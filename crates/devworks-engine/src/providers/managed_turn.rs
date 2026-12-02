//! Bounded, portable result of a managed trial's native generation. Only the authenticated
//! private transcript writer may attach these frames and dispatch their tool calls.
use devworks_core::{
    ports::storage::StorageError,
    protocol::{
        Counter,
        provider::{QualifiedId, SchemaRef},
    },
    providers::{PreparedTool, decode::DecodedToolCall},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const MEDIA_TYPE: &str = "application/vnd.devworks.managed-turn+json";
pub const MAX_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ManagedFrame {
    Text {
        block_index: Counter,
        text: String,
    },
    ToolCall {
        native_call_id: String,
        ordinal: u64,
        capability_id: QualifiedId,
        input_schema: SchemaRef,
        arguments_raw: String,
        native_item: Value,
    },
    NativeContinuation {
        item: Value,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedTurn {
    pub frames: Vec<ManagedFrame>,
}
#[derive(Default)]
pub(super) struct ManagedFrames {
    content: BTreeMap<(u64, u64), Vec<ManagedFrame>>,
    bytes: usize,
    count: usize,
}
impl ManagedFrames {
    pub(super) fn add(
        &mut self,
        position: (u64, u64),
        frame: ManagedFrame,
    ) -> Result<(), StorageError> {
        let len = serde_json::to_vec(&frame)
            .map_err(|e| StorageError::InvalidRecord(e.to_string()))?
            .len();
        if self.count >= 65536 || self.bytes.saturating_add(len + 1) > MAX_BYTES - 32 {
            return Err(StorageError::InvalidRecord(
                "managed provider turn exceeds its bound".into(),
            ));
        }
        self.bytes += len + 1;
        self.count += 1;
        self.content.entry(position).or_default().push(frame);
        Ok(())
    }
    pub(super) fn call(
        &mut self,
        position: (u64, u64),
        tool: PreparedTool,
        call: DecodedToolCall,
    ) -> Result<(), StorageError> {
        self.add(
            position,
            ManagedFrame::ToolCall {
                native_call_id: call.native_call_id,
                ordinal: call.ordinal,
                capability_id: tool.capability_id,
                input_schema: tool.input_schema,
                arguments_raw: call.arguments_raw,
                native_item: call.native_item,
            },
        )
    }
    pub(super) fn finish(self) -> ManagedTurn {
        ManagedTurn {
            frames: self.content.into_values().flatten().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_calls_keep_the_selected_schema_and_provider_order_without_dispatch() {
        let reference: SchemaRef = serde_json::from_value(serde_json::json!({
            "schemaId":"managed/tool-input", "revision":"1", "sha256":"a".repeat(64)
        }))
        .unwrap();
        let tool = PreparedTool {
            wire_name: "code_source".into(),
            capability_id: serde_json::from_value(serde_json::json!("devworks/code.source"))
                .unwrap(),
            input_schema: reference,
            schema: serde_json::json!({"type":"object"}),
            description: None,
        };
        let args = r#"{"path":"lib.rs"}"#;
        let native = serde_json::json!({"id":"call-one","name":"code_source","arguments":args});
        let call = DecodedToolCall {
            native_call_id: "call-one".into(),
            native_item_id: None,
            ordinal: 2,
            content_position: Some(0),
            name: "code_source".into(),
            arguments_raw: args.into(),
            arguments: serde_json::from_str(args).unwrap(),
            native_item: native.clone(),
        };
        let mut frames = ManagedFrames::default();
        frames.call((2, 0), tool, call).unwrap();
        frames
            .add(
                (1, 0),
                ManagedFrame::Text {
                    block_index: Counter::new(0).unwrap(),
                    text: "Inspecting".into(),
                },
            )
            .unwrap();
        assert!(
            frames
                .add(
                    (3, 0),
                    ManagedFrame::NativeContinuation {
                        item: Value::String("x".repeat(MAX_BYTES))
                    }
                )
                .is_err()
        );
        let turn = frames.finish();
        assert!(
            matches!(&turn.frames[..],[ManagedFrame::Text{..}, ManagedFrame::ToolCall{native_call_id,input_schema,native_item,arguments_raw,..}] if native_call_id=="call-one" && input_schema.schema_id.as_str()=="managed/tool-input" && *native_item==native && arguments_raw==args)
        );
    }
}
