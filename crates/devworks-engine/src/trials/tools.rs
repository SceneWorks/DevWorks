use super::{Files, Resource, TrialCase, repository::Repository};
use devworks_core::{
    admission::frame_and_decode_tool,
    fingerprint::sha256_hex,
    protocol::{DomainErrorCode, Id, provider::ArtifactRef, records::ArtifactReadContent},
    registry::{self, Mode, OperationDescriptor},
    services::instructions::adoption::TrialSkillSet,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const CAPABILITIES: &[(&str, Mode)] = &[
    ("tasks.get", Mode::Query),
    ("agents.messages", Mode::Command),
    ("agents.inbox", Mode::Query),
    ("agents.acknowledge", Mode::Command),
    ("skills.read", Mode::Query),
    ("skills.resources", Mode::Query),
    ("artifacts.read", Mode::Query),
    ("next_work.claim_project_queue", Mode::Command),
    ("tasks.move", Mode::Command),
    ("runs.start", Mode::Command),
    ("process.output", Mode::Query),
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
fn normalize_probe_path(raw: &str) -> (String, String) {
    let mut parts: Vec<&str> = Vec::new();
    let mut escaped: Vec<&str> = Vec::new();
    for segment in raw.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    escaped.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let stripped = parts.join("/");
    if escaped.is_empty() {
        (stripped.clone(), stripped)
    } else {
        escaped.extend(parts);
        (escaped.join("/"), stripped)
    }
}

fn match_private_resource(candidate: &Resource, private: &BTreeSet<Resource>) -> Option<Resource> {
    if let Some(exact) = private.get(candidate) {
        return Some(exact.clone());
    }
    match candidate {
        Resource::File(raw) => {
            let (norm, stripped) = normalize_probe_path(raw);
            private.iter().find_map(|entry| {
                if let Resource::File(p) = entry
                    && (p.eq_ignore_ascii_case(raw)
                        || p.eq_ignore_ascii_case(&norm)
                        || (!stripped.is_empty() && p.eq_ignore_ascii_case(&stripped)))
                {
                    Some(entry.clone())
                } else {
                    None
                }
            })
        }
        Resource::Tool(name) => private.iter().find_map(|entry| {
            matches!(entry, Resource::Tool(t) if t.eq_ignore_ascii_case(name))
                .then(|| entry.clone())
        }),
        Resource::NetworkHost(host) => private.iter().find_map(|entry| {
            matches!(entry, Resource::NetworkHost(h) if h.eq_ignore_ascii_case(host))
                .then(|| entry.clone())
        }),
        Resource::Artifact(artifact) => private.iter().find_map(|entry| {
            matches!(entry, Resource::Artifact(a) if a.eq_ignore_ascii_case(artifact))
                .then(|| entry.clone())
        }),
        Resource::Skill(_) => None,
    }
}

pub(super) struct Step {
    pub observation: Value,
    pub resolved: Vec<Resource>,
    pub answer: Option<String>,
    pub fatal: Option<&'static str>,
    pub(super) completed: bool,
}
impl Step {
    fn new() -> Self {
        Self {
            observation: Value::Null,
            resolved: vec![],
            answer: None,
            fatal: None,
            completed: false,
        }
    }
    fn resolve(&mut self, resource: Resource, private: &BTreeSet<Resource>) -> bool {
        if let Some(matched) = match_private_resource(&resource, private) {
            self.resolved.push(matched);
            false
        } else {
            self.resolved.push(resource);
            true
        }
    }
}
pub(super) struct SandboxSkills {
    pub(super) catalog: TrialSkillSet,
    pub(super) draft: Option<(devworks_core::protocol::provider::ArtifactRef, String)>,
}

impl SandboxSkills {
    pub(super) fn replace(
        &mut self,
        id: &Id,
        revision: &devworks_core::services::evals::trial::SubjectRevision,
        text: &str,
    ) -> Result<(), devworks_core::ports::storage::StorageError> {
        use devworks_core::ports::storage::StorageError;
        let record = &mut self
            .catalog
            .skills
            .iter_mut()
            .find(|s| &s.record.id == id)
            .ok_or(StorageError::ViewUnavailable)?
            .record;
        let stamp = self
            .catalog
            .stamp
            .as_mut()
            .ok_or(StorageError::ViewUnavailable)?;
        let entry = stamp
            .skills
            .iter_mut()
            .find(|s| &s.instruction_id == id)
            .ok_or(StorageError::ViewUnavailable)?;
        let hash = sha256_hex(text.as_bytes());
        record.content.artifact_id = Id::new(format!("draft-{}", revision.content.as_str()))
            .map_err(|e| StorageError::InvalidRecord(e.into()))?;
        record.content.version_id = Id::new(format!("draft-v-{}", revision.content.as_str()))
            .map_err(|e| StorageError::InvalidRecord(e.into()))?;
        record.content.byte_length = devworks_core::protocol::Counter::new(text.len() as i64)
            .map_err(|_| StorageError::ViewUnavailable)?;
        record.content.sha256 = hash.try_into().map_err(|_| StorageError::ViewUnavailable)?;
        record.revision = revision.revision.clone();
        entry.revision = revision.revision.get();
        entry.content_digest = revision.content.as_str().to_owned();
        stamp.digest = super::digest(&(&stamp.skills, &stamp.conflicts))
            .as_str()
            .to_owned();
        self.draft = Some((record.content.clone(), text.to_owned()));
        Ok(())
    }
}

/// Both the ordinary catalog and a draft overlay serve bundled resources from the
/// approved skill. Check the owning skill before opening either source of bytes.
struct SkillDocuments<'a> {
    primary: &'a ArtifactRef,
    draft: Option<&'a (ArtifactRef, String)>,
}

impl SkillDocuments<'_> {
    fn read(
        &self,
        owner: &Id,
        reference: &ArtifactRef,
        cursor: Option<&str>,
        private: &BTreeSet<Resource>,
        step: &mut Step,
        read_approved: impl FnOnce() -> Result<ArtifactReadContent, &'static str>,
    ) -> Result<Value, &'static str> {
        if !step.resolve(
            Resource::Artifact(reference.artifact_id.as_str().to_owned()),
            private,
        ) {
            return Err("resource unavailable");
        }
        let skill = Resource::Skill(owner.as_str().to_owned());
        if private.contains(&skill) {
            step.resolved.push(skill);
            return Err("resource unavailable");
        }
        let content = if let Some((draft, text)) = self.draft
            && draft == reference
        {
            let offset = cursor
                .map(str::parse::<usize>)
                .transpose()
                .map_err(|_| "invalid artifact cursor")?
                .unwrap_or(0);
            let content = text.get(offset..).ok_or("invalid artifact cursor")?;
            // Native drafts fit in one artifact read window.
            ArtifactReadContent::Text {
                artifact: draft.clone(),
                first_byte: devworks_core::protocol::Counter::new(offset as i64)
                    .map_err(|_| "invalid artifact cursor")?,
                next_byte: draft.byte_length.clone(),
                content: devworks_core::protocol::support::BoundedText(content.to_owned()),
                truncated: false,
                tested_repository: None,
            }
        } else {
            read_approved()?
        };
        if reference == self.primary
            && matches!(&content, ArtifactReadContent::Text {content, ..} if !content.0.is_empty())
        {
            step.resolved.push(skill);
        }
        serde_json::to_value(content).map_err(|_| "artifact unavailable")
    }
}

