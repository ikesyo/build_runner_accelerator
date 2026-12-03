use super::asset_request::{AssetOp, AssetRequest};
use super::asset_rpc::{
    batch_asset_request_context, missing_asset_response, validate_asset_request_context,
};
use super::client::{has_capability, is_worker_script, require_overlay_blob_capability};
use super::overlay_blob::{OverlayBlobEntry, OverlayBlobMetadata, empty_overlay_blob_metadata};
use super::pool::{
    homogeneous_resolver_usage_key, remember_resolver_usage, target_worker_count,
    validate_memory_overlay,
};
use super::request::{BuildRequest, batch_blocked_assets};
use super::wire::{
    AssetInterner, BatchWire, BlockedAssetsCache, PlainAssetIds, ResetDeltaFields,
    batch_request_wires, batch_request_wires_with, batch_shared_fields, batch_shared_request_wires,
    build_wire, compute_asset_digest_delta, reset_resolver_wire, rollback_asset_dictionary,
    write_batch_frame, write_reset_frame,
};
use crate::visibility::AssetVisibility;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[cfg(unix)]
mod batch_transport {
    use super::*;
    use crate::protocol::{BINARY_BUILD_RESULT_MAGIC, write_binary_frame_with_magic, write_frame};
    use crate::worker::{LazyBuildState, WorkerClient};
    use crate::worker_kernel::WorkerArtifact;
    use crate::workspace::Workspace;
    use serde_json::Value;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    struct TemporaryRoot(PathBuf);

    impl Drop for TemporaryRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl TemporaryRoot {
        fn workspace() -> io::Result<(Self, Workspace)> {
            let root = Self(std::env::temp_dir().join(format!(
                "batch-transport-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )));
            std::fs::create_dir_all(root.0.join(".dart_tool"))?;
            std::fs::create_dir_all(root.0.join("lib"))?;
            std::fs::write(root.0.join("lib/input.txt"), "input\n")?;
            std::fs::write(root.0.join("pubspec.yaml"), "name: example\n")?;
            std::fs::write(
                root.0.join(".dart_tool/package_config.json"),
                r#"{"configVersion":2,"packages":[{"name":"example","rootUri":"../"}]}"#,
            )?;
            let workspace = Workspace::load(root.0.clone())?;
            Ok((root, workspace))
        }

        fn replay(&self, response: Vec<u8>, script: &str) -> io::Result<WorkerClient> {
            std::fs::write(self.0.join("response.bin"), response)?;
            let executable = self.0.join("worker.sh");
            std::fs::write(&executable, script)?;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))?;
            WorkerClient::start(
                &self.0,
                "unused",
                "unused",
                &WorkerArtifact::Aot(executable),
            )
        }
    }

    #[test]
    fn workspace_lease_after_skipped_reset_sends_updates_and_known_deletions() -> io::Result<()> {
        use super::super::workspace::{
            ResetBlobCache, WorkspaceBaseline, WorkspaceLease, WorkspaceWorkerFactory, run_worker,
        };
        use std::fs;
        use std::sync::{OnceLock, mpsc};

        let (root, workspace) = TemporaryRoot::workspace()?;
        let executable = root.0.join("worker.sh");
        // Capture each framed request before replying to it.
        fs::write(
            &executable,
            r#"#!/bin/sh
set -eu
for id in 1 2 3 4 5 6; do
    set -- $(dd bs=1 count=4 2>/dev/null | od -An -tu1)
    length=$((($1 << 24) + ($2 << 16) + ($3 << 8) + $4))
    dd bs=1 count="$length" of="request-$id.json" 2>/dev/null
    cat "response-$id.bin"
done
"#,
        )?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        write_frame(
            &mut fs::File::create(root.0.join("response-1.bin"))?,
            &json!({
                "v": 1, "type": "initialized", "id": 1,
                "accelerator_version": env!("CARGO_PKG_VERSION"),
                "capabilities": ["asset-rpc-binary-read-v1", "build-result-binary-v1",
                    "shared-blocked-assets-v1", "reset-overlay-blob-v1",
                    "workspace-reset-delta-v1"]
            }),
        )?;
        for id in [3, 4, 6] {
            write_binary_frame_with_magic(
                &mut fs::File::create(root.0.join(format!("response-{id}.bin")))?,
                BINARY_BUILD_RESULT_MAGIC,
                &json!({
                    "v": 1, "type": "build_batch_result", "id": id, "encoding": "raw",
                    "results": [{
                        "v": 1, "type": "build_result", "id": 0, "status": "success",
                        "encoding": "raw", "outputs": [], "deleted": [], "reads": [],
                        "resolver_reads": [], "resolver_entrypoints": [], "resolver_used": false,
                        "glob_reads": [], "diagnostics": []
                    }],
                    "dep_graph": {}
                }),
                &[],
            )?;
        }

        let updated = "example|lib/updated.dart";
        let removed = "example|lib/removed.dart";
        let missing = "example|lib/missing.dart";
        let visibility = AssetVisibility::default();
        let empty = BTreeSet::new();
        let initial = WorkspaceBaseline::new(
            &BTreeMap::from([(removed.into(), Arc::from(&b"previously generated"[..]))]),
            &empty,
            &empty,
            &visibility,
            &empty,
        );
        let changed = WorkspaceBaseline::new(
            &BTreeMap::from([(updated.into(), Arc::from(&b"generated"[..]))]),
            &BTreeSet::from([removed.into(), missing.into()]),
            &BTreeSet::from([removed.into()]),
            &visibility,
            &empty,
        );
        for (id, target) in [(2, initial.id()), (5, changed.id())] {
            write_frame(
                &mut fs::File::create(root.0.join(format!("response-{id}.bin")))?,
                &json!({"v": 1, "type": "reset_resolver", "id": id, "epoch": 1, "target": target}),
            )?;
        }
        let requests = Arc::new(vec![
            build_request(0, false),
            build_request(1, true),
            build_request(1, false),
        ]);
        let (leases, work) = mpsc::sync_channel(3);
        let (completed, results) = mpsc::channel();
        for (index, baseline) in [initial.clone(), changed.clone(), changed.clone()]
            .into_iter()
            .enumerate()
        {
            leases
                .send(WorkspaceLease {
                    trace_context: None,
                    queued: None,
                    application: index,
                    package: "example".into(),
                    requests: requests.clone(),
                    range: index..index + 1,
                    baseline,
                })
                .unwrap();
        }
        drop(leases);
        let outcome = run_worker(
            0,
            &WorkspaceWorkerFactory {
                reset_blobs: ResetBlobCache::default(),
                workspace: &workspace,
                dart_binary: "unused",
                worker_executable: "unused",
                auto_worker_artifact: false,
                artifact: OnceLock::from(Ok(WorkerArtifact::Aot(executable))),
                phase_count: 2,
                restrictions: BTreeMap::new(),
                retained_output_guard: false,
                asset_digests: None,
                visibility: &visibility,
            },
            work,
            completed,
            None,
        );
        for index in 0..3 {
            let completion = results.recv().unwrap();
            assert_eq!(completion.application, index);
            assert_eq!(completion.results?.len(), 1);
        }
        assert_eq!(outcome.resets, 2);

        let read_request = |id| -> io::Result<Value> {
            Ok(serde_json::from_reader(fs::File::open(
                root.0.join(format!("request-{id}.json")),
            )?)?)
        };
        let first_reset = read_request(2)?;
        assert_eq!(first_reset["epoch"], 1);
        assert_eq!(first_reset["base"], 0);
        assert_eq!(first_reset["target"], initial.id());
        assert_eq!(first_reset["updated_sources"], json!([removed]));
        assert_eq!(read_request(4)?["type"], "build_batch");
        let reset = read_request(5)?;
        assert_eq!(reset["type"], "reset_resolver");
        assert_eq!(reset["epoch"], 1);
        assert_eq!(reset["base"], initial.id());
        assert_eq!(reset["target"], changed.id());
        assert_eq!(reset["updated_sources"], json!([updated]));
        assert_eq!(reset["deleted_sources"], json!([removed]));
        assert_eq!(reset["deleted_cache"], json!([]));
        assert_eq!(reset["released_sources"], json!([]));
        assert_eq!(reset["released_cache"], json!([]));
        assert_eq!(
            read_request(6)?["blocked_assets"],
            json!([missing, removed])
        );
        Ok(())
    }

    fn run_workspace_package_switch(
        set_package_capable: bool,
        switch_fails: bool,
    ) -> io::Result<()> {
        use super::super::workspace::{
            ResetBlobCache, WorkspaceBaseline, WorkspaceLease, WorkspaceWorkerFactory, run_worker,
        };
        use std::fs;
        use std::sync::{OnceLock, mpsc};

        let (root, workspace) = TemporaryRoot::workspace()?;
        let executable = root.0.join("worker.sh");
        fs::write(
            &executable,
            r#"#!/bin/sh
set -eu
for id in 1 2 3 4; do
    set -- $(dd bs=1 count=4 2>/dev/null | od -An -tu1)
    length=$((($1 << 24) + ($2 << 16) + ($3 << 8) + $4))
    dd bs=1 count="$length" of="request-$id.json" 2>/dev/null
    cat "response-$id.bin"
done
"#,
        )?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;

        let mut capabilities = vec![
            "asset-rpc-binary-read-v1",
            "build-result-binary-v1",
            "shared-blocked-assets-v1",
            "reset-overlay-blob-v1",
            "workspace-reset-delta-v1",
        ];
        if set_package_capable {
            capabilities.push("set-package-v1");
        }
        write_frame(
            &mut fs::File::create(root.0.join("response-1.bin"))?,
            &json!({
                "v": 1, "type": "initialized", "id": 1,
                "accelerator_version": env!("CARGO_PKG_VERSION"),
                "capabilities": capabilities
            }),
        )?;
        let switch_response = if switch_fails {
            json!({"v": 1, "type": "error", "id": 3, "error": "package switch rejected"})
        } else if set_package_capable {
            json!({"v": 1, "type": "package_set", "id": 3, "package": "other"})
        } else {
            json!({
                "v": 1, "type": "initialized", "id": 3,
                "accelerator_version": env!("CARGO_PKG_VERSION"),
                "capabilities": capabilities
            })
        };
        write_frame(
            &mut fs::File::create(root.0.join("response-3.bin"))?,
            &switch_response,
        )?;
        for id in [2, 4] {
            write_binary_frame_with_magic(
                &mut fs::File::create(root.0.join(format!("response-{id}.bin")))?,
                BINARY_BUILD_RESULT_MAGIC,
                &json!({
                    "v": 1, "type": "build_batch_result", "id": id, "encoding": "raw",
                    "results": [{
                        "v": 1, "type": "build_result", "id": 0, "status": "success",
                        "encoding": "raw", "outputs": [], "deleted": [], "reads": [],
                        "resolver_reads": [], "resolver_entrypoints": [], "resolver_used": false,
                        "glob_reads": [], "diagnostics": []
                    }],
                    "dep_graph": {}
                }),
                &[],
            )?;
        }

        let visibility = AssetVisibility::default();
        let empty = BTreeSet::new();
        let first_baseline =
            WorkspaceBaseline::new(&BTreeMap::new(), &empty, &empty, &visibility, &empty);
        let second_baseline =
            WorkspaceBaseline::new(&BTreeMap::new(), &empty, &empty, &visibility, &empty);
        let requests = Arc::new(vec![build_request(0, false), build_request(0, false)]);
        let (leases, work) = mpsc::sync_channel(2);
        let (completed, results) = mpsc::channel();
        for (index, (package, baseline)) in
            [("example", first_baseline), ("other", second_baseline)]
                .into_iter()
                .enumerate()
        {
            leases
                .send(WorkspaceLease {
                    trace_context: None,
                    queued: None,
                    application: index,
                    package: package.into(),
                    requests: requests.clone(),
                    range: index..index + 1,
                    baseline,
                })
                .unwrap();
        }
        drop(leases);

        let outcome = run_worker(
            0,
            &WorkspaceWorkerFactory {
                reset_blobs: ResetBlobCache::default(),
                workspace: &workspace,
                dart_binary: "unused",
                worker_executable: "unused",
                auto_worker_artifact: false,
                artifact: OnceLock::from(Ok(WorkerArtifact::Aot(executable))),
                phase_count: 1,
                restrictions: BTreeMap::new(),
                retained_output_guard: false,
                asset_digests: None,
                visibility: &visibility,
            },
            work,
            completed,
            None,
        );
        for index in 0..2 {
            let completion = results.recv().unwrap();
            assert_eq!(completion.application, index);
            if switch_fails && index == 1 {
                assert!(completion.results.is_err());
            } else {
                assert_eq!(completion.results?.len(), 1);
            }
        }
        assert_eq!(outcome.resets, 0);

        let read_request = |id| -> io::Result<Value> {
            Ok(serde_json::from_reader(fs::File::open(
                root.0.join(format!("request-{id}.json")),
            )?)?)
        };
        assert_eq!(read_request(1)?["type"], "initialize");
        assert_eq!(read_request(1)?["package"], "example");
        assert_eq!(read_request(2)?["type"], "build_batch");
        let third = read_request(3)?;
        assert_eq!(third["package"], "other");
        if switch_fails {
            assert_eq!(third["type"], "set_package");
            assert_eq!(outcome.initializes, 1);
            assert_eq!(outcome.package_switches, 0);
            assert!(outcome.worker.is_none());
            return Ok(());
        }
        assert_eq!(read_request(4)?["type"], "build_batch");
        if set_package_capable {
            assert_eq!(third["type"], "set_package");
            assert_eq!(outcome.initializes, 1);
            assert_eq!(outcome.package_switches, 1);
        } else {
            assert_eq!(third["type"], "initialize");
            assert_eq!(outcome.initializes, 2);
            assert_eq!(outcome.package_switches, 0);
        }
        Ok(())
    }

    #[test]
    fn workspace_lease_uses_set_package_when_worker_supports_it() -> io::Result<()> {
        run_workspace_package_switch(true, false)
    }

