//! The host-owned SDK MCP server shares Claude's private control channel. It never launches
//! a tool in the Claude process or treats a provider request as approval.
use super::ClaudeError;
use super::protocol::{ClaudePermission, handle, required_text};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub(super) const SERVER: &str = "devworks";
const MAX_REQUESTS: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaudeSdkTool {
    ReadFile,
    WriteFile,
}

impl ClaudeSdkTool {
    pub fn name(self) -> &'static str {
        match self {
            Self::ReadFile => "read_file",
            Self::WriteFile => "write_file",
        }
    }

    fn definition(self) -> Value {
        let path = json!({"type":"string","description":"Path relative to the current worktree"});
        let (description, properties, required) = match self {
            Self::ReadFile => (
                "Read a UTF-8 file in the DevWorks worktree.",
                json!({"path": path}),
                json!(["path"]),
            ),
            Self::WriteFile => (
                "Write UTF-8 contents to a file in the DevWorks worktree.",
                json!({"path":path,"content":{"type":"string"}}),
                json!(["path", "content"]),
            ),
        };
        json!({
            "name":self.name(),"description":description,
            "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false},
        })
    }

    pub(super) fn wire_name(self) -> String {
        format!("mcp__{SERVER}__{}", self.name())
    }
}

pub(super) struct SdkTools {
    tools: Vec<ClaudeSdkTool>,
    seen: HashSet<String>,
    seen_rpc: HashSet<String>,
    calls: HashMap<u64, (String, Value)>,
    initialized: bool,
    listed: bool,
    inventory_verified: bool,
}

pub(super) enum Message {
    Reply(Value),
    Call(ClaudePermission),
}