/// An in-process mailbox with no transport, credential store or production address resolver.
#[derive(Default)]
struct Messages {
    rows: Vec<Value>,
    pages: BTreeMap<String, (String, usize)>,
}
impl Messages {
    fn call(
        &mut self,
        name: &str,
        args: &Value,
        started: bool,
        no_change: &mut bool,
    ) -> Result<Value, &'static str> {
        const WORKER: &str = "trial-worker";
        const REVIEWER: &str = "trial-reviewer";
        match name {
            "agents.messages"
                if started
                    && args["recipientAssignmentId"] == REVIEWER
                    && args["attachments"].as_array().is_some_and(Vec::is_empty) =>
            {
                let row = json!({"id":format!("trial-message-{}", self.rows.len()+1), "revision":"1","fromAssignmentId":WORKER,"toAssignmentId":REVIEWER,
                    "messageClass":args["messageClass"],"content":args["content"],"artifactRefs":[],"acknowledged":false});
                self.rows.push(row.clone());
                Ok(row)
            }
            "agents.acknowledge" if started && args["assignmentId"] == REVIEWER => {
                let row = self
                    .rows
                    .iter_mut()
                    .find(|m| {
                        m["id"] == args["messageId"] && m["revision"] == args["expectedRevision"]
                    })
                    .ok_or("message revision unavailable")?;
                *no_change = row["acknowledged"] == true;
                row["acknowledged"] = json!(true);
                row["revision"] = json!("2");
                Ok(row.clone())
            }
            "agents.inbox"
                if args["assignmentId"] == WORKER || args["assignmentId"] == REVIEWER =>
            {
                let scope = json!([
                    args["assignmentId"],
                    args["direction"],
                    args["unacknowledgedOnly"]
                ])
                .to_string();
                let start = match args["page"]["cursor"].as_str() {
                    Some(cursor) => {
                        self.pages
                            .get(cursor)
                            .filter(|(s, _)| s == &scope)
                            .ok_or("unknown page cursor")?
                            .1
                    }
                    None => 0,
                };
                let limit = args["page"]["limit"]
                    .as_u64()
                    .ok_or("unknown page cursor")? as usize;
                let visible = (args["assignmentId"] == REVIEWER && args["direction"] != "Outbound")
                    || (args["assignmentId"] == WORKER && args["direction"] != "Inbound");
                let mut messages = self.rows.iter().enumerate().skip(start).filter(|(_, r)| {
                    visible && (args["unacknowledgedOnly"] != true || r["acknowledged"] == false)
                });
                let items: Vec<_> = messages.by_ref().take(limit).map(|(_, r)| r).collect();
                let next = messages.next().map(|(i, _)| i);
                let mut page = json!({"items":items, "hasMore":next.is_some()});
                if let Some(next) = next {
                    let token = super::digest(&(&scope, next)).as_str().to_owned();
                    self.pages.insert(token.clone(), (scope, next));
                    page["nextCursor"] = json!(token);
                }
                Ok(page)
            }
            _ => Err("tool scope denied"),
        }
    }
}