    #[test]
    fn batch_trace_follows_package_switch_and_batch_creation_paths() -> io::Result<()> {
        // Isolate the process-cached sink settings and capture the real wall stream.
        const CHILD: &str = "BRA_TEST_BATCH_TRACE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let _session = crate::wall::Session::new();
            run_workspace_package_switch(true, false)?;
            discarded_prepared_batch_frame_rolls_back_dictionary_and_preserves_digest_delta()?;
            return check_response(true, BatchReply::Complete);
        }
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("BUILD_RUNNER_ACCELERATOR_WALL_TRACE", "1")
            .env_remove("BUILD_RUNNER_ACCELERATOR_WALL_TRACE_MAX_EVENTS")
            .env_remove("BUILD_RUNNER_ACCELERATOR_OTEL_FILE")
            .output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        let records = stderr
            .lines()
            .filter_map(|line| line.strip_prefix("Rust wall trace: "))
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        for (stage, expected_packages) in [
            ("worker_lease", vec![Some("example"), Some("other")]),
            ("worker_batch", vec![Some("example"), Some("other"), None]),
            ("worker_batch_lazy", vec![None]),
        ] {
            let spans = records
                .iter()
                .filter(|e| e["stage"] == stage)
                .collect::<Vec<_>>();
            assert_eq!(spans.len(), expected_packages.len(), "{stage}");
            for (span, package) in spans.into_iter().zip(expected_packages) {
                assert_eq!(span["package"].as_str(), package);
                if stage == "worker_batch" && package.is_none() {
                    assert!(span.get("builder").is_none() && span.get("phase").is_none());
                } else {
                    assert_eq!(span["phase"], 0);
                    assert_eq!(span["builder"], "example:builder");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn workspace_lease_falls_back_to_initialize_without_set_package_capability() -> io::Result<()> {
        run_workspace_package_switch(false, false)
    }

    #[test]
    fn workspace_lease_retires_worker_after_failed_set_package() -> io::Result<()> {
        run_workspace_package_switch(true, true)
    }

    fn write_empty_batch_response(path: &std::path::Path, id: u64) -> io::Result<()> {
        write_binary_frame_with_magic(
            &mut std::fs::File::create(path)?,
            BINARY_BUILD_RESULT_MAGIC,
            &json!({
                "v": 1, "type": "build_batch_result", "id": id, "encoding": "raw",
                "results": [{
                    "v": 1, "type": "build_result", "id": 0, "status": "success",
                    "encoding": "raw", "outputs": [], "deleted": [], "reads": [],
                    "resolver_reads": [], "resolver_entrypoints": [], "resolver_used": false,
                    "glob_reads": [], "diagnostics": []
                }],
                "dep_graph": {}
            }),
            &[],
        )?;
        Ok(())
    }

    fn write_capturing_worker_script(
        executable: &std::path::Path,
        count: usize,
        disconnect_at: Option<usize>,
    ) -> io::Result<()> {
        let mut script = String::from("#!/bin/sh\nset -eu\n");
        for id in 1..=count {
            script.push_str(&format!(
                r#"set -- $(dd bs=1 count=4 2>/dev/null | od -An -tu1)
length=$((($1 << 24) + ($2 << 16) + ($3 << 8) + $4))
dd bs=1 count="$length" of="request-{id}.json" 2>/dev/null
blob_path=$(sed -n 's/.*"path":"\([^"]*\)".*/\1/p' "request-{id}.json")
if [ -n "$blob_path" ] && [ -f "$blob_path" ]; then
    cp "$blob_path" "blob-{id}.bin"
fi
"#
            ));
            if disconnect_at == Some(id) {
                script.push_str("exit 0\n");
            } else {
                script.push_str(&format!("cat \"response-{id}.bin\"\n"));
            }
        }
        std::fs::write(executable, script)?;
        std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o700))
    }

    #[test]
    fn workspace_delta_rejects_worker_without_capability() -> io::Result<()> {
        use super::super::workspace::{
            ResetBlobCache, WorkspaceBaseline, WorkspaceLease, WorkspaceWorkerFactory, run_worker,
        };
        use std::fs;
        use std::sync::{OnceLock, mpsc};

        let (root, workspace) = TemporaryRoot::workspace()?;
        let executable = root.0.join("worker.sh");
        write_capturing_worker_script(&executable, 1, None)?;
        write_frame(
            &mut fs::File::create(root.0.join("response-1.bin"))?,
            &json!({
                "v": 1, "type": "initialized", "id": 1,
                "accelerator_version": env!("CARGO_PKG_VERSION"),
                "capabilities": ["asset-rpc-binary-read-v1", "build-result-binary-v1",
                    "shared-blocked-assets-v1", "reset-overlay-blob-v1"]
            }),
        )?;

        let visibility = AssetVisibility::default();
        let empty = BTreeSet::new();
        let baseline =
            WorkspaceBaseline::new(&BTreeMap::new(), &empty, &empty, &visibility, &empty);
        let requests = Arc::new(vec![build_request(0, false)]);
        let (leases, work) = mpsc::sync_channel(1);
        let (completed, results) = mpsc::channel();
        leases
            .send(WorkspaceLease {
                trace_context: None,
                queued: None,
                application: 0,
                package: "example".into(),
                requests,
                range: 0..1,
                baseline,
            })
            .unwrap();
        drop(leases);

        let outcome = run_worker(
            0,
            &WorkspaceWorkerFactory {
                reset_blobs: ResetBlobCache::default(),
                workspace: &workspace,
                dart_binary: "unused",
                worker_executable: "unused",
                auto_worker_artifact: false,
                artifact: OnceLock::from(Ok(WorkerArtifact::Aot(executable))),
                phase_count: 1,
                restrictions: BTreeMap::new(),
                retained_output_guard: false,
                asset_digests: None,
                visibility: &visibility,
            },
            work,
            completed,
            None,
        );
        let completion = results.recv().unwrap();
        let error = completion.results.unwrap_err().to_string();
        assert!(error.contains("workspace-reset-delta-v1"), "{error}");
        assert!(outcome.worker.is_none());
        assert_eq!(outcome.initializes, 0);
        Ok(())
    }

    #[test]
    fn workspace_delta_first_reset_reuse_multi_skip_empty_blob_and_metrics() -> io::Result<()> {
        use super::super::workspace::{
            ResetBlobCache, WorkspaceBaseline, WorkspaceLease, WorkspaceWorkerFactory, run_worker,
        };
        use std::fs;
        use std::sync::{OnceLock, mpsc};

        let (root, workspace) = TemporaryRoot::workspace()?;
        let executable = root.0.join("worker.sh");
        // Frames:
        // 1: initialize
        // 2: reset (0 -> A), 3: batch (lease 0, normal A)
        // 4: batch (lease 1, Reuse A - no reset!)
        // 5: batch (lease 2, Skip B - post_process)
        // 6: batch (lease 3, Skip C - post_process)
        // 7: reset (A -> D), 8: batch (lease 4, normal D)
        // 9: reset (D -> E, empty puts!), 10: batch (lease 5, normal E)
        write_capturing_worker_script(&executable, 10, None)?;
        write_frame(
            &mut fs::File::create(root.0.join("response-1.bin"))?,
            &json!({
                "v": 1, "type": "initialized", "id": 1,
                "accelerator_version": env!("CARGO_PKG_VERSION"),
                "capabilities": ["asset-rpc-binary-read-v1", "build-result-binary-v1",
                    "shared-blocked-assets-v1", "reset-overlay-blob-v1",
                    "workspace-reset-delta-v1"]
            }),
        )?;

        let keep_arc = "example|lib/keep_arc.dart";
        let keep_bytes = "example|lib/keep_bytes.dart";
        let modified = "example|lib/modified.dart";
        let released = "example|lib/released.dart";
        let added = "example|lib/added.dart";
        let empty_file = "example|lib/empty.dart";
        let unnotified = "example|lib/unnotified.dart";

        let visibility = AssetVisibility::default();
        let empty = BTreeSet::new();
        let shared = Arc::<[u8]>::from(&b"unchanged-arc"[..]);

        let baseline_a = WorkspaceBaseline::new(
            &BTreeMap::from([
                (keep_arc.into(), Arc::clone(&shared)),
                (keep_bytes.into(), Arc::<[u8]>::from(&b"same-bytes"[..])),
                (modified.into(), Arc::<[u8]>::from(&b"old"[..])),
                (released.into(), Arc::<[u8]>::from(&b"drop"[..])),
                (empty_file.into(), Arc::<[u8]>::from(&b""[..])),
            ]),
            &BTreeSet::from([unnotified.into()]),
            &empty,
            &visibility,
            &empty,
        );
        let baseline_b = WorkspaceBaseline::new(
            &BTreeMap::from([(added.into(), Arc::<[u8]>::from(&b"intermediate-b"[..]))]),
            &BTreeSet::from(["example|lib/skip_b_del.dart".into()]),
            &empty,
            &visibility,
            &empty,
        );
        let baseline_c = WorkspaceBaseline::new(
            &BTreeMap::from([(added.into(), Arc::<[u8]>::from(&b"intermediate-c"[..]))]),
            &BTreeSet::from(["example|lib/skip_c_del.dart".into()]),
            &empty,
            &visibility,
            &empty,
        );
        let baseline_d = WorkspaceBaseline::new(
            &BTreeMap::from([
                (keep_arc.into(), Arc::clone(&shared)),
                (keep_bytes.into(), Arc::<[u8]>::from(&b"same-bytes"[..])),
                (modified.into(), Arc::<[u8]>::from(&b"new-content"[..])),
                (added.into(), Arc::<[u8]>::from(&b"fresh"[..])),
                (empty_file.into(), Arc::<[u8]>::from(&b""[..])),
            ]),
            &BTreeSet::from([unnotified.into()]),
            &empty,
            &visibility,
            &empty,
        );
        let baseline_e = WorkspaceBaseline::new(
            &BTreeMap::from([
                (keep_arc.into(), Arc::clone(&shared)),
                (keep_bytes.into(), Arc::<[u8]>::from(&b"same-bytes"[..])),
                (added.into(), Arc::<[u8]>::from(&b"fresh"[..])),
                (empty_file.into(), Arc::<[u8]>::from(&b""[..])),
            ]),
            &BTreeSet::from([modified.into(), unnotified.into()]),
            &BTreeSet::from([modified.into()]),
            &visibility,
            &empty,
        );

        for (id, target) in [
            (2, baseline_a.id()),
            (7, baseline_d.id()),
            (9, baseline_e.id()),
        ] {
            write_frame(
                &mut fs::File::create(root.0.join(format!("response-{id}.bin")))?,
                &json!({"v": 1, "type": "reset_resolver", "id": id, "epoch": 1, "target": target}),
            )?;
        }
        for id in [3, 4, 5, 6, 8, 10] {
            write_empty_batch_response(&root.0.join(format!("response-{id}.bin")), id)?;
        }

        let requests = Arc::new(vec![
            build_request(0, false),
            build_request(0, false),
            build_request(1, true),
            build_request(1, true),
            build_request(1, false),
            build_request(2, false),
        ]);
        let (leases, work) = mpsc::sync_channel(6);
        let (completed, results) = mpsc::channel();
        for (index, baseline) in [
            baseline_a.clone(),
            baseline_a.clone(),
            baseline_b,
            baseline_c,
            baseline_d.clone(),
            baseline_e.clone(),
        ]
        .into_iter()
        .enumerate()
        {
            leases
                .send(WorkspaceLease {
                    trace_context: None,
                    queued: None,
                    application: index,
                    package: "example".into(),
                    requests: requests.clone(),
                    range: index..index + 1,
                    baseline,
                })
                .unwrap();
        }
        drop(leases);

        let outcome = run_worker(
            0,
            &WorkspaceWorkerFactory {
                reset_blobs: ResetBlobCache::default(),
                workspace: &workspace,
                dart_binary: "unused",
                worker_executable: "unused",
                auto_worker_artifact: false,
                artifact: OnceLock::from(Ok(WorkerArtifact::Aot(executable))),
                phase_count: 3,
                restrictions: BTreeMap::new(),
                retained_output_guard: false,
                asset_digests: None,
                visibility: &visibility,
            },
            work,
            completed,
            None,
        );
        for index in 0..6 {
            let completion = results.recv().unwrap();
            assert_eq!(completion.application, index);
            assert_eq!(completion.results?.len(), 1);
        }
        assert_eq!(outcome.resets, 3);

        let read_request = |id| -> io::Result<Value> {
            Ok(serde_json::from_reader(fs::File::open(
                root.0.join(format!("request-{id}.json")),
            )?)?)
        };

        // Reset 1 (id=2): empty -> A
        let r1 = read_request(2)?;
        assert_eq!(r1["epoch"], 1);
        assert_eq!(r1["base"], 0);
        assert_eq!(r1["target"], baseline_a.id());
        assert_eq!(
            r1["updated_sources"],
            json!([empty_file, keep_arc, keep_bytes, modified, released])
        );
        let r1_index = r1["overlay_blob"]["index"].as_object().unwrap();
        assert_eq!(r1_index.len(), 5);
        assert_eq!(r1_index[empty_file]["length"], 0);
        assert_eq!(
            fs::read(root.0.join("blob-2.bin"))?,
            b"unchanged-arcsame-bytesolddrop"
        );
        // Blob file is unlinked after ACK.
        assert!(!std::path::Path::new(r1["overlay_blob"]["path"].as_str().unwrap()).exists());

        // Lease 1 (id=4): Reuse A — no reset frame between batch 3 and batch 4.
        assert_eq!(read_request(4)?["type"], "build_batch");
        // Skipped leases 2 & 3 still get their own blocked_assets.
        assert_eq!(
            read_request(5)?["blocked_assets"],
            json!(["example|lib/skip_b_del.dart"])
        );
        assert_eq!(
            read_request(6)?["blocked_assets"],
            json!(["example|lib/skip_c_del.dart"])
        );

        // Reset 2 (id=7): direct diff(A, D), skipping B and C.
        let r2 = read_request(7)?;
        assert_eq!(r2["epoch"], 1);
        assert_eq!(r2["base"], baseline_a.id());
        assert_eq!(r2["target"], baseline_d.id());
        assert_eq!(r2["updated_sources"], json!([added, modified]));
        assert_eq!(r2["deleted_sources"], json!([]));
        assert_eq!(r2["released_sources"], json!([released]));
        assert_eq!(r2["released_cache"], json!([]));
        let r2_index = r2["overlay_blob"]["index"].as_object().unwrap();
        assert_eq!(
            r2_index.keys().cloned().collect::<Vec<_>>(),
            vec![added.to_owned(), modified.to_owned()]
        );
        assert_eq!(fs::read(root.0.join("blob-7.bin"))?, b"freshnew-content");
        assert!(!std::path::Path::new(r2["overlay_blob"]["path"].as_str().unwrap()).exists());

        // Reset 3 (id=9): diff(D, E) has only a deletion (no puts) -> explicit null-path descriptor, no file.
        let r3 = read_request(9)?;
        assert_eq!(r3["epoch"], 1);
        assert_eq!(r3["base"], baseline_d.id());
        assert_eq!(r3["target"], baseline_e.id());
        assert_eq!(r3["updated_sources"], json!([]));
        assert_eq!(r3["deleted_sources"], json!([modified]));
        assert_eq!(
            r3["overlay_blob"],
            json!({"path": null, "length": 0, "index": {}})
        );
        assert!(!root.0.join("blob-9.bin").exists());

        // Metrics verify full-equivalent vs sent delta counts and blob file count.
        let m = outcome.reset_metrics;
        assert_eq!(m.full_overlay_entries, 14);
        assert_eq!(m.full_deleted_entries, 1);
        assert_eq!(
            m.full_overlay_bytes,
            (b"unchanged-arcsame-bytesolddrop".len()
                + b"unchanged-arcsame-bytesnew-contentfresh".len()
                + b"unchanged-arcsame-bytesfresh".len()) as u64
        );
        assert_eq!(m.delta_puts, 7);
        assert_eq!(m.delta_deletes, 1);
        assert_eq!(m.delta_releases, 1);
        assert_eq!(
            m.blob_bytes_written,
            (b"unchanged-arcsame-bytesolddrop".len() + b"freshnew-content".len()) as u64
        );
        assert_eq!(m.blob_files_written, 2);
        Ok(())
    }

    #[test]
    fn workspace_delta_different_workers_different_bases_to_same_target() -> io::Result<()> {
        use super::super::workspace::{
            ResetBlobCache, WorkspaceBaseline, WorkspaceLease, WorkspaceWorkerFactory, run_worker,
        };
        use std::fs;
        use std::sync::{OnceLock, mpsc};

        let a_only = "example|lib/a_only.dart";
        let b_only = "example|lib/b_only.dart";
        let shared_key = "example|lib/shared.dart";
        let visibility = AssetVisibility::default();
        let empty = BTreeSet::new();
        let shared_bytes = Arc::<[u8]>::from(&b"common"[..]);

        let base_a = WorkspaceBaseline::new(
            &BTreeMap::from([
                (a_only.into(), Arc::<[u8]>::from(&b"from-a"[..])),
                (shared_key.into(), Arc::clone(&shared_bytes)),
            ]),
            &empty,
            &empty,
            &visibility,
            &empty,
        );
        let base_b = WorkspaceBaseline::new(
            &BTreeMap::from([(b_only.into(), Arc::<[u8]>::from(&b"from-b"[..]))]),
            &empty,
            &empty,
            &visibility,
            &empty,
        );
        let target = WorkspaceBaseline::new(
            &BTreeMap::from([
                (a_only.into(), Arc::<[u8]>::from(&b"from-a"[..])),
                (b_only.into(), Arc::<[u8]>::from(&b"from-b"[..])),
                (shared_key.into(), Arc::clone(&shared_bytes)),
            ]),
            &empty,
            &empty,
            &visibility,
            &empty,
        );

        let run_one = |initial: Arc<WorkspaceBaseline>| -> io::Result<(Value, Vec<u8>)> {
            let (root, workspace) = TemporaryRoot::workspace()?;
            let executable = root.0.join("worker.sh");
            write_capturing_worker_script(&executable, 5, None)?;
            write_frame(
                &mut fs::File::create(root.0.join("response-1.bin"))?,
                &json!({
                    "v": 1, "type": "initialized", "id": 1,
                    "accelerator_version": env!("CARGO_PKG_VERSION"),
                    "capabilities": ["asset-rpc-binary-read-v1", "build-result-binary-v1",
                        "shared-blocked-assets-v1", "reset-overlay-blob-v1",
                        "workspace-reset-delta-v1"]
                }),
            )?;
            write_frame(
                &mut fs::File::create(root.0.join("response-2.bin"))?,
                &json!({"v": 1, "type": "reset_resolver", "id": 2, "epoch": 1, "target": initial.id()}),
            )?;
            write_empty_batch_response(&root.0.join("response-3.bin"), 3)?;
            write_frame(
                &mut fs::File::create(root.0.join("response-4.bin"))?,
                &json!({"v": 1, "type": "reset_resolver", "id": 4, "epoch": 1, "target": target.id()}),
            )?;
            write_empty_batch_response(&root.0.join("response-5.bin"), 5)?;

            let requests = Arc::new(vec![build_request(0, false), build_request(1, false)]);
            let (leases, work) = mpsc::sync_channel(2);
            let (completed, results) = mpsc::channel();
            for (index, baseline) in [initial, target.clone()].into_iter().enumerate() {
                leases
                    .send(WorkspaceLease {
                        trace_context: None,
                        queued: None,
                        application: index,
                        package: "example".into(),
                        requests: requests.clone(),
                        range: index..index + 1,
                        baseline,
                    })
                    .unwrap();
            }
            drop(leases);
            let outcome = run_worker(
                0,
                &WorkspaceWorkerFactory {
                    reset_blobs: ResetBlobCache::default(),
                    workspace: &workspace,
                    dart_binary: "unused",
                    worker_executable: "unused",
                    auto_worker_artifact: false,
                    artifact: OnceLock::from(Ok(WorkerArtifact::Aot(executable))),
                    phase_count: 2,
                    restrictions: BTreeMap::new(),
                    retained_output_guard: false,
                    asset_digests: None,
                    visibility: &visibility,
                },
                work,
                completed,
                None,
            );
            assert_eq!(outcome.resets, 2);
            for _ in 0..2 {
                assert_eq!(results.recv().unwrap().results?.len(), 1);
            }
            let req = serde_json::from_reader(fs::File::open(root.0.join("request-4.json"))?)?;
            let blob = fs::read(root.0.join("blob-4.bin"))?;
            Ok((req, blob))
        };

        let (req_a, blob_a) = run_one(base_a.clone())?;
        assert_eq!(req_a["base"], base_a.id());
        assert_eq!(req_a["target"], target.id());
        assert_eq!(req_a["updated_sources"], json!([b_only]));
        assert_eq!(blob_a, b"from-b");

        let (req_b, blob_b) = run_one(base_b.clone())?;
        assert_eq!(req_b["base"], base_b.id());
        assert_eq!(req_b["target"], target.id());
        assert_eq!(req_b["updated_sources"], json!([a_only, shared_key]));
        assert_eq!(blob_b, b"from-acommon");
        Ok(())
    }

    const PRESERVE_SWITCH_CAPS: &[&str] = &["set-package-v1", "package-switch-preserve-state-v1"];

    fn source_baseline(
        entries: &[(&str, &[u8])],
    ) -> Arc<super::super::workspace::WorkspaceBaseline> {
        let overlay = entries
            .iter()
            .map(|(asset, bytes)| ((*asset).to_owned(), Arc::from(*bytes)))
            .collect();
        let empty = BTreeSet::new();
        super::super::workspace::WorkspaceBaseline::new(
            &overlay,
            &empty,
            &empty,
            &AssetVisibility::default(),
            &empty,
        )
    }

    enum SwitchReply {
        Init(&'static [&'static str]),
        Reset {
            epoch: u64,
            target: u64,
        },
        PackageSet {
            package: &'static str,
            preserve_state: Option<bool>,
        },
        Raw(Value),
        Batch,
    }

    struct SwitchHarness {
        outcome: super::super::workspace::WorkspaceWorkerOutcome,
        completions: Vec<super::super::workspace::WorkspaceCompletion>,
        root: TemporaryRoot,
    }

