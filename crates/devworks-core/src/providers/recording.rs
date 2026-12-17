//! Content-free witnesses for provider material and recorded context.
use crate::fingerprint::canonical_digest;
use crate::protocol::{Id, ProjectId, Revision, provider::ArtifactRef};
use crate::providers::context::ProviderContext;
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Original digests for projected result text, keyed by message, content block and result block.
pub(crate) type ToolSourceDigests = std::collections::BTreeMap<(usize, usize, usize), String>;

/// The settings source applied to the loaded role, admitted route, and running build.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedNativeRevisions {
    pub role_revision: Option<String>,
    pub routing_revision: String,
    pub app_revision: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillRevision {
    pub instruction_id: Id,
    pub revision: Revision,
}

impl Ord for SkillRevision {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.instruction_id.as_str(), self.revision.get())
            .cmp(&(other.instruction_id.as_str(), other.revision.get()))
    }
}

impl PartialOrd for SkillRevision {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The scope and revisions independently qualified by the native instruction guard.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillEligibility {
    pub project_id: Option<ProjectId>,
    pub revisions: Vec<SkillRevision>,
    /// Exact digests of the catalog matched by the native send guard.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub content_digests: std::collections::BTreeMap<String, String>,
}

impl SkillEligibility {
    pub fn from_selection(
        project_id: Option<ProjectId>,
        stamp: Option<&crate::providers::instructions::SkillStamp>,
    ) -> Self {
        Self {
            project_id,
            content_digests: stamp
                .into_iter()
                .flat_map(|s| &s.skills)
                .map(|e| {
                    (
                        e.instruction_id.as_str().to_owned(),
                        e.content_digest.clone(),
                    )
                })
                .collect(),
            revisions: stamp
                .into_iter()
                .flat_map(|stamp| &stamp.skills)
                .map(|entry| SkillRevision {
                    instruction_id: entry.instruction_id.clone(),
                    revision: Revision::new(entry.revision)
                        .expect("validated selected skill revision"),
                })
                .collect(),
        }
    }
}

/// Compact evidence derived from the validated material that the encoder submitted. The
/// skill catalog is rendered as a single block, but each entry identifies one included source.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedProviderContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_delivery: Option<super::context_policy::ContextDelivery>,
    pub sources: Vec<RecordedSkillSource>,
    pub token_estimate: u64,
    pub role_instruction_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_instruction_digest: Option<String>,
    /// Set by the native reviewer driver when its fixed first block is present.
    #[serde(skip)]
    pub reviewer_rubric: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lessons: Vec<super::instructions::LessonStampEntry>,
    #[serde(default)]
    pub repository_revisions: Vec<(Id, String)>,
    #[serde(default)]
    pub instruction_sources_complete: bool,
    /// Call binding and result digest. Authorized projections retain the original result digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_results: Vec<(String, String)>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedSkillSource {
    pub skill: SkillRevision,
    pub disposition: SkillDisposition,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum SkillDisposition {
    Included,
    Truncated,
    Omitted,
}

impl RecordedProviderContext {
    /// Whether the unstamped instruction prefix is exactly `role`, followed by the guarded
    /// tool instructions only when an applied guarded policy inserted them.
    pub fn role_prefix_is(&self, role: Option<&str>, guarded: bool) -> bool {
        let guard = guarded.then_some(crate::kernel::optimization::Policy::GUARDED_INSTRUCTIONS);
        let prefix: Vec<&str> = role.into_iter().chain(guard).collect();
        crate::fingerprint::sha256_hex(prefix.join("\n\n").as_bytes())
            == self.role_instruction_digest
    }

    pub fn from_material(context: &ProviderContext) -> Self {
        Self::from_projection(context, &ToolSourceDigests::new())
    }