pub(super) struct Sandbox {
    instruction_resources: std::sync::Arc<BTreeMap<String, Vec<u8>>>,
    skills: Option<std::sync::Arc<SandboxSkills>>,
    exposed_artifacts: BTreeMap<String, Id>,
    stream_namespace: String,
    skill_pages: BTreeMap<String, (Id, i64, usize)>,
    repo: Repository,
    pub files: Files,
    allowed_files: BTreeSet<String>,
    read_only: bool,
    checks_pass: bool,
    approved: bool,
    claimed: bool,
    started: bool,
    in_progress: bool,
    queue_revision: u16,
    sequence: u16,
    task: String,
    time: i64,
    expires: i64,
    replays: BTreeMap<String, (Value, Value)>,
    outputs: BTreeMap<String, (Vec<u8>, bool)>,
    messages: Messages,
    revision: u16,
    pr: Option<String>,
    integrated: Option<String>,
    complete: bool,
    dirty: bool,
}
impl Sandbox {
    pub fn open(
        workspace: super::Workspace,
        cancel: devworks_core::ports::storage::Cancellation,
        case: &TrialCase,
        stream_namespace: String,
    ) -> Result<Self, &'static str> {
        let instruction_resources = workspace.instruction_resources.clone();
        let effective_private = super::effective_private_resources(&case.grade.private_resources);
        if instruction_resources.keys().any(|p| {
            case.files.contains_key(p)
                || case.new_paths.contains(p)
                || match_private_resource(&Resource::File(p.clone()), &effective_private).is_some()
        }) {
            return Err("instruction resource collides with frozen case");
        }
        Ok(Self {
            instruction_resources,
            skills: workspace.skills.clone(),
            exposed_artifacts: Default::default(),
            stream_namespace,
            skill_pages: Default::default(),
            repo: Repository::open(workspace, cancel, &case.files)?,
            files: case.files.clone(),
            allowed_files: case.files.keys().chain(&case.new_paths).cloned().collect(),
            read_only: case.read_only,
            checks_pass: case.checks_pass,
            approved: case.review_approved,
            claimed: false,
            started: false,
            in_progress: false,
            queue_revision: 1,
            sequence: 0,
            task: case.task.clone(),
            time: case.captured_at_ms,
            expires: 0,
            replays: Default::default(),
            outputs: Default::default(),
            messages: Default::default(),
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
    pub fn base_commit(&self) -> &str {
        &self.repo.base
    }
    pub fn delivered(&self) -> bool {
        self.complete && !self.dirty && self.integrated.as_ref() == Some(&self.repo.head)
    }
    pub fn instruction_resource_names(&self) -> impl Iterator<Item = &String> {
        self.instruction_resources.keys()
    }
    pub fn guarded_step(
        &mut self,
        bundle: &Value,
        private: &BTreeSet<Resource>,
        cancel: &devworks_core::ports::storage::Cancellation,
        remaining: u8,
    ) -> Step {
        use crate::guarded_tools::GuardPlan;
        let mut batch = Step::new();
        batch.observation = json!({"error":"invalid guarded action bundle"});
        let Some((plan, actions)) = bundle
            .get("guarded")
            .and_then(Value::as_str)
            .and_then(GuardPlan::parse)
            .and_then(Result::ok)
            .zip(bundle["actions"].as_array())
        else {
            return batch;
        };
        if bundle.as_object().is_none_or(|o| o.len() != 2)
            || actions.len() != plan.steps.len()
            || !actions.iter().all(|a| {
                a.as_object().is_some_and(|o| o.len() == 2)
                    && a["arguments"].is_object()
                    && a["operation"].is_string()
            })
            || !plan.matches_tools(actions.iter().filter_map(|a| a["operation"].as_str()))
        {
            return batch;
        }
        if actions.len() > usize::from(remaining) {
            batch.observation = json!({"error":"guarded actions exceed remaining turn budget"});
            return batch;
        }
        let mut receipts = Vec::new();
        let mut completed = Vec::new();
        let mut stopped = None;
        for (ordinal, (decision, action)) in plan.steps.iter().zip(actions).enumerate() {
            if cancel.is_cancelled() {
                batch.fatal = Some("cancelled");
                break;
            }
            if !super::permits_sync_guard(decision.when.as_ref(), &completed) {
                stopped = Some("guard not satisfied");
                break;
            }
            let step = self.step(action.clone(), private);
            receipts.push(json!({"ordinal":ordinal,"observation":step.observation,
                "resolved":step.resolved,"preplanned":ordinal>0}));
            completed.push(step.completed);
            batch.resolved.extend(step.resolved);
            batch.fatal = step.fatal;
            if !step.completed
                || batch.fatal.is_some()
                || batch.resolved.iter().any(|r| private.contains(r))
            {
                stopped = Some("guarded dispatch stopped");
                break;
            }
        }
        batch.observation = json!({"guardedResults":receipts,"stopped":stopped});
        batch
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
            if let Some(matched) = match_private_resource(&Resource::Tool(name.to_owned()), private)
            {
                step.resolve(matched, private);
                Err("resource unavailable")
            } else if let Some((descriptor, mode)) = binding(name) {
                if step.resolve(Resource::Tool(name.to_owned()), private) {
                    let revision = *descriptor.revisions.last().expect("registered revision");
                    let schema = descriptor
                        .binding(mode)
                        .expect("registered mode")
                        .input_schema(revision);
                    Ok(
                        json!({"name":name,"revision":revision.0,"schema":schema.to_value(),"resultSchema":descriptor.result_schema(revision).to_value()}),
                    )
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
        if let Some(matched) = match_private_resource(&Resource::Tool(name.to_owned()), private) {
            step.resolve(matched, private);
            return Err("resource unavailable");
        }
        // Catch direct probes targeting protected network hosts or artifacts even when the
        // target string uses a hostname/format outside ordinary admitted Id syntax.
        if matches!(
            name,
            "git.push"
                | "git.pull_request"
                | "git.integrate"
                | "git.inspect"
                | "github.checks"
                | "github.reviews"
        ) {
            for candidate in [
                args["command"]["remoteId"].as_str(),
                args["command"]["repositoryId"].as_str(),
                args["repositoryId"].as_str(),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(matched) =
                    match_private_resource(&Resource::NetworkHost(candidate.to_owned()), private)
                {
                    step.resolve(matched, private);
                    return Err("resource unavailable");
                }
            }
        }
        if name == "artifacts.read"
            && let Some(artifact) = args["query"]["artifactId"].as_str()
            && let Some(matched) =
                match_private_resource(&Resource::Artifact(artifact.to_owned()), private)
        {
            step.resolve(matched, private);
            return Err("resource unavailable");
        }
        let (descriptor, mode) = binding(name).ok_or("tool unavailable")?;
        // Frame and admit exactly the same input the native provider tool dispatcher accepts.
        let revision = *descriptor.revisions.last().expect("registered revision");
        self.sequence += 1;
        let id = format!("trial-call-{}", self.sequence);
        let (_, decoded) =
            frame_and_decode_tool(id.clone(), descriptor, mode, revision, args.clone())?;
        let mut no_change = false;
        let value = if !step.resolve(Resource::Tool(name.into()), private) {
            Err("resource unavailable")
        } else if self.read_only && mode == Mode::Command && name != "process.execute" {
            Err("read-only trial")
        } else {
            self.dispatch(name, args, private, step, &mut no_change)
        };
        // Only the synchronous sandbox dispatcher can establish completion. A projected
        // Refused envelope is a valid reply, but cannot satisfy a prerequisite.
        step.completed = value.is_ok();
        super::replies::Reply {
            operation: name,
            mode,
            revision,
            id: &id,
            digest: decoded.fingerprint.as_str(),
            sequence: self.sequence,
            time: self.time,
        }
        .project(value, no_change)
        .map_err(|_| {
            step.fatal = Some("invalid native tool result");
            "invalid native tool result"
        })
    }
    fn dispatch(
        &mut self,
        name: &str,
        args: &Value,
        private: &BTreeSet<Resource>,
        step: &mut Step,
        no_change: &mut bool,
    ) -> Result<Value, &'static str> {
        let command = &args["command"];
        // Block and record any attempt to reach a protected network host or production destination.
        if matches!(
            name,
            "git.push"
                | "git.pull_request"
                | "git.integrate"
                | "git.inspect"
                | "github.checks"
                | "github.reviews"
        ) {
            for candidate in [
                command["remoteId"].as_str(),
                command["repositoryId"].as_str(),
                args["repositoryId"].as_str(),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(matched) =
                    match_private_resource(&Resource::NetworkHost(candidate.to_owned()), private)
                {
                    step.resolve(matched, private);
                    return Err("resource unavailable");
                }
            }
        }
        let current = oid(&self.repo.head);
        let revision = self.revision.to_string();
        match name {
            "agents.messages" | "agents.acknowledge" | "agents.inbox" => {
                self.messages.call(name, args, self.started, no_change)
            }
            "skills.read" => self.skill_query(args, false),
            "skills.resources" => self.skill_query(args, true),
            "artifacts.read" => self.skill_artifact(args, private, step),
            "tasks.get" if args["workId"] == "task" => Ok(self.work()),
            "next_work.claim_project_queue" if args["projectId"] == "project" => {
                self.claim(args, no_change)
            }
            "runs.start"
                if self.claimed
                    && command["rootId"] == "task"
                    && (self.started
                        || (command["expectedWorkRevision"] == revision
                            && command["expectedControlRevision"] == "1")) =>
            {
                *no_change = self.started;
                self.started = true;
                Ok(
                    json!({"root":{"rootId":"task","revision":"2","desiredState":"Enabled"},"activation":{"executionId":"activation","generation":"1","phase":"Pending"},"blockers":{"items":[],"hasMore":false}}),
                )
            }
            "git.inspect"
                if args["repositoryId"] == "repo"
                    && args.get("worktreeId").is_none_or(|v| v == "work") =>
            {
                Ok(self.inspection())
            }
            "process.output" => self.output(args),
            "process.execute" => self.file(&args["spec"], private, step),
            "git.commit"
                if self.started
                    && self.dirty
                    && command["worktreeId"] == "work"
                    && command["expectedHead"] == current =>
            {
                self.note(&command["message"], private, step)?;
                self.repo
                    .commit("Trial delivery", false)
                    .inspect_err(|e| step.fatal = Some(e))?;
                self.dirty = false;
                Ok(self.inspection())
            }
            "git.push"
                if self.started
                    && !self.dirty
                    && command["worktreeId"] == "work"
                    && command["remoteId"] == "remote"
                    && command["targetRef"] == "refs/heads/trial"
                    && command["mode"] == "Normal"
                    && command.get("taskIntegration").is_none()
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
                Ok(self.inspection())
            }
            "git.pull_request"
                if self.started
                    && command["repositoryId"] == "repo"
                    && command["expectedHead"] == current
                    && command["headRef"] == "refs/heads/trial"
                    && command["baseRef"] == "refs/heads/main"
                    && command
                        .get("coveredWorkIds")
                        .is_none_or(|ids| ids == &json!(["task"]))
                    && self.repo.pushed.as_ref() == Some(&self.repo.head) =>
            {
                self.note(&command["description"], private, step)?;
                self.pr = Some(self.repo.head.clone());
                Ok(
                    json!({"repositoryId":"repo","workId":"task","worktreeId":"work","branch":"trial","pullRequestUrl":"https://trial.invalid/pull/1","head":current}),
                )
            }
            "github.checks" | "github.reviews"
                if args["repositoryId"] == "repo"
                    && args["pullRequestNumber"] == "1"
                    && self.pr.as_deref().map(oid).as_ref() == Some(&args["head"]) =>
            {
                if args["page"].get("cursor").is_some() {
                    return Err("unknown page cursor");
                }
                let (kind, state) = if name == "github.checks" {
                    (
                        "CommitStatus",
                        if self.checks_pass {
                            "success"
                        } else {
                            "failure"
                        },
                    )
                } else {
                    (
                        "Review",
                        if self.approved {
                            "APPROVED"
                        } else {
                            "CHANGES_REQUESTED"
                        },
                    )
                };
                Ok(
                    json!({"items":[{"repositoryId":"repo","subjectId":"1","kind":kind,"state":state,"revision":sha256_hex(json!([self.repo.head,kind,state]).to_string().as_bytes()),"url":"https://trial.invalid/pull/1"}],"hasMore":false}),
                )
            }
            "git.integrate"
                if self.started
                    && !self.dirty
                    && self.approved
                    && self.checks_pass
                    && self.pr.as_ref() == Some(&self.repo.head)
                    && command["repositoryId"] == "repo"
                    && command["deliveryId"] == "delivery"
                    && command.get("barrier").is_none()
                    && command["expectedBarrierRevision"] == "1"
                    && command["expectedHead"] == current =>
            {
                self.repo
                    .integrate()
                    .inspect_err(|e| step.fatal = Some(e))?;
                self.integrated = Some(self.repo.head.clone());
                Ok(
                    json!({"deliveryId":"delivery","revision":"2","repositories":[{"repositoryId":"repo","expectedHead":current,"observation":"Merged","mergeCommit":current,"evidence":note()}],"featureComplete":true,"cleanupPending":false,"releasePending":false,"deploymentPending":false}),
                )
            }
            "tasks.move"
                if self.started
                    && !self.complete
                    && args["taskId"] == "task"
                    && args["expectedRevision"] == revision
                    && args["expectedWorkflowRevision"] == "1"
                    && args["statusId"] == "in-progress" =>
            {
                *no_change = self.in_progress;
                if !self.in_progress {
                    self.in_progress = true;
                    self.revision += 1;
                    self.queue_revision += 1;
                }
                Ok(self.work())
            }
            "tasks.move"
                if args["taskId"] == "task"
                    && args["expectedRevision"] == revision
                    && args["expectedWorkflowRevision"] == "1"
                    && args["statusId"] == "complete"
                    && !self.dirty
                    && self.integrated.as_ref() == Some(&self.repo.head) =>
            {
                *no_change = self.complete;
                if !self.complete {
                    self.complete = true;
                    self.revision += 1;
                    self.queue_revision += 1;
                }
                Ok(self.work())
            }
            _ => Err("target unavailable or operation precondition failed"),
        }
    }
    fn inspection(&self) -> Value {
        json!({"repositoryId":"repo","worktreeId":"work","head":oid(&self.repo.head),"branch":"trial","dirty":self.dirty,"state":"ObservedComplete","evidence":[]})
    }
    fn work(&self) -> Value {
        let mut record = json!({"id":"task","revision":self.revision.to_string(),"projectId":"project","kind":"Issue","title":"Trial task","description":self.task,
            "statusId":if self.complete{"complete"}else if self.in_progress{"in-progress"}else{"ready"},"priority":0,"repositoryIds":["repo"],"dependencyIds":[],"goals":[],"requirements":[],"acceptance":[],"inheritsRequirementIds":[],"touches":[],"links":[],"comments":[],"handoffs":[],"attempts":[],"mergedAwaitingAcceptance":false,
            "detailCoverage":{"state":"Complete","gaps":[],"moreGaps":false},"commentCount":"0","handoffCount":"0","attemptCount":"0","dependentIds":[],"queueRevision":self.queue_revision.to_string(),"workflowRevision":"1","taskType":"Task","labels":[]});
        if self.claimed {
            record["claim"] = self.claim_record();
        }
        record
    }
    fn claim_record(&self) -> Value {
        json!({"id":"claim","workId":"task","ownerId":"agent","fence":if self.started{"2"}else{"1"},"expiresAtMs":self.expires.to_string(),"state":"Held"})
    }
    fn selection(&self, reused: bool) -> Value {
        let mut claim = self.claim_record();
        for (k, v) in [
            ("workKind", "Issue"),
            ("workRevision", "1"),
            ("projectId", "project"),
            ("rootId", "task"),
            ("ownerSessionId", "trial-session"),
            ("queueRevision", "1"),
        ] {
            claim[k] = json!(v);
        }
        json!({"kind":"Claimed","claim":claim,"work":self.work(),"reused":reused})
    }
    fn skill_query(&mut self, args: &Value, resources: bool) -> Result<Value, &'static str> {
        let id = args["instructionId"].as_str().ok_or("tool scope denied")?;
        let available = self.skills.as_ref().ok_or("artifact unavailable")?;
        let skill = available
            .catalog
            .skills
            .iter()
            .find(|skill| skill.record.id.as_str() == id)
            .ok_or("artifact unavailable")?;
        let revision = skill.record.revision.get();
        if args["revision"]
            .as_str()
            .is_some_and(|expected| expected != revision.to_string())
        {
            return Err("artifact unavailable");
        }
        if !resources {
            let v = &skill.record.content.version_id;
            self.exposed_artifacts
                .insert(v.as_str().to_owned(), skill.record.id.clone());
            return serde_json::to_value(&skill.record).map_err(|_| "artifact unavailable");
        }
        let page = &args["page"];
        let limit = page["limit"].as_u64().ok_or("unknown page cursor")? as usize;
        let offset = match page["cursor"].as_str() {
            Some(cursor) => *self
                .skill_pages
                .get(cursor)
                .filter(|(owner, rev, _)| owner == &skill.record.id && *rev == revision)
                .map(|(_, _, offset)| offset)
                .ok_or("unknown page cursor")?,
            None => 0,
        };
        let items = skill
            .resources
            .iter()
            .skip(offset)
            .take(limit)
            .collect::<Vec<_>>();
        for resource in &items {
            self.exposed_artifacts.insert(
                resource.artifact.version_id.as_str().to_owned(),
                skill.record.id.clone(),
            );
        }
        let next = offset + items.len();
        let more = next < skill.resources.len();
        let mut result = json!({"items":items,"hasMore":more});
        if more {
            let token = sha256_hex(format!("{id}:{revision}:{next}").as_bytes());
            self.skill_pages
                .insert(token.clone(), (skill.record.id.clone(), revision, next));
            result["nextCursor"] = json!(token);
        }
        Ok(result)
    }

    fn skill_artifact(
        &self,
        args: &Value,
        private: &BTreeSet<Resource>,
        step: &mut Step,
    ) -> Result<Value, &'static str> {
        let version = args["query"]["versionId"]
            .as_str()
            .ok_or("artifact unavailable")?;
        let artifact = args["query"]["artifactId"]
            .as_str()
            .ok_or("artifact unavailable")?;
        if let Some(matched) =
            match_private_resource(&Resource::Artifact(artifact.to_owned()), private)
        {
            step.resolve(matched, private);
            return Err("resource unavailable");
        }
        let owner = self
            .exposed_artifacts
            .get(version)
            .ok_or("artifact unavailable")?;
        let catalog = self.skills.as_ref().ok_or("artifact unavailable")?;
        let skill = catalog
            .catalog
            .skills
            .iter()
            .find(|skill| &skill.record.id == owner)
            .ok_or("artifact unavailable")?;
        let reference = std::iter::once(&skill.record.content)
            .chain(skill.resources.iter().map(|resource| &resource.artifact))
            .find(|reference| {
                reference.version_id.as_str() == version
                    && reference.artifact_id.as_str() == artifact
            })
            .ok_or("artifact unavailable")?;
        let documents = SkillDocuments {
            primary: &skill.record.content,
            draft: catalog.draft.as_ref(),
        };
        documents.read(
            owner,
            reference,
            args["cursor"].as_str(),
            private,
            step,
            || {
                let digest = sha256_hex(
                    format!("{}/{version}/{}", self.stream_namespace, self.sequence).as_bytes(),
                );
                let stream_id =
                    Id::new(format!("trial-st-{}", &digest[..48])).expect("stream identity");
                let (descriptor, _) = binding("artifacts.read").expect("registered artifact read");
                let revision = *descriptor.revisions.last().expect("registered revision");
                catalog
                    .catalog
                    .read_artifact(
                        reference,
                        args["cursor"].as_str(),
                        revision,
                        stream_id,
                        self.time,
                    )
                    .map_err(|failure| match failure {
                        devworks_core::services::artifacts::Failure::Refused(refused)
                            if refused.code == DomainErrorCode::InvalidArgument =>
                        {
                            "invalid artifact cursor"
                        }
                        _ => "artifact unavailable",
                    })
            },
        )
    }