    impl SwitchHarness {
        fn run(
            replies: &[SwitchReply],
            leases: &[(&str, Arc<super::super::workspace::WorkspaceBaseline>)],
        ) -> io::Result<Self> {
            use super::super::workspace::{
                ResetBlobCache, WorkspaceLease, WorkspaceWorkerFactory, run_worker,
            };
            use std::sync::{OnceLock, mpsc};

            let (root, workspace) = TemporaryRoot::workspace()?;
            let executable = root.0.join("worker.sh");
            write_capturing_worker_script(&executable, replies.len(), None)?;
            for (index, reply) in replies.iter().enumerate() {
                let id = (index + 1) as u64;
                let path = root.0.join(format!("response-{id}.bin"));
                match reply {
                    SwitchReply::Init(extra) => {
                        let mut capabilities = vec![
                            "asset-rpc-binary-read-v1",
                            "build-result-binary-v1",
                            "shared-blocked-assets-v1",
                            "reset-overlay-blob-v1",
                            "workspace-reset-delta-v1",
                        ];
                        capabilities.extend_from_slice(extra);
                        write_frame(
                            &mut std::fs::File::create(&path)?,
                            &json!({
                                "v": 1,
                                "type": "initialized",
                                "id": id,
                                "accelerator_version": env!("CARGO_PKG_VERSION"),
                                "capabilities": capabilities,
                            }),
                        )?;
                    }
                    SwitchReply::Reset { epoch, target } => {
                        write_frame(
                            &mut std::fs::File::create(&path)?,
                            &json!({
                                "v": 1,
                                "type": "reset_resolver",
                                "id": id,
                                "epoch": epoch,
                                "target": target,
                            }),
                        )?;
                    }
                    SwitchReply::PackageSet {
                        package,
                        preserve_state,
                    } => {
                        let mut reply = json!({
                            "v": 1,
                            "type": "package_set",
                            "id": id,
                            "package": package,
                        });
                        if let Some(preserved) = preserve_state {
                            reply["preserve_state"] = json!(preserved);
                        }
                        write_frame(&mut std::fs::File::create(&path)?, &reply)?;
                    }
                    SwitchReply::Raw(reply) => {
                        write_frame(&mut std::fs::File::create(&path)?, reply)?;
                    }
                    SwitchReply::Batch => write_empty_batch_response(&path, id)?,
                }
            }

            let visibility = AssetVisibility::default();
            let requests = Arc::new(
                (0..leases.len())
                    .map(|_| build_request(0, false))
                    .collect::<Vec<_>>(),
            );
            let (sender, work) = mpsc::sync_channel(leases.len());
            let (completed, results) = mpsc::channel();
            for (index, (package, baseline)) in leases.iter().enumerate() {
                sender
                    .send(WorkspaceLease {
                        trace_context: None,
                        queued: None,
                        application: index,
                        package: (*package).into(),
                        requests: requests.clone(),
                        range: index..index + 1,
                        baseline: Arc::clone(baseline),
                    })
                    .unwrap();
            }
            drop(sender);

            let outcome = run_worker(
                0,
                &WorkspaceWorkerFactory {
                    reset_blobs: ResetBlobCache::default(),
                    workspace: &workspace,
                    dart_binary: "unused",
                    worker_executable: "unused",
                    auto_worker_artifact: false,
                    artifact: OnceLock::from(Ok(WorkerArtifact::Aot(executable))),
                    phase_count: 1,
                    restrictions: BTreeMap::new(),
                    retained_output_guard: false,
                    asset_digests: None,
                    visibility: &visibility,
                },
                work,
                completed,
                None,
            );
            let completions = results.into_iter().collect();
            Ok(Self {
                outcome,
                completions,
                root,
            })
        }

        fn request(&self, id: usize) -> io::Result<Value> {
            Ok(serde_json::from_reader(std::fs::File::open(
                self.root.0.join(format!("request-{id}.json")),
            )?)?)
        }

        fn blob(&self, id: usize) -> io::Result<Vec<u8>> {
            std::fs::read(self.root.0.join(format!("blob-{id}.bin")))
        }

        fn has_request(&self, id: usize) -> bool {
            self.root.0.join(format!("request-{id}.json")).exists()
        }

        fn has_blob(&self, id: usize) -> bool {
            self.root.0.join(format!("blob-{id}.bin")).exists()
        }

        fn assert_all_succeeded(&self, expected: usize) {
            assert_eq!(self.completions.len(), expected);
            for (index, completion) in self.completions.iter().enumerate() {
                assert_eq!(completion.application, index);
                assert_eq!(completion.results.as_ref().unwrap().len(), 1);
            }
        }
    }

    #[test]
    fn workspace_delta_package_switch_and_reinitialize_restart_from_empty() -> io::Result<()> {
        let baseline_a = source_baseline(&[("example|lib/a.dart", b"aaa")]);
        let baseline_b = source_baseline(&[("other|lib/b.dart", b"bbb")]);

        for set_package_capable in [true, false] {
            let caps: &[&str] = if set_package_capable {
                &["set-package-v1"]
            } else {
                &[]
            };
            let switch_reply = |package| {
                if set_package_capable {
                    SwitchReply::PackageSet {
                        package,
                        preserve_state: None,
                    }
                } else {
                    SwitchReply::Init(caps)
                }
            };
            let run = SwitchHarness::run(
                &[
                    SwitchReply::Init(caps),
                    SwitchReply::Reset {
                        epoch: 1,
                        target: baseline_a.id(),
                    },
                    SwitchReply::Batch,
                    switch_reply("other"),
                    SwitchReply::Reset {
                        epoch: 2,
                        target: baseline_b.id(),
                    },
                    SwitchReply::Batch,
                    switch_reply("example"),
                    SwitchReply::Reset {
                        epoch: 3,
                        target: baseline_a.id(),
                    },
                    SwitchReply::Batch,
                ],
                &[
                    ("example", baseline_a.clone()),
                    ("other", baseline_b.clone()),
                    ("example", baseline_a.clone()),
                ],
            )?;

            run.assert_all_succeeded(3);
            assert_eq!(run.outcome.resets, 3);
            for id in [4, 7] {
                let switch_req = run.request(id)?;
                assert!(switch_req.get("preserve_state").is_none());
                assert_eq!(
                    switch_req["type"],
                    if set_package_capable {
                        "set_package"
                    } else {
                        "initialize"
                    }
                );
            }
            if set_package_capable {
                assert_eq!(run.outcome.initializes, 1);
                assert_eq!(run.outcome.package_switches, 2);
            } else {
                assert_eq!(run.outcome.initializes, 3);
                assert_eq!(run.outcome.package_switches, 0);
            }
            let r3 = run.request(8)?;
            assert_eq!(r3["epoch"], 3);
            assert_eq!(r3["base"], 0);
            assert_eq!(r3["target"], baseline_a.id());
            assert_eq!(r3["updated_sources"], json!(["example|lib/a.dart"]));
            assert_eq!(r3["released_sources"], json!([]));
        }
        Ok(())
    }

    #[test]
    fn workspace_delta_preserved_package_switch_reuses_diffs_and_releases_to_empty()
    -> io::Result<()> {
        let shared_asset = "example|lib/shared.dart";
        let only_a = "example|lib/only_a.dart";
        let added_b = "other|lib/added.dart";
        let baseline_a = source_baseline(&[(shared_asset, b"shared"), (only_a, b"old-a")]);
        let baseline_b = source_baseline(&[(shared_asset, b"shared"), (added_b, b"new-b")]);
        let baseline_empty = source_baseline(&[]);

        // 1: init(example) epoch 1 -> 2: reset(0 -> A) -> 3: batch(example, A)
        // 4: set_package(other, preserve) -> 5: batch(other, same-Arc A, no reset)
        // 6: set_package(example, preserve) -> 7: reset(epoch 1, A -> B) -> 8: batch(example, B)
        // 9: set_package(other, preserve) -> 10: reset(epoch 1, B -> empty) -> 11: batch(other, empty)
        let run = SwitchHarness::run(
            &[
                SwitchReply::Init(PRESERVE_SWITCH_CAPS),
                SwitchReply::Reset {
                    epoch: 1,
                    target: baseline_a.id(),
                },
                SwitchReply::Batch,
                SwitchReply::PackageSet {
                    package: "other",
                    preserve_state: Some(true),
                },
                SwitchReply::Batch,
                SwitchReply::PackageSet {
                    package: "example",
                    preserve_state: Some(true),
                },
                SwitchReply::Reset {
                    epoch: 1,
                    target: baseline_b.id(),
                },
                SwitchReply::Batch,
                SwitchReply::PackageSet {
                    package: "other",
                    preserve_state: Some(true),
                },
                SwitchReply::Reset {
                    epoch: 1,
                    target: baseline_empty.id(),
                },
                SwitchReply::Batch,
            ],
            &[
                ("example", baseline_a.clone()),
                ("other", baseline_a.clone()),
                ("example", baseline_b.clone()),
                ("other", baseline_empty.clone()),
            ],
        )?;

        run.assert_all_succeeded(4);
        assert_eq!(run.outcome.initializes, 1);
        assert_eq!(run.outcome.package_switches, 3);
        assert_eq!(run.outcome.resets, 3);
        assert!(run.outcome.worker.is_some());

        for (id, package) in [(4, "other"), (6, "example"), (9, "other")] {
            let switch_req = run.request(id)?;
            assert_eq!(switch_req["type"], "set_package");
            assert_eq!(switch_req["package"], package);
            assert_eq!(switch_req["preserve_state"], true);
        }
        // Same-Arc reuse across a preserved switch sends no reset.
        assert_eq!(run.request(5)?["type"], "build_batch");

        // Changed nonempty target after a preserved cross-package switch diffs in epoch 1.
        let diff_reset = run.request(7)?;
        assert_eq!(diff_reset["type"], "reset_resolver");
        assert_eq!(diff_reset["epoch"], 1);
        assert_eq!(diff_reset["base"], baseline_a.id());
        assert_eq!(diff_reset["target"], baseline_b.id());
        assert_eq!(diff_reset["updated_sources"], json!([added_b]));
        assert_eq!(diff_reset["deleted_sources"], json!([]));
        assert_eq!(diff_reset["released_sources"], json!([only_a]));
        assert_eq!(diff_reset["released_cache"], json!([]));
        assert_eq!(run.blob(7)?, b"new-b");

        // Empty target after a preserved cross-package switch sends a release diff.
        let release_reset = run.request(10)?;
        assert_eq!(release_reset["type"], "reset_resolver");
        assert_eq!(release_reset["epoch"], 1);
        assert_eq!(release_reset["base"], baseline_b.id());
        assert_eq!(release_reset["target"], baseline_empty.id());
        assert_eq!(release_reset["updated_sources"], json!([]));
        assert_eq!(release_reset["deleted_sources"], json!([]));
        assert_eq!(
            release_reset["released_sources"],
            json!([shared_asset, added_b])
        );
        assert_eq!(release_reset["released_cache"], json!([]));
        assert_eq!(
            release_reset["overlay_blob"],
            json!({"path": null, "length": 0, "index": {}})
        );
        assert!(!run.has_blob(10));
        assert_eq!(run.request(11)?["type"], "build_batch");
        Ok(())
    }

    #[test]
    fn workspace_delta_false_preserve_reply_forces_full_hydration_with_new_epoch() -> io::Result<()>
    {
        let asset_a = "example|lib/a.dart";
        let asset_b = "example|lib/b.dart";
        let baseline_a = source_baseline(&[(asset_a, b"aaa"), (asset_b, b"bbb")]);

        let run = SwitchHarness::run(
            &[
                SwitchReply::Init(PRESERVE_SWITCH_CAPS),
                SwitchReply::Reset {
                    epoch: 1,
                    target: baseline_a.id(),
                },
                SwitchReply::Batch,
                SwitchReply::PackageSet {
                    package: "other",
                    preserve_state: Some(false),
                },
                SwitchReply::Reset {
                    epoch: 2,
                    target: baseline_a.id(),
                },
                SwitchReply::Batch,
            ],
            &[
                ("example", baseline_a.clone()),
                ("other", baseline_a.clone()),
            ],
        )?;

        run.assert_all_succeeded(2);
        assert_eq!(run.outcome.initializes, 1);
        assert_eq!(run.outcome.package_switches, 1);
        assert_eq!(run.outcome.resets, 2);
        assert!(run.outcome.worker.is_some());

        let switch_req = run.request(4)?;
        assert_eq!(switch_req["type"], "set_package");
        assert_eq!(switch_req["package"], "other");
        assert_eq!(switch_req["preserve_state"], true);

        let rehydrate = run.request(5)?;
        assert_eq!(rehydrate["type"], "reset_resolver");
        assert_eq!(rehydrate["epoch"], 2);
        assert_eq!(rehydrate["base"], 0);
        assert_eq!(rehydrate["target"], baseline_a.id());
        assert_eq!(rehydrate["updated_sources"], json!([asset_a, asset_b]));
        assert_eq!(rehydrate["deleted_sources"], json!([]));
        assert_eq!(rehydrate["released_sources"], json!([]));
        assert_eq!(rehydrate["released_cache"], json!([]));
        assert_eq!(run.blob(5)?, b"aaabbb");
        Ok(())
    }

    #[test]
    fn workspace_delta_invalid_preserve_ack_fails_and_retires_worker() -> io::Result<()> {
        let baseline_a = source_baseline(&[("example|lib/a.dart", b"aaa")]);

        for bad_reply in [
            json!({"v": 1, "type": "package_set", "id": 4, "package": "other"}),
            json!({"v": 1, "type": "package_set", "id": 4, "package": "other", "preserve_state": null}),
            json!({"v": 1, "type": "package_set", "id": 4, "package": "other", "preserve_state": "true"}),
            json!({"v": 1, "type": "package_set", "id": 4, "package": "other", "preserve_state": 1}),
        ] {
            let run = SwitchHarness::run(
                &[
                    SwitchReply::Init(PRESERVE_SWITCH_CAPS),
                    SwitchReply::Reset {
                        epoch: 1,
                        target: baseline_a.id(),
                    },
                    SwitchReply::Batch,
                    SwitchReply::Raw(bad_reply),
                ],
                &[
                    ("example", baseline_a.clone()),
                    ("other", baseline_a.clone()),
                    ("other", baseline_a.clone()),
                ],
            )?;

            assert_eq!(run.completions.len(), 2);
            assert_eq!(run.completions[0].results.as_ref().unwrap().len(), 1);
            let err = run.completions[1].results.as_ref().unwrap_err().to_string();
            assert!(
                err.contains("worker package switch missing or invalid preserve_state"),
                "{err}"
            );
            assert_eq!(run.outcome.initializes, 1);
            assert_eq!(run.outcome.package_switches, 0);
            assert_eq!(run.outcome.resets, 1);
            assert!(run.outcome.worker.is_none());

            let switch_req = run.request(4)?;
            assert_eq!(switch_req["type"], "set_package");
            assert_eq!(switch_req["package"], "other");
            assert_eq!(switch_req["preserve_state"], true);
            assert!(!run.has_request(5));
        }
        Ok(())
    }

    #[test]
    fn workspace_delta_asset_interning_on_and_off() -> io::Result<()> {
        use super::super::workspace::{
            ResetBlobCache, WorkspaceBaseline, WorkspaceLease, WorkspaceWorkerFactory, run_worker,
        };
        use std::fs;
        use std::sync::{OnceLock, mpsc};

        for interning in [true, false] {
            let (root, workspace) = TemporaryRoot::workspace()?;
            let executable = root.0.join("worker.sh");
            write_capturing_worker_script(&executable, 5, None)?;
            let mut capabilities = vec![
                "asset-rpc-binary-read-v1",
                "build-result-binary-v1",
                "shared-blocked-assets-v1",
                "reset-overlay-blob-v1",
                "workspace-reset-delta-v1",
            ];
            if interning {
                capabilities.push("asset-id-interning-v1");
            }
            write_frame(
                &mut fs::File::create(root.0.join("response-1.bin"))?,
                &json!({
                    "v": 1, "type": "initialized", "id": 1,
                    "accelerator_version": env!("CARGO_PKG_VERSION"),
                    "capabilities": capabilities
                }),
            )?;
            let a = "example|lib/a.dart";
            let b = "example|lib/b.dart";
            let visibility = AssetVisibility::default();
            let empty = BTreeSet::new();
            let first = WorkspaceBaseline::new(
                &BTreeMap::from([(a.into(), Arc::<[u8]>::from(&b"one"[..]))]),
                &empty,
                &empty,
                &visibility,
                &empty,
            );
            let second = WorkspaceBaseline::new(
                &BTreeMap::from([(b.into(), Arc::<[u8]>::from(&b"two"[..]))]),
                &empty,
                &empty,
                &visibility,
                &empty,
            );
            write_frame(
                &mut fs::File::create(root.0.join("response-2.bin"))?,
                &json!({"v": 1, "type": "reset_resolver", "id": 2, "epoch": 1, "target": first.id()}),
            )?;
            write_empty_batch_response(&root.0.join("response-3.bin"), 3)?;
            write_frame(
                &mut fs::File::create(root.0.join("response-4.bin"))?,
                &json!({"v": 1, "type": "reset_resolver", "id": 4, "epoch": 1, "target": second.id()}),
            )?;
            write_empty_batch_response(&root.0.join("response-5.bin"), 5)?;

            let requests = Arc::new(vec![build_request(0, false), build_request(1, false)]);
            let (leases, work) = mpsc::sync_channel(2);
            let (completed, results) = mpsc::channel();
            for (index, baseline) in [first.clone(), second.clone()].into_iter().enumerate() {
                leases
                    .send(WorkspaceLease {
                        trace_context: None,
                        queued: None,
                        application: index,
                        package: "example".into(),
                        requests: requests.clone(),
                        range: index..index + 1,
                        baseline,
                    })
                    .unwrap();
            }
            drop(leases);

            let outcome = run_worker(
                0,
                &WorkspaceWorkerFactory {
                    reset_blobs: ResetBlobCache::default(),
                    workspace: &workspace,
                    dart_binary: "unused",
                    worker_executable: "unused",
                    auto_worker_artifact: false,
                    artifact: OnceLock::from(Ok(WorkerArtifact::Aot(executable))),
                    phase_count: 2,
                    restrictions: BTreeMap::new(),
                    retained_output_guard: false,
                    asset_digests: None,
                    visibility: &visibility,
                },
                work,
                completed,
                None,
            );
            assert_eq!(outcome.resets, 2);
            for _ in 0..2 {
                assert_eq!(results.recv().unwrap().results?.len(), 1);
            }
            let r1: Value =
                serde_json::from_reader(fs::File::open(root.0.join("request-2.json"))?)?;
            let r2: Value =
                serde_json::from_reader(fs::File::open(root.0.join("request-4.json"))?)?;
            if interning {
                assert_eq!(r1["asset_dict_add"], json!([a]));
                assert_eq!(r1["updated_sources"], json!([0]));
                assert!(r1["overlay_blob"]["index"].get("0").is_some());
                // `a` was interned at index 0 in reset 1; `b` is added in reset 2.
                let dict_add_2 = r2["asset_dict_add"].as_array().unwrap();
                assert!(dict_add_2.iter().any(|v| v == b));
                let b_index = r2["updated_sources"][0].as_u64().unwrap();
                assert_eq!(r2["released_sources"], json!([0]));
                assert!(
                    r2["overlay_blob"]["index"]
                        .get(b_index.to_string())
                        .is_some()
                );
            } else {
                assert!(r1.get("asset_dict_add").is_none());
                assert_eq!(r1["updated_sources"], json!([a]));
                assert!(r1["overlay_blob"]["index"].get(a).is_some());
                assert_eq!(r2["updated_sources"], json!([b]));
                assert_eq!(r2["released_sources"], json!([a]));
                assert!(r2["overlay_blob"]["index"].get(b).is_some());
            }
        }
        Ok(())
    }

