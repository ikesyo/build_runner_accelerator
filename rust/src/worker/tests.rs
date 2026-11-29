use super::asset_request::{AssetOp, AssetRequest};
use super::asset_rpc::{
    batch_asset_request_context, missing_asset_response, validate_asset_request_context,
};
use super::client::{has_capability, is_worker_script, require_overlay_blob_capability};
use super::pool::{
    homogeneous_resolver_usage_key, remember_resolver_usage, target_worker_count,
    validate_memory_overlay,
};
use super::request::{BuildRequest, batch_blocked_assets};
use super::wire::{
    AssetInterner, BatchWire, BlockedAssetsCache, PlainAssetIds, batch_request_wires,
    batch_request_wires_with, batch_shared_fields, batch_shared_request_wires, build_wire,
    compute_asset_digest_delta, intern_asset_list, intern_overlay_blob, rollback_asset_dictionary,
    write_batch_frame,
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
            WorkspaceBaseline, WorkspaceLease, WorkspaceWorkerFactory, run_worker,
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
                    "shared-blocked-assets-v1", "reset-overlay-blob-v1"]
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
        for id in [2, 5] {
            write_frame(
                &mut fs::File::create(root.0.join(format!("response-{id}.bin")))?,
                &json!({"v": 1, "type": "reset_resolver", "id": id}),
            )?;
        }

        let updated = "example|lib/updated.dart";
        let removed = "example|lib/removed.dart";
        let missing = "example|lib/missing.dart";
        let visibility = AssetVisibility::default();
        let empty = BTreeSet::new();
        let initial = WorkspaceBaseline::new(
            &workspace,
            &BTreeMap::from([(removed.into(), Arc::from(&b"previously generated"[..]))]),
            &empty,
            &empty,
            &visibility,
            &empty,
        )?;
        let changed = WorkspaceBaseline::new(
            &workspace,
            &BTreeMap::from([(updated.into(), Arc::from(&b"generated"[..]))]),
            &BTreeSet::from([removed.into(), missing.into()]),
            &BTreeSet::from([removed.into()]),
            &visibility,
            &empty,
        )?;
        let requests = Arc::new(vec![
            build_request(0, false),
            build_request(1, true),
            build_request(1, false),
        ]);
        let (leases, work) = mpsc::sync_channel(3);
        let (completed, results) = mpsc::channel();
        for (index, baseline) in [initial, changed.clone(), changed].into_iter().enumerate() {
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
        assert_eq!(read_request(2)?["updated_sources"], json!([removed]));
        assert_eq!(read_request(4)?["type"], "build_batch");
        let reset = read_request(5)?;
        assert_eq!(reset["type"], "reset_resolver");
        assert_eq!(reset["updated_sources"], json!([updated]));
        assert_eq!(reset["deleted_sources"], json!([removed]));
        assert_eq!(reset["deleted_cache"], json!([]));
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
            WorkspaceBaseline, WorkspaceLease, WorkspaceWorkerFactory, run_worker,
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
        let first_baseline = WorkspaceBaseline::new(
            &workspace,
            &BTreeMap::new(),
            &empty,
            &empty,
            &visibility,
            &empty,
        )?;
        let second_baseline = WorkspaceBaseline::new(
            &workspace,
            &BTreeMap::new(),
            &empty,
            &empty,
            &visibility,
            &empty,
        )?;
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
    fn workspace_lease_falls_back_to_initialize_without_set_package_capability() -> io::Result<()> {
        run_workspace_package_switch(false, false)
    }

    #[test]
    fn workspace_lease_retires_worker_after_failed_set_package() -> io::Result<()> {
        run_workspace_package_switch(true, true)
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
fn interned_reset_values_rewrite_lists_and_overlay_index() {
    let mut dictionary = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut interner = AssetInterner::new(&mut dictionary, &mut index);
    let list = intern_asset_list(
        &json!(["example|lib/a.dart", "example|lib/b.dart"]),
        &mut interner,
    );
    assert_eq!(list, json!([0, 1]));
    // The overlay index reuses the indexes the list just established, and
    // its offsets and descriptor fields pass through unchanged.
    let blob = intern_overlay_blob(
        &json!({
            "path": "blob.bin",
            "length": 3,
            "index": {"example|lib/b.dart": {"offset": 0, "length": 3}},
        }),
        &mut interner,
    );
    assert_eq!(blob["index"], json!({"1": {"offset": 0, "length": 3}}));
    assert_eq!(blob["path"], json!("blob.bin"));
    assert_eq!(blob["length"], json!(3));
    // The blob introduced no additions beyond the list's own two ids.
    assert_eq!(
        interner.additions,
        vec!["example|lib/a.dart", "example|lib/b.dart"]
    );
    // Null and index-less descriptors pass through untouched.
    assert_eq!(
        intern_overlay_blob(&serde_json::Value::Null, &mut interner),
        serde_json::Value::Null
    );
    assert_eq!(
        intern_overlay_blob(&json!({"path": "blob.bin", "length": 0}), &mut interner),
        json!({"path": "blob.bin", "length": 0})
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
