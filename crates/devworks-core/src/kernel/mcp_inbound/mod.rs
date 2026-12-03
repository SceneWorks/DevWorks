//! Trusted incoming MCP registration, credential and publication bindings.
pub(crate) mod access;
mod credentials;
mod publication;
mod targets;

pub use access::AccessFence;
pub use credentials::{AuthenticatedClient, Binding, CredentialError, Credentials};
pub(crate) use publication::selected_operation;
pub use publication::{PublishedRequest, PublishedTool, published_tools};

use crate::kernel::failure::rev;
use crate::ports::storage::{ConfigScope, ConfigurationRead, StorageError};
use crate::protocol::Id;
use crate::protocol::records::{ItemState, McpClientAccess, McpInboundSettings, McpInboundStatus};
use crate::protocol::support::{BoundedList, BoundedText};
use serde::{Deserialize, Serialize};

pub const OPERATIONS: [&str; 4] = [
    "mcp_server.status",
    "mcp_server.configure",
    "mcp_server.clients",
    "mcp_server.set_client_access",
];
pub(crate) const NAMESPACE: &str = "incoming_mcp";
pub(crate) const SCHEMA_VERSION: i64 = 1;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Client {
    pub(crate) access: McpClientAccess,
    pub(crate) authorized_epoch: Option<i64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Configuration {
    pub(crate) settings: McpInboundSettings,
    pub(crate) authorized_epoch: Option<i64>,
    pub(crate) clients: Vec<Client>,
}

impl Default for Configuration {
    fn default() -> Self {
        Self {
            settings: McpInboundSettings {
                revision: rev(1),
                enabled: false,
                bindings: BoundedList(Vec::new()),
                http_port: None,
            },
            authorized_epoch: None,
            clients: Vec::new(),
        }
    }
}

impl Configuration {
    pub(crate) fn client(&self, id: &Id) -> Option<&Client> {
        self.clients
            .iter()
            .find(|client| &client.access.client_id == id)
    }

    pub(crate) fn status(&self, epoch: i64) -> McpInboundStatus {
        let mut settings = self.settings.clone();
        let restore_requires_approval = settings.enabled && self.authorized_epoch != Some(epoch);
        if restore_requires_approval {
            settings.enabled = false;
        }
        let (state, diagnostic) = if restore_requires_approval {
            (
                ItemState::Disabled,
                Some("Allow incoming connections again after restore."),
            )
        } else if settings.enabled {
            (
                ItemState::Unavailable,
                Some("The incoming MCP listener is unavailable in this build."),
            )
        } else {
            (ItemState::Disabled, None)
        };
        McpInboundStatus {
            settings,
            state,
            endpoint: None,
            protocol_versions: BoundedList(Vec::new()),
            publication_revision: rev(1),
            diagnostic: diagnostic.map(|value| BoundedText(value.into())),
        }
    }
}

pub(crate) fn current(read: &dyn ConfigurationRead) -> Result<(i64, Configuration), StorageError> {
    let Some(revision) = read.current(&ConfigScope::Workspace, NAMESPACE)? else {
        return Ok((1, Configuration::default()));
    };
    if revision.schema_version != SCHEMA_VERSION {
        return Err(StorageError::IncompatibleSchema(NAMESPACE.into()));
    }
    let body = serde_json::from_value(revision.body)
        .map_err(|_| StorageError::InvalidRecord(NAMESPACE.into()))?;
    Ok((revision.revision, body))
}