    #[test]
    fn workspace_delta_failure_injection_retires_worker_without_advancing_base() -> io::Result<()> {
        use super::super::workspace::{
            ResetBlobCache, WorkspaceBaseline, WorkspaceLease, WorkspaceWorkerFactory, run_worker,
        };
        use std::fs;
        use std::sync::{OnceLock, mpsc};

        enum Fault {
            WrongEpoch,
            WrongTarget,
            MalformedAck,
            ErrorReply,
            Disconnect,
        }

        for fault in [
            Fault::WrongEpoch,
            Fault::WrongTarget,
            Fault::MalformedAck,
            Fault::ErrorReply,
            Fault::Disconnect,
        ] {
            let (root, workspace) = TemporaryRoot::workspace()?;
            let executable = root.0.join("worker.sh");
            write_capturing_worker_script(
                &executable,
                4,
                matches!(fault, Fault::Disconnect).then_some(4),
            )?;
            write_frame(
                &mut fs::File::create(root.0.join("response-1.bin"))?,
                &json!({
                    "v": 1, "type": "initialized", "id": 1,
                    "accelerator_version": env!("CARGO_PKG_VERSION"),
                    "capabilities": ["asset-rpc-binary-read-v1", "build-result-binary-v1",
                        "shared-blocked-assets-v1", "reset-overlay-blob-v1",
                        "workspace-reset-delta-v1"]
                }),
            )?;
            let visibility = AssetVisibility::default();
            let empty = BTreeSet::new();
            let first = WorkspaceBaseline::new(
                &BTreeMap::from([("example|lib/a.dart".into(), Arc::<[u8]>::from(&b"v1"[..]))]),
                &empty,
                &empty,
                &visibility,
                &empty,
            );
            let second = WorkspaceBaseline::new(
                &BTreeMap::from([("example|lib/a.dart".into(), Arc::<[u8]>::from(&b"v2"[..]))]),
                &empty,
                &empty,
                &visibility,
                &empty,
            );
            let third = WorkspaceBaseline::new(
                &BTreeMap::from([("example|lib/a.dart".into(), Arc::<[u8]>::from(&b"v3"[..]))]),
                &empty,
                &empty,
                &visibility,
                &empty,
            );
            write_frame(
                &mut fs::File::create(root.0.join("response-2.bin"))?,
                &json!({"v": 1, "type": "reset_resolver", "id": 2, "epoch": 1, "target": first.id()}),
            )?;
            write_empty_batch_response(&root.0.join("response-3.bin"), 3)?;
            let bad_reply = match fault {
                Fault::WrongEpoch => Some(
                    json!({"v": 1, "type": "reset_resolver", "id": 4, "epoch": 99, "target": second.id()}),
                ),
                Fault::WrongTarget => Some(
                    json!({"v": 1, "type": "reset_resolver", "id": 4, "epoch": 1, "target": first.id()}),
                ),
                Fault::MalformedAck => Some(json!({"v": 1, "type": "reset_resolver", "id": 4})),
                Fault::ErrorReply => Some(
                    json!({"v": 1, "type": "error", "id": 4, "error": "stale base or bad blob"}),
                ),
                Fault::Disconnect => None,
            };
            if let Some(reply) = bad_reply {
                write_frame(
                    &mut fs::File::create(root.0.join("response-4.bin"))?,
                    &reply,
                )?;
            }

            let requests = Arc::new(vec![
                build_request(0, false),
                build_request(1, false),
                build_request(2, false),
            ]);
            let (leases, work) = mpsc::sync_channel(3);
            let (completed, results) = mpsc::channel();
            for (index, baseline) in [first, second, third].into_iter().enumerate() {
                leases
                    .send(WorkspaceLease {
                        trace_context: None,
                        queued: None,
                        application: index,
                        package: "example".into(),
                        requests: requests.clone(),
                        range: index..index + 1,
                        baseline,
                    })
                    .unwrap();
            }
            drop(leases);

            let outcome = run_worker(
                0,
                &WorkspaceWorkerFactory {
                    reset_blobs: ResetBlobCache::default(),
                    workspace: &workspace,
                    dart_binary: "unused",
                    worker_executable: "unused",
                    auto_worker_artifact: false,
                    artifact: OnceLock::from(Ok(WorkerArtifact::Aot(executable))),
                    phase_count: 3,
                    restrictions: BTreeMap::new(),
                    retained_output_guard: false,
                    asset_digests: None,
                    visibility: &visibility,
                },
                work,
                completed,
                None,
            );

            // Lease 0 succeeded; lease 1 failed; lease 2 was never attempted on the retired worker.
            assert_eq!(results.recv().unwrap().results?.len(), 1);
            assert!(results.recv().unwrap().results.is_err());
            assert!(results.try_recv().is_err());
            assert_eq!(outcome.resets, 1);
            assert!(outcome.worker.is_none());
            // The blob for the failed reset is still cleaned up.
            let failed_req: Value =
                serde_json::from_reader(fs::File::open(root.0.join("request-4.json"))?)?;
            assert!(
                !std::path::Path::new(failed_req["overlay_blob"]["path"].as_str().unwrap())
                    .exists()
            );
        }
        Ok(())
    }

    #[test]
    fn prepared_batch_frame_matches_send_batch_bytes_and_subsequent_state() -> io::Result<()> {
        let make_request = |phase: u32, input: &str, output: &str| {
            let mut request = build_request(phase, false);
            request.input = input.to_owned();
            request.outputs = vec![output.to_owned()];
            request
        };

        for interning in [true, false] {
            let (root_direct, _) = TemporaryRoot::workspace()?;
            let (root_prepared, _) = TemporaryRoot::workspace()?;
            let mut direct = root_direct.replay(Vec::new(), "#!/bin/sh\nexec cat\n")?;
            let mut prepared_client = root_prepared.replay(Vec::new(), "#!/bin/sh\nexec cat\n")?;

            let initial_digests = Arc::new(BTreeMap::from([
                ("example|lib/shared.dart".to_owned(), "aaa111".to_owned()),
                ("example|lib/removed.dart".to_owned(), "bbb222".to_owned()),
            ]));
            for client in [&mut direct, &mut prepared_client] {
                client.asset_interning_capable = interning;
                client.batch_shared_fields_capable = true;
                client.asset_digests_capable = true;
                client.blocked_assets_cache = BlockedAssetsCache::new(true);
                client.stage_asset_digests(Some(Arc::clone(&initial_digests)));
            }

            let visibility = AssetVisibility::default();
            let prior_requests = [
                make_request(0, "example|lib/shared.dart", "example|lib/shared.g.dart"),
                make_request(0, "example|lib/prior.dart", "example|lib/prior.g.dart"),
            ];
            let prior_deleted = BTreeSet::from(["example|lib/prior_del.dart".to_owned()]);
            for client in [&mut direct, &mut prepared_client] {
                let id = client.next_id();
                let (blocked, reuse) = client.blocked_assets_cache.prepare(
                    &prior_requests,
                    &visibility,
                    &prior_deleted,
                )?;
                client.send_batch(id, &prior_requests, &blocked, reuse)?;
                let _ = client.read_raw_frame()?;
            }
            if interning {
                assert!(!direct.asset_dictionary.is_empty());
            }

            // Stage updated + removed digests so the next batch carries a non-empty delta.
            let next_digests = Arc::new(BTreeMap::from([
                ("example|lib/shared.dart".to_owned(), "ccc333".to_owned()),
                ("example|lib/added.dart".to_owned(), "ddd444".to_owned()),
            ]));
            direct.stage_asset_digests(Some(Arc::clone(&next_digests)));
            prepared_client.stage_asset_digests(Some(Arc::clone(&next_digests)));

            let target_requests = [
                make_request(
                    1,
                    "example|lib/shared.dart",
                    "example|lib/shared.freezed.dart",
                ),
                make_request(
                    1,
                    "example|lib/new_input.dart",
                    "example|lib/new_input.g.dart",
                ),
            ];
            let target_deleted = BTreeSet::from([
                "example|lib/prior_del.dart".to_owned(),
                "example|lib/new_del.dart".to_owned(),
            ]);

            let direct_id = direct.next_id();
            let (direct_blocked, direct_reuse) = direct.blocked_assets_cache.prepare(
                &target_requests,
                &visibility,
                &target_deleted,
            )?;
            direct.send_batch(direct_id, &target_requests, &direct_blocked, direct_reuse)?;
            let direct_bytes = direct.read_raw_frame()?;

            let frames_before = prepared_client.metrics.ipc_frames_sent;
            let bytes_before = prepared_client.metrics.ipc_bytes_sent;
            let digests_before = prepared_client.sent_asset_digests.clone();

            let prepared = prepared_client.prepare_batch_frame(
                &target_requests,
                &visibility,
                &target_deleted,
            )?;
            assert_eq!(prepared.bytes(), direct_bytes.as_slice());
            assert_eq!(prepared_client.metrics.ipc_frames_sent, frames_before);
            assert_eq!(prepared_client.metrics.ipc_bytes_sent, bytes_before);
            assert_eq!(prepared_client.sent_asset_digests, digests_before);
            assert_eq!(prepared_client.metrics.batch_pre_encoded, 1);

            prepared_client.send_prepared_batch_frame(prepared)?;
            let prepared_bytes = prepared_client.read_raw_frame()?;
            assert_eq!(prepared_bytes, direct_bytes);
            assert_eq!(prepared_client.asset_dictionary, direct.asset_dictionary);
            assert_eq!(
                prepared_client.asset_dictionary_index,
                direct.asset_dictionary_index
            );
            assert_eq!(
                prepared_client.sent_asset_digests,
                direct.sent_asset_digests
            );
            assert_eq!(
                prepared_client.metrics.ipc_frames_sent,
                direct.metrics.ipc_frames_sent
            );
            assert_eq!(
                prepared_client.metrics.ipc_bytes_sent,
                direct.metrics.ipc_bytes_sent
            );

            // A subsequent normal batch must also produce identical bytes on both paths.
            let follow_up_requests = [
                make_request(
                    1,
                    "example|lib/new_input.dart",
                    "example|lib/final_a.g.dart",
                ),
                make_request(
                    1,
                    "example|lib/follow_up.dart",
                    "example|lib/final_b.g.dart",
                ),
            ];
            let mut follow_up_frames = Vec::new();
            for client in [&mut direct, &mut prepared_client] {
                let id = client.next_id();
                let (blocked, reuse) = client.blocked_assets_cache.prepare(
                    &follow_up_requests,
                    &visibility,
                    &target_deleted,
                )?;
                client.send_batch(id, &follow_up_requests, &blocked, reuse)?;
                follow_up_frames.push(client.read_raw_frame()?);
            }
            assert_eq!(follow_up_frames[0], follow_up_frames[1]);
        }
        Ok(())
    }

    #[test]
    fn discarded_prepared_batch_frame_rolls_back_dictionary_and_preserves_digest_delta()
    -> io::Result<()> {
        use super::super::client::WorkspaceResetDeltaRequest;

        let make_request = |phase: u32, input: &str, output: &str| {
            let mut request = build_request(phase, false);
            request.input = input.to_owned();
            request.outputs = vec![output.to_owned()];
            request
        };

        let (root_baseline, _) = TemporaryRoot::workspace()?;
        let (root_discarded, _) = TemporaryRoot::workspace()?;
        let mut baseline = root_baseline.replay(Vec::new(), "#!/bin/sh\nexec cat\n")?;
        let mut discarded = root_discarded.replay(Vec::new(), "#!/bin/sh\nexec cat\n")?;

        let staged_digests = Arc::new(BTreeMap::from([
            ("example|lib/seed.dart".to_owned(), "111aaa".to_owned()),
            ("example|lib/next.dart".to_owned(), "222bbb".to_owned()),
        ]));
        let seed_sources = vec!["example|lib/seed.dart".to_owned()];
        let empty_list: Vec<String> = Vec::new();
        let empty_blob = empty_overlay_blob_metadata();

        for client in [&mut baseline, &mut discarded] {
            client.asset_interning_capable = true;
            client.batch_shared_fields_capable = true;
            client.asset_digests_capable = true;
            client.blocked_assets_cache = BlockedAssetsCache::new(true);
            client.stage_asset_digests(Some(Arc::clone(&staged_digests)));
            let _pending = client.send_reset_resolver_delta(&WorkspaceResetDeltaRequest {
                epoch: 1,
                base: 0,
                target: 1,
                updated_sources: &seed_sources,
                deleted_sources: &empty_list,
                updated_cache: &empty_list,
                deleted_cache: &empty_list,
                released_sources: &empty_list,
                released_cache: &empty_list,
                incremental: true,
                overlay_blob: &empty_blob,
            })?;
            let _ = client.read_raw_frame()?;
        }

        let checkpoint = baseline.asset_dictionary.len();
        assert_eq!(checkpoint, 1);

        let visibility = AssetVisibility::default();
        let mut discarded_requests = [
            make_request(
                0,
                "example|lib/discard_a.dart",
                "example|lib/discard_a.g.dart",
            ),
            make_request(
                0,
                "example|lib/discard_b.dart",
                "example|lib/discard_b.g.dart",
            ),
        ];
        discarded_requests[1].builder = "example:other".into();
        let discarded_deleted = BTreeSet::from(["example|lib/discard_del.dart".to_owned()]);
        let frames_before = discarded.metrics.ipc_frames_sent;

        let prepared =
            discarded.prepare_batch_frame(&discarded_requests, &visibility, &discarded_deleted)?;
        assert!(discarded.asset_dictionary.len() > checkpoint);
        assert!(discarded.sent_asset_digests.is_empty());
        assert_eq!(discarded.metrics.ipc_frames_sent, frames_before);

        discarded.discard_prepared_batch_frame(prepared);
        assert_eq!(discarded.asset_dictionary, baseline.asset_dictionary);
        assert_eq!(
            discarded.asset_dictionary_index,
            baseline.asset_dictionary_index
        );
        assert!(discarded.sent_asset_digests.is_empty());
        assert_eq!(discarded.metrics.ipc_frames_sent, frames_before);

        let next_requests = [
            make_request(0, "example|lib/next.dart", "example|lib/next.g.dart"),
            make_request(0, "example|lib/seed.dart", "example|lib/seed.g.dart"),
        ];
        let next_deleted = BTreeSet::from(["example|lib/next_del.dart".to_owned()]);
        let mut frames = Vec::new();
        for client in [&mut baseline, &mut discarded] {
            let id = client.next_id();
            let (blocked, reuse) =
                client
                    .blocked_assets_cache
                    .prepare(&next_requests, &visibility, &next_deleted)?;
            client.send_batch(id, &next_requests, &blocked, reuse)?;
            frames.push(client.read_raw_frame()?);
        }
        assert_eq!(frames[1], frames[0]);

        let payload: Value = serde_json::from_slice(&frames[1][4..]).map_err(io::Error::other)?;
        let digests = payload["asset_digests"]
            .as_object()
            .expect("digest delta must still be carried by the next batch");
        assert_eq!(digests.len(), 2);
        assert_eq!(discarded.sent_asset_digests.len(), 2);
        Ok(())
    }

    #[test]
    fn send_prepared_batch_frame_write_error_rolls_back_dictionary() -> io::Result<()> {
        let (root, _) = TemporaryRoot::workspace()?;
        let mut worker = root.replay(Vec::new(), "#!/bin/sh\nexit 0\n")?;
        // Wait until the child has exited and closed its stdin pipe.
        worker.wait_for_stdout_eof()?;

        worker.asset_interning_capable = true;
        worker.asset_digests_capable = true;
        worker
            .asset_dictionary
            .push("example|lib/kept.dart".to_owned());
        worker
            .asset_dictionary_index
            .insert("example|lib/kept.dart".to_owned(), 0);
        worker.stage_asset_digests(Some(Arc::new(BTreeMap::from([(
            "example|lib/kept.dart".to_owned(),
            "deadbeef".to_owned(),
        )]))));

        let mut request = build_request(0, false);
        request.input = "example|lib/failed.dart".to_owned();
        let visibility = AssetVisibility::default();
        let deleted = BTreeSet::new();
        let prepared = worker.prepare_batch_frame(&[request], &visibility, &deleted)?;
        assert_eq!(
            worker.asset_dictionary,
            ["example|lib/kept.dart", "example|lib/failed.dart"]
        );

        let err = worker.send_prepared_batch_frame(prepared).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(worker.asset_dictionary, ["example|lib/kept.dart"]);
        assert_eq!(worker.asset_dictionary_index.len(), 1);
        assert!(worker.sent_asset_digests.is_empty());
        assert_eq!(worker.metrics.ipc_frames_sent, 0);
        Ok(())
    }