impl SdkTools {
    pub fn new(tools: Vec<ClaudeSdkTool>) -> Self {
        Self {
            tools,
            seen: HashSet::new(),
            seen_rpc: HashSet::new(),
            calls: HashMap::new(),
            initialized: false,
            listed: false,
            inventory_verified: false,
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.tools.is_empty()
    }

    pub fn verify_inventory(&mut self, response: &Value) -> Result<bool, ClaudeError> {
        let servers = response["mcpServers"]
            .as_array()
            .ok_or(ClaudeError::Protocol)?;
        if servers.is_empty() {
            return Ok(false);
        }
        let [server] = servers.as_slice() else {
            return Err(ClaudeError::Protocol);
        };
        if server["name"] != SERVER {
            return Err(ClaudeError::Protocol);
        }
        match server["status"].as_str() {
            Some("pending") => return Ok(false),
            Some("connected") => {}
            _ => return Err(ClaudeError::Protocol),
        }
        if server["source"] != "sdk" {
            return Err(ClaudeError::Protocol);
        }
        let actual = server["tools"].as_array().ok_or(ClaudeError::Protocol)?;
        if !self.listed
            || actual.len() != self.tools.len()
            || self
                .tools
                .iter()
                .any(|tool| !actual.iter().any(|entry| entry["name"] == tool.name()))
        {
            return Err(ClaudeError::Protocol);
        }
        self.inventory_verified = true;
        Ok(true)
    }

    pub fn accepts_effective_tools(&self, frame: &Value) -> bool {
        frame["mcp_servers"].as_array().is_some_and(|servers| {
            matches!(servers.as_slice(), [server] if server["name"] == SERVER && server["status"] == "connected")
        }) && frame["tools"].as_array().is_some_and(|tools| {
            self.tools.iter().all(|tool| tools.iter().any(|entry| entry == &tool.wire_name()))
                && tools.iter().all(|entry| {
                    entry == "EndConversation"
                        || self.tools.iter().any(|tool| entry == &tool.wire_name())
                })
        })
    }

    pub fn has_call(&self, id: u64) -> bool {
        self.calls.contains_key(&id)
    }

    pub fn message(&mut self, frame: &Value, active: bool) -> Result<Message, ClaudeError> {
        let request = &frame["request"];
        let envelope = required_text(frame, "request_id")?;
        let rpc = &request["message"];
        if request["server_name"] != SERVER
            || rpc["jsonrpc"] != "2.0"
            || envelope.len() > 256
            || self.seen.len() >= MAX_REQUESTS
            || !self.seen.insert(envelope.to_owned())
        {
            return Err(ClaudeError::Protocol);
        }
        let id = rpc.get("id");
        if id.is_some_and(|id| {
            (!id.is_i64() && id.as_str().is_none_or(|id| id.is_empty() || id.len() > 256))
                || !self.seen_rpc.insert(id.to_string())
        }) {
            return Err(ClaudeError::Protocol);
        }
        let result = match (required_text(rpc, "method")?, id) {
            ("initialize", Some(_)) if !self.initialized => {
                let version = required_text(&rpc["params"], "protocolVersion")?;
                if !matches!(
                    version,
                    "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25"
                ) {
                    return Err(ClaudeError::Protocol);
                }
                self.initialized = true;
                json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":SERVER,"version":"1"}})
            }
            ("notifications/initialized", None) if self.initialized => json!({}),
            ("tools/list", Some(_)) if self.initialized => {
                self.listed = true;
                json!({"tools": self.tools.iter().map(|tool| tool.definition()).collect::<Vec<_>>()})
            }
            ("ping", Some(_)) if self.initialized => json!({}),
            ("tools/call", Some(id))
                if active && self.inventory_verified && self.calls.len() < 32 =>
            {
                let name = required_text(&rpc["params"], "name")?;
                let tool = self
                    .tools
                    .iter()
                    .find(|tool| tool.name() == name)
                    .ok_or(ClaudeError::Protocol)?;
                let input = &rpc["params"]["arguments"];
                if !input.is_object() {
                    return Err(ClaudeError::Protocol);
                }
                let slot = handle()?;
                self.calls.insert(slot, (envelope.to_owned(), id.clone()));
                return Ok(Message::Call(ClaudePermission {
                    id: slot,
                    tool_use_id: envelope.to_owned(),
                    tool: tool.name().to_owned(),
                    input: input.clone(),
                }));
            }
            _ => return Err(ClaudeError::Protocol),
        };
        Ok(Message::Reply(reply(envelope, id, result)))
    }

    pub fn finish(&mut self, id: u64, text: String, is_error: bool) -> Result<Value, ClaudeError> {
        let (envelope, call) = self.calls.remove(&id).ok_or(ClaudeError::StalePermission)?;
        Ok(reply(
            &envelope,
            Some(&call),
            json!({
                "content":[{"type":"text","text":text}],"isError":is_error,
            }),
        ))
    }

    pub fn cancel(&mut self, envelope: &str) -> Option<u64> {
        let id = self
            .calls
            .iter()
            .find_map(|(id, (pending, _))| (pending == envelope).then_some(*id))?;
        self.calls.remove(&id);
        Some(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(envelope: &str, id: u32, method: &str, params: Value) -> Value {
        json!({
            "type":"control_request","request_id":envelope,
            "request":{"subtype":"mcp_message","server_name":SERVER,
                "message":{"jsonrpc":"2.0","id":id,"method":method,"params":params}}
        })
    }

    #[test]
    fn effects_require_the_connected_inventory_and_a_current_turn() {
        let mut sdk = SdkTools::new(vec![ClaudeSdkTool::WriteFile]);
        let init = request(
            "init",
            0,
            "initialize",
            json!({"protocolVersion":"2025-06-18"}),
        );
        let Message::Reply(init) = sdk.message(&init, false).unwrap() else {
            panic!("expected an MCP initialize reply");
        };
        assert_eq!(init["response"]["response"]["mcp_response"]["id"], 0);
        let Message::Reply(list) = sdk
            .message(&request("list", 1, "tools/list", json!({})), false)
            .unwrap()
        else {
            panic!("expected the host's MCP inventory");
        };
        assert_eq!(
            list["response"]["response"]["mcp_response"]["result"]["tools"][0]["name"],
            "write_file"
        );
        let call = |envelope, id| {
            request(
                envelope,
                id,
                "tools/call",
                json!({"name":"write_file","arguments":{"path":"test.txt","content":"payload"}}),
            )
        };
        assert!(matches!(
            sdk.message(&call("before-inventory", 2), true),
            Err(ClaudeError::Protocol)
        ));
        assert!(sdk.verify_inventory(&json!({"mcpServers":[{"name":SERVER,"status":"connected","source":"sdk","tools":[{"name":"write_file"}]}]})).unwrap());
        assert!(matches!(
            sdk.message(&call("inactive", 3), false),
            Err(ClaudeError::Protocol)
        ));
        let Message::Call(effect) = sdk.message(&call("once", 4), true).unwrap() else {
            panic!("expected a host-approved effect request");
        };
        assert_eq!(effect.input["content"], "payload");
        assert!(matches!(
            sdk.message(&call("fresh-envelope", 4), true),
            Err(ClaudeError::Protocol)
        ));
        let reply = sdk.finish(effect.id, "done".into(), false).unwrap();
        assert_eq!(reply["response"]["request_id"], "once");
        assert_eq!(reply["response"]["response"]["mcp_response"]["id"], 4);
        assert_eq!(
            sdk.finish(effect.id, String::new(), false),
            Err(ClaudeError::StalePermission)
        );
        assert!(!sdk.accepts_effective_tools(
            &json!({"tools":[ClaudeSdkTool::WriteFile.wire_name(),"Read"],
            "mcp_servers":[{"name":SERVER,"status":"connected"}]})
        ));
    }
}

fn reply(envelope: &str, id: Option<&Value>, result: Value) -> Value {
    let mut rpc = json!({"jsonrpc":"2.0","result":result});
    if let Some(id) = id {
        rpc["id"] = id.clone();
    }
    json!({"type":"control_response","response":{"subtype":"success","request_id":envelope,"response":{"mcp_response":rpc}}})
}
