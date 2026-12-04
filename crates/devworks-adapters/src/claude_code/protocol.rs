use super::{ClaudeError, ClaudeSessionOptions};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

/// The CLI's cumulative conversation cost is an estimate, including earlier resumed turns.
/// Missing counters and absent rate-limit evidence are distinct from a provider report of zero.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeUsage {
    pub input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub estimated_conversation_cost_usd: Option<f64>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeResult {
    pub text: String,
    pub is_error: bool,
    pub usage: ClaudeUsage,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudePermission {
    /// Process-local handle. A new request never reuses an earlier process/turn's handle.
    pub id: u64,
    pub tool_use_id: String,
    pub tool: String,
    pub input: Value,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeRateLimit {
    pub status: Option<String>,
    pub overage_status: Option<String>,
    pub is_using_overage: Option<bool>,
}
#[derive(Clone, Debug, PartialEq)]
pub enum ClaudeEvent {
    TextDelta(String),
    Permission(ClaudePermission),
    SdkTool(ClaudePermission),
    PermissionCancelled(u64),
    InterruptAcknowledged,
    RateLimit(ClaudeRateLimit),
    Result(ClaudeResult),
}

pub(super) fn account_plan(frame: &Value) -> Result<&'static str, ClaudeError> {
    if frame["type"] != "control_response"
        || frame["response"]["request_id"] != "init"
        || frame["response"]["subtype"] != "success"
    {
        return Err(ClaudeError::Protocol);
    }
    let account = &frame["response"]["response"]["account"];
    if account["apiProvider"] == "firstParty"
        && account["apiKeySource"].is_null()
        && account["tokenSource"] == "none"
        && account["subscriptionType"].is_null()
    {
        return Err(ClaudeError::SignInRequired);
    }
    if account["apiProvider"] != "firstParty"
        || !account["apiKeySource"].is_null()
        || !account["tokenSource"].is_null()
    {
        return Err(ClaudeError::UnverifiedFunding);
    }
    match account["subscriptionType"].as_str() {
        Some("Claude Pro") => Ok("Claude Pro"),
        Some("Claude Max") => Ok("Claude Max"),
        Some("Claude Ultra") => Ok("Claude Ultra"),
        Some("Claude Team") => Ok("Claude Team"),
        Some("Claude Enterprise") => Ok("Claude Enterprise"),
        _ => Err(ClaudeError::UnverifiedFunding),
    }
}

pub(super) fn included_usage(frame: &Value, id: &str, plan: &str) -> Result<(), ClaudeError> {
    let envelope = &frame["response"];
    let usage = &envelope["response"];
    let limits = &usage["rate_limits"];
    let expected_plan = match plan {
        "Claude Pro" => "pro",
        "Claude Max" | "Claude Ultra" => "max",
        "Claude Team" => "team",
        "Claude Enterprise" => "enterprise",
        _ => return Err(ClaudeError::UnverifiedFunding),
    };
    if frame["type"] != "control_response"
        || envelope["request_id"] != id
        || envelope["subtype"] != "success"
        || usage["subscription_type"] != expected_plan
        || usage["rate_limits_available"] != true
        // SDK 0.3.336 only includes model_scoped on fresh usage fetches.
        || !limits["model_scoped"].is_array()
        || !limits["limits"].as_array().is_some_and(|meters| !meters.is_empty())
    {
        return Err(ClaudeError::UnverifiedFunding);
    }
    match limits["extra_usage"]["is_enabled"].as_bool() {
        Some(false) => Ok(()),
        Some(true) => Err(ClaudeError::UsageCreditsEnabled),
        None => Err(ClaudeError::UnverifiedFunding),
    }
}

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);
const MAX_CONTROLS_PER_SESSION: usize = 4096;
#[derive(Default)]
pub(super) struct Conversation {
    pub active_message: Option<String>,
    pending: HashMap<u64, (String, Value)>,
    seen: HashSet<String>,
    interrupt_id: Option<String>,
    cancelling_turn: bool,
    results: HashSet<String>,
}