    #[test]
    fn workspace_wrong_reset_ack_retires_worker_without_sending_batch_frame() -> io::Result<()> {
        use super::super::workspace::{
            ResetBlobCache, WorkspaceBaseline, WorkspaceLease, WorkspaceWorkerFactory, run_worker,
        };
        use std::fs;
        use std::sync::{OnceLock, mpsc};

        enum Case {
            Valid,
            WrongTarget,
            WrongId,
        }

        for case in [Case::Valid, Case::WrongTarget, Case::WrongId] {
            let (root, workspace) = TemporaryRoot::workspace()?;
            let executable = root.0.join("worker.sh");
            let script = match case {
                Case::Valid => {
                    r#"#!/bin/sh
set -eu
id=0
while true; do
    header=$(dd bs=1 count=4 2>/dev/null | od -An -tu1)
    set -- $header
    if [ $# -lt 4 ]; then
        exit 0
    fi
    id=$((id + 1))
    length=$((($1 << 24) + ($2 << 16) + ($3 << 8) + $4))
    dd bs=1 count="$length" of="request-$id.json" 2>/dev/null
    if [ -f "response-$id.bin" ]; then
        cat "response-$id.bin"
    fi
done
"#
                }
                Case::WrongTarget | Case::WrongId => {
                    // After reading the reset frame (step 2), probe stdin with
                    // a bounded POSIX-only read both before and after sending
                    // the wrong ACK so any premature or post-ACK batch frame is
                    // recorded deterministically as request-3.json.
                    r#"#!/bin/sh
set -eu
exec 3<&0
read_frame() {
    out="$1"
    header=$(dd bs=1 count=4 2>/dev/null | od -An -tu1)
    set -- $header
    if [ $# -lt 4 ]; then
        exit 0
    fi
    length=$((($1 << 24) + ($2 << 16) + ($3 << 8) + $4))
    dd bs=1 count="$length" of="$out" 2>/dev/null
}
probe_stdin() {
    out="$1"
    status_file="$2"
    probe_pid=
    dd bs=1 count=4 of="$out" <&3 2>/dev/null & probe_pid=$!
    probe_status=0
    waited=0
    while kill -0 "$probe_pid" 2>/dev/null; do
        if [ "$waited" -ge 2 ]; then
            kill "$probe_pid" 2>/dev/null || true
            wait "$probe_pid" 2>/dev/null || true
            probe_status=124
            break
        fi
        sleep 1
        waited=$((waited + 1))
    done
    if [ "$probe_status" -eq 0 ]; then
        wait "$probe_pid" || probe_status=$?
    fi
    printf '%s' "$probe_status" > "$status_file.tmp"
    mv "$status_file.tmp" "$status_file"
    if [ -s "$out" ]; then
        cp "$out" "request-3.json"
    fi
}
read_frame request-1.json
cat response-1.bin
read_frame request-2.json
probe_stdin probe.bin probe_status
cat response-2.bin
probe_stdin probe2.bin probe2_status
exit 0
"#
                }
            };
            fs::write(&executable, script)?;
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;

            write_frame(
                &mut fs::File::create(root.0.join("response-1.bin"))?,
                &json!({
                    "v": 1, "type": "initialized", "id": 1,
                    "accelerator_version": env!("CARGO_PKG_VERSION"),
                    "capabilities": [
                        "asset-rpc-binary-read-v1",
                        "build-result-binary-v1",
                        "shared-blocked-assets-v1",
                        "reset-overlay-blob-v1",
                        "workspace-reset-delta-v1",
                        "asset-id-interning-v1"
                    ]
                }),
            )?;
            let visibility = AssetVisibility::default();
            let empty = BTreeSet::new();
            let baseline = WorkspaceBaseline::new(
                &BTreeMap::from([(
                    "example|lib/a.dart".to_owned(),
                    Arc::<[u8]>::from(&b"v1"[..]),
                )]),
                &empty,
                &empty,
                &visibility,
                &empty,
            );
            let reset_reply = match case {
                Case::Valid => json!({
                    "v": 1, "type": "reset_resolver", "id": 2, "epoch": 1, "target": baseline.id()
                }),
                Case::WrongTarget => json!({
                    "v": 1, "type": "reset_resolver", "id": 2, "epoch": 1, "target": baseline.id() + 999
                }),
                Case::WrongId => json!({
                    "v": 1, "type": "reset_resolver", "id": 999, "epoch": 1, "target": baseline.id()
                }),
            };
            write_frame(
                &mut fs::File::create(root.0.join("response-2.bin"))?,
                &reset_reply,
            )?;
            if matches!(case, Case::Valid) {
                write_empty_batch_response(&root.0.join("response-3.bin"), 3)?;
            }

            let requests = Arc::new(vec![build_request(0, false)]);
            let (leases, work) = mpsc::sync_channel(1);
            let (completed, results) = mpsc::channel();
            leases
                .send(WorkspaceLease {
                    trace_context: None,
                    queued: None,
                    application: 0,
                    package: "example".into(),
                    requests,
                    range: 0..1,
                    baseline,
                })
                .unwrap();
            drop(leases);

            let outcome = run_worker(
                0,
                &WorkspaceWorkerFactory {
                    reset_blobs: ResetBlobCache::default(),
                    workspace: &workspace,
                    dart_binary: "unused",
                    worker_executable: "unused",
                    auto_worker_artifact: false,
                    artifact: OnceLock::from(Ok(WorkerArtifact::Aot(executable))),
                    phase_count: 1,
                    restrictions: BTreeMap::new(),
                    retained_output_guard: false,
                    asset_digests: None,
                    visibility: &visibility,
                },
                work,
                completed,
                None,
            );

            let completion = results.recv().unwrap();
            let req1: Value =
                serde_json::from_reader(fs::File::open(root.0.join("request-1.json"))?)?;
            let req2: Value =
                serde_json::from_reader(fs::File::open(root.0.join("request-2.json"))?)?;
            assert_eq!(req1["type"], "initialize");
            assert_eq!(req2["type"], "reset_resolver");

            match case {
                Case::Valid => {
                    assert_eq!(completion.results?.len(), 1);
                    assert_eq!(outcome.resets, 1);
                    let worker = outcome.worker.as_ref().expect("worker stays alive");
                    assert_eq!(worker.metrics().batch_pre_encoded, 1);
                    let req3: Value =
                        serde_json::from_reader(fs::File::open(root.0.join("request-3.json"))?)?;
                    assert_eq!(req3["type"], "build_batch");
                    assert_eq!(req3["id"], 3);
                }
                Case::WrongTarget | Case::WrongId => {
                    let err = completion.results.unwrap_err();
                    assert!(
                        err.to_string().contains("worker resolver reset failed"),
                        "expected reset ACK protocol error, got: {err}"
                    );
                    assert_eq!(outcome.resets, 0);
                    assert!(outcome.worker.is_none());
                    let probe_status: i32 = fs::read_to_string(root.0.join("probe_status"))?
                        .trim()
                        .parse()
                        .expect("probe_status should be an integer exit code");
                    assert!(
                        matches!(probe_status, 0 | 124),
                        "expected probe exit status 0 or 124, got: {probe_status}"
                    );
                    let probe2_status_path = root.0.join("probe2_status");
                    if probe2_status_path.exists() {
                        let probe2_status: i32 = fs::read_to_string(&probe2_status_path)?
                            .trim()
                            .parse()
                            .expect("probe2_status should be an integer exit code");
                        assert!(
                            matches!(probe2_status, 0 | 124),
                            "expected post-ACK probe exit status 0 or 124, got: {probe2_status}"
                        );
                    }
                    assert!(
                        !root.0.join("request-3.json").exists(),
                        "batch frame must not be sent after a rejected reset ACK"
                    );
                }
            }
        }
        Ok(())
    }

    #[derive(Clone, Copy)]
    enum BatchReply {
        Complete,
        Interrupted,
        DuplicateResult,
        Rejected,
    }

    fn check_response(lazy: bool, reply: BatchReply) -> io::Result<()> {
        let terminal = match reply {
            BatchReply::Complete => Some(1),
            BatchReply::DuplicateResult => Some(0),
            _ => None,
        };
        let (root, workspace) = TemporaryRoot::workspace()?;
        let mut response = Vec::new();
        if matches!(reply, BatchReply::Rejected) {
            // Rejected before the worker accepts the new visibility hint.
            write_frame(
                &mut response,
                &json!({
                    "v": 1, "type": "error", "id": 1,
                    "error": "invalid build_batch child instance_key"
                }),
            )?;
        } else {
            for (id, more) in std::iter::once((0, true)).chain(terminal.map(|id| (id, false))) {
                write_binary_frame_with_magic(
                    &mut response,
                    BINARY_BUILD_RESULT_MAGIC,
                    &json!({
                        "v": 1, "id": 1, "encoding": "raw",
                        "type": if more {"build_batch_chunk"} else {"build_batch_result"},
                        "results": [{
                            "v": 1, "type": "build_result", "id": id, "status": "success",
                            "encoding": "raw", "execution_us": 5000,
                            "outputs": [{"asset": format!("example|{id}.bin"), "length": 3}],
                            "deleted": [], "reads": [], "resolver_reads": [],
                            "resolver_entrypoints": [], "resolver_used": false,
                            "glob_reads": [], "diagnostics": []
                        }],
                        "dep_graph": {format!("example|entry{id}.dart"): ["example|dep.dart"]},
                        "api_fingerprints": {format!("example|entry{id}.dart"): if id == 0 { json!({"digest": "d0", "fingerprint": "fp0"}) } else { json!(null) }}
                    }),
                    &[0, 255, id as u8],
                )?;
            }
        }
        // Replay real binary frames, then close stdout to test interruption too.
        let mut worker = root.replay(
            response,
            "#!/bin/sh\ndd bs=1 count=4 of=/dev/null 2>/dev/null\ncat response.bin\n",
        )?;
        worker.blocked_assets_cache = super::super::wire::BlockedAssetsCache::new(true);
        worker
            .blocked_assets_cache
            .prepare_list(vec!["example|old.dart".to_owned()]);
        let blocked_assets = vec!["example|hidden.dart".to_owned()];
        worker
            .dep_graph
            .insert("example|existing.dart".to_owned(), vec![]);
        let requests = [build_request(0, false), build_request(0, false)];
        let mut overlay = BTreeMap::new();
        let mut deleted = blocked_assets.iter().cloned().collect();
        let visibility = AssetVisibility::default();
        let result = if lazy {
            worker.build_batch_lazy(
                &workspace,
                &requests,
                &mut overlay,
                &mut deleted,
                &visibility,
                &BTreeMap::new(),
                &mut LazyBuildState::new(BTreeSet::new()),
            )
        } else {
            worker.build_batch(&workspace, &requests, &overlay, &deleted, &visibility)
        };
        if terminal == Some(1) {
            let results = result?;
            assert_eq!(results.len(), 2);
            for (id, result) in results.iter().enumerate() {
                assert_eq!(result.id, id as u64);
                assert_eq!(result.execution_us, Some(5000));
                assert_eq!(result.outputs[0].bytes.as_ref(), &[0, 255, id as u8]);
                assert!(
                    worker
                        .dep_graph
                        .contains_key(&format!("example|entry{id}.dart"))
                );
            }
            assert_eq!(worker.dep_graph.len(), 3);
            assert_eq!(
                worker.api_fingerprints,
                BTreeMap::from([
                    (
                        "example|entry0.dart".to_owned(),
                        Some(crate::protocol::ApiFingerprintRecord {
                            digest: "d0".to_owned(),
                            fingerprint: "fp0".to_owned(),
                        }),
                    ),
                    ("example|entry1.dart".to_owned(), None),
                ])
            );
            // Both ordinary and lazy batches prime the same connection cache.
            assert_eq!(
                worker
                    .blocked_assets_cache
                    .prepare_list(blocked_assets.clone()),
                (vec![], true)
            );
        } else {
            let error = result.unwrap_err();
            let message = error.to_string();
            match reply {
                BatchReply::Rejected => {
                    assert_eq!(error.kind(), io::ErrorKind::Other);
                    assert!(
                        message.contains("worker error: invalid build_batch child instance_key"),
                        "unexpected rejection error: {message}"
                    );
                }
                BatchReply::DuplicateResult => {
                    assert_eq!(error.kind(), io::ErrorKind::Other);
                    assert!(
                        message.contains("worker batch result id mismatch"),
                        "unexpected duplicate result error: {message}"
                    );
                }
                BatchReply::Interrupted => {
                    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
                    assert!(
                        message.contains("Dart worker exited"),
                        "unexpected interrupted error: {message}"
                    );
                }
                BatchReply::Complete => unreachable!("handled above"),
            }
            // A retry must send a full list, including after rejection, malformed
            // results, or interruption. Successful calls above still reuse it.
            assert_eq!(
                worker
                    .blocked_assets_cache
                    .prepare_list(blocked_assets.clone()),
                (blocked_assets, false)
            );
            assert_eq!(worker.dep_graph.len(), 1, "partial dependencies escaped");
            assert!(worker.dep_graph.contains_key("example|existing.dart"));
            assert!(
                worker.api_fingerprints.is_empty(),
                "partial fingerprints escaped"
            );
        }
        Ok(())
    }

    #[test]
    fn normal_and_lazy_clients_receive_complete_fragmented_batches() -> io::Result<()> {
        for lazy in [false, true] {
            check_response(lazy, BatchReply::Complete)?;
        }
        Ok(())
    }

    #[test]
    fn normal_and_lazy_clients_resend_full_hint_after_rejection() -> io::Result<()> {
        for lazy in [false, true] {
            check_response(lazy, BatchReply::Rejected)?;
        }
        Ok(())
    }

    #[test]
    fn normal_and_lazy_clients_discard_invalid_or_interrupted_batches() -> io::Result<()> {
        for lazy in [false, true] {
            for reply in [BatchReply::DuplicateResult, BatchReply::Interrupted] {
                check_response(lazy, reply)?;
            }
        }
        Ok(())
    }

    fn replay_asset_requests(
        payloads: &[&str],
        lazy: Option<LazyBuildState>,
        expected: Result<&[Value], &str>,
    ) -> io::Result<()> {
        let (root, workspace) = TemporaryRoot::workspace()?;
        let mut frames = Vec::new();
        for payload in payloads {
            frames.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            frames.extend_from_slice(payload.as_bytes());
        }
        write_binary_frame_with_magic(
            &mut frames,
            BINARY_BUILD_RESULT_MAGIC,
            &json!({
                "v": 1, "type": "build_batch_result", "id": 1, "encoding": "raw",
                "results": [{
                    "v": 1, "type": "build_result", "id": 0, "status": "success",
                    "encoding": "raw", "outputs": [], "deleted": [], "reads": [],
                    "resolver_reads": [], "resolver_entrypoints": [], "resolver_used": false,
                    "glob_reads": [], "diagnostics": []
                }],
                "dep_graph": {}, "api_fingerprints": {}
            }),
            &[],
        )?;
        // Replay the worker frames first, then echo the client's messages for inspection.
        let mut worker = root.replay(frames, "#!/bin/sh\ncat response.bin\nexec cat\n")?;
        let requests = [build_request(0, false)];
        let mut overlay = BTreeMap::new();
        let mut deleted = BTreeSet::from([
            "example|.dart_tool/package_config.json".to_owned(),
            "example|response.bin".to_owned(),
            "example|worker.sh".to_owned(),
        ]);
        let visibility = AssetVisibility::default();
        let result = if let Some(mut lazy) = lazy {
            worker.build_batch_lazy(
                &workspace,
                &requests,
                &mut overlay,
                &mut deleted,
                &visibility,
                &BTreeMap::new(),
                &mut lazy,
            )
        } else {
            worker.build_batch(&workspace, &requests, &overlay, &deleted, &visibility)
        };
        match expected {
            Ok(responses) => {
                assert_eq!(result?.len(), 1);
                assert_eq!(worker.metrics.ipc_frames_sent, 1 + responses.len() as u64);
                assert_eq!(
                    worker.metrics.ipc_frames_received,
                    1 + responses.len() as u64
                );
                assert_eq!(worker.metrics.build_result_frames, 1);
                assert_eq!(worker.receive_json()?["type"], "build_batch");
                for expected in responses {
                    assert_eq!(&worker.receive_json()?, expected);
                }
            }
            Err(message) => assert_eq!(result.unwrap_err().to_string(), message),
        }
        Ok(())
    }

    #[test]
    fn asset_requests_preserve_responses_and_allow_the_batch_to_finish() -> io::Result<()> {
        replay_asset_requests(
            &[
                r#"{"v":1,"type":"asset_request","id":1,"build_id":0,"phase":0,"kind":"normal","op":"future_op"}"#,
                r#"{"v":1,"type":"otel_action"}"#,
                r#"{"type":"asset_request","v":1,"build_id":0,"phase":0,"kind":"normal","id":2,"op":"find_assets","extra":true}"#,
                r#"{"v":1,"type":"asset_request","id":3,"build_id":0,"phase":0,"kind":"normal","op":"list_visible_assets"}"#,
                r#"{"v":1,"type":"asset_request","id":4,"build_id":0,"phase":0,"kind":"normal","op":"resolve_assets","assets":[42,"example|missing.txt",null]}"#,
                r#"{"v":1,"type":"asset_request","id":5,"build_id":0,"phase":0,"kind":"normal","op":"resolve_assets","assets":42,"assets":[]}"#,
            ],
            None,
            Ok(&[
                json!({"v": 1, "type": "asset_response", "id": 1, "ok": false, "error": "unsupported asset operation: future_op"}),
                json!({"v": 1, "type": "asset_response", "id": 2, "ok": true, "assets": ["example|lib/input.txt", "example|pubspec.yaml"]}),
                json!({"v": 1, "type": "asset_response", "id": 3, "ok": true, "sources": ["lib/input.txt", "pubspec.yaml"], "generated": []}),
                json!({"v": 1, "type": "asset_response", "id": 4, "ok": true, "assets": [{"status": "not_found"}, {"status": "not_found"}, {"status": "not_found"}]}),
                json!({"v": 1, "type": "asset_response", "id": 5, "ok": true, "assets": []}),
            ]),
        )
    }

    #[test]
    fn asset_request_errors_preserve_precedence() -> io::Result<()> {
        for (fields, message) in [
            (
                r#""build_id":1,"op":"read""#,
                "asset request build_id is out of range: 1",
            ),
            (
                r#""build_id":0,"op":"read""#,
                "asset request has invalid phase",
            ),
            (
                r#""build_id":0,"phase":0,"kind":"normal","op":"read""#,
                "asset request has no id",
            ),
            (
                r#""build_id":0,"phase":0,"kind":"normal","id":1,"op":"read""#,
                "read request has no asset",
            ),
            (
                r#""build_id":0,"phase":0,"kind":"normal","id":1,"op":"can_read""#,
                "can_read request has no asset",
            ),
            (
                r#""build_id":0,"phase":0,"kind":"normal","id":1,"op":"resolve_assets","assets":42"#,
                "resolve_assets request has no assets",
            ),
        ] {
            let payload = format!(r#"{{"v":1,"type":"asset_request",{fields}}}"#);
            replay_asset_requests(&[&payload], None, Err(message))?;
        }
        Ok(())
    }

    #[test]
    fn lazy_asset_requests_decline_before_checking_parameters() -> io::Result<()> {
        replay_asset_requests(
            &[
                r#"{"v":1,"type":"asset_request","id":1,"build_id":0,"phase":0,"kind":"normal","op":"resolve_assets","assets":42}"#,
                r#"{"v":1,"type":"asset_request","id":2,"build_id":0,"phase":0,"kind":"normal","op":"list_visible_assets","package":42}"#,
            ],
            Some(LazyBuildState::new(BTreeSet::new())),
            Ok(&[
                json!({"v": 1, "type": "asset_response", "id": 1, "ok": false, "error": "dependency prefetch disabled during lazy builds"}),
                json!({"v": 1, "type": "asset_response", "id": 2, "ok": false, "error": "visible asset listing disabled during lazy builds"}),
            ]),
        )?;
        replay_asset_requests(
            &[
                r#"{"v":1,"type":"asset_request","id":"bad","build_id":0,"phase":0,"kind":"normal","op":"resolve_assets","assets":42}"#,
            ],
            Some(LazyBuildState::new(BTreeSet::new())),
            Err("asset request has no id"),
        )
    }

    #[test]
    fn filtered_find_assets_echoes_the_original_id() -> io::Result<()> {
        replay_asset_requests(
            &[
                r#"{"v":1,"type":"asset_request","id":{"raw":1},"build_id":0,"phase":0,"kind":"normal","op":"find_assets"}"#,
                r#"{"v":1,"type":"asset_request","build_id":0,"phase":0,"kind":"normal","op":"find_assets","pattern":"lib/**"}"#,
            ],
            Some(LazyBuildState::filtered(
                Default::default(),
                Default::default(),
                false,
                false,
            )),
            Ok(&[
                json!({"v": 1, "type": "asset_response", "id": {"raw": 1}, "ok": true, "assets": ["example|lib/input.txt", "example|pubspec.yaml"]}),
                json!({"v": 1, "type": "asset_response", "id": null, "ok": true, "assets": ["example|lib/input.txt"]}),
            ]),
        )
    }
}

fn build_request(phase: u32, post_process: bool) -> BuildRequest {
    BuildRequest {
        part_phase_index: None,
        builder: "example:builder".to_owned(),
        input: "example|lib/input.txt".to_owned(),
        outputs: Vec::new(),
        options: serde_json::Map::new(),
        phase,
        instance_key: "example".to_owned(),
        is_root: true,
        api_cutoff: false,
        post_process,
        triggers: Vec::new(),
    }
}

#[test]
fn batch_trace_requires_common_phase_and_builder() {
    use super::request::common_phase_builder;
    assert_eq!(common_phase_builder(&[]), None);
    let mut requests = [build_request(2, false), build_request(2, false)];
    assert_eq!(
        common_phase_builder(&requests),
        Some((2, "example:builder"))
    );
    requests[1].phase = 1;
    assert_eq!(common_phase_builder(&requests), None);
    requests[1].phase = 2;
    requests[1].builder.push('2');
    assert_eq!(common_phase_builder(&requests), None);
}

#[test]
fn worker_count_follows_available_requests() {
    assert_eq!(target_worker_count(4, 0), 1);
    assert_eq!(target_worker_count(4, 1), 1);
    assert_eq!(target_worker_count(4, 3), 3);
    assert_eq!(target_worker_count(4, 8), 4);
    assert_eq!(target_worker_count(1, 8), 1);
}

#[test]
fn resolver_usage_is_classified_per_builder_instance() {
    let requests = vec![build_request(0, false), build_request(0, false)];
    assert_eq!(
        homogeneous_resolver_usage_key(&requests),
        Some(("example:builder".to_owned(), "example".to_owned()))
    );

    let mut different_instance = build_request(0, false);
    different_instance.instance_key = "another-instance".to_owned();
    assert_eq!(
        homogeneous_resolver_usage_key(&[build_request(0, false), different_instance]),
        None
    );

    assert_eq!(
        homogeneous_resolver_usage_key(&[build_request(0, false), build_request(0, true),]),
        None
    );
}

#[test]
fn resolver_usage_observations_only_promote_to_resolver_backed() {
    let key = ("example:builder".to_owned(), "example".to_owned());
    let mut usage = BTreeMap::new();
    remember_resolver_usage(&mut usage, key.clone(), false);
    assert_eq!(usage.get(&key), Some(&false));
    remember_resolver_usage(&mut usage, key.clone(), true);
    assert_eq!(usage.get(&key), Some(&true));
    remember_resolver_usage(&mut usage, key.clone(), false);
    assert_eq!(usage.get(&key), Some(&true));
}

#[test]
fn batch_blocked_assets_requires_one_visibility_context() {
    let requests = vec![build_request(0, false), build_request(0, false)];
    let visibility = AssetVisibility::default();
    let deleted = BTreeSet::new();
    assert_eq!(
        batch_blocked_assets(&requests, &visibility, &deleted).unwrap(),
        Vec::<String>::new()
    );

    let mixed = vec![build_request(0, false), build_request(1, false)];
    assert!(batch_blocked_assets(&mixed, &visibility, &deleted).is_err());
}

#[test]
fn typed_build_wires_match_the_json_message_shape() {
    // Telemetry injection adds fields to the typed wires only while a
    // session is active; unit tests run without one.
    if crate::telemetry::request_context().is_some() {
        return;
    }
    let mut normal = build_request(2, false);
    normal.part_phase_index = Some(1);
    normal.outputs = vec!["example|lib/input.out".to_owned()];
    normal.options =
        serde_json::Map::from_iter([("flag".to_owned(), serde_json::Value::Bool(true))]);
    let post = build_request(2, true);
    let requests = vec![normal, post];
    let blocked = vec!["example|hidden.dart".to_owned()];

    let wires = batch_request_wires(&requests, &mut PlainAssetIds);
    let wire = BatchWire {
        v: 1,
        message_type: "build_batch",
        id: 9,
        asset_dict_add: None,
        blocked_assets: blocked.as_slice(),
        blocked_assets_reuse: false,
        shared: None,
        asset_digests: None,
        requests: &wires,
    };
    let value = json!({
        "v": 1,
        "type": "build_batch",
        "id": 9,
        "blocked_assets": blocked,
        "blocked_assets_reuse": false,
        "requests": requests.iter().enumerate().map(|(index, request)| json!({
            "id": index as u64,
            "builder": request.builder,
            "input": request.input,
            "kind": if request.post_process { "post_process" } else { "normal" },
            "allowed_outputs": request.outputs,
            "options": request.options,
            "phase": request.phase,
            "part_phase_index": request.part_phase_index,
            "instance_key": request.instance_key,
            "is_root": request.is_root,
            "triggers": request.triggers,
        })).collect::<Vec<_>>(),
    });
    assert_eq!(serde_json::to_value(&wire).unwrap(), value);
    assert_eq!(
        serde_json::to_string(&wire).unwrap(),
        serde_json::to_string(&value).unwrap(),
        "serialized bytes keep the historical key order",
    );

    let single = build_wire(7, &requests[0], &blocked);
    let single_value = json!({
        "v": 1,
        "type": "build",
        "id": 7,
        "builder": requests[0].builder,
        "input": requests[0].input,
        "kind": "normal",
        "allowed_outputs": requests[0].outputs,
        "options": requests[0].options,
        "phase": requests[0].phase,
        "part_phase_index": requests[0].part_phase_index,
        "instance_key": requests[0].instance_key,
        "is_root": requests[0].is_root,
        "blocked_assets": blocked,
        "triggers": requests[0].triggers,
    });
    assert_eq!(serde_json::to_value(&single).unwrap(), single_value);
    assert_eq!(
        serde_json::to_string(&single).unwrap(),
        serde_json::to_string(&single_value).unwrap(),
    );
}

#[test]
fn batch_wires_carry_telemetry_contexts_in_order() {
    let requests = vec![
        build_request(2, false),
        build_request(2, false),
        build_request(2, false),
    ];
    let mut scripted = vec![
        Some(("parent-0".to_owned(), 10u64)),
        Some(("parent-1".to_owned(), 11u64)),
    ]
    .into_iter();
    let mut calls = 0usize;
    let wires = batch_request_wires_with(&requests, &mut PlainAssetIds, || {
        calls += 1;
        scripted.next().unwrap_or(None)
    });
    // One message-level draw, then one fresh draw per later request.
    assert_eq!(calls, 3);
    let values: Vec<serde_json::Value> = wires
        .iter()
        .map(|wire| serde_json::to_value(wire).unwrap())
        .collect();
    assert_eq!(values[0]["traceparent"].as_str(), Some("parent-0"));
    assert_eq!(values[0]["otel_report_id"].as_u64(), Some(10));
    assert_eq!(values[1]["traceparent"].as_str(), Some("parent-1"));
    assert_eq!(values[1]["otel_report_id"].as_u64(), Some(11));
    // The provider is exhausted: the fields are omitted, not null.
    assert!(values[2].get("traceparent").is_none());
    assert!(values[2].get("otel_report_id").is_none());

    // Without a session the provider is probed exactly once and no
    // telemetry fields are emitted.
    let mut calls = 0usize;
    let wires = batch_request_wires_with(&requests, &mut PlainAssetIds, || {
        calls += 1;
        None
    });
    assert_eq!(calls, 1);
    for wire in &wires {
        let value = serde_json::to_value(wire).unwrap();
        assert!(value.get("traceparent").is_none());
        assert!(value.get("otel_report_id").is_none());
    }
}

#[test]
fn api_cutoff_rides_requests_only_when_opted_in() {
    let plain = build_request(0, false);
    let wire = build_wire(1, &plain, &[]);
    let value = serde_json::to_value(&wire).unwrap();
    assert!(value.get("api_cutoff").is_none(), "absent unless opted in");

    let mut opted = build_request(0, false);
    opted.api_cutoff = true;
    let wire = build_wire(2, &opted, &[]);
    let value = serde_json::to_value(&wire).unwrap();
    assert_eq!(value["api_cutoff"], serde_json::json!(true));

    let wires = batch_request_wires(std::slice::from_ref(&opted), &mut PlainAssetIds);
    let value = serde_json::to_value(&wires[0]).unwrap();
    assert_eq!(value["api_cutoff"], serde_json::json!(true));

    let opted_batch = [opted.clone(), opted];
    let shared = batch_shared_fields(&opted_batch).expect("uniform opted batch");
    let value = serde_json::to_value(&shared).unwrap();
    assert_eq!(value["api_cutoff"], serde_json::json!(true));

    let mut mixed_opted = build_request(2, false);
    mixed_opted.api_cutoff = true;
    let mixed = vec![build_request(2, false), mixed_opted];
    assert!(batch_shared_fields(&mixed).is_none(), "mixed cutoff");
}

#[test]
fn shared_batch_fields_require_a_uniform_multi_request_batch() {
    let requests = vec![build_request(2, false), build_request(2, false)];
    assert!(batch_shared_fields(&requests).is_some());
    assert!(
        batch_shared_fields(&requests[..1]).is_none(),
        "single request"
    );
    assert!(batch_shared_fields(&[]).is_none(), "empty batch");

    let mixed_phase = vec![build_request(2, false), build_request(3, false)];
    assert!(batch_shared_fields(&mixed_phase).is_none(), "mixed phase");

    let mixed_kind = vec![build_request(2, false), build_request(2, true)];
    assert!(batch_shared_fields(&mixed_kind).is_none(), "mixed kind");

    let mut other_instance = build_request(2, false);
    other_instance.instance_key = "other".to_owned();
    let mixed_instance = vec![build_request(2, false), other_instance];
    assert!(
        batch_shared_fields(&mixed_instance).is_none(),
        "mixed instance"
    );

    let mut other_root = build_request(2, false);
    other_root.is_root = false;
    let mixed_root = vec![build_request(2, false), other_root];
    assert!(batch_shared_fields(&mixed_root).is_none(), "mixed is_root");

    let mut other_part = build_request(2, false);
    other_part.part_phase_index = Some(0);
    let mixed_part = vec![build_request(2, false), other_part];
    assert!(
        batch_shared_fields(&mixed_part).is_none(),
        "mixed part index"
    );

    let mut other_builder = build_request(2, false);
    other_builder.builder = "example:other".to_owned();
    let mixed_builder = vec![build_request(2, false), other_builder];
    assert!(
        batch_shared_fields(&mixed_builder).is_none(),
        "mixed builder"
    );
}

#[test]
fn shared_batch_merges_back_to_the_full_batch_requests() {
    // See typed_build_wires_match_the_json_message_shape for why telemetry
    // must be inactive.
    if crate::telemetry::request_context().is_some() {
        return;
    }
    let requests = vec![build_request(2, false), build_request(2, false)];
    let blocked = vec!["example|hidden.dart".to_owned()];
    let shared = batch_shared_fields(&requests).expect("uniform batch lifts");
    let wires = batch_shared_request_wires(&requests, &mut PlainAssetIds);
    let value = serde_json::to_value(&BatchWire {
        v: 1,
        message_type: "build_batch",
        id: 9,
        asset_dict_add: None,
        blocked_assets: blocked.as_slice(),
        blocked_assets_reuse: false,
        shared: Some(shared),
        asset_digests: None,
        requests: &wires,
    })
    .unwrap();

    // Simulate the worker-side merge: shared fields under each request,
    // with request fields winning.
    let shared_map = value["shared"].as_object().unwrap().clone();
    let merged: Vec<serde_json::Value> = value["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|request| {
            let mut merged = shared_map.clone();
            merged.extend(request.as_object().unwrap().clone());
            serde_json::Value::Object(merged)
        })
        .collect();

    let full_wires = batch_request_wires(&requests, &mut PlainAssetIds);
    let full = serde_json::to_value(&BatchWire {
        v: 1,
        message_type: "build_batch",
        id: 9,
        asset_dict_add: None,
        blocked_assets: blocked.as_slice(),
        blocked_assets_reuse: false,
        shared: None,
        asset_digests: None,
        requests: &full_wires,
    })
    .unwrap();
    assert_eq!(serde_json::Value::Array(merged), full["requests"]);
}

#[test]
fn required_worker_capabilities_are_detected() {
    let response = json!({
        "capabilities": [
            "asset-rpc-v1",
            "asset-rpc-binary-read-v1",
            "shared-blocked-assets-v1"
        ]
    });
    assert!(has_capability(&response, "asset-rpc-binary-read-v1"));
    assert!(has_capability(&response, "shared-blocked-assets-v1"));
    assert!(!has_capability(&response, "other-capability"));
    assert!(!has_capability(&json!({}), "asset-rpc-binary-read-v1"));
}

#[test]
fn missing_asset_response_uses_the_asset_not_found_message() {
    let response = missing_asset_response(42, "app|lib/missing.dart");

    assert_eq!(response["ok"], false);
    assert_eq!(response["error"], "asset not found: app|lib/missing.dart");
}

#[test]
fn dart_scripts_bypass_package_runner_and_kernel() {
    assert!(is_worker_script("/tmp/dynamic_worker.dart"));
    assert!(is_worker_script("relative_worker.dart"));
    assert!(!is_worker_script("example_builder:worker"));
}

#[test]
fn asset_request_constructors_agree_on_operations_and_defaults() {
    let asset = "example|lib/input.txt";
    let mixed_assets = [
        String::new(),
        asset.to_owned(),
        String::new(),
        String::new(),
    ];
    for (parameters, operation) in [
        (
            json!({"op": "read", "asset": asset}),
            AssetOp::Read(Some(asset)),
        ),
        (
            json!({"op": "can_read", "asset": asset}),
            AssetOp::CanRead(Some(asset)),
        ),
        (
            json!({"op": "resolve_assets", "assets": [asset]}),
            AssetOp::ResolveAssets(Some(&mixed_assets[1..2])),
        ),
        (
            json!({"op": "find_assets", "package": "example", "pattern": "lib/**"}),
            AssetOp::FindAssets {
                package: Some("example"),
                pattern: Some("lib/**"),
            },
        ),
        (
            json!({"op": "list_visible_assets", "package": "example"}),
            AssetOp::ListVisibleAssets(Some("example")),
        ),
        (json!({"op": "read"}), AssetOp::Read(None)),
        (
            json!({"op": "can_read", "asset": null}),
            AssetOp::CanRead(None),
        ),
        (
            json!({"op": "resolve_assets"}),
            AssetOp::ResolveAssets(None),
        ),
        (
            json!({"op": "resolve_assets", "assets": []}),
            AssetOp::ResolveAssets(Some(&[])),
        ),
        (
            json!({"op": "resolve_assets", "assets": [42, asset, {"nested": ["value"]}, null]}),
            AssetOp::ResolveAssets(Some(&mixed_assets)),
        ),
        (
            json!({"op": "find_assets"}),
            AssetOp::FindAssets {
                package: None,
                pattern: None,
            },
        ),
        (
            json!({"op": "list_visible_assets"}),
            AssetOp::ListVisibleAssets(None),
        ),
        (
            json!({"op": "future_op", "extra": {"unused": [1, true]}}),
            AssetOp::Unknown("future_op"),
        ),
        (json!({}), AssetOp::Unknown("")),
    ] {
        for id in [None, Some(42)] {
            let mut frame = json!({"v": 1, "type": "asset_request", "build_id": 7, "phase": 3, "kind": "normal"});
            frame
                .as_object_mut()
                .unwrap()
                .extend(parameters.as_object().unwrap().clone());
            if let Some(id) = id {
                frame["id"] = json!(id);
            }
            let typed = AssetRequest::from_slice(&serde_json::to_vec(&frame).unwrap()).unwrap();
            assert_eq!(typed, AssetRequest::from_value(&frame));
            assert_eq!(typed.id, id);
            assert_eq!(typed.operation(), operation);
        }
    }
}

#[test]
fn malformed_and_duplicate_asset_fields_require_value_decoding() {
    for (payload, operation) in [
        (
            r#"{"v":1,"type":"asset_request","op":"resolve_assets","assets":42}"#,
            AssetOp::ResolveAssets(None),
        ),
        (
            r#"{"v":1,"type":"asset_request","op":"can_read","asset":42}"#,
            AssetOp::CanRead(None),
        ),
        (
            r#"{"v":1,"type":"asset_request","op":"read","op":"future_op"}"#,
            AssetOp::Unknown("future_op"),
        ),
        (
            r#"{"v":1,"type":"asset_request","op":42}"#,
            AssetOp::Unknown(""),
        ),
    ] {
        assert!(AssetRequest::from_slice(payload.as_bytes()).is_err());
        let value = serde_json::from_str(payload).unwrap();
        assert_eq!(AssetRequest::from_value(&value).operation(), operation);
    }
}

#[test]
fn asset_request_context_must_match_the_rust_build_request() {
    let active_request = build_request(3, false);
    let valid = AssetRequest::from_value(&json!({"build_id": 7, "phase": 3, "kind": "normal"}));
    assert!(validate_asset_request_context(&valid, &active_request, 7).is_ok());
    for (request, expected) in [
        (json!({}), "asset request has no build_id"),
        (json!({"build_id": "7"}), "asset request has no build_id"),
        (
            json!({"build_id": 8}),
            "asset request build_id mismatch: expected 7, got 8",
        ),
        (json!({"build_id": 7}), "asset request has invalid phase"),
        (
            json!({"build_id": 7, "phase": -1}),
            "asset request has invalid phase",
        ),
        (
            json!({"build_id": 7, "phase": u64::from(u32::MAX) + 1}),
            "asset request has invalid phase",
        ),
        (
            json!({"build_id": 7, "phase": 4}),
            "asset request phase mismatch: expected 3, got 4",
        ),
        (
            json!({"build_id": 7, "phase": 3}),
            "asset request has no kind",
        ),
        (
            json!({"build_id": 7, "phase": 3, "kind": true}),
            "asset request has no kind",
        ),
        (
            json!({"build_id": 7, "phase": 3, "kind": "unknown"}),
            "asset request has invalid kind: unknown",
        ),
        (
            json!({"build_id": 7, "phase": 3, "kind": "post_process"}),
            "asset request kind mismatch: expected normal, got post_process",
        ),
    ] {
        let request = AssetRequest::from_value(&request);
        let error = validate_asset_request_context(&request, &active_request, 7).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), expected);
    }
}

#[test]
fn batch_asset_request_context_uses_the_matching_build_item() {
    let requests = vec![build_request(0, false), build_request(3, true)];
    let request = AssetRequest::from_value(&json!({"build_id": 1}));
    let (build_id, active_request) = batch_asset_request_context(&request, &requests).unwrap();
    assert_eq!(build_id, 1);
    assert_eq!(active_request.phase, 3);
    assert!(active_request.post_process);
    let request = AssetRequest::from_value(&json!({"build_id": 2}));
    let Err(error) = batch_asset_request_context(&request, &requests) else {
        panic!("accepted an out-of-range build id");
    };
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(
        error.to_string(),
        "asset request build_id is out of range: 2"
    );
}

#[test]
fn old_workers_cannot_silently_ignore_overlay_blobs() {
    let old = json!({"capabilities": ["asset-rpc-binary-read-v1", "build-result-binary-v1", "shared-blocked-assets-v1"]});
    assert!(require_overlay_blob_capability(&old).is_err());
    assert!(
        require_overlay_blob_capability(&json!({"capabilities": ["reset-overlay-blob-v1"]}))
            .is_ok()
    );
}

#[test]
fn memory_transport_rejects_missing_source_and_cache_updates() {
    let source = "app|lib/generated.dart".to_string();
    let cache = "app|lib/generated.part".to_string();
    let sources = BTreeSet::from([source.clone()]);
    let caches = BTreeSet::from([cache.clone()]);
    let mut overlay = BTreeMap::from([
        (source.clone(), Arc::<[u8]>::from([1])),
        (cache.clone(), Arc::from([])),
    ]);
    assert!(validate_memory_overlay(&overlay, &sources, &caches).is_ok());
    for asset in [&source, &cache] {
        let bytes = overlay.remove(asset).unwrap();
        let error = validate_memory_overlay(&overlay, &sources, &caches).unwrap_err();
        assert!(error.to_string().contains(asset));
        overlay.insert(asset.clone(), bytes);
        assert!(validate_memory_overlay(&overlay, &sources, &caches).is_ok());
    }
    assert!(validate_memory_overlay(&BTreeMap::new(), &BTreeSet::new(), &BTreeSet::new()).is_ok());
}

#[test]
fn blocked_assets_reuse_tracks_exact_lists_per_connection() {
    let assets = vec!["example|lib/hidden.dart".to_owned()];
    let mut cache = BlockedAssetsCache::default();
    // A worker without the capability always receives the full list.
    assert_eq!(cache.prepare_list(assets.clone()), (assets.clone(), false));
    assert_eq!(cache.prepare_list(assets.clone()), (assets.clone(), false));
    cache.capable = true;
    assert_eq!(cache.prepare_list(assets.clone()), (assets.clone(), false));
    assert_eq!(cache.prepare_list(assets.clone()), (vec![], true));
    // Phase/deletion/context changes replace the cache, including an empty list.
    assert_eq!(cache.prepare_list(vec![]), (vec![], false));
    assert_eq!(cache.prepare_list(vec![]), (vec![], true));
    assert_eq!(cache.prepare_list(assets.clone()), (assets.clone(), false));
    let mut other = BlockedAssetsCache::new(true);
    assert_eq!(other.prepare_list(assets.clone()), (assets, false));
}

#[test]
fn interner_rollback_restores_the_pre_message_dictionary() {
    let mut dictionary = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    assert_eq!(interner.intern("pkg|lib/kept.dart"), 0);
    drop(interner);
    let checkpoint = dictionary.len();

    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    assert_eq!(interner.intern("pkg|lib/failed.dart"), 1);
    assert_eq!(interner.additions, ["pkg|lib/failed.dart"]);
    drop(interner);
    rollback_asset_dictionary(&mut dictionary, &mut index, checkpoint);
    assert_eq!(dictionary, ["pkg|lib/kept.dart"]);
    assert_eq!(index.len(), 1);

    // Re-interning after a rollback assigns the same indexes the failed
    // message used, so the worker's dictionary stays aligned.
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    assert_eq!(interner.intern("pkg|lib/failed.dart"), 1);
    assert_eq!(interner.intern("pkg|lib/kept.dart"), 0);
}

#[test]
fn failed_reset_frame_write_rolls_back_dictionary_additions() {
    struct FailingWriter;
    impl std::io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("injected write failure"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut dictionary = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    assert_eq!(interner.intern("pkg|lib/kept.dart"), 0);
    drop(interner);
    let checkpoint = dictionary.len();

    // The sequence send_reset_resolver performs on an interned connection:
    // encode and write the frame through the interner, and on error roll
    // the dictionary back to the pre-message checkpoint.
    let updated = vec!["pkg|lib/failed.dart".to_owned()];
    let empty: Vec<String> = Vec::new();
    let mut buffer = Vec::new();
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let result = write_reset_frame(
        &mut FailingWriter,
        &mut buffer,
        7,
        &updated,
        &empty,
        &empty,
        &empty,
        None,
        true,
        None,
        &mut interner,
    );
    assert!(result.is_err());
    drop(interner);
    // The failed frame interned the new asset into the dictionary even
    // though the worker never received it.
    assert_eq!(dictionary, ["pkg|lib/kept.dart", "pkg|lib/failed.dart"]);
    rollback_asset_dictionary(&mut dictionary, &mut index, checkpoint);
    assert_eq!(dictionary, ["pkg|lib/kept.dart"]);
    assert_eq!(index.len(), 1);

    // Re-encoding the same reset after the rollback assigns the same
    // dictionary index the failed frame used.
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    assert_eq!(interner.intern("pkg|lib/failed.dart"), 1);
    assert_eq!(interner.intern("pkg|lib/kept.dart"), 0);
}

#[test]
fn interned_batch_wire_replaces_ids_with_dictionary_indexes() {
    let mut first = build_request(2, false);
    first.outputs = vec!["example|lib/out.txt".to_owned()];
    let mut second = build_request(2, false);
    second.input = "example|lib/other.txt".to_owned();
    let requests = vec![first, second];
    let mut dictionary = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let blocked = interner.intern_list(&["example|lib/hidden.dart".to_owned()]);
    let wires = batch_request_wires_with(&requests, &mut interner, || None);
    let wire = BatchWire {
        v: 1,
        message_type: "build_batch",
        id: 9,
        asset_dict_add: Some(interner.additions),
        blocked_assets: blocked,
        blocked_assets_reuse: false,
        shared: None,
        asset_digests: None,
        requests: &wires,
    };
    let value = serde_json::to_value(&wire).unwrap();
    assert_eq!(
        value["asset_dict_add"],
        json!([
            "example|lib/hidden.dart",
            "example|lib/input.txt",
            "example|lib/out.txt",
            "example|lib/other.txt",
        ])
    );
    assert_eq!(value["blocked_assets"], json!([0]));
    assert_eq!(value["requests"][0]["input"], json!(1));
    assert_eq!(value["requests"][0]["allowed_outputs"], json!([2]));
    assert_eq!(value["requests"][1]["input"], json!(3));
    assert_eq!(dictionary.len(), 4);

    // A later message over the same dictionary adds nothing and reuses
    // the established indexes.
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let wires = batch_request_wires_with(&requests, &mut interner, || None);
    assert!(interner.additions.is_empty());
    let value = serde_json::to_value(&wires[0]).unwrap();
    assert_eq!(value["input"], json!(1));
}

#[test]
fn asset_digest_delta_reports_updates_and_removals() {
    let sent: std::collections::HashMap<String, String> = [
        ("pkg|lib/same.dart".to_owned(), "aaa".to_owned()),
        ("pkg|lib/changed.dart".to_owned(), "bbb".to_owned()),
        ("pkg|lib/removed.dart".to_owned(), "ccc".to_owned()),
    ]
    .into_iter()
    .collect();
    let staged: std::collections::BTreeMap<String, String> = [
        ("pkg|lib/same.dart".to_owned(), "aaa".to_owned()),
        ("pkg|lib/changed.dart".to_owned(), "ddd".to_owned()),
        ("pkg|lib/added.dart".to_owned(), "eee".to_owned()),
    ]
    .into_iter()
    .collect();

    // Capability off or nothing staged: no delta is ever attached.
    assert!(compute_asset_digest_delta(false, &sent, Some(&staged)).is_empty());
    assert!(compute_asset_digest_delta(true, &sent, None).is_empty());
    // Already current: no delta.
    let current: std::collections::BTreeMap<String, String> = sent
        .iter()
        .map(|(asset, digest)| (asset.clone(), digest.clone()))
        .collect();
    assert!(compute_asset_digest_delta(true, &sent, Some(&current)).is_empty());

    let mut delta = compute_asset_digest_delta(true, &sent, Some(&staged));
    delta.sort();
    assert_eq!(
        delta,
        vec![
            ("pkg|lib/added.dart".to_owned(), Some("eee".to_owned())),
            ("pkg|lib/changed.dart".to_owned(), Some("ddd".to_owned())),
            ("pkg|lib/removed.dart".to_owned(), None),
        ]
    );
}

#[test]
fn interned_batch_wire_carries_asset_digests_by_index() {
    let requests = vec![build_request(2, false)];
    let mut dictionary = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let wires = batch_request_wires_with(&requests, &mut interner, || None);
    let digests: std::collections::BTreeMap<String, Option<String>> = [
        (
            interner.intern("example|lib/input.txt").to_string(),
            Some("2cf24dba".to_owned()),
        ),
        (interner.intern("example|lib/gone.txt").to_string(), None),
    ]
    .into_iter()
    .collect();
    let wire = BatchWire {
        v: 1,
        message_type: "build_batch",
        id: 11,
        asset_dict_add: Some(interner.additions),
        blocked_assets: Vec::<u32>::new(),
        blocked_assets_reuse: false,
        shared: None,
        asset_digests: Some(digests),
        requests: &wires,
    };
    let value = serde_json::to_value(&wire).unwrap();
    assert_eq!(value["asset_digests"], json!({"0": "2cf24dba", "1": null}));
}

#[test]
fn interned_shared_batch_wire_keeps_indexes_outside_shared_fields() {
    let requests = vec![build_request(2, false), build_request(2, false)];
    let shared = batch_shared_fields(&requests).expect("uniform batch");
    let mut dictionary = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let wires = batch_shared_request_wires(&requests, &mut interner);
    let wire = BatchWire {
        v: 1,
        message_type: "build_batch",
        id: 10,
        asset_dict_add: Some(interner.additions),
        blocked_assets: Vec::<u32>::new(),
        blocked_assets_reuse: true,
        shared: Some(shared),
        asset_digests: None,
        requests: &wires,
    };
    let value = serde_json::to_value(&wire).unwrap();
    assert_eq!(value["asset_dict_add"], json!(["example|lib/input.txt"]));
    assert_eq!(value["shared"]["builder"], json!("example:builder"));
    assert_eq!(value["requests"][0]["input"], json!(0));
    assert_eq!(value["requests"][1]["input"], json!(0));
    assert!(value["requests"][0].get("builder").is_none());
}

#[test]
fn reset_resolver_wire_pool_form_matches_json_plain_and_interned() {
    let updated_sources = vec![
        "example|lib/src_a.dart".to_owned(),
        "example|lib/src_b.dart".to_owned(),
    ];
    let deleted_sources = vec!["example|lib/del_src.dart".to_owned()];
    let updated_cache = vec!["example|lib/cache_a.part".to_owned()];
    let deleted_cache = vec!["example|lib/del_cache.part".to_owned()];
    let blob = OverlayBlobMetadata {
        path: Some(std::path::PathBuf::from("/workspace/blob.bin")),
        length: 9,
        index: BTreeMap::from([
            (
                "example|lib/cache_a.part".to_owned(),
                OverlayBlobEntry {
                    offset: 0,
                    length: 2,
                },
            ),
            (
                "example|lib/extra_overlay.dart".to_owned(),
                OverlayBlobEntry {
                    offset: 2,
                    length: 4,
                },
            ),
            (
                "example|lib/src_b.dart".to_owned(),
                OverlayBlobEntry {
                    offset: 6,
                    length: 3,
                },
            ),
        ]),
    };

    // Plain codec with non-empty overlay descriptor.
    let plain_wire = reset_resolver_wire(
        7,
        &updated_sources,
        &deleted_sources,
        &updated_cache,
        &deleted_cache,
        None,
        true,
        Some(&blob),
        &mut PlainAssetIds,
    );
    let expected_plain = json!({
        "v": 1,
        "type": "reset_resolver",
        "id": 7,
        "updated_sources": ["example|lib/src_a.dart", "example|lib/src_b.dart"],
        "deleted_sources": ["example|lib/del_src.dart"],
        "updated_cache": ["example|lib/cache_a.part"],
        "deleted_cache": ["example|lib/del_cache.part"],
        "incremental": true,
        "overlay_blob": {
            "path": "/workspace/blob.bin",
            "length": 9,
            "index": {
                "example|lib/cache_a.part": {"offset": 0, "length": 2},
                "example|lib/extra_overlay.dart": {"offset": 2, "length": 4},
                "example|lib/src_b.dart": {"offset": 6, "length": 3},
            },
        },
    });
    let plain_json = serde_json::to_string(&plain_wire).unwrap();
    assert_eq!(plain_json, serde_json::to_string(&expected_plain).unwrap());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&plain_json).unwrap(),
        expected_plain
    );

