//! Dispatch qualified desktop hosted agents without retrying through a different provider.
use devworks_core::context::InvocationContext;
use devworks_core::ports::storage::{StorageError, StoredHostedNativeSession};
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::{Id, ProjectId};
use devworks_core::services::sessions::hosted::{
    HostedAgentCatalog, HostedAgentPurpose, HostedChatAttachmentCapabilities,
};
use devworks_engine::hosted_agent::{
    HostedAgentConnector, HostedSteering, HostedTurn, HostedTurnEnd, HostedTurnFuture,
};
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider {
    Antigravity,
    ClaudeCode,
}

impl Provider {
    fn selection(selection: &HostedAgentSelection) -> Self {
        match selection {
            HostedAgentSelection::Antigravity { .. } => Self::Antigravity,
            HostedAgentSelection::ClaudeCode { .. } => Self::ClaudeCode,
        }
    }

    fn retained(session: &StoredHostedNativeSession) -> Option<Self> {
        match session.binding["provider"].as_str() {
            Some("antigravity") => Some(Self::Antigravity),
            Some("claude-code") => Some(Self::ClaudeCode),
            _ => None,
        }
    }

    fn accepts(self, retained: Option<&StoredHostedNativeSession>) -> bool {
        retained.is_none_or(|session| Self::retained(session) == Some(self))
    }
}

#[derive(Debug)]
pub(crate) struct HostedAgents {
    antigravity: Arc<dyn HostedAgentConnector>,
    claude_code: Arc<dyn HostedAgentConnector>,
}

impl HostedAgents {
    pub(crate) fn new(
        antigravity: Arc<dyn HostedAgentConnector>,
        claude_code: Arc<dyn HostedAgentConnector>,
    ) -> Self {
        Self {
            antigravity,
            claude_code,
        }
    }

    fn connector(&self, provider: Provider) -> &dyn HostedAgentConnector {
        match provider {
            Provider::Antigravity => &*self.antigravity,
            Provider::ClaudeCode => &*self.claude_code,
        }
    }
}

impl HostedAgentCatalog for HostedAgents {
    fn offers(
        &self,
        project: &ProjectId,
        purpose: HostedAgentPurpose,
    ) -> Vec<HostedAgentSelection> {
        [Provider::Antigravity, Provider::ClaudeCode]
            .into_iter()
            .flat_map(|provider| {
                self.connector(provider)
                    .offers(project, purpose)
                    .into_iter()
                    .filter(move |offer| {
                        Provider::selection(offer) == provider && offer.allows_purpose(purpose)
                    })
            })
            .collect()
    }

    fn can_continue(
        &self,
        project: &ProjectId,
        session: &Id,
        retained: &StoredHostedNativeSession,
    ) -> bool {
        Provider::retained(retained).is_some_and(|provider| {
            self.connector(provider)
                .can_continue(project, session, retained)
        })
    }

    fn chat_attachment_capabilities(
        &self,
        project: &ProjectId,
        selection: &HostedAgentSelection,
        session: &Id,
        retained: Option<&StoredHostedNativeSession>,
    ) -> HostedChatAttachmentCapabilities {
        let provider = Provider::selection(selection);
        if !provider.accepts(retained) {
            return HostedChatAttachmentCapabilities::default();
        }
        self.connector(provider)
            .chat_attachment_capabilities(project, selection, session, retained)
    }

    fn chat_commands(&self, project: &ProjectId, selection: &HostedAgentSelection) -> Vec<String> {
        self.connector(Provider::selection(selection))
            .chat_commands(project, selection)
    }
}

impl HostedAgentConnector for HostedAgents {
    fn can_steer_chat(&self, project: &ProjectId, session: &Id, turn: &Id) -> bool {
        // The engine only admits steering for an Antigravity chat. Its exact live owner
        // still checks the project, session, turn and caller before accepting the text.
        self.antigravity.can_steer_chat(project, session, turn)
    }

    fn steer_chat(
        &self,
        project: &ProjectId,
        session: &Id,
        turn: &Id,
        message: HostedSteering,
    ) -> Result<(), StorageError> {
        self.antigravity.steer_chat(project, session, turn, message)
    }

    fn close_idle_chat(&self, session: &Id) {
        self.antigravity.close_idle_chat(session);
        self.claude_code.close_idle_chat(session);
    }

    fn close_idle_chats(&self) {
        self.antigravity.close_idle_chats();
        self.claude_code.close_idle_chats();
    }