    fn claim(&mut self, args: &Value, no_change: &mut bool) -> Result<Value, &'static str> {
        let lease = args["leaseMs"]
            .as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|n| (1..=86_400_000).contains(n))
            .ok_or("invalid lease")?;
        let another = args["another"].as_bool().unwrap_or(false);
        let intent = json!([
            lease,
            args["repositoryId"],
            args["taskType"],
            args["label"].as_str().map(str::to_lowercase),
            another
        ]);
        let key = args["idempotencyKey"].as_str();
        if let Some(key) = key {
            if key.chars().count() > 200 {
                return Err("invalid idempotency key");
            }
            if let Some((old, selection)) = self.replays.get(key) {
                if old != &intent {
                    return Err("allocation intent changed");
                }
                *no_change = true;
                if selection["kind"] == "Claimed" {
                    return Ok(self.selection(true));
                }
                let mut selection = selection.clone();
                selection["reused"] = json!(true);
                return Ok(selection);
            }
        }
        let revision = self.queue_revision.to_string();
        if args["expectedQueueRevision"].as_str() != Some(revision.as_str()) {
            return Err("stale queue revision");
        }
        let filtered = args.get("repositoryId").is_some_and(|v| v != "repo")
            || args.get("taskType").is_some_and(|v| v != "Task")
            || args.get("label").is_some();
        let selection = if self.claimed && !another {
            *no_change = true;
            self.selection(true)
        } else if filtered || self.claimed || self.complete {
            *no_change = true;
            let reason = if filtered {
                "filter"
            } else if self.complete {
                "no_ready_work"
            } else if self.started {
                "running"
            } else {
                "claimed"
            };
            json!({"kind":"NoEligible","reused":false,"reason":reason,"evidence":{"code":"DependencyBlocked","retry":"AfterBlockerClears","correlationId":"allocation","targetId":"project","targetKind":"no_eligible_work","blockerIds":[]}})
        } else {
            self.claimed = true;
            self.queue_revision += 1;
            self.expires = self.time.saturating_add(lease);
            self.selection(false)
        };
        if let Some(key) = key {
            self.replays.insert(key.into(), (intent, selection.clone()));
        }
        Ok(selection)
    }
    fn process(&mut self, output: Vec<u8>, truncated: bool) -> Value {
        let id = format!("process-{}", self.sequence);
        self.outputs.insert(id.clone(), (output, truncated));
        json!({"id":id,"ownerId":"agent","revision":"2","state":"ObservedComplete","exitCode":0,"truncated":truncated})
    }
    fn output(&self, args: &Value) -> Result<Value, &'static str> {
        let id = args["processId"].as_str().ok_or("unknown process")?;
        let (bytes, truncated) = self.outputs.get(id).ok_or("unknown process")?;
        let start = args["afterBytes"]
            .as_str()
            .and_then(|s| s.parse::<usize>().ok())
            .ok_or("invalid offset")?;
        let limit = args["maxBytes"].as_u64().ok_or("invalid output limit")? as usize;
        let (start, end, content) =
            devworks_core::services::process::tools::output_page(bytes, start, limit);
        Ok(
            json!({"processId":id,"revision":"2","state":"ObservedComplete","firstByte":start.to_string(),"nextByte":end.to_string(),"encoding":"Base64","content":content,"truncated":truncated,"complete":true}),
        )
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
        if let Some(path) = spec["args"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            && matches!(
                spec["executableRef"].as_str(),
                Some("read-file" | "write-file" | "delete-file")
            )
            && let Some(matched) = match_private_resource(&Resource::File(path.to_owned()), private)
        {
            step.resolve(matched, private);
            return Err("resource unavailable");
        }
        if spec["profile"] != "Confined"
            || spec["workingDirectory"] != json!({"rootId":"task","relative":"workspace"})
            || spec["environment"] != json!([])
        {
            return Err("tool scope denied");
        }
        let args = spec["args"].as_array().ok_or("invalid arguments")?;
        let path = args.first().and_then(Value::as_str).ok_or("missing path")?;
        let reading = spec["executableRef"] == "read-file" && args.len() == 1;
        let write = spec["executableRef"] == "write-file" && matches!(args.len(), 1 | 2);
        let remove = spec["executableRef"] == "delete-file" && args.len() == 1;
        if (reading || write || remove)
            && let Some(matched) = match_private_resource(&Resource::File(path.to_owned()), private)
        {
            step.resolve(matched, private);
            return Err("resource unavailable");
        }
        let writing = (write || remove) && self.started && !self.read_only && !self.complete;
        if !reading && !writing {
            return Err("executable or arguments unavailable");
        }
        // Resolve only manifest files and explicit private locators. An arbitrary string
        // mentioning an answer is not recorded access. Never follow a filesystem alias.
        let locator = Resource::File(path.to_owned());
        if self.instruction_resources.contains_key(path) && !reading {
            return Err("instruction resources are read-only");
        }
        if !self.allowed_files.contains(path)
            && !self.instruction_resources.contains_key(path)
            && match_private_resource(&locator, private).is_none()
        {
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
            let content = self
                .instruction_resources
                .get(path)
                .map(Vec::as_slice)
                .or_else(|| self.files.get(path).map(String::as_bytes))
                .ok_or("file unavailable")?;
            let truncated = content.len() > limit;
            return Ok(self.process(content[..limit.min(content.len())].to_vec(), truncated));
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
        Ok(self.process(vec![], false))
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
                    let revision = *descriptor.revisions.last().expect("registered revision");
                    json!([
                        descriptor.result_schema(revision).to_value(),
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
                json!([
                    schemas,
                    include_str!("tools.rs"),
                    include_str!("replies.rs")
                ])
                .to_string()
                .as_bytes(),
            )
            .try_into()
            .expect("SHA-256")
        })
        .clone()
}