    // Interned codec with non-empty overlay descriptor: lists intern first,
    // then overlay index keys in contiguous-offset order.
    let mut dictionary = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let interned_wire = reset_resolver_wire(
        8,
        &updated_sources,
        &deleted_sources,
        &updated_cache,
        &deleted_cache,
        None,
        true,
        Some(&blob),
        &mut interner,
    );
    let expected_interned = json!({
        "v": 1,
        "type": "reset_resolver",
        "id": 8,
        "asset_dict_add": [
            "example|lib/src_a.dart",
            "example|lib/src_b.dart",
            "example|lib/del_src.dart",
            "example|lib/cache_a.part",
            "example|lib/del_cache.part",
            "example|lib/extra_overlay.dart",
        ],
        "updated_sources": [0, 1],
        "deleted_sources": [2],
        "updated_cache": [3],
        "deleted_cache": [4],
        "incremental": true,
        "overlay_blob": {
            "path": "/workspace/blob.bin",
            "length": 9,
            "index": {
                "3": {"offset": 0, "length": 2},
                "5": {"offset": 2, "length": 4},
                "1": {"offset": 6, "length": 3},
            },
        },
    });
    let interned_json = serde_json::to_string(&interned_wire).unwrap();
    assert_eq!(
        interned_json,
        serde_json::to_string(&expected_interned).unwrap()
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&interned_json).unwrap(),
        expected_interned
    );

    // Pool single-worker in-memory transport sends explicit `"overlay_blob":null`
    // in both plain and interned modes, and keeps empty `"asset_dict_add":[]`
    // when all assets are already in the dictionary.
    let plain_null_wire = reset_resolver_wire(
        9,
        &updated_sources,
        &[],
        &[],
        &[],
        None,
        false,
        None,
        &mut PlainAssetIds,
    );
    let expected_plain_null = json!({
        "v": 1,
        "type": "reset_resolver",
        "id": 9,
        "updated_sources": ["example|lib/src_a.dart", "example|lib/src_b.dart"],
        "deleted_sources": [],
        "updated_cache": [],
        "deleted_cache": [],
        "incremental": false,
        "overlay_blob": null,
    });
    let plain_null_json = serde_json::to_string(&plain_null_wire).unwrap();
    assert_eq!(
        plain_null_json,
        serde_json::to_string(&expected_plain_null).unwrap()
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&plain_null_json).unwrap(),
        expected_plain_null
    );

    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let interned_null_wire = reset_resolver_wire(
        10,
        &updated_sources,
        &[],
        &[],
        &[],
        None,
        false,
        None,
        &mut interner,
    );
    let expected_interned_null = json!({
        "v": 1,
        "type": "reset_resolver",
        "id": 10,
        "asset_dict_add": [],
        "updated_sources": [0, 1],
        "deleted_sources": [],
        "updated_cache": [],
        "deleted_cache": [],
        "incremental": false,
        "overlay_blob": null,
    });
    let interned_null_json = serde_json::to_string(&interned_null_wire).unwrap();
    assert_eq!(
        interned_null_json,
        serde_json::to_string(&expected_interned_null).unwrap()
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&interned_null_json).unwrap(),
        expected_interned_null
    );
}

