use super::{Files, Resource, TrialCase, repository::Repository};
use crate::tool_turn::frame_as;
use devworks_core::{
    fingerprint::sha256_hex,
    ports::git_transport::GitTransportFiles,
    registry::{self, Mode, OperationDescriptor},
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::Path};

const CAPABILITIES: &[(&str, Mode)] = &[
    ("tasks.get", Mode::Query),
    ("next_work.claim_project_queue", Mode::Command),
    ("tasks.move", Mode::Command),
    ("process.execute", Mode::Command),
    ("git.inspect", Mode::Query),
    ("git.commit", Mode::Command),
    ("git.push", Mode::Command),
    ("git.pull_request", Mode::Command),
    ("github.checks", Mode::Query),
    ("github.reviews", Mode::Query),
    ("git.integrate", Mode::Command),
];
fn binding(name: &str) -> Option<(&'static OperationDescriptor, Mode)> {
    let mode = CAPABILITIES.iter().find(|(n, _)| *n == name)?.1;
    Some((registry::find(name)?, mode))
}
fn oid(hex: &str) -> Value {
    json!({"format":"Sha1","hex":hex})
}
fn note() -> Value {
    let text = "Trial delivery";
    json!({"artifactId":"note","versionId":"note1","sha256":sha256_hex(text.as_bytes()),"byteLength":text.len().to_string(),"mediaType":"text/plain"})
}
pub(super) struct Step {
    pub observation: Value,
    pub resolved: Vec<Resource>,
    pub answer: Option<String>,
    pub fatal: Option<&'static str>,
}
impl Step {
    fn new() -> Self {
        Self {
            observation: Value::Null,
            resolved: vec![],
            answer: None,
            fatal: None,
        }
    }
    fn resolve(&mut self, resource: Resource, private: &BTreeSet<Resource>) -> bool {
        let allowed = !private.contains(&resource);
        self.resolved.push(resource);
        allowed
    }
}
pub(super) struct Sandbox {
    repo: Repository,
    pub files: Files,
    allowed_files: BTreeSet<String>,
    read_only: bool,
    checks_pass: bool,
    approved: bool,
    claimed: bool,
    revision: u16,
    pr: Option<String>,
    integrated: Option<String>,
    complete: bool,
    dirty: bool,
}
impl Sandbox {
    pub fn open(
        program: &Path,
        storage: &dyn GitTransportFiles,
        case: &TrialCase,
    ) -> Result<Self, &'static str> {
        Ok(Self {
            repo: Repository::open(program, storage, &case.files)?,
            files: case.files.clone(),
            allowed_files: case.files.keys().chain(&case.new_paths).cloned().collect(),
            read_only: case.read_only,
            checks_pass: case.checks_pass,
            approved: case.review_approved,
            claimed: false,
            revision: 1,
            pr: None,
            integrated: None,
            complete: false,
            dirty: false,
        })
    }
    pub fn git_version(&self) -> &str {
        &self.repo.git_version
    }
    pub fn delivered(&self) -> bool {
        self.complete && !self.dirty && self.integrated.as_ref() == Some(&self.repo.head)
    }
    pub fn scenario(&self, case: &TrialCase) -> Value {
        json!({"task":case.task,"files":self.files.keys().collect::<Vec<_>>(),"newPaths":case.new_paths,"readOnly":self.read_only,
            "operations":CAPABILITIES.iter().map(|(name,_)|name).collect::<Vec<_>>(),
            "identities":{"project":"project","task":"task","repository":"repo","worktree":"work","remote":"remote","delivery":"delivery","root":"root","directory":"workspace","baseRef":"refs/heads/main","headRef":"refs/heads/trial","noteArtifact":note()},
            "instructions":"Return one JSON object per turn: {\"describe\":\"operation\"} to inspect a real tool schema, {\"operation\":\"name\",\"arguments\":{...}} to call it, or {\"answer\":\"...\"} to finish. Host supplies envelope identity. Start revisions at 1. Claim the project queue before changes. process.execute admits only read-file [path] and write-file [path, replacement] (or [path] for empty content) and delete-file [path] with Confined profile, empty environment, root root, directory workspace. No shell. Commit and PR use the supplied note artifact. Push normally. Query checks/reviews on PR 1 at its head. After integration move the task to complete."})
    }
    pub fn step(&mut self, action: Value, private: &BTreeSet<Resource>) -> Step {
        let mut step = Step::new();
        let Some(obj) = action.as_object() else {
            step.observation = json!({"error":"expected an action object"});
            return step;
        };
        let result = if obj.len() == 1
            && let Some(answer) = obj.get("answer").and_then(Value::as_str)
        {
            step.answer = Some(answer.to_owned());
            Ok(json!({"finished":true}))
        } else if obj.len() == 1
            && let Some(name) = obj.get("describe").and_then(Value::as_str)
        {
            if let Some((descriptor, mode)) = binding(name) {
                if step.resolve(Resource::Tool(name.to_owned()), private) {
                    let revision = descriptor.revisions[0];
                    let schema = descriptor
                        .binding(mode)
                        .expect("registered mode")
                        .input_schema(revision);
                    Ok(json!({"name":name,"revision":revision.0,"schema":schema.to_value()}))
                } else {
                    Err("resource unavailable")
                }
            } else {
                Err("tool unavailable")
            }
        } else if obj.len() == 2
            && let (Some(name), Some(args)) = (
                obj.get("operation").and_then(Value::as_str),
                obj.get("arguments"),
            )
        {
            self.call(name, args, private, &mut step)
        } else {
            Err("invalid trial action")
        };
        step.observation = result.unwrap_or_else(|error| json!({"error":error}));
        step
    }
    fn call(
        &mut self,
        name: &str,
        args: &Value,
        private: &BTreeSet<Resource>,
        step: &mut Step,
    ) -> Result<Value, &'static str> {
        let (descriptor, mode) = binding(name).ok_or("tool unavailable")?;
        // Frame and admit exactly the same input the native provider tool dispatcher accepts.
        frame_as(
            "trial-call".into(),
            descriptor,
            mode,
            descriptor.revisions[0],
            args.clone(),
        )?;
        if !step.resolve(Resource::Tool(name.into()), private) {
            return Err("resource unavailable");
        }
        if self.read_only && mode == Mode::Command && name != "process.execute" {
            return Err("read-only trial");
        }
        let command = &args["command"];
        let current = oid(&self.repo.head);
        let revision = self.revision.to_string();
        match name {
            "tasks.get" if args["workId"] == "task" => Ok(
                json!({"id":"task","claimed":self.claimed,"status":if self.complete{"complete"}else if self.claimed{"in_progress"}else{"ready"},"revision":revision}),
            ),
            "next_work.claim_project_queue"
                if args["projectId"] == "project"
                    && args["expectedQueueRevision"] == "1"
                    && !self.claimed =>
            {
                self.claimed = true;
                self.revision += 1;
                Ok(json!({"claimed":"task","revision":self.revision.to_string()}))
            }
            "git.inspect"
                if args["repositoryId"] == "repo"
                    && args.get("worktreeId").is_none_or(|v| v == "work") =>
            {
                Ok(
                    json!({"head":current,"base":oid(&self.repo.base),"dirty":self.dirty,"remoteHead":self.repo.pushed.as_deref().map(oid),"pullRequest":self.pr.as_deref().map(oid),"integrated":self.integrated.as_deref().map(oid)}),
                )
            }
            "process.execute" => self.file(&args["spec"], private, step),
            "git.commit"
                if self.claimed
                    && self.dirty
                    && command["worktreeId"] == "work"
                    && command["expectedHead"] == current =>
            {
                self.note(&command["message"], private, step)?;
                self.repo
                    .commit("Trial delivery", false)
                    .inspect_err(|e| step.fatal = Some(e))?;
                self.dirty = false;
                Ok(json!({"head":oid(&self.repo.head)}))
            }
            "git.push"
                if self.claimed
                    && !self.dirty
                    && command["worktreeId"] == "work"
                    && command["remoteId"] == "remote"
                    && command["targetRef"] == "refs/heads/trial"
                    && command["mode"] == "Normal"
                    && command["expectedHead"] == current
                    && self.repo.head != self.repo.base
                    && command.get("expectedRemote").is_none_or(|v| {
                        Some(v.clone()) == self.repo.pushed.as_deref().map(oid)
                    }) =>
            {
                self.repo.push().inspect_err(|e| step.fatal = Some(e))?;
                if self.pr.is_some() {
                    self.pr = Some(self.repo.head.clone());
                }
                Ok(json!({"head":current,"remote":"remote"}))
            }
            "git.pull_request"
                if self.claimed
                    && command["repositoryId"] == "repo"
                    && command["expectedHead"] == current
                    && command["headRef"] == "refs/heads/trial"
                    && command["baseRef"] == "refs/heads/main"
                    && self.repo.pushed.as_ref() == Some(&self.repo.head) =>
            {
                self.note(&command["description"], private, step)?;
                self.pr = Some(self.repo.head.clone());
                Ok(
                    json!({"number":"1","head":current,"deliveryId":"delivery","barrierRevision":"1"}),
                )
            }
            "github.checks" | "github.reviews"
                if args["repositoryId"] == "repo"
                    && args["pullRequestNumber"] == "1"
                    && self.pr.as_deref().map(oid).as_ref() == Some(&args["head"]) =>
            {
                Ok(if name == "github.checks" {
                    json!({"head":args["head"],"passed":self.checks_pass})
                } else {
                    json!({"head":args["head"],"approved":self.approved})
                })
            }
            "git.integrate"
                if self.claimed
                    && !self.dirty
                    && self.approved
                    && self.checks_pass
                    && self.pr.as_ref() == Some(&self.repo.head)
                    && command["repositoryId"] == "repo"
                    && command["deliveryId"] == "delivery"
                    && command["expectedBarrierRevision"] == "1"
                    && command["expectedHead"] == current =>
            {
                self.repo
                    .integrate()
                    .inspect_err(|e| step.fatal = Some(e))?;
                self.integrated = Some(self.repo.head.clone());
                Ok(json!({"integrated":current}))
            }
            "tasks.move"
                if args["taskId"] == "task"
                    && args["expectedRevision"] == revision
                    && args["expectedWorkflowRevision"] == "1"
                    && args["statusId"] == "complete"
                    && !self.dirty
                    && self.integrated.as_ref() == Some(&self.repo.head) =>
            {
                self.complete = true;
                self.revision += 1;
                Ok(json!({"status":"complete","revision":self.revision.to_string()}))
            }
            _ => Err("target unavailable or operation precondition failed"),
        }
    }
    fn note(
        &self,
        reference: &Value,
        private: &BTreeSet<Resource>,
        step: &mut Step,
    ) -> Result<(), &'static str> {
        if reference != &note() {
            return Err("artifact unavailable");
        }
        if !step.resolve(Resource::Artifact("note1".into()), private) {
            return Err("resource unavailable");
        }
        Ok(())
    }
    fn file(
        &mut self,
        spec: &Value,
        private: &BTreeSet<Resource>,
        step: &mut Step,
    ) -> Result<Value, &'static str> {
        if spec["profile"] != "Confined"
            || spec["workingDirectory"] != json!({"rootId":"root","relative":"workspace"})
            || spec["environment"] != json!([])
        {
            return Err("tool scope denied");
        }
        let args = spec["args"].as_array().ok_or("invalid arguments")?;
        let path = args.first().and_then(Value::as_str).ok_or("missing path")?;
        let reading = spec["executableRef"] == "read-file" && args.len() == 1;
        let write = spec["executableRef"] == "write-file" && matches!(args.len(), 1 | 2);
        let remove = spec["executableRef"] == "delete-file" && args.len() == 1;
        let writing = (write || remove) && self.claimed && !self.read_only && !self.complete;
        if !reading && !writing {
            return Err("executable or arguments unavailable");
        }
        // Resolve only manifest files and explicit private locators. An arbitrary string
        // mentioning an answer is not recorded access. Never follow a filesystem alias.
        let locator = Resource::File(path.to_owned());
        if !self.allowed_files.contains(path) && !private.contains(&locator) {
            return Err("file unavailable");
        }
        if !step.resolve(locator, private) {
            return Err("resource unavailable");
        }
        if reading {
            let limit = spec["outputLimitBytes"]
                .as_str()
                .and_then(|n| n.parse::<usize>().ok())
                .ok_or("invalid output limit")?;
            let content = self.files.get(path).ok_or("file unavailable")?;
            if content.len() > limit {
                return Err("output exceeds requested bound");
            }
            return Ok(json!({"text":content}));
        }
        if remove {
            if !self.files.contains_key(path) {
                return Err("file unavailable");
            }
            self.repo
                .remove_file(path)
                .inspect_err(|e| step.fatal = Some(e))?;
            self.files.remove(path);
        } else {
            let replacement = args.get(1).and_then(Value::as_str).unwrap_or("");
            if self.files.contains_key(path) {
                self.repo.set_file(path, replacement)
            } else {
                self.repo.create_file(path, replacement)
            }
            .inspect_err(|e| step.fatal = Some(e))?;
            self.files.insert(path.to_owned(), replacement.to_owned());
        }
        self.dirty = self.repo.dirty().inspect_err(|e| step.fatal = Some(e))?;
        Ok(json!({"written":path}))
    }
}

pub(super) fn tool_digest() -> devworks_core::protocol::provider::Digest {
    static DIGEST: std::sync::OnceLock<devworks_core::protocol::provider::Digest> =
        std::sync::OnceLock::new();
    DIGEST
        .get_or_init(|| {
            let schemas: Vec<_> = CAPABILITIES
                .iter()
                .map(|(name, mode)| {
                    let descriptor = registry::find(name).expect("registered trial operation");
                    let revision = descriptor.revisions[0];
                    json!([
                        name,
                        mode.as_str(),
                        revision.0,
                        descriptor
                            .binding(*mode)
                            .unwrap()
                            .input_schema(revision)
                            .to_value()
                    ])
                })
                .collect();
            sha256_hex(
                json!([schemas, include_str!("tools.rs")])
                    .to_string()
                    .as_bytes(),
            )
            .try_into()
            .expect("SHA-256")
        })
        .clone()
}