    pub(crate) fn from_projection(context: &ProviderContext, original: &ToolSourceDigests) -> Self {
        let guide_count: usize = context
            .instruction_stamps
            .iter()
            .map(|s| s.sources.len())
            .sum();
        // The encoder has validated the suffix, catalog and lesson positions.
        let prefix_count = context.instructions.len().saturating_sub(
            guide_count
                + usize::from(context.skill_stamp.is_some())
                + usize::from(context.lesson_stamp.is_some()),
        );
        let prefix: Vec<_> = context.instructions[..prefix_count]
            .iter()
            .filter(|block| block.text != crate::providers::instructions::TOOL_WINDOW_NOTICE)
            .map(|block| block.text.as_str())
            .collect();
        let role_instruction_digest =
            crate::fingerprint::sha256_hex(prefix.join("\n\n").as_bytes());
        use crate::providers::context::{ContentBlock, ResultBlock};
        let mut calls = std::collections::HashMap::new();
        let mut tool_results = Vec::new();
        let mut complete = true;
        let blocks = context
            .messages
            .iter()
            .enumerate()
            .flat_map(|(m, message)| {
                message
                    .content
                    .iter()
                    .enumerate()
                    .map(move |(b, block)| (m, b, block))
            });
        for (message, block_index, block) in blocks {
            match block {
                ContentBlock::Native { .. } => complete = false,
                ContentBlock::ToolCall {
                    call_id, arguments, ..
                } => {
                    if calls.insert(call_id, arguments).is_some() {
                        complete = false;
                    }
                }
                ContentBlock::ToolResult {
                    call_id,
                    operation_id,
                    content,
                    ..
                } => {
                    let Some(args) = calls.remove(call_id) else {
                        complete = false;
                        continue;
                    };
                    let binding = call_binding(call_id, args);
                    if content.is_empty() {
                        complete = false;
                    }
                    for (index, block) in content.iter().enumerate() {
                        let digest = original.get(&(message, block_index, index));
                        match block {
                            ResultBlock::Text { text }
                                if index == 0
                                    || digest.is_some()
                                    || (operation_id.is_some()
                                        && text.starts_with("Tool operation update: ")) =>
                            {
                                tool_results.push((
                                    binding.clone(),
                                    digest.cloned().unwrap_or_else(|| {
                                        crate::fingerprint::sha256_hex(text.as_bytes())
                                    }),
                                ))
                            }
                            _ => complete = false,
                        }
                    }
                }
                _ => {}
            }
        }
        Self {
            context_delivery: None,
            sources: context
                .skill_stamp
                .iter()
                .flat_map(|stamp| &stamp.skills)
                .filter_map(|entry| {
                    Some(RecordedSkillSource {
                        skill: SkillRevision {
                            instruction_id: entry.instruction_id.clone(),
                            revision: Revision::new(entry.revision).ok()?,
                        },
                        disposition: SkillDisposition::Included,
                    })
                })
                .collect(),
            token_estimate: context
                .instructions
                .iter()
                .map(|block| (block.text.len() as u64).div_ceil(4))
                .sum(),
            reviewer_rubric: false,
            first_instruction_digest: prefix
                .first()
                .map(|s| crate::fingerprint::sha256_hex(s.as_bytes())),
            lessons: context
                .lesson_stamp
                .iter()
                .flat_map(|s| s.rules.iter().cloned())
                .collect(),
            role_instruction_digest,
            instruction_sources_complete: complete,
            tool_results,
            repository_revisions: context
                .instruction_stamps
                .iter()
                .map(|stamp| (stamp.repository_id.clone(), stamp.revision.clone()))
                .collect(),
        }
    }
}

/// How a recorded context source entered the context (CONTEXT-02).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum SourceDisposition {
    Included,
    /// Included only in part (for example a window of a long file).
    Truncated,
    /// Considered and deliberately left out (budget, scope or authority).
    Omitted,
}
impl SourceDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Included => "Included",
            Self::Truncated => "Truncated",
            Self::Omitted => "Omitted",
        }
    }
}

/// One context source the host assembled for the batch's epoch: instruction revisions, work
/// briefs, retrieved code/knowledge and prior evidence, with omissions and truncation.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextSourceInput {
    pub source_id: Id,
    pub kind: String,
    pub source_revision: i64,
    pub artifact: Option<ArtifactRef>,
    pub token_estimate: i64,
    pub disposition: SourceDisposition,
}

pub(crate) fn call_binding(call: &str, args: &crate::protocol::provider::ArtifactRef) -> String {
    canonical_digest(&json!(["native-tool-call-arguments", call, args]))
        .expect("native tool binding")
}
