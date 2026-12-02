//! Project-scoped hosted agent selection. Offers come from the desktop host's qualified
//! connector and must include the model and this use of it in the selected project.
use crate::ports::storage::ConfigurationRead;
use crate::protocol::records::HostedAgentSelection;
use crate::protocol::{DomainErrorCode, ProjectId};
use crate::services::kernel::{Failure, Refusal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostedAgentPurpose {
    Chat,
    Delegation,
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
    match selection {
        HostedAgentSelection::ClaudeCode { .. }
            if crate::services::settings::claude_code_delegation(read, project)? =>
        {
            Ok(())
        }
        HostedAgentSelection::ClaudeCode { .. } => Err(Refusal::new(
            DomainErrorCode::UnsupportedCapability,
            "hosted_delegation_disabled",
            Some(project.0.clone()),
        )
        .into()),
    }
}

pub fn require_offer(
    catalog: Option<&dyn HostedAgentCatalog>,
    project: &ProjectId,
    purpose: HostedAgentPurpose,
    selection: &HostedAgentSelection,
) -> Result<(), Failure> {
    let HostedAgentSelection::ClaudeCode { model } = selection;
    if catalog.is_some_and(|catalog| {
        catalog.offers(project, purpose).into_iter().any(|offer| {
        matches!(offer, HostedAgentSelection::ClaudeCode { model: offered } if &offered == model)
    })
    }) {
        Ok(())
    } else {
        Err(Refusal::new(
            DomainErrorCode::UnsupportedCapability,
            "hosted_agent",
            Some(model.clone()),
        )
        .into())
    }
}
