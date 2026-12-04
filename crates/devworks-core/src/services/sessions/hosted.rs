//! Project-scoped hosted agent selection. Offers come from the desktop host's qualified
//! connector and must include the model and this use of it in the selected project.
use crate::ports::storage::{ConfigurationRead, StoredHostedNativeSession};
use crate::protocol::provider::ArtifactRef;
use crate::protocol::records::HostedAgentSelection;
use crate::protocol::{DomainErrorCode, Id, ProjectId, Revision};
use crate::services::kernel::{Failure, Refusal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostedAgentPurpose {
    Chat,
    Delegation,
}

impl HostedAgentSelection {
    pub fn model(&self) -> &Id {
        match self {
            Self::Antigravity { model, .. } | Self::ClaudeCode { model, .. } => model,
        }
    }

    pub fn thinking(&self) -> Option<&Id> {
        match self {
            Self::Antigravity { thinking, .. } => thinking.as_ref(),
            Self::ClaudeCode { .. } => None,
        }
    }

    /// The immutable checkout selected when the user starts a hosted chat.
    pub fn chat_checkout(&self) -> Option<(&Id, &Revision)> {
        let (worktree, revision) = self.checkout_scope();
        worktree.zip(revision)
    }

    fn checkout_scope(&self) -> (Option<&Id>, Option<&Revision>) {
        match self {
            Self::Antigravity {
                worktree,
                worktree_revision,
                ..
            }
            | Self::ClaudeCode {
                worktree,
                worktree_revision,
                ..
            } => (worktree.as_ref(), worktree_revision.as_ref()),
        }
    }

    pub fn allows_purpose(&self, purpose: HostedAgentPurpose) -> bool {
        let (worktree, revision) = self.checkout_scope();
        match purpose {
            HostedAgentPurpose::Chat => worktree.is_some() && revision.is_some(),
            HostedAgentPurpose::Delegation => worktree.is_none() && revision.is_none(),
        }
    }

    pub fn provider_label(&self) -> &'static str {
        match self {
            Self::Antigravity { .. } => "Antigravity",
            Self::ClaudeCode { .. } => "Claude Code",
        }
    }
}

impl PartialEq for HostedAgentSelection {
    fn eq(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
            && self.model() == other.model()
            && self.thinking() == other.thinking()
            && self.checkout_scope() == other.checkout_scope()
    }
}
impl Eq for HostedAgentSelection {}

/// Leave room for ACP framing and base64 expansion within the shared 1 MiB request bound.
pub const MAX_CHAT_ATTACHMENT_BYTES: u64 = 384 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostedAttachmentFormat {
    Image,
    EmbeddedText,
}

pub fn chat_attachment_format(media: &str) -> Option<HostedAttachmentFormat> {
    match media {
        "image/png" | "image/jpeg" => Some(HostedAttachmentFormat::Image),
        "text/plain" | "text/markdown" | "text/csv" | "application/json" => {
            Some(HostedAttachmentFormat::EmbeddedText)
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostedChatAttachmentCapabilities {
    pub image: bool,
    pub embedded_context: bool,
}

impl HostedChatAttachmentCapabilities {
    pub fn supports(self, media_type: &str) -> bool {
        match chat_attachment_format(media_type) {
            Some(HostedAttachmentFormat::Image) => self.image,
            Some(HostedAttachmentFormat::EmbeddedText) => self.embedded_context,
            None => false,
        }
    }
}

pub fn accepts_chat_attachments<'a>(
    selection: &HostedAgentSelection,
    capabilities: HostedChatAttachmentCapabilities,
    attachments: impl IntoIterator<Item = &'a ArtifactRef>,
) -> bool {
    let mut total = 0_u64;
    attachments.into_iter().enumerate().all(|(i, reference)| {
        total = total.saturating_add(reference.byte_length.get() as u64);
        i < 4
            && total <= MAX_CHAT_ATTACHMENT_BYTES
            && matches!(selection, HostedAgentSelection::Antigravity { .. })
            && capabilities.supports(&reference.media_type)
    })
}

/// Hosted Chat permits these foreground commands when Antigravity advertises them.
pub const ANTIGRAVITY_CHAT_COMMANDS: [&str; 3] = ["compact", "plan", "grill-me"];

fn slash_name(word: &str) -> Option<&str> {
    word.strip_prefix('/').filter(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    })
}

/// The provider can expand consecutive leading slash commands in one prompt. DevWorks
/// admits one at a time and uses the actual session's advertised options at dispatch.
pub fn chat_slash_command(text: &str) -> Result<Option<&str>, &'static str> {
    let mut words = text.split_whitespace();
    let Some(command) = words.next().and_then(slash_name) else {
        return Ok(None);
    };
    if !ANTIGRAVITY_CHAT_COMMANDS.contains(&command) {
        return Err("This slash command is unavailable in Antigravity project Chat.");
    }
    if words.next().and_then(slash_name).is_some() {
        return Err("Send one Antigravity slash command at a time.");
    }
    Ok(Some(command))
}

