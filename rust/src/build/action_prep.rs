use crate::builder::BuildTo;
use crate::graph::GraphState;
use crate::plan::BuildSpec;
use crate::workspace::Workspace;
use std::collections::{BTreeMap, BTreeSet};
use std::io;

use super::cutoff::{BoundaryCounts, BoundaryOutcome, DeferredAction, boundary_outcome};
use super::dirty::ExistingOutputs;
use super::part_directive::empty_build_result;
use super::prefilter::{PrefilterDecision, Prefilters};
use super::results::{record_build_result, record_missing_primary_input};
use super::transaction::PendingTransaction;
use super::trigger_preskip::not_triggered_build_result;

/// Evaluates deferred API-cutoff proofs at their settlement boundary, activates
/// every non-waived action on `transaction`, and returns the activated specs.
///
/// Ordinary execution passes `Some(&mut boundary_waived)` so waived keys remain
/// eligible for re-activation during shared-part directive replay; workspace
/// execution passes `None`.
pub(super) fn settle_deferred_actions<'a>(
    proofs: &[&'a DeferredAction],
    builder_id: &str,
    state: &GraphState,
    transaction: &mut PendingTransaction,
    mut boundary_waived: Option<&mut BTreeSet<String>>,
    boundary_metrics: Option<&mut BTreeMap<String, BoundaryCounts>>,
) -> Vec<&'a BuildSpec> {
    if proofs.is_empty() {
        return Vec::new();
    }
    let _boundary_span = crate::wall::Span::new("cutoff_boundary_check");
    let mut activated = Vec::new();
    let mut builder_metrics =
        boundary_metrics.map(|metrics| metrics.entry(builder_id.to_owned()).or_default());
    for &proof in proofs {
        let outcome = boundary_outcome(proof, state, transaction);
        if outcome == BoundaryOutcome::WaivedIdentical {
            if let Some(waived) = boundary_waived.as_deref_mut() {
                waived.insert(proof.spec.action_key());
            }
        } else {
            transaction.activate(state, &proof.spec);
            activated.push(&proof.spec);
        }
        if let Some(counts) = builder_metrics.as_deref_mut() {
            counts.record(outcome);
        }
    }
    activated
}

/// Checks whether a generated primary input at `build_to` is visible in the
/// current transaction or on disk. When it is missing, records the skipped
/// action on `transaction` and returns `Ok(false)`.
pub(super) fn ensure_generated_primary_visible(
    workspace: &Workspace,
    state: &GraphState,
    spec: &BuildSpec,
    build_to: BuildTo,
    existing_outputs: Option<&ExistingOutputs>,
    transaction: &mut PendingTransaction,
) -> io::Result<bool> {
    let visible = !transaction.deleted_overlay.contains(&spec.input)
        && (transaction.overlay.contains_key(&spec.input)
            || workspace.asset_exists_at(&spec.input, build_to)?);
    if !visible {
        record_missing_primary_input(workspace, state, spec, existing_outputs, transaction)?;
        return Ok(false);
    }
    Ok(true)
}

/// Classifies `spec` against `prefilters`. Returns `Ok(true)` when the action
/// should be dispatched to a worker; otherwise increments the matching skip
/// counter, records the synthetic result on `transaction`, and returns `Ok(false)`.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_prefilter(
    prefilters: &Prefilters,
    workspace: &Workspace,
    state: &GraphState,
    spec: &BuildSpec,
    existing_outputs: Option<&ExistingOutputs>,
    transaction: &mut PendingTransaction,
    part_filtered_actions: &mut usize,
    trigger_filtered_actions: &mut usize,
) -> io::Result<bool> {
    let result = match prefilters.classify(workspace, &transaction.overlay, spec) {
        PrefilterDecision::Dispatch => return Ok(true),
        PrefilterDecision::PartEmpty => {
            *part_filtered_actions += 1;
            empty_build_result(spec)
        }
        PrefilterDecision::NotTriggered => {
            *trigger_filtered_actions += 1;
            not_triggered_build_result(spec)
        }
    };
    record_build_result(
        workspace,
        state,
        spec,
        result,
        existing_outputs,
        transaction,
    )?;
    Ok(false)
}