pub(super) fn handle() -> Result<u64, ClaudeError> {
    NEXT_HANDLE
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .map_err(|_| ClaudeError::Protocol)
}
pub(super) fn required_text<'a>(object: &'a Value, key: &str) -> Result<&'a str, ClaudeError> {
    object[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(ClaudeError::Protocol)
}
fn rate_status(value: &Value) -> Option<String> {
    let status = value.as_str()?;
    matches!(status, "allowed" | "allowed_warning" | "rejected").then(|| status.to_owned())
}

impl Conversation {
    pub fn interrupt_pending(&self) -> bool {
        self.interrupt_id.is_some()
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.active_message = None;
        self.cancelling_turn = false;
    }

    fn permission(
        &mut self,
        frame: &Value,
        options: &ClaudeSessionOptions,
    ) -> Result<ClaudeEvent, ClaudeError> {
        let req = &frame["request"];
        let id = required_text(frame, "request_id")?;
        let tool = required_text(req, "tool_name")?;
        let tool_use_id = required_text(req, "tool_use_id")?;
        if self.active_message.is_none()
            || self.cancelling_turn
            || req["subtype"] != "can_use_tool"
            || !options.tools.iter().any(|t| t == tool)
            || !req["input"].is_object()
            || id.len() > 256
            || tool_use_id.len() > 256
            || self.pending.len() >= 32
            || self.seen.len() >= MAX_CONTROLS_PER_SESSION
            || !self.seen.insert(id.to_owned())
        {
            return Err(ClaudeError::Protocol);
        }
        let key = handle()?;
        self.pending
            .insert(key, (id.to_owned(), req["input"].clone()));
        Ok(ClaudeEvent::Permission(ClaudePermission {
            id: key,
            tool: tool.to_owned(),
            tool_use_id: tool_use_id.to_owned(),
            input: req["input"].clone(),
        }))
    }

    pub fn permission_reply(&mut self, key: u64, allow: bool) -> Result<Value, ClaudeError> {
        let (request_id, input) = self
            .pending
            .remove(&key)
            .ok_or(ClaudeError::StalePermission)?;
        let decision = if allow {
            json!({"behavior":"allow","updatedInput":input})
        } else {
            json!({"behavior":"deny","message":"DevWorks denied this request."})
        };
        Ok(
            json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":decision}}),
        )
    }

    pub fn interrupt(&mut self) -> Result<Value, ClaudeError> {
        if self.interrupt_id.is_some() || self.cancelling_turn {
            return Err(ClaudeError::Busy);
        }
        let id = format!("interrupt-{}", handle()?);
        self.cancelling_turn = self.active_message.is_some();
        self.interrupt_id = Some(id.clone());
        self.pending.clear();
        Ok(json!({"type":"control_request","request_id":id,"request":{"subtype":"interrupt"}}))
    }