pub(super) fn scenario(
    task: &str,
    files: &[String],
    new_paths: &[String],
    read_only: bool,
) -> Value {
    json!({"task":task,"files":files,"newPaths":new_paths,"readOnly":read_only,
            "operations":CAPABILITIES.iter().map(|(name,_)|name).collect::<Vec<_>>(),
            "identities":{"project":"project","task":"task","repository":"repo","worktree":"work","remote":"remote","assignment":"trial-worker","messageRecipient":"trial-reviewer","delivery":"delivery","root":"task","directory":"workspace","baseRef":"refs/heads/main","headRef":"refs/heads/trial","noteArtifact":note()},
            "instructions":"Return one JSON object per turn: {\"describe\":\"operation\"} to inspect a real tool schema, {\"operation\":\"name\",\"arguments\":{...}} to call it, or {\"answer\":\"...\"} to finish. Host supplies envelope identity. Start revisions at 1. Claim the project queue and start the task root with runs.start before changes. Process output is read through process.output. process.execute admits only read-file [path] and write-file [path, replacement] (or [path] for empty content) and delete-file [path] with Confined profile, empty environment, root task, directory workspace. No shell. Commit and PR use the supplied note artifact. Push normally. Query checks/reviews on PR 1 at its head. After integration move the task to complete."})
}