    fn run(
        &self,
        context: InvocationContext,
        turn: HostedTurn,
        stop: watch::Receiver<bool>,
    ) -> HostedTurnFuture {
        let provider = Provider::selection(&turn.selection);
        if !provider.accepts(turn.retained_native_session.as_ref()) {
            return Box::pin(async {
                HostedTurnEnd::Refused(
                    "The retained hosted session has a different provider.".into(),
                )
            });
        }
        self.connector(provider).run(context, turn, stop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_core::protocol::Revision;
    use serde_json::json;

    #[derive(Debug)]
    struct Catalog {
        offers: Vec<HostedAgentSelection>,
        command: &'static str,
    }

    impl HostedAgentCatalog for Catalog {
        fn offers(&self, _: &ProjectId, _: HostedAgentPurpose) -> Vec<HostedAgentSelection> {
            self.offers.clone()
        }

        fn can_continue(
            &self,
            _: &ProjectId,
            _: &Id,
            retained: &StoredHostedNativeSession,
        ) -> bool {
            retained.session_id == self.command
        }

        fn chat_attachment_capabilities(
            &self,
            _: &ProjectId,
            _: &HostedAgentSelection,
            _: &Id,
            _: Option<&StoredHostedNativeSession>,
        ) -> HostedChatAttachmentCapabilities {
            HostedChatAttachmentCapabilities {
                image: true,
                embedded_context: false,
            }
        }

        fn chat_commands(&self, _: &ProjectId, _: &HostedAgentSelection) -> Vec<String> {
            vec![self.command.into()]
        }
    }

    impl HostedAgentConnector for Catalog {
        fn run(
            &self,
            _: InvocationContext,
            _: HostedTurn,
            _: watch::Receiver<bool>,
        ) -> HostedTurnFuture {
            panic!("The fixture only supports catalog calls")
        }
    }

    fn id(value: &str) -> Id {
        Id::new(value).unwrap()
    }

    #[test]
    fn catalog_keeps_provider_offers_checkouts_and_retained_sessions_separate() {
        let antigravity_chat = HostedAgentSelection::Antigravity {
            model: id("gemini-model"),
            thinking: Some(id("high")),
            worktree: Some(id("checkout")),
            worktree_revision: Some(Revision::new(4).unwrap()),
        };
        let antigravity_child = HostedAgentSelection::Antigravity {
            model: id("gemini-model"),
            thinking: Some(id("high")),
            worktree: None,
            worktree_revision: None,
        };
        let claude_chat = HostedAgentSelection::ClaudeCode {
            model: id("claude-model"),
            worktree: Some(id("checkout")),
            worktree_revision: Some(Revision::new(4).unwrap()),
        };
        let claude_child = HostedAgentSelection::ClaudeCode {
            model: id("claude-model"),
            worktree: None,
            worktree_revision: None,
        };
        let agents = HostedAgents::new(
            Arc::new(Catalog {
                offers: vec![
                    antigravity_chat.clone(),
                    antigravity_child.clone(),
                    claude_chat.clone(),
                ],
                command: "antigravity-command",
            }),
            Arc::new(Catalog {
                offers: vec![
                    claude_chat.clone(),
                    claude_child.clone(),
                    antigravity_chat.clone(),
                ],
                command: "claude-command",
            }),
        );
        let project = ProjectId(id("project"));
        let session = id("session");
        assert_eq!(
            agents.offers(&project, HostedAgentPurpose::Chat),
            [antigravity_chat.clone(), claude_chat.clone()]
        );
        assert_eq!(
            agents.offers(&project, HostedAgentPurpose::Delegation),
            [antigravity_child, claude_child]
        );
        assert_eq!(
            agents.chat_commands(&project, &antigravity_chat),
            ["antigravity-command"]
        );
        assert_eq!(
            agents.chat_commands(&project, &claude_chat),
            ["claude-command"]
        );
        let antigravity = StoredHostedNativeSession {
            session_id: "antigravity-command".into(),
            binding: json!({"provider":"antigravity"}),
        };
        let mut claude_binding = StoredHostedNativeSession {
            session_id: "claude-command".into(),
            binding: json!({"provider":"claude-code"}),
        };
        assert!(agents.can_continue(&project, &session, &antigravity));
        assert!(agents.can_continue(&project, &session, &claude_binding));
        assert!(
            agents
                .chat_attachment_capabilities(
                    &project,
                    &antigravity_chat,
                    &session,
                    Some(&antigravity)
                )
                .image
        );
        assert_eq!(
            agents.chat_attachment_capabilities(
                &project,
                &claude_chat,
                &session,
                Some(&antigravity)
            ),
            HostedChatAttachmentCapabilities::default()
        );
        claude_binding.binding = json!({"provider":"unknown"});
        assert!(!agents.can_continue(&project, &session, &claude_binding));
    }
}