    pub fn frame(
        &mut self,
        frame: Value,
        options: &ClaudeSessionOptions,
    ) -> Result<Option<ClaudeEvent>, ClaudeError> {
        if !frame["session_id"].is_null() && frame["session_id"] != options.session_id {
            return Err(ClaudeError::Protocol);
        }
        let event = match required_text(&frame, "type")? {
            "control_request" => self.permission(&frame, options)?,
            "control_cancel_request" => {
                let req = required_text(&frame, "request_id")?;
                let key = self
                    .pending
                    .iter()
                    .find_map(|(k, (p, _))| (p == req).then_some(*k));
                let Some(key) = key else {
                    return Ok(None);
                };
                self.pending.remove(&key);
                ClaudeEvent::PermissionCancelled(key)
            }
            "control_response" => {
                let response = &frame["response"];
                let id = required_text(response, "request_id")?;
                if self.interrupt_id.as_deref() != Some(id) || response["subtype"] != "success" {
                    return Err(ClaudeError::Protocol);
                }
                self.interrupt_id = None;
                ClaudeEvent::InterruptAcknowledged
            }
            "stream_event" if frame["parent_tool_use_id"].is_null() => {
                if self.active_message.is_none() {
                    return Err(ClaudeError::Protocol);
                }
                let event = &frame["event"];
                if event["type"] != "content_block_delta" || event["delta"]["type"] != "text_delta"
                {
                    return Ok(None);
                }
                ClaudeEvent::TextDelta(
                    event["delta"]["text"]
                        .as_str()
                        .ok_or(ClaudeError::Protocol)?
                        .to_owned(),
                )
            }
            "rate_limit_event" => {
                let info = &frame["rate_limit_info"];
                let overage = info["isUsingOverage"].as_bool();
                let other_overage = info["overageInUse"].as_bool();
                ClaudeEvent::RateLimit(ClaudeRateLimit {
                    status: rate_status(&info["status"]),
                    overage_status: rate_status(&info["overageStatus"]),
                    is_using_overage: if overage == Some(true) || other_overage == Some(true) {
                        Some(true)
                    } else {
                        overage.or(other_overage)
                    },
                })
            }
            "result" => {
                let uuid = required_text(&frame, "uuid")?;
                if uuid.len() > 128 || self.results.len() >= MAX_CONTROLS_PER_SESSION {
                    return Err(ClaudeError::Protocol);
                }
                if self.results.contains(uuid) {
                    return Ok(None);
                }
                if self.active_message.is_none() || frame["session_id"] != options.session_id {
                    return Err(ClaudeError::Protocol);
                }
                let id = self
                    .active_message
                    .as_deref()
                    .ok_or(ClaudeError::Protocol)?;
                let matches_user = frame["user_message_uuid"] == id
                    || frame["user_message_uuids"]
                        .as_array()
                        .is_some_and(|ids| ids.iter().any(|v| v == id));
                if !matches_user {
                    return Err(ClaudeError::Protocol);
                }
                let error = frame["is_error"].as_bool().ok_or(ClaudeError::Protocol)?;
                let subtype = required_text(&frame, "subtype")?;
                if !error && subtype != "success" {
                    return Err(ClaudeError::Protocol);
                }
                let interrupted = self.cancelling_turn
                    || matches!(
                        frame["terminal_reason"].as_str(),
                        Some("aborted_tools" | "aborted_streaming")
                    );
                let text = match frame["result"].as_str() {
                    Some(s) => s.to_owned(),
                    None if error => String::new(),
                    None => return Err(ClaudeError::Protocol),
                };
                let usage = &frame["usage"];
                self.results.insert(uuid.to_owned());
                self.clear();
                ClaudeEvent::Result(ClaudeResult {
                    text,
                    is_error: error || interrupted,
                    usage: ClaudeUsage {
                        input_tokens: usage["input_tokens"].as_u64(),
                        output_tokens: usage["output_tokens"].as_u64(),
                        cache_creation_input_tokens: usage["cache_creation_input_tokens"].as_u64(),
                        cache_read_input_tokens: usage["cache_read_input_tokens"].as_u64(),
                        estimated_conversation_cost_usd: frame["total_cost_usd"]
                            .as_f64()
                            .filter(|cost| *cost >= 0.0),
                    },
                })
            }
            "system" if frame["subtype"] == "api_retry" => return Err(ClaudeError::Interrupted),
            "system" if frame["subtype"] == "init" => {
                let tools = frame["tools"].as_array().ok_or(ClaudeError::Protocol)?;
                let servers = frame["mcp_servers"]
                    .as_array()
                    .ok_or(ClaudeError::Protocol)?;
                if !servers.is_empty()
                    || tools
                        .iter()
                        .any(|tool| !options.tools.iter().any(|t| tool == t))
                {
                    return Err(ClaudeError::Protocol);
                }
                return Ok(None);
            }
            // Complete assistant messages repeat the streamed text. Tool progress and nested
            // subagent deltas are not a second result or text from the top-level conversation.
            _ => return Ok(None),
        };
        Ok(Some(event))
    }
}