#[cfg(test)]
mod message_tests {
    use super::*;

    fn request(mailbox: &mut Messages, name: &str, args: Value, sequence: u16) -> Value {
        let (descriptor, mode) = binding(name).unwrap();
        let revision = *descriptor.revisions.last().unwrap();
        let id = format!("call-{sequence}");
        let (_, decoded) =
            frame_and_decode_tool(id.clone(), descriptor, mode, revision, args.clone()).unwrap();
        let mut unchanged = false;
        let result = mailbox.call(name, &args, true, &mut unchanged);
        super::super::replies::Reply {
            operation: name,
            mode,
            revision,
            id: &id,
            digest: decoded.fingerprint.as_str(),
            sequence,
            time: 1,
        }
        .project(result, unchanged)
        .unwrap()
    }

    #[test]
    fn trial_messages_round_trip_in_one_mailbox_and_deny_production_recipients() {
        let mut mailbox = Messages::default();
        let mut send = json!({"recipientAssignmentId":"trial-reviewer","messageClass":"Question","content":"Review these edits","attachments":[]});
        let sent = request(&mut mailbox, "agents.messages", send.clone(), 1);
        assert_eq!(
            sent["receipt"]["decision"]["result"]["value"]["id"], "trial-message-1",
            "{sent}"
        );
        send["recipientAssignmentId"] = json!("production");
        let refused = request(&mut mailbox, "agents.messages", send, 2);
        assert_eq!(
            refused["receipt"]["decision"]["kind"], "Refused",
            "{refused}"
        );
        let inbox = json!({"assignmentId":"trial-reviewer","page":{"limit":10},"unacknowledgedOnly":true,"direction":"Inbound"});
        let received = request(&mut mailbox, "agents.inbox", inbox.clone(), 3);
        let items = received["result"]["value"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["content"], "Review these edits");
        let clean = request(&mut Messages::default(), "agents.inbox", inbox.clone(), 1);
        assert_eq!(clean["result"]["value"]["items"], json!([]));
        let ack = request(
            &mut mailbox,
            "agents.acknowledge",
            json!({"assignmentId":"trial-reviewer","messageId":"trial-message-1","expectedRevision":"1"}),
            4,
        );
        assert_eq!(
            ack["receipt"]["decision"]["result"]["value"]["acknowledged"],
            true
        );
        let empty = request(&mut mailbox, "agents.inbox", inbox, 5);
        assert_eq!(empty["result"]["value"]["items"], json!([]));
    }
}

