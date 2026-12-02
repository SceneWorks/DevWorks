//! Project-scoped hosted agent selection. Offers come from the desktop host's qualified
//! connector and must include the model and this use of it in the selected project.
use crate::ports::storage::ConfigurationRead;
use crate::protocol::records::HostedAgentSelection;
use crate::protocol::{DomainErrorCode, Id, ProjectId};
use crate::services::kernel::{Failure, Refusal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostedAgentPurpose {
    Chat,
    Delegation,
}

impl HostedAgentSelection {
    pub fn model(&self) -> &Id {
        match self {
            Self::Antigravity { model, .. } | Self::ClaudeCode { model } => model,
        }
    }

    pub fn thinking(&self) -> Option<&Id> {
        match self {
            Self::Antigravity { thinking, .. } => thinking.as_ref(),
            Self::ClaudeCode { .. } => None,
        }
    }

    pub fn provider_label(&self) -> &'static str {
        match self {
            Self::Antigravity { .. } => "Antigravity",
            Self::ClaudeCode { .. } => "Claude Code",
        }
    }
}

pub trait HostedAgentCatalog: Send + Sync {
    /// Current eligible models under this project's opt-in and the effective account policy.
    /// This is a local snapshot; the connector rechecks its live launch gates before sending.
    fn offers(&self, project: &ProjectId, purpose: HostedAgentPurpose)
    -> Vec<HostedAgentSelection>;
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
    if catalog.is_some_and(|catalog| {
        catalog.offers(project, purpose).into_iter().any(|offer| {
            std::mem::discriminant(&offer) == std::mem::discriminant(selection)
                && offer.model() == selection.model()
                && offer.thinking() == selection.thinking()
        })
    }) {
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
