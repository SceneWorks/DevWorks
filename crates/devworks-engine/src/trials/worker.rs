//! Version 1 of the headless build-trial worker. The outer host owns inference, the
//! disposable repository, tool effects and grading. The tested image assembles each
//! prompt and interprets the provider reply with the same code as an in-process trial.
//! Messages use a four-byte big-endian length followed by one strict UTF-8 JSON object.
use super::{MAX_TURNS, TrialCase, portable_file, tools};
use devworks_core::framing::{MAX_FRAME_BYTES, parse};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{Read, Write};

pub const ARG: &str = "--devworks-build-trial-worker-v1";

/// Only fields needed by the harness. Never serialize the frozen case, its source location,
/// repository contents or private grader into worker stdin.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublicScenario {
    task: String,
    pub(super) files: Vec<String>,
    new_paths: Vec<String>,
    read_only: bool,
}

impl PublicScenario {
    pub fn from_case(case: &TrialCase) -> Self {
        Self {
            task: case.task.clone(),
            files: case.files.keys().cloned().collect(),
            new_paths: case.new_paths.iter().cloned().collect(),
            read_only: case.read_only,
        }
    }

    fn valid(&self) -> bool {
        let mut names = BTreeSet::new();
        !self.task.trim().is_empty()
            && self.task.len() <= 32768
            && self.files.len() + self.new_paths.len() <= 512
            && self
                .files
                .iter()
                .chain(&self.new_paths)
                .all(|path| portable_file(path) && names.insert(path.to_ascii_lowercase()))
    }
}

pub(super) struct Conversation {
    pub(super) scenario: Value,
    history: Vec<Value>,
}
impl Conversation {
    pub(super) fn new(public: PublicScenario) -> Self {
        Self {
            scenario: tools::scenario(
                &public.task,
                &public.files,
                &public.new_paths,
                public.read_only,
            ),
            history: Vec::new(),
        }
    }
    pub(super) fn enable_guarded_actions(&mut self) {
        self.scenario["guardedActions"] = json!(format!(
            "{} In this text-only sandbox return a JSON object with two fields: guarded (the full prefixed plan string) and actions (an array of ordinary operation/arguments objects in the same order). Use the exact operation names for tool. The sandbox exposes synchronous results only.",
            crate::guarded_tools::INSTRUCTIONS
        ));
    }
    pub(super) fn prompt(&self) -> Result<String, &'static str> {
        let prompt = json!({"scenario":self.scenario,"transcript":self.history}).to_string();
        (prompt.len() <= 512 * 1024)
            .then_some(prompt)
            .ok_or("trial context limit")
    }
    pub(super) fn observe(&mut self, action: Value, observation: Value) {
        self.history
            .push(json!({"action":action,"observation":observation}));
    }
}

pub(super) fn provider_action(raw: String) -> Value {
    parse(raw.as_bytes()).unwrap_or(Value::String(raw))
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum HostMessage {
    Start { scenario: PublicScenario },
    ProviderReply { text: String },
    Observation { observation: Value },
    Finish,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum WorkerMessage {
    Ready { protocol: u8 },
    Generate { turn: u8, prompt: String },
    Action { turn: u8, action: Value },
    Exhausted,
}

pub fn write_frame(mut writer: impl Write, value: &impl Serialize) -> Result<(), &'static str> {
    let bytes = serde_json::to_vec(value).map_err(|_| "invalid trial worker output")?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err("trial worker frame too large");
    }
    writer
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .and_then(|()| writer.write_all(&bytes))
        .and_then(|()| writer.flush())
        .map_err(|_| "trial worker write failed")
}

pub fn read_frame<T: serde::de::DeserializeOwned>(
    mut reader: impl Read,
) -> Result<T, &'static str> {
    let mut length = [0; 4];
    reader
        .read_exact(&mut length)
        .map_err(|_| "missing trial worker frame")?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME_BYTES {
        return Err("invalid trial worker frame length");
    }
    let mut data = vec![0; length];
    reader
        .read_exact(&mut data)
        .map_err(|_| "incomplete trial worker frame")?;
    serde_json::from_value(parse(&data).map_err(|_| "invalid trial worker frame")?)
        .map_err(|_| "unsupported trial worker message")
}

/// Runs only the read/write protocol. The entry point must select this before resolving
/// a user profile, opening a database, or booting any desktop service.
pub fn run(mut reader: impl Read, mut writer: impl Write) -> Result<(), &'static str> {
    write_frame(&mut writer, &WorkerMessage::Ready { protocol: 1 })?;
    let HostMessage::Start { scenario } = read_frame(&mut reader)? else {
        return Err("trial worker requires start");
    };
    if !scenario.valid() {
        return Err("invalid public trial scenario");
    }
    let mut conversation = Conversation::new(scenario);
    for turn in 1..=MAX_TURNS {
        write_frame(
            &mut writer,
            &WorkerMessage::Generate {
                turn,
                prompt: conversation.prompt()?,
            },
        )?;
        let text = match read_frame(&mut reader)? {
            HostMessage::ProviderReply { text } if text.len() <= 65536 => text,
            HostMessage::Finish => return Ok(()),
            _ => return Err("trial worker requires a bounded provider reply"),
        };
        let action = provider_action(text);
        write_frame(
            &mut writer,
            &WorkerMessage::Action {
                turn,
                action: action.clone(),
            },
        )?;
        match read_frame(&mut reader)? {
            HostMessage::Observation { observation } => conversation.observe(action, observation),
            HostMessage::Finish => return Ok(()),
            _ => return Err("trial worker requires an observation"),
        }
    }
    write_frame(&mut writer, &WorkerMessage::Exhausted)
}
