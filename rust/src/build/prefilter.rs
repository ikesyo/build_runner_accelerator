use super::part_directive::{part_directive_filter_disabled, part_directive_skips};
use super::trigger_preskip::{trigger_preskip_disabled, trigger_preskip_skips};
use crate::plan::BuildSpec;
use crate::workspace::Workspace;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PrefilterDecision {
    Dispatch,
    PartEmpty,
    NotTriggered,
}

pub(super) struct Prefilters {
    pub(super) part: bool,
    pub(super) trigger: bool,
}

impl Prefilters {
    pub(super) fn from_env() -> Self {
        Self {
            part: !part_directive_filter_disabled(),
            trigger: !trigger_preskip_disabled(),
        }
    }

    /// The part check must win when both filters apply: an empty success
    /// records no stock inputs, whereas not_triggered records the primary.
    pub(super) fn classify(
        &self,
        workspace: &Workspace,
        overlay: &BTreeMap<String, Arc<[u8]>>,
        spec: &BuildSpec,
    ) -> PrefilterDecision {
        if self.part && part_directive_skips(workspace, overlay, spec) {
            PrefilterDecision::PartEmpty
        } else if self.trigger && trigger_preskip_skips(workspace, overlay, spec) {
            PrefilterDecision::NotTriggered
        } else {
            PrefilterDecision::Dispatch
        }
    }
}
