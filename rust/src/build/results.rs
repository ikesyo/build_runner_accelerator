use crate::builder::BuilderKind;
use crate::graph::{ActionState, GraphState};
use crate::plan::BuildSpec;
use crate::protocol::BuildResult;
use crate::workspace::Workspace;
use bra_model::validation::{
    validate_allowed_output, validate_deleted, validate_shared_part_metadata, validate_status,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;

use super::dirty::ExistingOutputs;
use super::transaction::{PendingOutput, PendingTransaction};

fn format_validation_error(error: bra_model::validation::ResultValidationError) -> io::Error {
    // Display carries the recording path's wording; demand execution formats
    // its two differing variants itself.
    io::Error::other(error.to_string())
}

/// Record an action skipped for a missing generated primary input, or an
/// optional producer that normal consumers did not demand. Keeping the empty action in the
/// graph makes the missing-output state stable across no-op builds and removes
/// stale outputs from a previous successful run at the same commit boundary as
/// ordinary Builder results.
pub(super) fn record_missing_primary_input(
    workspace: &Workspace,
    state: &GraphState,
    spec: &BuildSpec,
    existing_outputs: Option<&ExistingOutputs>,
    pending: &mut PendingTransaction,
) -> io::Result<()> {
    // Journal candidates first: replace_action_outputs discards the
    // pending previous outputs that are part of the superset.
    pending.record_action_visibility_candidates(state, spec, &[]);
    let key = spec.action_key();
    pending.replace_action_outputs(spec);
    let mut outputs_to_delete = if let Some(previous) = state.actions.get(&key) {
        pending
            .deleted_notify
            .extend(previous.outputs.iter().cloned());
        previous.outputs.clone()
    } else {
        Vec::new()
    };
    for output in &spec.outputs {
        if !outputs_to_delete.contains(output) {
            outputs_to_delete.push(output.clone());
        }
    }
    for output in outputs_to_delete {
        pending.deleted_overlay.insert(output.clone());
        pending.overlay.remove(&output);
        pending
            .resolver
            .mark_deleted(spec.instance.builder.build_to, &output);
        let exists = match existing_outputs {
            Some(existing) if spec.outputs.iter().any(|declared| declared == &output) => {
                existing.contains(spec.instance.builder.build_to, &output)
            }
            _ => workspace.asset_exists_at(&output, spec.instance.builder.build_to)?,
        };
        if exists {
            pending.deleted_notify.insert(output.clone());
            pending
                .pending_deletions
                .push((spec.instance.builder.build_to, output));
        }
    }
    pending
        .pending_stock_inputs
        .insert(key.clone(), Some(Vec::new()));
    pending
        .pending_stock_globs
        .insert(key.clone(), BTreeMap::new());
    pending.pending_actions.insert(
        key,
        ActionState {
            shared_part: None,
            builder: spec.instance.builder.id.to_owned(),
            input: spec.input.clone(),
            reads: Vec::new(),
            resolver_reads: Vec::new(),
            resolver_content_reads: Vec::new(),
            resolver_entrypoints: Vec::new(),
            glob_reads: Vec::new(),
            outputs: Vec::new(),
            output_digests: BTreeMap::new(),
            status: if spec.instance.builder.is_optional {
                "undemanded"
            } else {
                "skipped_missing_input"
            }
            .to_owned(),
        },
    );
    Ok(())
}

pub(super) fn record_build_result(
    workspace: &Workspace,
    state: &GraphState,
    spec: &BuildSpec,
    result: BuildResult,
    existing_outputs: Option<&ExistingOutputs>,
    pending: &mut PendingTransaction,
) -> io::Result<()> {
    // Journal candidates first, before validation and
    // replace_action_outputs: recording a superset for a result that
    // then fails validation is harmless, missing one is not.
    if pending.visibility_journal.is_some() {
        let additional: Vec<&str> = result
            .outputs
            .iter()
            .map(|output| output.asset.as_str())
            .chain(result.deleted.iter().map(String::as_str))
            .collect();
        pending.record_action_visibility_candidates(state, spec, &additional);
    }
    let builder = spec.instance.builder.as_ref();
    validate_shared_part_metadata(spec, &result).map_err(format_validation_error)?;
    // Replacement is keyed by action/asset, not inferred from source-edit state.
    pending.replace_action_outputs(spec);
    validate_status(spec, &result).map_err(format_validation_error)?;
    for diagnostic in &result.diagnostics {
        eprintln!("{}: {}", diagnostic.level, diagnostic.message);
    }
    validate_deleted(spec, &result).map_err(format_validation_error)?;
    if !result.deleted.is_empty() {
        for deleted in &result.deleted {
            if deleted != &spec.input {
                return Err(io::Error::other(format!(
                    "post-process builder {} deleted an asset other than its primary input: {}",
                    spec.instance.builder.id, deleted
                )));
            }
            pending.deleted_overlay.insert(deleted.clone());
            pending.deleted_notify.insert(deleted.clone());
            pending.overlay.remove(deleted);
            pending.resolver.mark_deleted(builder.build_to, deleted);
            pending
                .pending_deletions
                .push((builder.build_to, deleted.clone()));
        }
    }

    let mut output_digests = BTreeMap::new();
    let allowed = spec
        .outputs
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    for generated in &result.outputs {
        if crate::placeholders::is_placeholder_asset(&generated.asset) {
            return Err(io::Error::other(format!(
                "Unsupported runtime output at a virtual primary path: {}",
                generated.asset
            )));
        }
        validate_allowed_output(spec, &allowed, &generated.asset)
            .map_err(format_validation_error)?;
        if builder.kind == BuilderKind::PostProcess {
            let (package, path) = generated.asset.split_once('|').ok_or_else(|| {
                io::Error::other(format!(
                    "post-process output is not a valid AssetId: {}",
                    generated.asset
                ))
            })?;
            if package != spec.instance.package
                || path.is_empty()
                || path.starts_with('/')
                || path.contains("..")
                || generated.asset == spec.input
            {
                return Err(io::Error::other(format!(
                    "invalid post-process output from {}: {}",
                    spec.instance.builder.id, generated.asset
                )));
            }
            let previous_outputs = state
                .actions
                .get(&spec.action_key())
                .map(|action| action.outputs.contains(&generated.asset))
                .unwrap_or(false);
            if !previous_outputs
                && !pending.deleted_overlay.contains(&generated.asset)
                && (pending.overlay.contains_key(&generated.asset)
                    || workspace.asset_exists_or_cache(&generated.asset)?)
            {
                return Err(io::Error::other(format!(
                    "post-process output conflicts with an existing asset: {}",
                    generated.asset
                )));
            }
        }
        pending
            .overlay
            .insert(generated.asset.clone(), Arc::clone(&generated.bytes));
        pending.deleted_overlay.remove(&generated.asset);
        // The producer already holds these bytes, even before a baseline is sent.
        pending.deleted_notify.insert(generated.asset.clone());
        pending
            .resolver
            .mark_updated(builder.build_to, &generated.asset);
        let output =
            PendingOutput::new(spec.instance.builder.clone(), Arc::clone(&generated.bytes));
        output_digests.insert(generated.asset.clone(), output.digest.clone());
        pending
            .pending_outputs
            .insert(generated.asset.clone(), output);
    }
    let actual_outputs = result
        .outputs
        .iter()
        .map(|output| output.asset.as_str())
        .collect::<BTreeSet<_>>();
    // build_runner permits a normal builder to declare an output mapping and
    // then emit no output for a particular input. Remove outputs recorded by
    // the previous action when that happens.
    if (builder.kind == BuilderKind::Normal || builder.output_is_optional)
        && let Some(previous) = state.actions.get(&spec.action_key())
    {
        for previous_output in &previous.outputs {
            if !actual_outputs.contains(previous_output.as_str()) {
                pending.deleted_overlay.insert(previous_output.clone());
                pending.deleted_notify.insert(previous_output.clone());
                pending
                    .resolver
                    .mark_deleted(builder.build_to, previous_output);
                pending
                    .pending_deletions
                    .push((builder.build_to, previous_output.clone()));
            }
        }
    }
    if builder.kind == BuilderKind::Normal {
        // A declared output may already exist on disk even when the previous
        // graph did not record it. Keep it out of later phases and remove it
        // at the commit boundary when this action emits nothing.
        for expected in &spec.outputs {
            if actual_outputs.contains(expected.as_str()) {
                continue;
            }
            pending.deleted_overlay.insert(expected.clone());
            pending.resolver.mark_deleted(builder.build_to, expected);
            let exists = match existing_outputs {
                Some(existing) => existing.contains(builder.build_to, expected),
                None => workspace.asset_exists_at(expected, builder.build_to)?,
            };
            if exists {
                pending.deleted_notify.insert(expected.clone());
                pending
                    .pending_deletions
                    .push((builder.build_to, expected.clone()));
            }
        }
    }
    pending
        .pending_stock_inputs
        .insert(spec.action_key(), result.stock_inputs);
    pending
        .pending_stock_globs
        .insert(spec.action_key(), result.stock_globs.unwrap_or_default());
    let shared_part = result.shared_part.map(|part| {
        let (contribution, edit) = part.into_parts();
        pending
            .source_edit_evidence
            .insert(spec.input.clone(), edit);
        contribution
    });
    pending.pending_actions.insert(
        spec.action_key(),
        ActionState {
            shared_part,
            builder: spec.instance.builder.id.to_owned(),
            input: spec.input.clone(),
            reads: result.reads,
            resolver_reads: result.resolver_reads,
            resolver_content_reads: result.resolver_content_reads,
            resolver_entrypoints: result.resolver_entrypoints,
            glob_reads: result.glob_reads,
            outputs: result
                .outputs
                .into_iter()
                .map(|output| output.asset)
                .collect(),
            output_digests,
            status: result.status,
        },
    );
    Ok(())
}