#[test]
fn reset_resolver_wire_delta_form_matches_json_plain_and_interned() {
    let updated_sources = vec!["example|lib/src.dart".to_owned()];
    let deleted_sources = vec!["example|lib/del_src.dart".to_owned()];
    let updated_cache = vec!["example|lib/cache.part".to_owned()];
    let deleted_cache = vec!["example|lib/del_cache.part".to_owned()];
    let released_sources = vec!["example|lib/rel_src.dart".to_owned()];
    let released_cache = vec!["example|lib/rel_cache.part".to_owned()];
    let blob = OverlayBlobMetadata {
        path: Some(std::path::PathBuf::from("/workspace/delta.blob")),
        length: 8,
        index: BTreeMap::from([
            (
                "example|lib/cache.part".to_owned(),
                OverlayBlobEntry {
                    offset: 0,
                    length: 2,
                },
            ),
            (
                "example|lib/extra.dart".to_owned(),
                OverlayBlobEntry {
                    offset: 2,
                    length: 1,
                },
            ),
            (
                "example|lib/src.dart".to_owned(),
                OverlayBlobEntry {
                    offset: 3,
                    length: 5,
                },
            ),
        ]),
    };

    // Delta form, plain codec, non-empty descriptor.
    let plain_wire = reset_resolver_wire(
        12,
        &updated_sources,
        &deleted_sources,
        &updated_cache,
        &deleted_cache,
        Some(ResetDeltaFields {
            epoch: 2,
            base: 3,
            target: 5,
            released_sources: &released_sources,
            released_cache: &released_cache,
        }),
        true,
        Some(&blob),
        &mut PlainAssetIds,
    );
    let expected_plain = json!({
        "v": 1,
        "type": "reset_resolver",
        "id": 12,
        "epoch": 2,
        "base": 3,
        "target": 5,
        "updated_sources": ["example|lib/src.dart"],
        "deleted_sources": ["example|lib/del_src.dart"],
        "updated_cache": ["example|lib/cache.part"],
        "deleted_cache": ["example|lib/del_cache.part"],
        "released_sources": ["example|lib/rel_src.dart"],
        "released_cache": ["example|lib/rel_cache.part"],
        "incremental": true,
        "overlay_blob": {
            "path": "/workspace/delta.blob",
            "length": 8,
            "index": {
                "example|lib/cache.part": {"offset": 0, "length": 2},
                "example|lib/extra.dart": {"offset": 2, "length": 1},
                "example|lib/src.dart": {"offset": 3, "length": 5},
            },
        },
    });
    let plain_json = serde_json::to_string(&plain_wire).unwrap();
    assert_eq!(plain_json, serde_json::to_string(&expected_plain).unwrap());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&plain_json).unwrap(),
        expected_plain
    );

    // Delta form, interned codec, non-empty descriptor: epoch/base/target
    // precede asset_dict_add, released_* follow deleted_cache, and overlay
    // index keys intern after all six lists.
    let mut dictionary = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let interned_wire = reset_resolver_wire(
        13,
        &updated_sources,
        &deleted_sources,
        &updated_cache,
        &deleted_cache,
        Some(ResetDeltaFields {
            epoch: 2,
            base: 3,
            target: 5,
            released_sources: &released_sources,
            released_cache: &released_cache,
        }),
        true,
        Some(&blob),
        &mut interner,
    );
    let expected_interned = json!({
        "v": 1,
        "type": "reset_resolver",
        "id": 13,
        "epoch": 2,
        "base": 3,
        "target": 5,
        "asset_dict_add": [
            "example|lib/src.dart",
            "example|lib/del_src.dart",
            "example|lib/cache.part",
            "example|lib/del_cache.part",
            "example|lib/rel_src.dart",
            "example|lib/rel_cache.part",
            "example|lib/extra.dart",
        ],
        "updated_sources": [0],
        "deleted_sources": [1],
        "updated_cache": [2],
        "deleted_cache": [3],
        "released_sources": [4],
        "released_cache": [5],
        "incremental": true,
        "overlay_blob": {
            "path": "/workspace/delta.blob",
            "length": 8,
            "index": {
                "2": {"offset": 0, "length": 2},
                "6": {"offset": 2, "length": 1},
                "0": {"offset": 3, "length": 5},
            },
        },
    });
    let interned_json = serde_json::to_string(&interned_wire).unwrap();
    assert_eq!(
        interned_json,
        serde_json::to_string(&expected_interned).unwrap()
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&interned_json).unwrap(),
        expected_interned
    );

    // Explicit empty descriptor (`path: null, length: 0, index: {}`) on delta
    // path in both plain and interned modes.
    let empty_blob = empty_overlay_blob_metadata();
    let plain_empty_wire = reset_resolver_wire(
        14,
        &[],
        &[],
        &[],
        &[],
        Some(ResetDeltaFields {
            epoch: 2,
            base: 5,
            target: 0,
            released_sources: &released_sources,
            released_cache: &[],
        }),
        true,
        Some(&empty_blob),
        &mut PlainAssetIds,
    );
    let expected_plain_empty = json!({
        "v": 1,
        "type": "reset_resolver",
        "id": 14,
        "epoch": 2,
        "base": 5,
        "target": 0,
        "updated_sources": [],
        "deleted_sources": [],
        "updated_cache": [],
        "deleted_cache": [],
        "released_sources": ["example|lib/rel_src.dart"],
        "released_cache": [],
        "incremental": true,
        "overlay_blob": {
            "path": null,
            "length": 0,
            "index": {},
        },
    });
    let plain_empty_json = serde_json::to_string(&plain_empty_wire).unwrap();
    assert_eq!(
        plain_empty_json,
        serde_json::to_string(&expected_plain_empty).unwrap()
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&plain_empty_json).unwrap(),
        expected_plain_empty
    );

    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let interned_empty_wire = reset_resolver_wire(
        15,
        &[],
        &[],
        &[],
        &[],
        Some(ResetDeltaFields {
            epoch: 2,
            base: 5,
            target: 0,
            released_sources: &released_sources,
            released_cache: &[],
        }),
        true,
        Some(&empty_blob),
        &mut interner,
    );
    let expected_interned_empty = json!({
        "v": 1,
        "type": "reset_resolver",
        "id": 15,
        "epoch": 2,
        "base": 5,
        "target": 0,
        "asset_dict_add": [],
        "updated_sources": [],
        "deleted_sources": [],
        "updated_cache": [],
        "deleted_cache": [],
        "released_sources": [4],
        "released_cache": [],
        "incremental": true,
        "overlay_blob": {
            "path": null,
            "length": 0,
            "index": {},
        },
    });
    let interned_empty_json = serde_json::to_string(&interned_empty_wire).unwrap();
    assert_eq!(
        interned_empty_json,
        serde_json::to_string(&expected_interned_empty).unwrap()
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&interned_empty_json).unwrap(),
        expected_interned_empty
    );
}