pub trait HostedAgentCatalog: Send + Sync {
    /// Current eligible models under this project's opt-in and the effective account policy.
    /// This is a local snapshot; the connector rechecks its live launch gates before sending.
    fn offers(&self, project: &ProjectId, purpose: HostedAgentPurpose)
    -> Vec<HostedAgentSelection>;

    /// Whether this boot owns the exact live native session for the saved chat.
    fn can_continue(
        &self,
        _project: &ProjectId,
        _session: &Id,
        _retained: &StoredHostedNativeSession,
    ) -> bool {
        false
    }

    fn chat_attachment_capabilities(
        &self,
        _project: &ProjectId,
        _selection: &HostedAgentSelection,
        _session: &Id,
        _retained: Option<&StoredHostedNativeSession>,
    ) -> HostedChatAttachmentCapabilities {
        HostedChatAttachmentCapabilities::default()
    }

    fn chat_commands(
        &self,
        _project: &ProjectId,
        _selection: &HostedAgentSelection,
    ) -> Vec<String> {
        Vec::new()
    }
}

pub fn require_delegation_enabled(
    read: &dyn ConfigurationRead,
    project: &ProjectId,
    selection: &HostedAgentSelection,
) -> Result<(), Failure> {
    use crate::settings::catalog::{ANTIGRAVITY_DELEGATION_KEY, CLAUDE_CODE_DELEGATION_KEY};
    let key = match selection {
        HostedAgentSelection::Antigravity { .. } => ANTIGRAVITY_DELEGATION_KEY,
        HostedAgentSelection::ClaudeCode { .. } => CLAUDE_CODE_DELEGATION_KEY,
    };
    if crate::services::settings::hosted_delegation(read, project, key)? {
        Ok(())
    } else {
        Err(Refusal::new(
            DomainErrorCode::UnsupportedCapability,
            "hosted_delegation_disabled",
            Some(project.0.clone()),
        )
        .into())
    }
}

pub fn require_offer(
    catalog: Option<&dyn HostedAgentCatalog>,
    project: &ProjectId,
    purpose: HostedAgentPurpose,
    selection: &HostedAgentSelection,
) -> Result<(), Failure> {
    if selection.allows_purpose(purpose)
        && catalog.is_some_and(|catalog| catalog.offers(project, purpose).contains(selection))
    {
        Ok(())
    } else {
        Err(Refusal::new(
            DomainErrorCode::UnsupportedCapability,
            "hosted_agent",
            Some(selection.model().clone()),
        )
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::{HostedAgentPurpose, HostedAgentSelection, chat_slash_command};

    #[test]
    fn claude_chat_requires_an_exact_checkout_while_legacy_selection_stays_readable() {
        let legacy: HostedAgentSelection =
            serde_json::from_str(r#"{"kind":"ClaudeCode","model":"haiku"}"#).unwrap();
        let partial: HostedAgentSelection =
            serde_json::from_str(r#"{"kind":"ClaudeCode","model":"haiku","worktree":"checkout"}"#)
                .unwrap();
        let scoped: HostedAgentSelection = serde_json::from_str(
            r#"{"kind":"ClaudeCode","model":"haiku","worktree":"checkout","worktreeRevision":"4"}"#,
        )
        .unwrap();
        assert_eq!(legacy.model().as_str(), "haiku");
        assert!(!legacy.allows_purpose(HostedAgentPurpose::Chat));
        assert!(legacy.allows_purpose(HostedAgentPurpose::Delegation));
        assert!(!partial.allows_purpose(HostedAgentPurpose::Chat));
        assert!(!partial.allows_purpose(HostedAgentPurpose::Delegation));
        assert!(scoped.allows_purpose(HostedAgentPurpose::Chat));
        assert!(!scoped.allows_purpose(HostedAgentPurpose::Delegation));
        let (worktree, revision) = scoped.chat_checkout().unwrap();
        assert_eq!(worktree.as_str(), "checkout");
        assert_eq!(revision.get(), 4);
    }

    #[test]
    fn hosted_slash_commands_exclude_settings_background_actions_and_chains() {
        assert_eq!(
            chat_slash_command("/plan inspect the tests"),
            Ok(Some("plan"))
        );
        assert_eq!(chat_slash_command(" /compact"), Ok(Some("compact")));
        assert_eq!(
            chat_slash_command("/grill-me clarify the goal"),
            Ok(Some("grill-me"))
        );
        assert_eq!(chat_slash_command("Explain /schedule as text"), Ok(None));
        assert_eq!(chat_slash_command("/src/lib.rs"), Ok(None));
        for command in [
            "/schedule later",
            "/config",
            "/browser",
            "/teamwork",
            "/plan /schedule now",
        ] {
            assert!(chat_slash_command(command).is_err(), "{command}");
        }
    }
}