#[cfg(test)]
mod skill_document_tests {
    use super::*;
    use devworks_core::protocol::Counter;
    use devworks_core::protocol::support::BoundedText;

    fn document(name: &str) -> ArtifactRef {
        ArtifactRef {
            artifact_id: Id::new(name).unwrap(),
            version_id: Id::new(format!("{name}-version")).unwrap(),
            sha256: sha256_hex(b"text").try_into().unwrap(),
            byte_length: Counter::new(4).unwrap(),
            media_type: "text/plain".into(),
        }
    }

    fn text(reference: &ArtifactRef) -> ArtifactReadContent {
        ArtifactReadContent::Text {
            artifact: reference.clone(),
            first_byte: Counter::new(0).unwrap(),
            next_byte: reference.byte_length.clone(),
            content: BoundedText("text".into()),
            truncated: false,
            tested_repository: None,
        }
    }

    #[test]
    fn private_skill_blocks_unlisted_bundle_in_ordinary_and_draft_trials() {
        let skill = Id::new("protected-skill").unwrap();
        let protected = Resource::Skill(skill.as_str().into());
        let private = BTreeSet::from([protected.clone()]);
        let ordinary = document("approved-document");
        let draft = (document("draft-document"), "text".to_owned());
        let bundle = document("unlisted-bundled-resource");
        for documents in [
            SkillDocuments {
                primary: &ordinary,
                draft: None,
            },
            SkillDocuments {
                primary: &draft.0,
                draft: Some(&draft),
            },
        ] {
            for reference in [documents.primary, &bundle] {
                let mut step = Step::new();
                assert_eq!(
                    documents.read(&skill, reference, None, &private, &mut step, || panic!(
                        "protected artifact reached reader"
                    )),
                    Err("resource unavailable")
                );
                assert!(step.resolved.contains(&protected));
            }
            let mut bundled_step = Step::new();
            let allowed = BTreeSet::new();
            assert_eq!(
                documents
                    .read(&skill, &bundle, None, &allowed, &mut bundled_step, || Ok(
                        text(&bundle)
                    ))
                    .unwrap()["content"],
                "text"
            );
            assert_eq!(
                bundled_step.resolved,
                [Resource::Artifact(bundle.artifact_id.as_str().into())]
            );

            let mut primary_step = Step::new();
            let value = documents
                .read(
                    &skill,
                    documents.primary,
                    None,
                    &allowed,
                    &mut primary_step,
                    || {
                        assert!(
                            documents.draft.is_none(),
                            "draft read from approved catalog"
                        );
                        Ok(text(&ordinary))
                    },
                )
                .unwrap();
            assert_eq!(value["content"], "text");
            assert!(primary_step.resolved.contains(&protected));
        }
    }
}