#[test]
fn interned_reset_wire_reuses_list_indexes_and_preserves_overlay_order() {
    let updated_sources = vec![
        "example|lib/a.dart".to_owned(),
        "example|lib/b.dart".to_owned(),
    ];
    let blob = OverlayBlobMetadata {
        path: Some(std::path::PathBuf::from("blob.bin")),
        length: 3,
        index: BTreeMap::from([(
            "example|lib/b.dart".to_owned(),
            OverlayBlobEntry {
                offset: 0,
                length: 3,
            },
        )]),
    };
    let mut dictionary = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let mut framed = Vec::new();
    let mut buffer = Vec::new();
    let frame_size = write_reset_frame(
        &mut framed,
        &mut buffer,
        4,
        &updated_sources,
        &[],
        &[],
        &[],
        None,
        true,
        Some(&blob),
        &mut interner,
    )
    .unwrap();
    assert_eq!(framed.len(), frame_size);
    let payload: serde_json::Value = serde_json::from_slice(&framed[4..]).unwrap();
    assert_eq!(payload["updated_sources"], json!([0, 1]));
    // The overlay index reuses the index the list just established, and its
    // offsets and descriptor fields pass through unchanged.
    assert_eq!(
        payload["overlay_blob"],
        json!({
            "path": "blob.bin",
            "length": 3,
            "index": {"1": {"offset": 0, "length": 3}},
        })
    );
    // The blob introduced no additions beyond the list's own two ids.
    assert_eq!(
        payload["asset_dict_add"],
        json!(["example|lib/a.dart", "example|lib/b.dart"])
    );
    assert_eq!(dictionary, vec!["example|lib/a.dart", "example|lib/b.dart"]);

    // Multi-digit dictionary indexes must keep contiguous offset order
    // (e.g. "2" before "10"), not lexicographical key order.
    let many_assets: Vec<String> = (0..11)
        .map(|i| format!("example|lib/f{i:02}.dart"))
        .collect();
    let mut many_index = BTreeMap::new();
    for (i, asset) in many_assets.iter().enumerate() {
        many_index.insert(
            asset.clone(),
            OverlayBlobEntry {
                offset: i as u64,
                length: 1,
            },
        );
    }
    let many_blob = OverlayBlobMetadata {
        path: Some(std::path::PathBuf::from("/workspace/many.blob")),
        length: many_assets.len() as u64,
        index: many_index,
    };
    let mut many_dict = Vec::new();
    let mut many_dict_index = std::collections::HashMap::new();
    let mut many_interner = AssetInterner::new(&mut many_dict, &mut many_dict_index);
    let many_wire = reset_resolver_wire(
        5,
        &many_assets,
        &[],
        &[],
        &[],
        None,
        true,
        Some(&many_blob),
        &mut many_interner,
    );
    let many_value = serde_json::to_value(&many_wire).unwrap();
    let keys: Vec<&str> = many_value["overlay_blob"]["index"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        vec!["0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10"]
    );
}

#[test]
fn interned_batch_wire_preserves_exact_key_order_and_empty_dict_add() {
    if crate::telemetry::request_context().is_some() {
        return;
    }
    let mut request = build_request(2, false);
    request.outputs = vec!["example|lib/out.txt".to_owned()];
    let requests = vec![request];
    let blocked = vec!["example|lib/hidden.dart".to_owned()];

    let mut dictionary = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let interned_blocked = interner.intern_list(&blocked);
    let wires = batch_request_wires(&requests, &mut interner);
    let wire = BatchWire {
        v: 1,
        message_type: "build_batch",
        id: 9,
        asset_dict_add: Some(interner.additions),
        blocked_assets: interned_blocked,
        blocked_assets_reuse: false,
        shared: None,
        asset_digests: None,
        requests: &wires,
    };
    let expected = json!({
        "v": 1,
        "type": "build_batch",
        "id": 9,
        "asset_dict_add": [
            "example|lib/hidden.dart",
            "example|lib/input.txt",
            "example|lib/out.txt",
        ],
        "blocked_assets": [0],
        "blocked_assets_reuse": false,
        "requests": [{
            "id": 0,
            "builder": "example:builder",
            "input": 1,
            "kind": "normal",
            "allowed_outputs": [2],
            "options": {},
            "phase": 2,
            "part_phase_index": null,
            "instance_key": "example",
            "is_root": true,
            "triggers": [],
        }],
    });
    assert_eq!(
        serde_json::to_string(&wire).unwrap(),
        serde_json::to_string(&expected).unwrap(),
        "interned envelope must place asset_dict_add right after id",
    );

    // An interned envelope with no new dictionary entries must still emit
    // `"asset_dict_add":[]` so the worker recognizes interned mode.
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let interned_blocked = interner.intern_list(&blocked);
    let wires = batch_request_wires(&requests, &mut interner);
    assert!(interner.additions.is_empty());
    let wire_empty_add = BatchWire {
        v: 1,
        message_type: "build_batch",
        id: 10,
        asset_dict_add: Some(interner.additions),
        blocked_assets: interned_blocked,
        blocked_assets_reuse: true,
        shared: None,
        asset_digests: None,
        requests: &wires,
    };
    let expected_empty_add = json!({
        "v": 1,
        "type": "build_batch",
        "id": 10,
        "asset_dict_add": [],
        "blocked_assets": [0],
        "blocked_assets_reuse": true,
        "requests": [{
            "id": 0,
            "builder": "example:builder",
            "input": 1,
            "kind": "normal",
            "allowed_outputs": [2],
            "options": {},
            "phase": 2,
            "part_phase_index": null,
            "instance_key": "example",
            "is_root": true,
            "triggers": [],
        }],
    });
    assert_eq!(
        serde_json::to_string(&wire_empty_add).unwrap(),
        serde_json::to_string(&expected_empty_add).unwrap(),
    );

    // Plain mode omits `asset_dict_add` completely.
    let plain_wires = batch_request_wires(&requests, &mut PlainAssetIds);
    let plain_wire = BatchWire {
        v: 1,
        message_type: "build_batch",
        id: 11,
        asset_dict_add: None,
        blocked_assets: blocked.as_slice(),
        blocked_assets_reuse: false,
        shared: None,
        asset_digests: None,
        requests: &plain_wires,
    };
    assert!(
        !serde_json::to_string(&plain_wire)
            .unwrap()
            .contains("\"asset_dict_add\"")
    );
}

#[test]
fn shared_batch_request_omits_part_phase_index_so_merge_preserves_shared_value() {
    if crate::telemetry::request_context().is_some() {
        return;
    }
    let mut first = build_request(2, false);
    first.part_phase_index = Some(1);
    let mut second = build_request(2, false);
    second.part_phase_index = Some(1);
    second.input = "example|lib/other.txt".to_owned();
    let requests = vec![first, second];

    let shared = batch_shared_fields(&requests).expect("uniform batch lifts");
    let wires = batch_shared_request_wires(&requests, &mut PlainAssetIds);
    let value = serde_json::to_value(&BatchWire {
        v: 1,
        message_type: "build_batch",
        id: 4,
        asset_dict_add: None,
        blocked_assets: &[] as &[String],
        blocked_assets_reuse: false,
        shared: Some(shared),
        asset_digests: None,
        requests: &wires,
    })
    .unwrap();

    assert_eq!(value["shared"]["part_phase_index"], json!(1));
    for child in value["requests"].as_array().unwrap() {
        assert!(
            child.get("part_phase_index").is_none(),
            "child must omit part_phase_index so worker merge does not clobber shared.part_phase_index"
        );
    }

    let shared_map = value["shared"].as_object().unwrap().clone();
    for child in value["requests"].as_array().unwrap() {
        let mut merged = shared_map.clone();
        merged.extend(child.as_object().unwrap().clone());
        assert_eq!(merged["part_phase_index"], json!(1));
    }
}

#[test]
fn write_batch_frame_matches_all_four_wire_modes_byte_for_byte() {
    if crate::telemetry::request_context().is_some() {
        return;
    }
    let mut first = build_request(2, false);
    first.part_phase_index = Some(1);
    first.outputs = vec!["example|lib/first.out".to_owned()];
    let mut second = build_request(2, false);
    second.part_phase_index = Some(1);
    second.input = "example|lib/second.txt".to_owned();
    second.outputs = vec!["example|lib/second.out".to_owned()];
    let requests = vec![first, second];
    let blocked = vec!["example|lib/hidden.dart".to_owned()];
    let digest_delta = vec![
        ("example|lib/input.txt".to_owned(), Some("aaa".to_owned())),
        ("example|lib/gone.txt".to_owned(), None),
    ];

    let decode_payload = |framed: &[u8]| -> String {
        let len = u32::from_be_bytes(framed[..4].try_into().unwrap()) as usize;
        assert_eq!(framed.len(), 4 + len);
        String::from_utf8(framed[4..].to_vec()).unwrap()
    };

    let mut buffer = Vec::new();

    // 1. Plain + full
    let mut framed = Vec::new();
    let written = write_batch_frame(
        &mut framed,
        &mut buffer,
        1,
        &requests,
        &blocked,
        false,
        &digest_delta,
        None,
        &mut PlainAssetIds,
    )
    .unwrap();
    assert_eq!(written, framed.len());
    let expected_plain_full = json!({
        "v": 1,
        "type": "build_batch",
        "id": 1,
        "blocked_assets": ["example|lib/hidden.dart"],
        "blocked_assets_reuse": false,
        "asset_digests": {
            "example|lib/gone.txt": null,
            "example|lib/input.txt": "aaa",
        },
        "requests": [
            {
                "id": 0,
                "builder": "example:builder",
                "input": "example|lib/input.txt",
                "kind": "normal",
                "allowed_outputs": ["example|lib/first.out"],
                "options": {},
                "phase": 2,
                "part_phase_index": 1,
                "instance_key": "example",
                "is_root": true,
                "triggers": [],
            },
            {
                "id": 1,
                "builder": "example:builder",
                "input": "example|lib/second.txt",
                "kind": "normal",
                "allowed_outputs": ["example|lib/second.out"],
                "options": {},
                "phase": 2,
                "part_phase_index": 1,
                "instance_key": "example",
                "is_root": true,
                "triggers": [],
            },
        ],
    });
    assert_eq!(
        decode_payload(&framed),
        serde_json::to_string(&expected_plain_full).unwrap(),
    );

    // 2. Plain + shared
    let mut framed = Vec::new();
    let shared = batch_shared_fields(&requests);
    let written = write_batch_frame(
        &mut framed,
        &mut buffer,
        2,
        &requests,
        &blocked,
        true,
        &digest_delta,
        shared,
        &mut PlainAssetIds,
    )
    .unwrap();
    assert_eq!(written, framed.len());
    let expected_plain_shared = json!({
        "v": 1,
        "type": "build_batch",
        "id": 2,
        "blocked_assets": ["example|lib/hidden.dart"],
        "blocked_assets_reuse": true,
        "shared": {
            "builder": "example:builder",
            "phase": 2,
            "kind": "normal",
            "part_phase_index": 1,
            "instance_key": "example",
            "is_root": true,
        },
        "asset_digests": {
            "example|lib/gone.txt": null,
            "example|lib/input.txt": "aaa",
        },
        "requests": [
            {
                "id": 0,
                "input": "example|lib/input.txt",
                "allowed_outputs": ["example|lib/first.out"],
                "options": {},
                "triggers": [],
            },
            {
                "id": 1,
                "input": "example|lib/second.txt",
                "allowed_outputs": ["example|lib/second.out"],
                "options": {},
                "triggers": [],
            },
        ],
    });
    assert_eq!(
        decode_payload(&framed),
        serde_json::to_string(&expected_plain_shared).unwrap(),
    );

    // 3. Interned + full (order: blocked -> digest_delta -> requests)
    let mut dictionary = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let mut framed = Vec::new();
    let written = write_batch_frame(
        &mut framed,
        &mut buffer,
        3,
        &requests,
        &blocked,
        false,
        &digest_delta,
        None,
        &mut interner,
    )
    .unwrap();
    assert_eq!(written, framed.len());
    let expected_interned_full = json!({
        "v": 1,
        "type": "build_batch",
        "id": 3,
        "asset_dict_add": [
            "example|lib/hidden.dart",
            "example|lib/input.txt",
            "example|lib/gone.txt",
            "example|lib/first.out",
            "example|lib/second.txt",
            "example|lib/second.out",
        ],
        "blocked_assets": [0],
        "blocked_assets_reuse": false,
        "asset_digests": {
            "1": "aaa",
            "2": null,
        },
        "requests": [
            {
                "id": 0,
                "builder": "example:builder",
                "input": 1,
                "kind": "normal",
                "allowed_outputs": [3],
                "options": {},
                "phase": 2,
                "part_phase_index": 1,
                "instance_key": "example",
                "is_root": true,
                "triggers": [],
            },
            {
                "id": 1,
                "builder": "example:builder",
                "input": 4,
                "kind": "normal",
                "allowed_outputs": [5],
                "options": {},
                "phase": 2,
                "part_phase_index": 1,
                "instance_key": "example",
                "is_root": true,
                "triggers": [],
            },
        ],
    });
    assert_eq!(
        decode_payload(&framed),
        serde_json::to_string(&expected_interned_full).unwrap(),
    );

    // 4. Interned + shared (reusing dictionary -> empty asset_dict_add)
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let mut framed = Vec::new();
    let shared = batch_shared_fields(&requests);
    let written = write_batch_frame(
        &mut framed,
        &mut buffer,
        4,
        &requests,
        &blocked,
        true,
        &digest_delta,
        shared,
        &mut interner,
    )
    .unwrap();
    assert_eq!(written, framed.len());
    let expected_interned_shared = json!({
        "v": 1,
        "type": "build_batch",
        "id": 4,
        "asset_dict_add": [],
        "blocked_assets": [0],
        "blocked_assets_reuse": true,
        "shared": {
            "builder": "example:builder",
            "phase": 2,
            "kind": "normal",
            "part_phase_index": 1,
            "instance_key": "example",
            "is_root": true,
        },
        "asset_digests": {
            "1": "aaa",
            "2": null,
        },
        "requests": [
            {
                "id": 0,
                "input": 1,
                "allowed_outputs": [3],
                "options": {},
                "triggers": [],
            },
            {
                "id": 1,
                "input": 4,
                "allowed_outputs": [5],
                "options": {},
                "triggers": [],
            },
        ],
    });
    assert_eq!(
        decode_payload(&framed),
        serde_json::to_string(&expected_interned_shared).unwrap(),
    );
}
