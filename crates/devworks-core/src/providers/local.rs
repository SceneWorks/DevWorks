//! Host-only, credential-free boundary for a qualified embedded text model.

use super::{PreparedTool, context::GenerationParameters, effort::NativeEffort};
use crate::{
    ports::storage::{Cancellation, StorageError},
    protocol::Id,
};
use serde_json::{Map, Value};

#[derive(Clone, Debug)]
pub struct Profile {
    pub snapshot: String,
    pub context_tokens: u32,
    pub efforts: Vec<String>,
    pub images: bool,
    pub tools: bool,
    pub thinking: bool,
    pub structured_output: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug)]
pub enum Content {
    Text(String),
    Image { media_type: String, bytes: Vec<u8> },
}

#[derive(Debug)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Content>,
    pub tools: Vec<ToolCall>,
    pub thinking: Option<String>,
}

#[derive(Debug)]
pub struct Request {
    pub messages: Vec<Message>,
    pub tools: Vec<PreparedTool>,
    pub parameters: GenerationParameters,
    pub effort: Option<NativeEffort>,
    pub max_new_tokens: u32,
    pub schema: Option<Value>,
    pub deadline_ms: u32,
}

#[derive(Debug)]
pub struct ToolCall {
    pub name: String,
    pub arguments: Map<String, Value>,
}

pub enum Delta {
    Text(String),
    Reasoning(String),
    Usage(Usage),
}

#[derive(Clone, Copy, Default)]
pub struct Usage {
    pub prompt_tokens: Option<u32>,
    pub generated_tokens: Option<u32>,
    pub prefix_hit_tokens: Option<u64>,
}

pub enum Finish {
    Stop,
    Length,
    Cancelled,
    Filtered,
}

pub struct Output {
    pub finish: Finish,
    pub tools: Vec<ToolCall>,
    pub reasoning: Option<String>,
    pub usage: Usage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterLoadTarget {
    pub peft_dir: std::path::PathBuf,
    pub expected_adapter_digest: String,
    pub expected_base_model: String,
    pub expected_base_config_sha256: String,
}

#[derive(Clone, Debug)]
pub struct Fault {
    pub code: &'static str,
    pub detail: String,
}

/// Only the host composition can supply a runtime. A loaded model is built and used on
/// the accelerator owner thread; the interface deliberately does not require it to be Send.
pub trait Runtime: Send + Sync {
    fn profile(&self, model_id: &Id) -> Result<Profile, StorageError>;
    /// Process-local key for the actual native device. Scripted runtimes may be independent.
    fn device_key(&self) -> Option<&'static str> {
        None
    }
    /// Lightweight read of the enabled, ready snapshot publication. No model bytes are read.
    fn publication(&self, snapshot: &str) -> Result<u64, Fault>;
    fn load(&self, snapshot: &str, cancellation: &Cancellation) -> Result<LoadedSnapshot, Fault>;
    /// Load a base snapshot together with an exact verified PEFT LoRA adapter without mutating
    /// base weights on disk or across resident slots (DW-478).
    fn load_adapted(
        &self,
        _snapshot: &str,
        _adapter: &AdapterLoadTarget,
        _cancellation: &Cancellation,
    ) -> Result<LoadedSnapshot, Fault> {
        Err(Fault {
            code: "LocalAdapterUnsupported",
            detail: "This local runtime does not support loading qualified adapters.".into(),
        })
    }
}

pub struct LoadedSnapshot {
    pub publication: u64,
    pub model: Box<dyn Loaded>,
}

pub trait Loaded {
    fn generate(
        &self,
        request: &Request,
        cancellation: &Cancellation,
        event: &mut dyn FnMut(Delta),
    ) -> Result<Output, Fault>;

    fn synchronize(&self) -> Result<(), Fault>;
}
