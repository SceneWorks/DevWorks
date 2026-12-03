use super::RuntimeFault;
use devworks_core::protocol::Id;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The native session/assignment owner supplies this interface. Before consuming a
/// decision it checks the exact callback, answer, person, current project/worktree
/// and activation against the durable human decision. Wire data cannot implement it.
pub trait SessionAuthority: Send + Sync {
    /// Revocation returns None. The witness changes on project, worktree, session,
    /// activation, or authority changes; the running process is then stopped.
    fn current_generation(&self) -> Option<String>;
    /// Stable binding to the human chat/assignment, project, worktree, and verified
    /// personal account/auth generation. None allows a fresh session only.
    fn resume_binding(&self) -> Option<String>;
    /// Match an exact binding recovered from the owner's retained-session ledger.
    /// Untrusted deserialized fields alone cannot claim another conversation.
    fn owns_retained(&self, _session: &RetainedSession) -> bool {
        false
    }
    /// The trusted owner verified that the native cache in this launch belongs
    /// to the active personal account. A model list alone cannot prove this.
    fn has_verified_personal_cache(&self, _generation: &str) -> bool {
        false
    }
    /// The owner rechecks paid entitlement using provider evidence for this
    /// account and active session. Opening a session or listing models is not
    /// evidence of paid funding. The runtime handles the account's credit policy.
    fn subscription_access(&self, _generation: &str, _session_id: &str) -> SubscriptionAccess {
        SubscriptionAccess::Unverified
    }
    /// Consume a human-initiated sign-in action scoped to this generation.
    fn consume_personal_sign_in(&self, _receipt: &Id, _generation: &str) -> bool {
        false
    }
    /// Called at prompt dispatch, after capability and funding checks. The
    /// native owner checks the current durable invocation and worktree fence.
    fn authorize_prompt(&self, generation: &str) -> bool {
        self.current_generation().as_deref() == Some(generation)
    }
    fn consume_human_decision(
        &self,
        receipt: &Id,
        request: &DecisionRequest,
        answer: &HumanAnswer,
    ) -> bool;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Authentication {
    #[default]
    Cached,
    /// Selected by the human sign-in action. Never entered automatically on -32000.
    PersonalBrowser { receipt: Id },
}

/// ACP v1 advertises available login methods but does not identify the one
/// used by an existing cache. This is identity evidence, not quota or cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PersonalAccess {
    #[default]
    UnreportedCache,
    VerifiedPersonalCache,
    ExplicitPersonalSignIn,
    /// The official runtime reported a known paid Google One plan for this
    /// process and session. This is not a stable account identifier.
    ProviderReportedPaidPlan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersonalPlan {
    GoogleAiPro,
    GoogleAiUltra,
}

impl PersonalPlan {
    fn from_session(result: &Value) -> Option<Self> {
        let tier = &result["_meta"]["antigravity"]["tier"];
        match (tier["id"].as_str(), tier["name"].as_str()) {
            (Some("g1-pro-tier"), Some("Google AI Pro")) => Some(Self::GoogleAiPro),
            (Some("g1-ultra-tier"), Some("Google AI Ultra")) => Some(Self::GoogleAiUltra),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubscriptionAccess {
    VerifiedPaidPlan,
    QuotaLimited,
    Unverified,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RetainedSession {
    session_id: String,
    runtime_version: String,
    worktree: String,
    binding: String,
}

#[derive(Clone, Debug, Default)]
pub enum SessionTarget {
    #[default]
    New,
    Load(RetainedSession),
    Resume(RetainedSession),
}

#[derive(Clone, Debug, Default)]
pub struct SessionOpen {
    pub authentication: Authentication,
    pub target: SessionTarget,
}

#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub id: String,
    pub runtime_version: String,
    pub personal_access: PersonalAccess,
    pub personal_plan: Option<PersonalPlan>,
    pub capabilities: Value,
    pub config_options: Vec<Value>,
    pub modes: Option<Value>,
    pub models: Option<Value>,
    pub hosted_commands: Option<Vec<String>>,
    has_model_selector: bool,
}
impl SessionInfo {
    pub(super) fn new(
        id: String,
        runtime_version: String,
        capabilities: Value,
        result: &Value,
    ) -> Result<Self, RuntimeFault> {
        if ["modes", "models"]
            .iter()
            .filter_map(|key| result.get(*key))
            .any(|v| !v.is_null() && !v.is_object())
        {
            return Err(RuntimeFault::InvalidFrame);
        }
        let options = match result.get("configOptions") {
            None | Some(Value::Null) => Vec::new(),
            Some(v) => v.as_array().cloned().ok_or(RuntimeFault::InvalidFrame)?,
        };
        Ok(Self {
            id,
            runtime_version,
            personal_access: PersonalAccess::UnreportedCache,
            personal_plan: PersonalPlan::from_session(result),
            capabilities,
            has_model_selector: options.iter().any(is_model_selector),
            config_options: options,
            modes: result.get("modes").filter(|v| !v.is_null()).cloned(),
            models: result.get("models").filter(|v| !v.is_null()).cloned(),
            hosted_commands: None,
        })
    }

    pub(super) fn retained(&self, worktree: &str, binding: String) -> RetainedSession {
        RetainedSession {
            session_id: self.id.clone(),
            runtime_version: self.runtime_version.clone(),
            worktree: worktree.into(),
            binding,
        }
    }

    pub(super) fn apply_update(&mut self, update: &Value) -> Result<(), RuntimeFault> {
        match update["sessionUpdate"].as_str() {
            Some("config_option_update") => {
                self.update_config_options(
                    update["configOptions"]
                        .as_array()
                        .cloned()
                        .ok_or(RuntimeFault::InvalidFrame)?,
                );
            }
            Some("available_commands_update") => {
                use devworks_core::services::sessions::hosted::ANTIGRAVITY_CHAT_COMMANDS;
                let commands = update["availableCommands"]
                    .as_array()
                    .ok_or(RuntimeFault::InvalidFrame)?;
                let mut hosted = Vec::new();
                for name in commands
                    .iter()
                    .filter_map(|command| command["name"].as_str())
                {
                    if ANTIGRAVITY_CHAT_COMMANDS.contains(&name)
                        && !hosted.iter().any(|known| known == name)
                    {
                        hosted.push(name.to_owned());
                    }
                }
                self.hosted_commands = Some(hosted);
            }
            Some("current_mode_update") => {
                let mode = update["currentModeId"]
                    .as_str()
                    .filter(|s| identifier(s))
                    .ok_or(RuntimeFault::InvalidFrame)?;
                if !hosted_mode(mode) {
                    return Err(RuntimeFault::UnsupportedConfinement);
                }
                if let Some(modes) = self.modes.as_mut() {
                    modes["currentModeId"] = Value::String(mode.into());
                }
            }
            Some(_) => {}
            None => return Err(RuntimeFault::InvalidFrame),
        }
        Ok(())
    }

    pub(super) fn reports_sandbox_availability(&self) -> bool {
        // Antigravity removes Auto from the CLI modes when the terminal
        // sandbox is unavailable. It is inspected here, never selected.
        self.modes.as_ref().is_some_and(|modes| {
            modes["availableModes"]
                .as_array()
                .is_some_and(|available| available.iter().any(|mode| mode["id"] == "auto"))
        })
    }

    pub(super) fn hosted_mode_is_safe(&self) -> bool {
        self.modes
            .as_ref()
            .is_none_or(|modes| modes["currentModeId"].as_str().is_some_and(hosted_mode))
    }

    pub(super) fn allows_option(&self, key: &str, value: &Value) -> bool {
        // ACP config can expose execution mode as an option. The desktop is
        // permitted to change the model and thinking level, not tool policy.
        if !matches!(key, "model" | "thought_level") {
            return false;
        }
        let mut found = self.config_options.iter().filter(|o| o["id"] == key);
        let Some(option) = found.next() else {
            return false;
        };
        if found.next().is_some() {
            return false;
        }
        match option["type"].as_str() {
            Some("boolean") => value.is_boolean(),
            Some("select") => {
                value.is_string()
                    && option["options"].as_array().is_some_and(|choices| {
                        choices.iter().any(|c| {
                            c.get("value") == Some(value)
                                || c["options"].as_array().is_some_and(|group| {
                                    group.iter().any(|v| v.get("value") == Some(value))
                                })
                        })
                    })
            }
            _ => false,
        }
    }

    pub(super) fn reports_models(&self) -> bool {
        if !self.has_model_selector {
            return self
                .models
                .as_ref()
                .and_then(|models| models["availableModels"].as_array())
                .is_some_and(|models| {
                    models
                        .iter()
                        .any(|model| model["modelId"].as_str().is_some_and(identifier))
                });
        }
        self.config_options.iter().any(|option| {
            is_model_selector(option)
                && option["type"] == "select"
                && option["options"].as_array().is_some_and(|choices| {
                    let valid = |choice: &Value| choice["value"].as_str().is_some_and(identifier);
                    choices.iter().any(|choice| {
                        valid(choice)
                            || choice["options"]
                                .as_array()
                                .is_some_and(|group| group.iter().any(valid))
                    })
                })
        })
    }

    pub(super) fn update_config_options(&mut self, options: Vec<Value>) {
        self.has_model_selector |= options.iter().any(is_model_selector);
        self.config_options = options;
    }
}

pub(super) fn hosted_mode(mode: &str) -> bool {
    matches!(mode, "default" | "plan")
}

fn is_model_selector(option: &Value) -> bool {
    option["id"] == "model" || option["category"] == "model"
}

impl RetainedSession {
    pub fn id(&self) -> &str {
        &self.session_id
    }
    pub(super) fn checked_id(
        &self,
        version: &str,
        worktree: &str,
        binding: Option<&str>,
    ) -> Result<&str, RuntimeFault> {
        if self.runtime_version != version
            || self.worktree != worktree
            || binding != Some(&self.binding)
            || !identifier(&self.session_id)
        {
            return Err(RuntimeFault::StaleScope);
        }
        Ok(&self.session_id)
    }
}

pub(super) fn identifier(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control)
}

#[derive(Clone, Debug)]
pub struct DecisionRequest {
    pub ticket: String,
    pub generation: String,
    pub session_id: String,
    pub turn_id: String,
    pub method: String,
    pub params: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub enum HumanAnswer {
    Permission { option_id: String },
    Form { values: Value },
    Decline,
}

/// Updates carry the complete ACP update (content, diffs, tools, commands,
/// usage, etc.). Consumers render it as untrusted provider data.
#[derive(Clone, Debug)]
pub enum SessionEvent {
    Update(Value),
    Decision(DecisionRequest),
    DecisionCancelled(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnStop {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
}

impl TurnStop {
    pub(super) fn parse(v: &Value) -> Result<Self, RuntimeFault> {
        match v["stopReason"].as_str() {
            Some("end_turn") => Ok(Self::EndTurn),
            Some("max_tokens") => Ok(Self::MaxTokens),
            Some("max_turn_requests") => Ok(Self::MaxTurnRequests),
            Some("refusal") => Ok(Self::Refusal),
            Some("cancelled") => Ok(Self::Cancelled),
            _ => Err(RuntimeFault::TurnUnresolved),
        }
    }
}
