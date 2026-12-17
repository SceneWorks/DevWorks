//! Immutable policy and decision witnesses for native request material and admission.
use crate::protocol::{Id, ProjectId, provider::Digest};
use crate::providers::context_policy::ContextPolicy;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Policy {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub guarded: bool,
    pub context: ContextPolicy,
}
impl Policy {
    /// Inserted at the end of the unstamped instruction prefix only by an applied guarded policy.
    pub const GUARDED_INSTRUCTIONS: &str = r#"To preplan dependent calls, emit the selected native tool calls with their final arguments in one response. Begin assistant text with DEVWORKS_GUARDED_V1 followed by JSON such as {"steps":[{"tool":"first_wire_name"},{"tool":"second_wire_name","when":{"kind":"completed","after":0}}]}. List every call in native ordinal order. Use 2 through 8 steps. Each step after the first needs one earlier zero-based dependency. Use completed for a successful synchronous receipt, operationSucceeded for a journaled process that exits successfully, or trailMatch for a Dreaming work-trail summary that contains the exact kind, id and expected_hash of the dependent full read. A skipped call returns control to you."#;
    pub fn unchanged(&self) -> bool {
        self == &Self::default()
    }
    /// The desktop and the search share the same switches and order.
    pub fn options(&mut self) -> [(&'static str, &mut bool); 7] {
        [
            (
                "Retrievable references",
                &mut self.context.retrievable_references,
            ),
            ("Deltas", &mut self.context.deltas),
            (
                "Relevant skill sections",
                &mut self.context.relevant_skill_sections,
            ),
            (
                "Resolved operation summaries",
                &mut self.context.resolved_operation_summaries,
            ),
            (
                "Stable cache prefixes",
                &mut self.context.stable_cache_prefixes,
            ),
            ("Compaction timing", &mut self.context.compaction_timing),
            ("Guarded actions", &mut self.guarded),
        ]
    }

    /// Test the requested bundle as well as each remaining addition to the
    /// retained parent. Never silently enable a strategy the owner left off.
    pub fn competitors(mut self, parent: Self) -> Vec<(Self, &'static str)> {
        let mut result = Vec::new();
        for (index, (label, on)) in self.options().into_iter().enumerate() {
            if !*on {
                continue;
            }
            let mut other = parent;
            *other.options()[index].1 = true;
            if other != parent {
                result.push((other, label));
            }
        }
        if result.len() > 1 {
            result.push((self, "Combined selected strategies"));
        }
        result
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecisionContext {
    pub project: ProjectId,
    pub model: Id,
    pub family: Id,
    pub phase: Id,
    pub role: Id,
}

/// A compact reference to one exact scoped decision; identical text reapproved later
/// has a different generation. The project-local journal owns the full evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleWitness {
    pub decision: DecisionContext,
    pub connection: Id,
    pub source: Id,
    pub generation: usize,
    pub run: Id,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SkillWitness {
    pub(crate) source: Id,
    pub(crate) version: Id,
    pub(crate) decision: DecisionContext,
    pub(crate) connection: Id,
    // Only populated for requests that reopen an assigned artifact read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) read_access: Option<(i64, i64, i64)>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LessonWitness {
    pub(crate) decision: DecisionContext,
    pub(crate) connection: Id,
    pub(crate) claim: Id,
    pub(crate) revision: i64,
    pub(crate) generation: usize,
    pub(crate) baseline: Digest,
}

/// Frozen between native preparation and the last transactional send gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    pub policy: Policy,
    pub revision: usize,
    pub context: DecisionContext,
}
/// The precise selection whose instructions were included when sizing and freezing a frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardedMaterial {
    pub applied: Applied,
    pub connection: Id,
}
