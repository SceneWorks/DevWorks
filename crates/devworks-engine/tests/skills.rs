//! Skills and role instructions end to end (DW-034) through the booted runtime, the real gateway,
//! host authority, the approvals path and the SQLite store, with real skill directories in a
//! temporary root. Shared skills are read in place and never written; agent content takes effect
//! only through the exact human approval. No inference.
mod common;
use common::*;
use devworks_adapters::fs::NativeFilesystem;
use devworks_adapters::fs::artifacts::NativeArtifactFiles;
use devworks_adapters::fs::skills::NativeSkillFiles;
use devworks_adapters::fs::sources::HostArtifactSources;
use devworks_adapters::index::NativeSourceTree;
use devworks_adapters::power::NativePower;
use devworks_adapters::process::NativeProcessHost;
use devworks_core::authority::HostAuthority;
use devworks_core::authority::service::bind_principal;
use devworks_core::context::{InvocationContext, PrincipalKind};
use devworks_core::ports::skill_files::{SkillFile, SkillFileFault, SkillFiles};
use devworks_core::ports::storage::*;
use devworks_core::ports::{
    AuthorityDenial, AuthorityPort, AuthorityRequest, Authorization, Clock, IdKind, IdSource,
};
use devworks_core::protocol::results::{DomainCommandReply, DomainDecision, DomainQueryReply};
use devworks_core::protocol::{CommandReply, ProjectId};
use devworks_core::services::UseCases;
use devworks_core::services::artifacts::ArtifactService;
use devworks_core::services::instructions::SkillRoots;
use devworks_core::settings::catalog::AgentRole;
use devworks_engine::runtime::InstructionComposition;
use devworks_engine::{ArtifactComposition, DiagnosticComposition, KnowledgeComposition};
use devworks_engine::{Composition, RunComposition, Runtime, RuntimeConfig, boot};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

struct NativeAuthority {
    store: Arc<dyn ApplicationStore>,
    clock: Arc<dyn Clock>,
}
impl AuthorityPort for NativeAuthority {
    fn authorize(
        &self,
        ctx: &InvocationContext,
        request: &AuthorityRequest<'_>,
    ) -> Result<Authorization, AuthorityDenial> {
        HostAuthority {
            store: &*self.store,
            clock: &*self.clock,
            protected_branches: &[],
        }
        .authorize(ctx, request)
    }
}

/// The native harness folder, with writes that fail while `fail` is set.
struct FlakyFiles {
    native: NativeSkillFiles,
    fail: std::sync::atomic::AtomicBool,
}
impl SkillFiles for FlakyFiles {
    fn root(&self) -> Result<PathBuf, SkillFileFault> {
        self.native.root()
    }
    fn materialize(&self, name: &str, files: &[SkillFile]) -> Result<(), SkillFileFault> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(SkillFileFault::Io("injected".into()));
        }
        self.native.materialize(name, files)
    }
    fn uncaptured_collision(
        &self,
        name: &str,
        paths: &[String],
    ) -> Result<Option<String>, SkillFileFault> {
        self.native.uncaptured_collision(name, paths)
    }
}

struct Fx {
    h: Harness,
    store: Arc<dyn ApplicationStore>,
    artifact_ports: ArtifactComposition,
    artifacts: Arc<ArtifactService>,
    shared: PathBuf,
    harness: PathBuf,
    projects: PathBuf,
}

fn write_skill(root: &Path, name: &str, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = root.join(name).join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}
fn tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else {
                out.push((
                    e.path()
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                    std::fs::read(e.path()).unwrap(),
                ));
            }
        }
    }
    out.sort();
    out
}

impl Fx {
    fn new() -> Self {
        let h = Harness::new();
        let store = h.open();
        let shared = h.root.with_extension("shared-skills");
        let harness = h.root.with_extension("harness-skills");
        let projects = h.root.with_extension("project-skills");
        let _ = std::fs::remove_dir_all(&shared);
        let _ = std::fs::remove_dir_all(&harness);
        let _ = std::fs::remove_dir_all(&projects);
        std::fs::create_dir_all(&shared).unwrap();
        let artifact_ports = ArtifactComposition::new(
            Arc::new(NativeArtifactFiles::new(
                h.root.clone(),
                h.root.with_extension("cache"),
            )),
            Arc::new(HostArtifactSources::new(h.clock(), h.ids.clone())),
            Arc::new(NativeFilesystem::new()),
        );
        let artifacts = h.artifact_service(&store, &artifact_ports);
        Self {
            h,
            store,
            artifact_ports,
            artifacts,
            shared,
            harness,
            projects,
        }
    }
    fn composition(&self) -> Composition {
        self.composition_with(Arc::new(
            NativeSkillFiles::new(&self.harness).with_projects(&self.projects),
        ))
    }
    fn composition_with(&self, files: Arc<dyn SkillFiles>) -> Composition {
        let h = &self.h;
        let mut config = RuntimeConfig::new(id("skills-dispatcher"));
        config.approval_resume_interval = Duration::from_secs(3600);
        config.instructions = Some(InstructionComposition {
            source: Arc::new(NativeSourceTree::new()),
            files,
            roots: SkillRoots {
                shared: Some(self.shared.clone()),
                harness: self.harness.clone(),
            },
            suites: None,
        });
        Composition {
            store: self.store.clone(),
            clock: h.clock(),
            ids: h.ids.clone(),
            authority: Arc::new(NativeAuthority {
                store: self.store.clone(),
                clock: h.clock(),
            }),
            artifacts: self.artifact_ports.clone(),
            process_host: Arc::new(NativeProcessHost),
            runs: RunComposition::default(),
            knowledge: KnowledgeComposition::default(),
            application: devworks_engine::ApplicationComposition {
                sessions: Some(Default::default()),
                ..Default::default()
            },
            web: None,
            power: Arc::new(NativePower),
            diagnostics: DiagnosticComposition::default(),
            browser: None,
            git: None,
            packages: None,
            use_cases: UseCases::new(),
            test_overrides: Default::default(),
            consumers: vec![],
            indexing: None,
            config,
        }
    }
    /// A human, a writable agent and a read-only reviewer, bound by the human.
    fn principals(&self) -> (InvocationContext, InvocationContext, InvocationContext) {
        let store = &*self.store;
        let user = principal(store, "user", PrincipalKind::Human);
        let agent = principal(store, "agent", PrincipalKind::Agent);
        let reviewer = principal(store, "reviewer", PrincipalKind::Agent);
        for (who, role) in [
            (&agent, AgentRole::WorkspaceCoordinator),
            (&reviewer, AgentRole::CodeReviewer),
        ] {
            let u = user.clone();
            let actor = who.principal().clone();
            write(store, move |tx| {
                bind_principal(
                    tx,
                    &u,
                    NewPrincipalBinding {
                        actor,
                        kind: PrincipalKind::Agent,
                        role: Some(role),
                        project_id: None,
                        tool_families: None,
                        bound_by: u.principal().clone(),
                    },
                    None,
                )
                .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
            })
            .unwrap();
        }
        let recipient = user.principal().clone();
        write(store, move |tx| {
            tx.decisions().bind_notification_user(&recipient)
        })
        .unwrap();
        (user, agent, reviewer)
    }
    /// An upload the actor owns, as a client would attach draft text.
    fn upload(&self, owner: &InvocationContext, text: &str) -> Value {
        self.upload_in(owner, text, ArtifactScope::Workspace)
    }
    fn upload_in(&self, owner: &InvocationContext, text: &str, scope: ArtifactScope) -> Value {
        let staged = self
            .artifacts
            .stage_host_bytes(&*self.store, text.as_bytes(), json!({"kind": "Test"}))
            .unwrap()
            .unwrap();
        let (artifacts, actor, s) = (
            self.artifacts.clone(),
            owner.principal().clone(),
            staged.clone(),
        );
        let scope = scope.clone();
        let version = write(&*self.store, move |tx| {
            artifacts.commit_host_bytes_in_scope(
                tx,
                &s,
                devworks_core::services::artifacts::host::HostArtifactPublication {
                    title: "draft",
                    media_type: "text/markdown",
                    provenance: json!({}),
                    scope,
                    owner: actor,
                },
            )
        })
        .unwrap();
        self.artifacts
            .settle_host_bytes(&*self.store, &staged, true);
        serde_json::to_value(devworks_core::services::artifacts::version_ref(&version)).unwrap()
    }
    fn command(
        &self,
        app: &Runtime,
        ctx: &InvocationContext,
        op: &str,
        body: Value,
    ) -> DomainCommandReply {
        self.command_at(app, ctx, op, 1, body)
    }
    fn command_at(
        &self,
        app: &Runtime,
        ctx: &InvocationContext,
        op: &str,
        revision: u32,
        mut body: Value,
    ) -> DomainCommandReply {
        body["kind"] = json!(op);
        let frame = serde_json::to_vec(
            &json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":revision,
            "requestKey":self.h.ids.next_id(IdKind::Link),"body":body}),
        )
        .unwrap();
        app.command(ctx, op, &frame).unwrap()
    }
    fn query(
        &self,
        app: &Runtime,
        ctx: &InvocationContext,
        op: &str,
        body: Value,
    ) -> Result<Value, Value> {
        self.query_at(app, ctx, op, 1, body)
    }
    fn query_at(
        &self,
        app: &Runtime,
        ctx: &InvocationContext,
        op: &str,
        revision: u32,
        mut body: Value,
    ) -> Result<Value, Value> {
        body["kind"] = json!(op);
        let frame = serde_json::to_vec(
            &json!({"mode":"Query","protocol":"1.0-draft.1","queryId":"q","schemaRevision":revision,"body":body}),
        )
        .unwrap();
        match app.query(ctx, op, &frame).unwrap() {
            DomainQueryReply::Result { result, .. } => {
                Ok(serde_json::to_value(result).unwrap()["value"].clone())
            }
            DomainQueryReply::Rejected { fault, .. } => Err(serde_json::to_value(fault).unwrap()),
        }
    }
}

fn applied(reply: DomainCommandReply) -> Value {
    match reply {
        CommandReply::Recorded { receipt, .. } => match receipt.decision {
            DomainDecision::Applied { result } | DomainDecision::NoChange { result } => {
                serde_json::to_value(result).unwrap()["value"].clone()
            }
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}
/// The refusal code of a recorded refusal or a rejected command.
fn refused(reply: DomainCommandReply) -> String {
    match reply {
        CommandReply::Recorded { receipt, .. } => match receipt.decision {
            DomainDecision::Refused { fault } => serde_json::to_value(fault).unwrap()["code"]
                .as_str()
                .unwrap()
                .to_owned(),
            other => panic!("expected a refusal, got {other:?}"),
        },
        // Refused before the use case (host authority): the rejection carries the code.
        other => serde_json::to_value(other).unwrap()["code"]
            .as_str()
            .unwrap()
            .to_owned(),
    }
}
fn labels(record: &Value) -> Vec<String> {
    record["applicability"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap().to_owned())
        .collect()
}
/// The revision digest a record exposes (what `*.propose` binds to).
fn digest_of(record: &Value) -> String {
    labels(record)
        .into_iter()
        .find_map(|l| l.strip_prefix("digest:").map(str::to_owned))
        .expect("records expose their revision digest")
}
fn find<'a>(page: &'a Value, name: &str, origin: &str) -> &'a Value {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == name && labels(r).contains(&format!("origin:{origin}")))
        .unwrap_or_else(|| panic!("{name} ({origin}) in {page}"))
}
fn discover(fx: &Fx, app: &Runtime, ctx: &InvocationContext) -> Value {
    fx.query(
        app,
        ctx,
        "skills.discover",
        json!({"scope":{"kind":"Workspace"},"rootIds":[],"page":{"limit":100}}),
    )
    .unwrap()
}
/// The newest revision in a skill's history.
fn newest(fx: &Fx, app: &Runtime, ctx: &InvocationContext, id: &Value) -> Value {
    fx.query(
        app,
        ctx,
        "skills.history",
        json!({"instructionId":id,"page":{"limit":1}}),
    )
    .unwrap()["items"][0]
        .clone()
}
/// Confirms, as the person would from each skill's history, every skill folder change observed
/// on disk that awaits confirmation.
fn review_reason(
    fx: &Fx,
    app: &Runtime,
    user: &InvocationContext,
    p: &Value,
    reason: &str,
) -> String {
    let inspected = fx
        .query_at(
            app,
            user,
            "approvals.inspect",
            3,
            json!({"proposalId":p["id"]}),
        )
        .unwrap();
    let review = &inspected["reviewedContent"]["evaluation"];
    devworks_core::services::evals::adoption::decision_reason(
        review,
        reason,
        review["overrideRequired"] == true,
    )
    .expect("bound comparison")
}
async fn confirm_revision(
    fx: &Fx,
    app: &Runtime,
    user: &InvocationContext,
    record: &Value,
) -> Value {
    let p=applied(fx.command(app,user,"skills.propose",json!({"instructionId":record["id"],"expectedRevision":record["revision"],"contentDigest":digest_of(record)})));
    let reason = review_reason(
        fx,
        app,
        user,
        &p,
        "Accept the observed file after reviewing its unvalidated comparison",
    );
    let frame = json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,"requestKey":fx.h.ids.next_id(IdKind::Link),
        "body":{"kind":"approvals.record_human_decision","proposalId":p["id"],"expectedRevision":p["revision"],"contentDigest":p["contentDigest"],"decision":"Approve","rationale":reason}});
    applied(
        app.record_human_decision(user, &serde_json::to_vec(&frame).unwrap())
            .unwrap(),
    );
    app.approval_resumes().tick().await.unwrap();
    newest(fx, app, user, &record["id"])
}
async fn confirm_observed(fx: &Fx, app: &Runtime, user: &InvocationContext) {
    for item in discover(fx, app, user)["items"].as_array().unwrap() {
        let newest = newest(fx, app, user, &item["id"]);
        if labels(&newest).contains(&"awaiting-confirmation".into()) {
            confirm_revision(fx, app, user, &newest).await;
        }
    }
}
fn setting(store: &dyn ApplicationStore, role: AgentRole) -> String {
    read(store, |s| {
        Ok(
            devworks_core::services::settings::role_instructions(s.configuration(), role, None)
                .map(|e| e.text)
                .unwrap(),
        )
    })
}

#[test]
fn shared_skills_are_discovered_in_place_and_harness_skills_take_precedence() {
    let fx = Fx::new();
    write_skill(
        &fx.shared,
        "alpha",
        &[
            (
                "SKILL.md",
                "---\nname: alpha\ndescription: Alpha skill\n---\nDo alpha.",
            ),
            ("scripts/run.sh", "#!/bin/sh\necho alpha\n"),
            ("docs/ref.md", "reference"),
        ],
    );
    write_skill(&fx.shared, "beta", &[("SKILL.md", "shared beta")]);
    write_skill(&fx.harness, "beta", &[("SKILL.md", "harness beta")]);
    write_skill(
        &fx.shared,
        "notaskill",
        &[("README.md", "no SKILL.md here")],
    );
    // A resource name the harness directory could never be written with is not captured.
    // (Unix only: NTFS reads `notes:today.md` as an alternate data stream of `notes`.)
    #[cfg(unix)]
    write_skill(
        &fx.shared,
        "colon",
        &[("SKILL.md", "colon"), ("notes:today.md", "x")],
    );
    let shared_before = tree(&fx.shared);
    runtime().block_on(async {
        let (user, agent, reviewer) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let boot_sync = app.instruction_boot_sync().unwrap().as_ref().unwrap();
        assert!(boot_sync.failures.is_empty());
        #[cfg(unix)]
        assert!(
            boot_sync.skipped.iter().any(|(n, reason)| n == "colon" && reason.contains("unsupported file name")),
            "{boot_sync:?}"
        );
        // Skill folders seen for the first time wait for the person's confirmation.
        let pending = discover(&fx, &app, &agent);
        assert!(labels(find(&pending, "alpha", "shared")).contains(&"awaiting-confirmation".into()), "{pending}");
        assert!(app.effective_skills().unwrap().skills.is_empty());
        confirm_observed(&fx, &app, &user).await;
        let page = discover(&fx, &app, &agent);
        assert_eq!(page["items"].as_array().unwrap().len(), 3, "{page}");
        let alpha = find(&page, "alpha", "shared");
        assert!(labels(alpha).contains(&"effective".into()));
        assert!(labels(alpha).contains(&"active".into()));
        assert_eq!(alpha["sourcePath"], json!({"rootId":"skills-shared","relative":"alpha"}));
        assert_eq!(alpha["approved"], true);
        assert!(labels(find(&page, "beta", "harness")).contains(&"effective".into()));
        assert!(labels(find(&page, "beta", "shared")).contains(&"overridden".into()));
        let only_harness = fx
            .query(&app, &agent, "skills.discover", json!({"scope":{"kind":"Workspace"},"rootIds":["skills-harness"],"page":{"limit":100}}))
            .unwrap();
        assert_eq!(only_harness["items"].as_array().unwrap().len(), 1);
        // Resources resolve from the owning skill directory, with their exact digests.
        let resources = fx
            .query(&app, &agent, "skills.resources", json!({"instructionId":alpha["id"],"revision":alpha["revision"],"page":{"limit":10}}))
            .unwrap();
        let digests: Vec<_> = resources["items"].as_array().unwrap().iter().map(|r| r["sha256"].as_str().unwrap().to_owned()).collect();
        assert_eq!(digests, [
            devworks_core::fingerprint::sha256_hex(b"reference"),
            devworks_core::fingerprint::sha256_hex(b"#!/bin/sh\necho alpha\n"),
        ]);
        // Revision 1 returns the plain artifact references; revision 3 returns each resource's
        // skill-relative path and executable flag beside the same artifact, in the same order.
        assert!(resources["items"].as_array().unwrap().iter().all(|r| r.get("path").is_none() && r.get("artifactId").is_some()), "{resources}");
        let located = fx
            .query_at(&app, &agent, "skills.resources", 3, json!({"instructionId":alpha["id"],"revision":alpha["revision"],"page":{"limit":10}}))
            .unwrap();
        let paths: Vec<_> = located["items"].as_array().unwrap().iter().map(|r| (r["path"].as_str().unwrap().to_owned(), r["executable"].as_bool().unwrap())).collect();
        assert_eq!(paths, [("docs/ref.md".to_owned(), false), ("scripts/run.sh".to_owned(), false)], "{located}");
        let artifacts: Vec<_> = located["items"].as_array().unwrap().iter().map(|r| r["artifact"].clone()).collect();
        assert_eq!(&artifacts, resources["items"].as_array().unwrap());
        // Revision 2 is not registered for skills.resources.
        let r2 = fx.query_at(&app, &agent, "skills.resources", 2, json!({"instructionId":alpha["id"],"revision":alpha["revision"],"page":{"limit":10}}));
        assert!(r2.is_err(), "{r2:?}");
        // Paging at revision 3 continues in the same path order.
        let first = fx
            .query_at(&app, &agent, "skills.resources", 3, json!({"instructionId":alpha["id"],"revision":alpha["revision"],"page":{"limit":1}}))
            .unwrap();
        assert_eq!(first["items"][0]["path"], "docs/ref.md");
        assert_eq!(first["hasMore"], true);
        let second = fx
            .query_at(&app, &agent, "skills.resources", 3, json!({"instructionId":alpha["id"],"revision":alpha["revision"],"page":{"limit":1,"cursor":first["nextCursor"]}}))
            .unwrap();
        assert_eq!(second["items"][0]["path"], "scripts/run.sh");
        assert_eq!(second["hasMore"], false);
        // Agents adopting a skill can read its text and resources, even a workspace code
        // reviewer that is not the workspace coordinator.
        let read_artifact = |ctx: &InvocationContext, r: &Value| {
            let frame = serde_json::to_vec(&json!({"protocol":"1.0-draft.1","queryId":"read",
                "query":{"kind":"Read","artifactId":r["artifactId"],"versionId":r["versionId"]},"limit":1})).unwrap();
            serde_json::to_value(app.query(ctx, "artifacts.read", &frame).unwrap()).unwrap()
        };
        let text = read_artifact(&reviewer, &alpha["content"]);
        assert!(text.to_string().contains("Do alpha."), "{text}");
        let resource = read_artifact(&reviewer, &resources["items"][0]);
        assert!(resource.to_string().contains("reference"), "{resource}");
        // Ordinary host artifacts do not become readable through this rule.
        let staged = fx.artifacts.stage_host_bytes(&*fx.store, b"private host text", json!({"kind":"Test"})).unwrap().unwrap();
        let (artifacts, s1) = (fx.artifacts.clone(), staged.clone());
        let host_only = write(&*fx.store, move |tx| artifacts.commit_host_bytes(tx, &s1, "Host only", "text/plain", json!({"note":"x"}))).unwrap();
        fx.artifacts.settle_host_bytes(&*fx.store, &staged, true);
        let hidden = read_artifact(&reviewer, &serde_json::to_value(devworks_core::services::artifacts::version_ref(&host_only)).unwrap());
        assert!(!hidden.to_string().contains("private host text"), "{hidden}");
        let first = app.effective_skills().unwrap();
        assert_eq!(first.skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["alpha", "beta"]);
        assert_eq!(first.skills[1].root_id, "skills-harness");
        // An external edit of a user-owned shared file is recorded as revision 2 awaiting the
        // person's confirmation; revision 1 stays in effect until the person confirms it.
        std::fs::write(fx.shared.join("alpha/SKILL.md"), "Do alpha better.").unwrap();
        let before = find(&discover(&fx, &app, &user), "alpha", "shared").clone();
        assert_eq!(before["revision"], "1");
        assert!(labels(&before).contains(&"disk-change-pending".into()), "{before}");
        assert_eq!(app.effective_skills().unwrap().digest, first.digest);
        confirm_observed(&fx, &app, &user).await;
        let page = discover(&fx, &app, &user);
        let alpha2 = find(&page, "alpha", "shared");
        assert_eq!(alpha2["revision"], "2");
        let history = fx
            .query(&app, &user, "skills.history", json!({"instructionId":alpha2["id"],"page":{"limit":1}}))
            .unwrap();
        assert_eq!(history["items"][0]["revision"], "2");
        assert_eq!(history["hasMore"], true);
        let older = fx
            .query(&app, &user, "skills.history", json!({"instructionId":alpha2["id"],"page":{"limit":5,"cursor":history["nextCursor"]}}))
            .unwrap();
        assert_eq!(older["items"][0]["revision"], "1");
        let second = app.effective_skills().unwrap();
        assert_ne!(first.digest, second.digest);
        assert_eq!(second.transitions(&first), ["alpha"]);
        // A session records the revisions it adopts, and only real transitions.
        let session = applied(fx.command(&app, &user, "sessions.start", json!({"scope":{"kind":"Workspace"},"title":"Skills"})));
        let session_id = id(session["id"].as_str().unwrap());
        let in_session = user.clone().with_session(session_id.clone());
        let (adopted, changed) = app.adopt_skills(&in_session, &session_id, Some(&first)).unwrap();
        assert!(changed);
        let (_, again) = app.adopt_skills(&in_session, &session_id, Some(&adopted)).unwrap();
        assert!(!again, "an unchanged set is not a new adoption");
        let events = read(&*fx.store, |s| s.history().page(&EventFilter::Aggregate{kind:"session".into(),id:session_id.as_str().into()},0,500));
        let adoptions: Vec<_> = events.events.iter().filter(|e| e.kind == "SkillRevisionsAdopted").collect();
        assert_eq!(adoptions.len(), 1);
        assert_eq!(adoptions[0].payload["transitions"], json!(["alpha"]));
        assert_eq!(adoptions[0].payload["skills"][0]["revision"], 2);
        assert!(app.adopt_skills(&user, &session_id, None).is_err(), "another session cannot record");
        // A skill that temporarily cannot be captured (here: a link appears in it) is reported,
        // not treated as deleted: its last approved revision stays in effect.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(fx.shared.join("alpha/SKILL.md"), fx.shared.join("alpha/link.md")).unwrap();
            let report = app.instructions().unwrap().sync().unwrap();
            assert!(report.skipped.iter().any(|(name, _)| name == "alpha"), "{report:?}");
            assert!(app.effective_skills().unwrap().skills.iter().any(|s| s.name == "alpha"));
            std::fs::remove_file(fx.shared.join("alpha/link.md")).unwrap();
        }
        // Idempotent: unchanged sources record nothing new.
        assert_eq!(app.instructions().unwrap().sync().unwrap().observed, 0);
        // A human restores the earlier captured revision. The shared file is not touched, so the
        // restored revision becomes a harness override whose files match it exactly.
        let restored = applied(fx.command(&app, &user, "skills.rollback", json!({"instructionId":alpha2["id"],"expectedRevision":"2","targetRevision":"1"})));
        assert!(labels(&restored).contains(&"origin:harness".into()) && labels(&restored).contains(&"active".into()));
        assert_eq!(
            std::fs::read(fx.harness.join("alpha/SKILL.md")).unwrap(),
            b"---\nname: alpha\ndescription: Alpha skill\n---\nDo alpha."
        );
        assert_eq!(std::fs::read(fx.harness.join("alpha/docs/ref.md")).unwrap(), b"reference");
        // A second shared restore cannot replace that override: the shared item's revision does
        // not guard it, so it is refused and the override's files stay as they are.
        assert_eq!(
            refused(fx.command(&app, &user, "skills.rollback", json!({"instructionId":alpha2["id"],"expectedRevision":"2","targetRevision":"1"}))),
            "Conflict"
        );
        assert_eq!(std::fs::read(fx.harness.join("alpha/docs/ref.md")).unwrap(), b"reference");
        let restored_set = app.effective_skills().unwrap();
        let alpha_now = restored_set.skills.iter().find(|s| s.name == "alpha").unwrap();
        assert_eq!(alpha_now.root_id, "skills-harness");
        assert_eq!(alpha_now.content_digest, first.skills[0].content_digest, "the restored files are in effect");
        let mut shared_now = shared_before.clone();
        shared_now.iter_mut().find(|(p, _)| p == "alpha/SKILL.md").unwrap().1 = b"Do alpha better.".to_vec();
        assert_eq!(tree(&fx.shared), shared_now);
        // An on-disk edit of a harness skill after it was read makes a stale save a conflict, and
        // the edit is captured rather than overwritten.
        let beta = find(&discover(&fx, &app, &user), "beta", "harness").clone();
        std::fs::write(fx.harness.join("beta/notes.md"), "added on disk").unwrap();
        assert_eq!(
            refused(fx.command(&app, &user, "skills.draft", json!({"scope":{"kind":"Workspace"},"instructionId":beta["id"],"expectedRevision":beta["revision"],"name":"beta","content":fx.upload(&user, "harness beta v2")}))),
            "RevisionConflict"
        );
        assert_eq!(std::fs::read(fx.harness.join("beta/notes.md")).unwrap(), b"added on disk");
        assert_eq!(newest(&fx, &app, &user, &beta["id"])["revision"], "2");
        confirm_observed(&fx, &app, &user).await;
        assert_eq!(find(&discover(&fx, &app, &user), "beta", "harness")["revision"], "2");
        // While the target's harness directory cannot be captured, no save may replace it.
        #[cfg(unix)]
        {
            let beta = find(&discover(&fx, &app, &user), "beta", "harness").clone();
            std::fs::write(fx.harness.join("beta/notes.md"), "edited again").unwrap();
            std::os::unix::fs::symlink("notes.md", fx.harness.join("beta/link.md")).unwrap();
            assert_eq!(
                refused(fx.command(&app, &user, "skills.draft", json!({"scope":{"kind":"Workspace"},"instructionId":beta["id"],"expectedRevision":beta["revision"],"name":"beta","content":fx.upload(&user, "harness beta v3")}))),
                "SourceChanged"
            );
            assert_eq!(std::fs::read(fx.harness.join("beta/notes.md")).unwrap(), b"edited again");
            std::fs::remove_file(fx.harness.join("beta/link.md")).unwrap();
            // Nor while an edit was scanned but its capture could not be recorded (the artifact
            // store refuses the write): a restore would replace the unrecorded edit.
            let beta = find(&discover(&fx, &app, &user), "beta", "harness").clone();
            use std::os::unix::fs::PermissionsExt;
            let staging = fx.h.root.join("staging");
            std::fs::create_dir_all(&staging).unwrap();
            std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o555)).unwrap();
            std::fs::write(fx.harness.join("beta/notes.md"), "edited a third time").unwrap();
            let restore = fx.command(&app, &user, "skills.rollback", json!({"instructionId":beta["id"],"expectedRevision":beta["revision"],"targetRevision":"1"}));
            std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(refused(restore), "SourceChanged");
            assert_eq!(std::fs::read(fx.harness.join("beta/notes.md")).unwrap(), b"edited a third time");
        }
        // A new harness skill whose name differs only in case from an existing one would share
        // its directory on case-insensitive filesystems: refused, never an unchecked overwrite.
        assert_eq!(
            refused(fx.command(&app, &user, "skills.draft", json!({"scope":{"kind":"Workspace"},"name":"BETA","content":fx.upload(&user, "other beta")}))),
            "Conflict"
        );
        // A harness directory that is not a discovered skill (no SKILL.md) holds uncaptured
        // files: a new skill of that name is refused rather than replacing them.
        std::fs::create_dir_all(fx.harness.join("gamma")).unwrap();
        std::fs::write(fx.harness.join("gamma/notes.md"), "keep me").unwrap();
        assert_eq!(
            refused(fx.command(&app, &user, "skills.draft", json!({"scope":{"kind":"Workspace"},"name":"gamma","content":fx.upload(&user, "new gamma")}))),
            "Conflict"
        );
        assert_eq!(std::fs::read(fx.harness.join("gamma/notes.md")).unwrap(), b"keep me");
        // A restore whose file `docs` would replace a live `docs/` folder holding an uncaptured
        // `.env` is refused before activation, so the reported active revision is the one on disk.
        write_skill(&fx.harness, "delta", &[("SKILL.md", "---\nname: delta\ndescription: Delta\n---\nDo delta."), ("docs", "flat")]);
        let delta = find(&discover(&fx, &app, &user), "delta", "harness").clone();
        confirm_revision(&fx,&app,&user,&delta).await;
        std::fs::remove_file(fx.harness.join("delta/docs")).unwrap();
        write_skill(&fx.harness, "delta", &[("docs/ref.md", "nested"), ("docs/.env", "secret")]);
        let _ = discover(&fx,&app,&user);
        let delta2=newest(&fx,&app,&user,&delta["id"]);
        assert_ne!(delta2["revision"], delta["revision"]);
        assert_eq!(
            refused(fx.command(&app, &user, "skills.rollback", json!({"instructionId":delta2["id"],"expectedRevision":delta2["revision"],"targetRevision":delta["revision"]}))),
            "Conflict"
        );
        assert_eq!(find(&discover(&fx, &app, &user), "delta", "harness")["revision"], delta["revision"]);
        assert_eq!(std::fs::read(fx.harness.join("delta/docs/.env")).unwrap(), b"secret");
        confirm_revision(&fx,&app,&user,&delta2).await;
        // A deleted directory is written again by a restore of its active revision, even though
        // the recorded digests already match it.
        std::fs::remove_dir_all(fx.harness.join("delta")).unwrap();
        let gone = find(&discover(&fx, &app, &user), "delta", "harness").clone();
        assert!(labels(&gone).contains(&"missing".into()), "{gone}");
        fx.command(&app, &user, "skills.rollback", json!({"instructionId":gone["id"],"expectedRevision":gone["revision"],"targetRevision":delta2["revision"]}));
        assert_eq!(std::fs::read(fx.harness.join("delta/docs/ref.md")).unwrap(), b"nested");
        assert!(!labels(find(&discover(&fx, &app, &user), "delta", "harness")).contains(&"missing".into()));
        // A directory that is there but no longer a capturable skill (its SKILL.md removed, a
        // resource edited) is not missing: restoring over it is refused and the edit stays.
        std::fs::remove_file(fx.harness.join("delta/SKILL.md")).unwrap();
        std::fs::write(fx.harness.join("delta/docs/ref.md"), "edited on disk").unwrap();
        let occupied = find(&discover(&fx, &app, &user), "delta", "harness").clone();
        assert!(labels(&occupied).contains(&"missing".into()), "{occupied}");
        assert_eq!(
            refused(fx.command(&app, &user, "skills.rollback", json!({"instructionId":occupied["id"],"expectedRevision":occupied["revision"],"targetRevision":delta2["revision"]}))),
            "Conflict"
        );
        assert_eq!(std::fs::read(fx.harness.join("delta/docs/ref.md")).unwrap(), b"edited on disk");
        std::fs::remove_dir_all(fx.harness.join("delta")).unwrap();
        // Captured skill versions stay out of artifact listings; other host artifacts remain.
        let staged = fx.artifacts.stage_host_bytes(&*fx.store, b"repository summary", json!({"kind":"Test"})).unwrap().unwrap();
        let (artifacts, s2) = (fx.artifacts.clone(), staged.clone());
        write(&*fx.store, move |tx| artifacts.commit_host_bytes(tx, &s2, "Repository summary", "text/markdown", json!({"repositoryId":"repo"}))).unwrap();
        fx.artifacts.settle_host_bytes(&*fx.store, &staged, true);
        let list = serde_json::to_vec(&json!({"protocol":"1.0-draft.1","queryId":"list","schemaRevision":4,
            "query":{"kind":"List","workspace":true},"limit":100})).unwrap();
        let listed = serde_json::to_value(app.query(&user, "artifacts.list", &list).unwrap()).unwrap();
        let names: Vec<String> = listed.pointer("/result/value/items").and_then(Value::as_array).unwrap_or_else(|| panic!("{listed}"))
            .iter().map(|a| a["name"].as_str().unwrap().to_owned()).collect();
        assert!(names.contains(&"Repository summary".to_owned()), "{names:?}");
        assert!(!names.iter().any(|n| n.starts_with("Skill ") || n.starts_with("Role ")), "{names:?}");
        // A save whose text with the carried resources would exceed what discovery captures is
        // refused; a save that fits is applied.
        let mib = 1024 * 1024;
        std::fs::create_dir_all(fx.harness.join("epsilon/assets")).unwrap();
        std::fs::write(fx.harness.join("epsilon/SKILL.md"), "Do epsilon.").unwrap();
        for i in 0..8 {
            let size = if i == 7 { 4 * mib - 100 * 1024 } else { 4 * mib };
            std::fs::write(fx.harness.join(format!("epsilon/assets/blob-{i}.bin")), vec![b'x'; size]).unwrap();
        }
        let epsilon = find(&discover(&fx, &app, &user), "epsilon", "harness").clone();
        let big = "y".repeat(150 * 1024);
        assert_eq!(
            refused(fx.command(&app, &user, "skills.draft", json!({"scope":{"kind":"Workspace"},"instructionId":epsilon["id"],"expectedRevision":epsilon["revision"],"name":"epsilon","content":fx.upload(&user, &big)}))),
            "InvalidArgument"
        );
        applied(fx.command(&app, &user, "skills.draft", json!({"scope":{"kind":"Workspace"},"instructionId":epsilon["id"],"expectedRevision":epsilon["revision"],"name":"epsilon","content":fx.upload(&user, "Do epsilon well.")})));
        std::fs::remove_dir_all(fx.harness.join("epsilon")).unwrap();
        // A creation that would take the harness root past what discovery reads is refused, so
        // the existing harness skills stay editable.
        // An agent draft adds no directory, so the root's room is checked again when it is
        // activated: here another entry filled the root in between.
        let present = std::fs::read_dir(&fx.harness).unwrap().count();
        for i in present..511 {
            std::fs::create_dir(fx.harness.join(format!("filler-{i}"))).unwrap();
        }
        let late = applied(fx.command(&app, &agent, "skills.draft", json!({"scope":{"kind":"Workspace"},"name":"late","content":fx.upload(&agent, "Do it late.")})));
        assert!(!fx.harness.join("late").exists());
        std::fs::create_dir(fx.harness.join("filler-last")).unwrap();
        let proposal = applied(fx.command(&app, &agent, "skills.propose", json!({"instructionId":late["id"],"expectedRevision":"1","contentDigest":digest_of(&late)})));
        let decision = serde_json::to_vec(&json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,
            "requestKey":fx.h.ids.next_id(IdKind::Link),"body":{"kind":"approvals.record_human_decision",
            "proposalId":proposal["id"],"expectedRevision":proposal["revision"],"contentDigest":proposal["contentDigest"],
            "decision":"Approve","rationale":review_reason(&fx,&app,&user,&proposal,"Reviewed")}})).unwrap();
        applied(app.record_human_decision(&user, &decision).unwrap());
        app.approval_resumes().tick().await.unwrap();
        // The approved activation is refused for lack of room: nothing is written or effective.
        assert!(!fx.harness.join("late").exists());
        assert!(!app.effective_skills().unwrap().skills.iter().any(|s| s.name == "late"));
        assert_eq!(
            refused(fx.command(&app, &user, "skills.draft", json!({"scope":{"kind":"Workspace"},"name":"overflow","content":fx.upload(&user, "one too many")}))),
            "Conflict"
        );
        assert!(!fx.harness.join("overflow").exists());
        // Unknown roots are refused, not ignored.
        assert_eq!(
            fx.query(&app, &user, "skills.discover", json!({"scope":{"kind":"Workspace"},"rootIds":["elsewhere"],"page":{"limit":5}}))
                .unwrap_err()["code"],
            "InvalidArgument"
        );
        app.shutdown().await;
    });
}

#[test]
fn an_agent_reading_a_binary_skill_resource_receives_a_handle() {
    use devworks_core::{
        protocol::records::ArtifactReadContent, protocol::results::OperationResult,
        services::artifacts::lifecycle::StreamRefusal,
    };
    use std::io::Read;

    let fx = Fx::new();
    let bytes = b"binary skill fixture sentinel\x00\xff";
    write_skill(
        &fx.shared,
        "binary-skill",
        &[("SKILL.md", "A skill with a binary resource.")],
    );
    std::fs::write(fx.shared.join("binary-skill/payload.bin"), bytes).unwrap();
    runtime().block_on(async {
        let (user, _, reviewer) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        confirm_observed(&fx, &app, &user).await;
        let page = discover(&fx, &app, &reviewer);
        let skill = find(&page, "binary-skill", "shared");
        let listed = fx.query_at(&app, &reviewer, "skills.resources", 3, json!({
            "instructionId":skill["id"],"revision":skill["revision"],"page":{"limit":10}
        })).unwrap();
        assert_eq!(listed["items"][0]["path"], "payload.bin");
        let reference = &listed["items"][0]["artifact"];
        let frame = serde_json::to_vec(&json!({
            "protocol":"1.0-draft.1","queryId":"read-binary-skill",
            "query":{"kind":"Read","artifactId":reference["artifactId"],"versionId":reference["versionId"]},"limit":1
        })).unwrap();
        let reply = app.query(&reviewer, "artifacts.read", &frame).unwrap();
        assert!(!serde_json::to_string(&reply).unwrap().contains("binary skill fixture sentinel"));
        let DomainQueryReply::Result { result: OperationResult::ArtifactsRead {
            value: ArtifactReadContent::Binary { artifact, stream_id, first_byte, byte_length, .. },
        }, .. } = reply else { panic!("expected a principal-bound binary result"); };
        assert_eq!(&json!(artifact), reference);
        assert_eq!(artifact.sha256.as_str(), devworks_core::fingerprint::sha256_hex(bytes));
        assert_eq!(first_byte.get(), 0);
        assert_eq!(byte_length.get(), bytes.len() as i64);
        let authority = NativeAuthority { store: fx.store.clone(), clock: fx.h.clock() };
        let mut captured = Vec::new();
        app.artifacts().open_stream(&authority, &*fx.store, &reviewer, &stream_id)
            .unwrap().read_to_end(&mut captured).unwrap();
        assert_eq!(captured, bytes);
        assert!(matches!(app.artifacts().open_stream(&authority, &*fx.store, &user, &stream_id), Err(StreamRefusal::NotFound)));
        assert!(devworks_core::registry::find("artifacts.read_stream").is_none());
        app.shutdown().await;
    });
}

#[test]
fn a_person_disables_and_re_enables_a_skill_without_losing_it() {
    let fx = Fx::new();
    write_skill(&fx.shared, "alpha", &[("SKILL.md", "shared alpha")]);
    write_skill(&fx.shared, "beta", &[("SKILL.md", "shared beta")]);
    runtime().block_on(async {
        let (user, agent, _reviewer) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        confirm_observed(&fx, &app, &user).await;
        let names = |app: &Runtime| -> Vec<String> {
            app.effective_skills()
                .unwrap()
                .skills
                .iter()
                .map(|s| s.name.clone())
                .collect()
        };
        assert_eq!(names(&app), ["alpha", "beta"]);
        let before = app.effective_skills().unwrap().digest;
        let page = discover(&fx, &app, &user);
        let alpha = find(&page, "alpha", "shared").clone();
        let toggle = |ctx: &InvocationContext, enabled: bool, expected: &Value| {
            fx.command_at(
                &app,
                ctx,
                "skills.set_enabled",
                8,
                json!({"instructionId":alpha["id"],"expectedRevision":expected,"enabled":enabled}),
            )
        };
        // An agent is refused, and nothing changes.
        assert_eq!(
            refused(toggle(&agent, false, &alpha["revision"])),
            "PermissionDenied"
        );
        assert_eq!(names(&app), ["alpha", "beta"]);
        // A stale revision is refused.
        assert_eq!(
            refused(toggle(&user, false, &json!("99"))),
            "RevisionConflict"
        );
        // A person disables it: it leaves the agents' effective skills but stays listed, with
        // its history.
        let disabled = applied(toggle(&user, false, &alpha["revision"]));
        assert!(labels(&disabled).contains(&"disabled".into()), "{disabled}");
        assert_eq!(names(&app), ["beta"]);
        assert_ne!(app.effective_skills().unwrap().digest, before);
        let page = discover(&fx, &app, &agent);
        let listed = find(&page, "alpha", "shared");
        assert!(labels(listed).contains(&"disabled".into()));
        assert!(labels(listed).contains(&"inactive".into()));
        let history = fx
            .query(
                &app,
                &agent,
                "skills.history",
                json!({"instructionId":alpha["id"],"page":{"limit":10}}),
            )
            .unwrap();
        assert_eq!(history["items"].as_array().unwrap().len(), 1);
        // Disabling again changes nothing.
        let again = applied(toggle(&user, false, &alpha["revision"]));
        assert!(labels(&again).contains(&"disabled".into()));
        // Re-enabling restores it, at the same revision.
        let enabled = applied(toggle(&user, true, &alpha["revision"]));
        assert!(!labels(&enabled).contains(&"disabled".into()), "{enabled}");
        assert_eq!(names(&app), ["alpha", "beta"]);
        assert_eq!(app.effective_skills().unwrap().digest, before);
        let adoption = read(&*fx.store, |snapshot| {
            snapshot.history().page(
                &EventFilter::Aggregate {
                    kind: "eval_adoption".into(),
                    id: alpha["id"].as_str().unwrap().into(),
                },
                0,
                100,
            )
        });
        let disabled = adoption
            .events
            .iter()
            .find(|event| event.payload["provenance"] == "InstructionDisabled")
            .unwrap();
        let reenabled = adoption
            .events
            .iter()
            .find(|event| event.payload["provenance"] == "InstructionEnabled")
            .unwrap();
        let marker = devworks_core::fingerprint::canonical_digest_or_text(
            &json!({"enabled":false,"item":alpha["id"]}),
        );
        assert_eq!(disabled.payload["subject"]["candidate"]["content"], marker);
        assert_eq!(
            reenabled.payload["subject"]["baseline"],
            disabled.payload["subject"]["candidate"]
        );
        assert_eq!(
            reenabled.payload["evidence"]["activeInstruction"],
            alpha["id"]
        );
        let page = discover(&fx, &app, &agent);
        assert!(labels(find(&page, "alpha", "shared")).contains(&"effective".into()));
        // The flag survives a sync of the unchanged folders.
        toggle(&user, false, &alpha["revision"]);
        app.instructions().unwrap().sync().unwrap();
        assert_eq!(names(&app), ["beta"]);
    });
}

#[test]
fn a_skill_adoption_binds_the_unicode_matched_fallback() {
    let fx = Fx::new();
    write_skill(&fx.shared, "écho", &[("SKILL.md", "shared instructions")]);
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        confirm_observed(&fx, &app, &user).await;
        let page = discover(&fx, &app, &user);
        let shared = find(&page, "écho", "shared");
        let harness = applied(fx.command(
            &app,
            &user,
            "skills.draft",
            json!({"scope":{"kind":"Workspace"},"name":"Écho","content":fx.upload(&user, "harness instructions")}),
        ));
        let before = app.effective_skills().unwrap();
        assert_eq!(before.skills.len(), 1);
        assert_eq!(before.skills[0].instruction_id.as_str(), harness["id"].as_str().unwrap());
        applied(fx.command_at(
            &app,
            &user,
            "skills.set_enabled",
            8,
            json!({"instructionId":harness["id"],"expectedRevision":harness["revision"],"enabled":false}),
        ));
        let page = read(&*fx.store, |snapshot| {
            snapshot.history().page(
                &EventFilter::Aggregate {
                    kind: "eval_adoption".into(),
                    id: harness["id"].as_str().unwrap().into(),
                },
                0,
                100,
            )
        });
        let adoption = page.events.iter().find(|event| event.payload["provenance"] == "HumanSaved").unwrap();
        assert_eq!(adoption.payload["evidence"]["previousInstruction"], shared["id"]);
        let disable = page.events.iter().find(|event| event.payload["provenance"] == "InstructionDisabled").unwrap();
        assert_eq!(disable.payload["evidence"]["activeInstruction"], shared["id"]);
        assert_eq!(disable.payload["subject"]["candidate"], adoption.payload["subject"]["baseline"]);
        let after = app.effective_skills().unwrap();
        assert_eq!(after.skills.len(), 1);
        assert_eq!(after.skills[0].instruction_id.as_str(), shared["id"].as_str().unwrap());
        app.shutdown().await;
    });
}

#[test]
fn a_person_adopts_skills_in_their_own_session_but_not_in_anothers_or_after_revocation() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, agent, _) = fx.principals();
        let other = principal(&*fx.store, "other-person", PrincipalKind::Human);
        let app = boot(fx.composition()).await.unwrap();
        let start = |who: &InvocationContext| {
            let s = applied(fx.command(
                &app,
                who,
                "sessions.start",
                json!({"scope":{"kind":"Workspace"},"title":"Mine"}),
            ));
            id(s["id"].as_str().unwrap())
        };
        let adoptions = |sid: &devworks_core::protocol::Id| {
            read(&*fx.store, |s| {
                s.history().page(
                    &EventFilter::Aggregate {
                        kind: "session".into(),
                        id: sid.as_str().into(),
                    },
                    0,
                    500,
                )
            })
            .events
            .iter()
            .filter(|e| e.kind == "SkillRevisionsAdopted")
            .count()
        };
        // A person's own chat session records an adoption.
        let mine = start(&user);
        let (_, changed) = app
            .adopt_skills(&user.clone().with_session(mine.clone()), &mine, None)
            .unwrap();
        assert!(changed);
        assert_eq!(adoptions(&mine), 1);
        // Another person, even naming that session, is refused and nothing is recorded.
        assert!(
            app.adopt_skills(&other.clone().with_session(mine.clone()), &mine, None)
                .is_err()
        );
        assert_eq!(adoptions(&mine), 1);
        // An agent adopts in its own session until a person revokes its binding.
        let theirs = start(&agent);
        let in_theirs = agent.clone().with_session(theirs.clone());
        app.adopt_skills(&in_theirs, &theirs, None).unwrap();
        assert_eq!(adoptions(&theirs), 1);
        let (u, actor) = (user.clone(), agent.principal().clone());
        write(&*fx.store, move |tx| {
            let revision = tx.authority().principal(&actor)?.unwrap().revision;
            devworks_core::authority::service::revoke_principal(tx, &u, &actor, revision)
                .map(|_| ())
                .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
        })
        .unwrap();
        assert!(app.adopt_skills(&in_theirs, &theirs, None).is_err());
        assert_eq!(adoptions(&theirs), 1);
    });
}

#[test]
fn agent_skill_changes_take_effect_only_through_exact_human_approval() {
    let fx = Fx::new();
    write_skill(
        &fx.shared,
        "alpha",
        &[
            ("SKILL.md", "Do alpha."),
            ("scripts/run.sh", "#!/bin/sh\n"),
            ("bin/tool", "ELF"),
        ],
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            fx.shared.join("alpha/bin/tool"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::set_permissions(
            fx.shared.join("alpha/scripts/run.sh"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
    }
    let shared_before = tree(&fx.shared);
    runtime().block_on(async {
        let (user, agent, reviewer) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        confirm_observed(&fx, &app, &user).await;
        let shared = find(&discover(&fx, &app, &agent), "alpha", "shared").clone();
        // Revision 3 of skills.resources reports each resource's execute permission.
        let located = fx
            .query_at(&app, &agent, "skills.resources", 3, json!({"instructionId":shared["id"],"revision":shared["revision"],"page":{"limit":10}}))
            .unwrap();
        let flags: Vec<_> = located["items"].as_array().unwrap().iter().map(|r| (r["path"].as_str().unwrap().to_owned(), r["executable"].as_bool().unwrap())).collect();
        assert_eq!(flags, [("bin/tool".to_owned(), cfg!(unix)), ("scripts/run.sh".to_owned(), false)], "{located}");
        let content = fx.upload(&agent, "Do alpha, improved.");
        // A read-only reviewer cannot author skills.
        assert_eq!(
            refused(fx.command(&app, &reviewer, "skills.draft", json!({"scope":{"kind":"Workspace"},"instructionId":shared["id"],"expectedRevision":"1","name":"alpha","content":fx.upload(&reviewer, "x")}))),
            "PermissionDenied"
        );
        // An agent improvement of a shared skill drafts a harness override; nothing is effective.
        let draft = applied(fx.command(&app, &agent, "skills.draft", json!({"scope":{"kind":"Workspace"},"instructionId":shared["id"],"expectedRevision":"1","name":"alpha","content":content})));
        assert_eq!(draft["approved"], false);
        assert!(labels(&draft).contains(&"origin:harness".into()));
        assert!(labels(&draft).contains(&"state:draft".into()));
        assert_eq!(tree(&fx.shared), shared_before, "shared originals are untouched");
        // The unapproved override is discoverable (to keep editing it with its own revision)
        // but never effective.
        let listed = find(&discover(&fx, &app, &user), "alpha", "harness").clone();
        assert_eq!(listed["id"], draft["id"]);
        assert!(labels(&listed).contains(&"inactive".into()) && labels(&listed).contains(&"state:draft".into()));
        assert!(labels(find(&discover(&fx, &app, &user), "alpha", "shared")).contains(&"effective".into()));
        assert!(!fx.harness.join("alpha").exists());
        assert_eq!(app.effective_skills().unwrap().skills[0].root_id, "skills-shared");
        // Direct activation by the agent is refused: it needs the exact human approval.
        let direct = fx.command(&app, &agent, "skills.rollback", json!({"instructionId":draft["id"],"expectedRevision":"1","targetRevision":"1"}));
        assert!(!matches!(&direct, CommandReply::Recorded{receipt,..} if matches!(receipt.decision, DomainDecision::Applied{..})), "{direct:?}");
        // The revision digest a proposal binds to comes from the public draft record.
        let digest = digest_of(&draft);
        let proposal = applied(fx.command(&app, &agent, "skills.propose", json!({"instructionId":draft["id"],"expectedRevision":"1","contentDigest":digest})));
        assert_eq!(proposal["state"], "Pending");
        assert_eq!(proposal["operationKind"], "skills.rollback");
        assert_eq!(app.effective_skills().unwrap().skills[0].root_id, "skills-shared", "pending proposals change nothing");
        let decision = |p: &Value, verdict: &str| {
            serde_json::to_vec(&json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,
                "requestKey":fx.h.ids.next_id(IdKind::Link),"body":{"kind":"approvals.record_human_decision",
                "proposalId":p["id"],"expectedRevision":p["revision"],"contentDigest":p["contentDigest"],
                "decision":verdict,"rationale":review_reason(&fx,&app,&user,p,"Reviewed the exact skill text")}})).unwrap()
        };
        let mut inadequate:Value=serde_json::from_slice(&decision(&proposal,"Approve")).unwrap();
        inadequate["body"]["rationale"]=json!("Approve this skill.");
        assert_eq!(refused(app.record_human_decision(&user,&serde_json::to_vec(&inadequate).unwrap()).unwrap()),"PermissionDenied");
        applied(app.record_human_decision(&user, &decision(&proposal, "Approve")).unwrap());
        app.approval_resumes().tick().await.unwrap();
        let effective = app.effective_skills().unwrap();
        assert_eq!(effective.skills.len(), 1);
        assert_eq!(effective.skills[0].root_id, "skills-harness");
        let page = discover(&fx, &app, &user);
        assert!(labels(find(&page, "alpha", "harness")).contains(&"effective".into()));
        assert!(labels(find(&page, "alpha", "shared")).contains(&"overridden".into()));
        // The approved override is materialized with the shared skill's resources carried over.
        assert_eq!(
            tree(&fx.harness.join("alpha")),
            [("SKILL.md".to_owned(), b"Do alpha, improved.".to_vec()), ("bin/tool".to_owned(), b"ELF".to_vec()), ("scripts/run.sh".to_owned(), b"#!/bin/sh\n".to_vec())]
        );
        // Execute permissions follow the source, not script detection.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &str| std::fs::metadata(fx.harness.join(p)).unwrap().permissions().mode() & 0o111;
            assert_ne!(mode("alpha/bin/tool"), 0, "a native helper stays executable");
            assert_eq!(mode("alpha/scripts/run.sh"), 0, "a non-executable script stays non-executable");
        }
        assert_eq!(tree(&fx.shared), shared_before);
        let events = read(&*fx.store, |s| s.history().page(&EventFilter::Aggregate{kind:"instruction".into(),id:draft["id"].as_str().unwrap().into()},0,500));
        let kinds: Vec<_> = events.events.iter().map(|e| (e.kind.as_str(), e.actor.0.as_str().to_owned())).collect();
        assert!(kinds.contains(&("InstructionDrafted", "agent".into())), "{kinds:?}");
        assert!(kinds.contains(&("InstructionProposed", "agent".into())));
        assert!(kinds.contains(&("InstructionProposalApproved", "user".into())));
        assert!(kinds.contains(&("InstructionActivated", "agent".into())), "the replay keeps its original actor");
        // Once an override exists, edits go through its identity and revision, never the shared
        // item's, so a concurrent override edit cannot be overwritten silently.
        assert_eq!(
            refused(fx.command(&app, &agent, "skills.draft", json!({"scope":{"kind":"Workspace"},"instructionId":shared["id"],"expectedRevision":"1","name":"alpha","content":fx.upload(&agent, "Another.")}))),
            "Conflict"
        );
        // A rejected proposal leaves the active revision unchanged.
        let item = read(&*fx.store, |s| s.instructions().instruction_item(&id(draft["id"].as_str().unwrap()))).unwrap();
        let second = applied(fx.command(&app, &agent, "skills.draft", json!({"scope":{"kind":"Workspace"},"instructionId":draft["id"],"expectedRevision":item.latest_revision.to_string(),"name":"alpha","content":fx.upload(&agent, "Worse alpha.")})));
        let digest = digest_of(&second);
        let rejected = applied(fx.command(&app, &agent, "skills.propose", json!({"instructionId":second["id"],"expectedRevision":"2","contentDigest":digest})));
        applied(app.record_human_decision(&user, &decision(&rejected, "Reject")).unwrap());
        app.approval_resumes().tick().await.unwrap();
        let revision = read(&*fx.store, |s| s.instructions().instruction_revision(&id(draft["id"].as_str().unwrap()), 2)).unwrap();
        assert_eq!(revision.state, InstructionRevisionState::Rejected);
        assert_eq!(app.effective_skills().unwrap().skills[0].revision, 1);
        assert_eq!(std::fs::read(fx.harness.join("alpha/SKILL.md")).unwrap(), b"Do alpha, improved.");
        // A decided proposal cannot be proposed again, and nobody activates the rejected content.
        let again = fx.command(&app, &agent, "skills.propose", json!({"instructionId":draft["id"],"expectedRevision":"2","contentDigest":digest}));
        assert_eq!(refused(again), "Conflict");
        let latest = read(&*fx.store, |s| s.instructions().instruction_item(&id(draft["id"].as_str().unwrap()))).unwrap().latest_revision;
        assert_eq!(
            refused(fx.command(&app, &user, "skills.rollback", json!({"instructionId":draft["id"],"expectedRevision":latest.to_string(),"targetRevision":"2"}))),
            "ApprovalRequired"
        );
        app.shutdown().await;
    });
}

#[test]
fn deferred_approval_is_rechecked_against_the_current_measurement_before_activation() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user,agent,_)=fx.principals();
        let app=boot(fx.composition()).await.unwrap();
        let draft=applied(fx.command(&app,&agent,"skills.draft",json!({"scope":{"kind":"Workspace"},"name":"deferred","content":fx.upload(&agent,"Use the selected role.")})));
        let propose=||applied(fx.command(&app,&agent,"skills.propose",json!({"instructionId":draft["id"],"expectedRevision":draft["revision"],"contentDigest":digest_of(&draft)})));
        let approve=|proposal:&Value,why:&str|{
            let frame=json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,"requestKey":fx.h.ids.next_id(IdKind::Link),
                "body":{"kind":"approvals.record_human_decision","proposalId":proposal["id"],"expectedRevision":proposal["revision"],"contentDigest":proposal["contentDigest"],"decision":"Approve","rationale":why}});
            app.record_human_decision(&user,&serde_json::to_vec(&frame).unwrap()).unwrap()
        };
        let first=propose();
        let staged_reason=review_reason(&fx,&app,&user,&first,"Confirm this candidate under these measurement inputs");
        applied(fx.command(&app,&user,"roles.draft",json!({"scope":{"kind":"Workspace"},"instructionId":"role-worker","expectedRevision":"1","name":"worker","content":fx.upload(&user,"New role before review.")})));
        assert_eq!(refused(approve(&first,&staged_reason)),"PermissionDenied");
        let reason=review_reason(&fx,&app,&user,&first,"Confirm this candidate under these measurement inputs");
        assert_ne!(staged_reason,reason);
        applied(approve(&first,&reason));
        applied(fx.command(&app,&user,"roles.draft",json!({"scope":{"kind":"Workspace"},"instructionId":"role-worker","expectedRevision":"2","name":"worker","content":fx.upload(&user,"Changed worker instructions.")})));
        app.approval_resumes().tick().await.unwrap();
        assert!(app.effective_skills().unwrap().skills.is_empty());
        let updated=propose();
        assert_ne!(first["id"],updated["id"]);
        assert_eq!(refused(approve(&updated,&reason)),"PermissionDenied");
        let next=review_reason(&fx,&app,&user,&updated,"Confirm the updated comparison");
        assert_ne!(reason.split_once('\n').unwrap().0,next.split_once('\n').unwrap().0);
        applied(approve(&updated,&next));
        app.approval_resumes().tick().await.unwrap();
        assert_eq!(app.effective_skills().unwrap().skills[0].name,"deferred");
        app.shutdown().await;
    });
}

#[test]
fn an_on_disk_skill_change_stays_pending_until_a_person_confirms_it() {
    let fx = Fx::new();
    write_skill(&fx.shared, "alpha", &[("SKILL.md", "Do alpha.")]);
    write_skill(&fx.harness, "gamma", &[("SKILL.md", "Do gamma.")]);
    runtime().block_on(async {
        let (user, agent, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let effective = |app: &Runtime| {
            app.effective_skills()
                .unwrap()
                .skills
                .iter()
                .map(|s| (s.name.clone(), s.revision))
                .collect::<Vec<_>>()
        };
        // A skill folder seen for the first time is recorded but not in effect.
        let page = discover(&fx, &app, &user);
        for (name, origin) in [("alpha", "shared"), ("gamma", "harness")] {
            let record = find(&page, name, origin);
            let l = labels(record);
            assert!(
                l.contains(&"awaiting-confirmation".into()) && l.contains(&"state:draft".into()),
                "{record}"
            );
            assert!(!l.contains(&"active".into()) && record["approved"] == false, "{record}");
        }
        assert_eq!(effective(&app), []);
        let alpha = find(&page, "alpha", "shared").clone();
        let gamma = find(&page, "gamma", "harness").clone();
        // An agent can neither activate nor propose the observed change.
        let direct = fx.command(&app, &agent, "skills.rollback", json!({"instructionId":alpha["id"],"expectedRevision":"1","targetRevision":"1"}));
        assert!(!matches!(&direct, CommandReply::Recorded{receipt,..} if matches!(receipt.decision, DomainDecision::Applied{..})), "{direct:?}");
        assert_eq!(
            refused(fx.command(&app, &agent, "skills.propose", json!({"instructionId":alpha["id"],"expectedRevision":"1","contentDigest":digest_of(&alpha)}))),
            "PermissionDenied"
        );
        assert_eq!(effective(&app), []);
        // The person's confirmation approves and activates it.
        for record in [&alpha, &gamma] {
            let confirmed = confirm_revision(&fx,&app,&user,record).await;
            assert!(labels(&confirmed).contains(&"active".into()) && confirmed["approved"] == true, "{confirmed}");
        }
        assert_eq!(effective(&app), [("alpha".to_owned(), 1), ("gamma".to_owned(), 1)]);
        // A later edit on disk, of a shared and of a harness skill, leaves revision 1 active.
        std::fs::write(fx.shared.join("alpha/SKILL.md"), "Do alpha, edited on disk.").unwrap();
        std::fs::write(fx.harness.join("gamma/SKILL.md"), "Do gamma, edited on disk.").unwrap();
        let page = discover(&fx, &app, &user);
        for (name, origin) in [("alpha", "shared"), ("gamma", "harness")] {
            let record = find(&page, name, origin);
            assert_eq!(record["revision"], "1");
            assert!(labels(record).contains(&"disk-change-pending".into()), "{record}");
            let pending = newest(&fx, &app, &user, &record["id"]);
            assert_eq!(pending["revision"], "2");
            assert!(labels(&pending).contains(&"awaiting-confirmation".into()), "{pending}");
        }
        assert_eq!(effective(&app), [("alpha".to_owned(), 1), ("gamma".to_owned(), 1)]);
        // Repeated syncs record nothing new and never replace the pending harness edit.
        assert_eq!(app.instructions().unwrap().sync().unwrap().observed, 0);
        assert_eq!(std::fs::read(fx.harness.join("gamma/SKILL.md")).unwrap(), b"Do gamma, edited on disk.");
        // Confirming revision 2 activates it, with the person's confirmation in its history.
        for record in [&alpha, &gamma] {
            confirm_revision(&fx,&app,&user,&newest(&fx,&app,&user,&record["id"])).await;
        }
        assert_eq!(effective(&app), [("alpha".to_owned(), 2), ("gamma".to_owned(), 2)]);
        let page = discover(&fx, &app, &user);
        assert!(!labels(find(&page, "alpha", "shared")).contains(&"disk-change-pending".into()));
        assert_eq!(std::fs::read(fx.harness.join("gamma/SKILL.md")).unwrap(), b"Do gamma, edited on disk.");
        let events = read(&*fx.store, |s| s.history().page(&EventFilter::Aggregate{kind:"instruction".into(),id:alpha["id"].as_str().unwrap().into()},0,500));
        let activations: Vec<_> = events.events.iter().filter(|e| e.kind == "InstructionActivated").collect();
        assert_eq!(activations.len(), 2);
        assert!(activations.iter().all(|e| e.actor.0.as_str() == "user" && e.payload["confirmedObservation"] == true));
        app.shutdown().await;
    });
}

/// A save over a pending on-disk edit whose write fails is written by the next sync; an edit
/// made on disk after that save is never replaced.
#[test]
fn a_failed_write_after_a_save_over_a_pending_edit_is_repaired_by_the_next_sync() {
    use std::sync::atomic::Ordering::SeqCst;
    let fx = Fx::new();
    write_skill(&fx.harness, "gamma", &[("SKILL.md", "Do gamma.")]);
    let files = Arc::new(FlakyFiles {
        native: NativeSkillFiles::new(&fx.harness),
        fail: false.into(),
    });
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition_with(files.clone())).await.unwrap();
        confirm_observed(&fx, &app, &user).await;
        let skill = fx.harness.join("gamma/SKILL.md");
        let gamma = find(&discover(&fx, &app, &user), "gamma", "harness").clone();
        // The save's write fails; the folder recovers only when `fail` is cleared.
        let save = |text: &str, expected: &str| {
            files.fail.store(true, SeqCst);
            applied(fx.command(&app, &user, "skills.draft", json!({"scope":{"kind":"Workspace"},"instructionId":gamma["id"],"expectedRevision":expected,"name":"gamma","content":fx.upload(&user, text)})))
        };
        let effective = |app: &Runtime| app.effective_skills().unwrap().skills[0].revision;
        // A pending edit, then a person's save over it whose write fails.
        std::fs::write(&skill, "Edited on disk.").unwrap();
        discover(&fx, &app, &user);
        save("Saved by the person.", "2");
        assert_eq!(effective(&app), 3);
        assert_eq!(std::fs::read(&skill).unwrap(), b"Edited on disk.");
        // Once the folder recovers, the next sync writes the approved revision.
        files.fail.store(false, SeqCst);
        app.instructions().unwrap().sync().unwrap();
        assert_eq!(std::fs::read(&skill).unwrap(), b"Saved by the person.");
        // Another save whose write fails, then an unconfirmed edit before the next sync: the
        // edit is recorded as pending and stays on disk.
        save("Saved again.", "3");
        assert_eq!(effective(&app), 4);
        std::fs::write(&skill, "Edited after the save.").unwrap();
        files.fail.store(false, SeqCst);
        app.instructions().unwrap().sync().unwrap();
        app.instructions().unwrap().sync().unwrap();
        assert_eq!(std::fs::read(&skill).unwrap(), b"Edited after the save.");
        assert_eq!(effective(&app), 4);
        let pending = newest(&fx, &app, &user, &gamma["id"]);
        assert_eq!(pending["revision"], "5");
        assert!(labels(&pending).contains(&"awaiting-confirmation".into()), "{pending}");
        app.shutdown().await;
    });
}

/// A writable agent bound to (and invoking within) its own new project.
#[test]
fn an_unfinished_write_never_replaces_a_directory_holding_uncaptured_files() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let saved = applied(fx.command(&app, &user, "skills.draft", json!({"scope":{"kind":"Workspace"},"name":"delta","content":fx.upload(&user, "Do delta.")})));
        assert!(fx.harness.join("delta/SKILL.md").exists());
        // The activation committed but its write never ran (the process stopped): the item's
        // last write differs from its active revision and still matches what the scan saw.
        let db = rusqlite::Connection::open(fx.h.root.join("workspace.sqlite")).unwrap();
        db.execute(
            "UPDATE instructions SET observed_digest=?1, materialized_digest=?1 WHERE id=?2",
            rusqlite::params!["f".repeat(64), saved["id"].as_str().unwrap()],
        )
        .unwrap();
        // Meanwhile the person removed SKILL.md and kept working in the directory.
        std::fs::remove_file(fx.harness.join("delta/SKILL.md")).unwrap();
        std::fs::write(fx.harness.join("delta/notes.md"), "my uncaptured notes").unwrap();
        // The next sync repairs nothing over those files.
        discover(&fx, &app, &user);
        assert_eq!(std::fs::read(fx.harness.join("delta/notes.md")).unwrap(), b"my uncaptured notes");
        assert!(!fx.harness.join("delta/SKILL.md").exists());
        app.shutdown().await;
    });
}

#[test]
fn a_proposal_with_a_review_over_the_inline_limit_is_readable_and_decidable() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, agent, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let content = fx.upload(&agent, "Do the big thing.");
        let draft = applied(fx.command(&app, &agent, "skills.draft", json!({"scope":{"kind":"Workspace"},"name":"big","content":content})));
        // A resource manifest past the 512 KiB inline review limit: 256 entries with long
        // nested paths, as a deep skill tree on a filesystem with long names records.
        let artifact = &draft["content"];
        let resources: Vec<Value> = (0..256)
            .map(|i| json!({"path": format!("{}/file-{i}.md", vec!["d".repeat(250); 8].join("/")), "artifact": artifact, "executable": false}))
            .collect();
        assert!(serde_json::to_vec(&resources).unwrap().len() > 512 * 1024);
        let db = rusqlite::Connection::open(fx.h.root.join("workspace.sqlite")).unwrap();
        db.execute(
            "UPDATE instruction_revisions SET resources_json=?1 WHERE instruction_id=?2 AND revision=1",
            rusqlite::params![serde_json::to_string(&resources).unwrap(), draft["id"].as_str().unwrap()],
        )
        .unwrap();
        let proposal = applied(fx.command(&app, &agent, "skills.propose", json!({"instructionId":draft["id"],"expectedRevision":"1","contentDigest":digest_of(&draft)})));
        // The stored review points at its complete evidence, so a person can read it ...
        let inspected = fx
            .query(&app, &user, "approvals.inspect", json!({"proposalId":proposal["id"]}))
            .expect("a sealed review is readable");
        assert_eq!(inspected["id"], proposal["id"], "{inspected}");
        // ... and decide it.
        let reject = serde_json::to_vec(&json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,
            "requestKey":fx.h.ids.next_id(IdKind::Link),"body":{"kind":"approvals.record_human_decision",
            "proposalId":proposal["id"],"expectedRevision":proposal["revision"],"contentDigest":proposal["contentDigest"],
            "decision":"Reject","rationale":"Too large to adopt"}})).unwrap();
        applied(app.record_human_decision(&user, &reject).unwrap());
        // An approved oversized review activates through the replayed activation.
        let edit = applied(fx.command(&app, &agent, "skills.draft", json!({"scope":{"kind":"Workspace"},"instructionId":draft["id"],"expectedRevision":"1","name":"big","content":fx.upload(&agent, "Do the big thing, revised.")})));
        assert_eq!(edit["revision"], "2");
        db.execute(
            "UPDATE instruction_revisions SET resources_json=?1 WHERE instruction_id=?2 AND revision=2",
            rusqlite::params![serde_json::to_string(&resources).unwrap(), draft["id"].as_str().unwrap()],
        )
        .unwrap();
        let second = applied(fx.command(&app, &agent, "skills.propose", json!({"instructionId":draft["id"],"expectedRevision":"2","contentDigest":digest_of(&edit)})));
        let approve = serde_json::to_vec(&json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,
            "requestKey":fx.h.ids.next_id(IdKind::Link),"body":{"kind":"approvals.record_human_decision",
            "proposalId":second["id"],"expectedRevision":second["revision"],"contentDigest":second["contentDigest"],
            "decision":"Approve","rationale":review_reason(&fx,&app,&user,&second,"Reviewed the complete manifest")}})).unwrap();
        applied(app.record_human_decision(&user, &approve).unwrap());
        app.approval_resumes().tick().await.unwrap();
        let active = fx.query(&app, &user, "skills.read", json!({"instructionId":draft["id"]})).unwrap();
        assert_eq!(active["revision"], "2", "{active}");
        assert!(labels(&active).contains(&"active".into()), "{active}");
        app.shutdown().await;
    });
}

#[test]
fn skill_history_shows_why_who_which_session_state_and_approval_outcome() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let agent = with_session_in(
            &fx,
            project_agent(&fx, &user, "agent-a", "project-a"),
            "session-a",
            "project-a",
        );
        let in_a = ArtifactScope::Project(ProjectId(id("project-a")));
        let draft_at = |who: &InvocationContext, item: Option<(&Value, &str)>, text: &str, why: Option<&str>| {
            let mut body = json!({"scope":{"kind":"Workspace"},"name":"deploy","content":fx.upload_in(who, text, in_a.clone())});
            if let Some((id, expected)) = item {
                body["instructionId"] = id.clone();
                body["expectedRevision"] = json!(expected);
            }
            if let Some(why) = why {
                body["rationale"] = json!(why);
            }
            applied(fx.command_at(&app, who, "skills.draft", 8, body))
        };
        let decide = |proposal: &Value, verdict: &str| {
            let frame = serde_json::to_vec(&json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,
                "requestKey":fx.h.ids.next_id(IdKind::Link),"body":{"kind":"approvals.record_human_decision",
                "proposalId":proposal["id"],"expectedRevision":proposal["revision"],"contentDigest":proposal["contentDigest"],
                "decision":verdict,"rationale":review_reason(&fx,&app,&user,proposal,"Reviewed")}})).unwrap();
            applied(app.record_human_decision(&user, &frame).unwrap());
        };
        let history = |revision: u32| -> Vec<Value> {
            let id = fx.query(&app, &user, "skills.discover", json!({"scope":{"kind":"Workspace"},"rootIds":[],"page":{"limit":10}})).unwrap()["items"][0]["id"].clone();
            fx.query_at(&app, &user, "skills.history", revision, json!({"instructionId":id,"page":{"limit":10}})).unwrap()["items"].as_array().unwrap().clone()
        };
        // A person's save has no approval; a draft without a rationale still validates.
        let saved = draft_at(&user, None, "Deploy v1.", Some("First version"));
        assert_eq!(saved["revision"], "1");
        let plain = draft_at(&user, Some((&saved["id"], "1")), "Deploy v1, plain.", None);
        assert_eq!(plain["revision"], "2");
        // An agent's draft says why, who made it and in which session.
        let drafted = draft_at(&agent, Some((&saved["id"], "2")), "Deploy v2.", Some("  Add the rollback step  "));
        let rows = history(8);
        assert_eq!(rows.iter().map(|r| r["revision"].as_str().unwrap()).collect::<Vec<_>>(), ["3", "2", "1"]);
        assert_eq!(
            (&rows[0]["rationale"], &rows[0]["author"], &rows[0]["sessionId"], &rows[0]["state"]),
            (&json!("Add the rollback step"), &json!("agent-a"), &json!("session-a"), &json!("Draft")),
            "{}", rows[0]
        );
        assert!(rows[0].get("approvalOutcome").is_none(), "not proposed yet: {}", rows[0]);
        assert_eq!((&rows[1]["author"], &rows[1]["state"], rows[1].get("rationale")), (&json!("user"), &json!("Approved"), None));
        assert_eq!((&rows[2]["rationale"], &rows[2]["state"]), (&json!("First version"), &json!("Approved")));
        assert!(rows[1].get("approvalOutcome").is_none() && rows[2].get("approvalOutcome").is_none(), "a person's save has no approval");
        // Proposed, then approved, then activated.
        let proposal = applied(fx.command(&app, &agent, "skills.propose", json!({"instructionId":drafted["id"],"expectedRevision":"3","contentDigest":digest_of(&drafted)})));
        let top = |rows: Vec<Value>| (rows[0]["state"].clone(), rows[0]["approvalOutcome"].clone());
        assert_eq!(top(history(8)), (json!("Proposed"), json!("Pending")));
        decide(&proposal, "Approve");
        assert_eq!(top(history(8)), (json!("Proposed"), json!("Approved")), "approved, not yet activated");
        app.approval_resumes().tick().await.unwrap();
        assert_eq!(top(history(8)), (json!("Approved"), json!("Approved")));
        // A rejected proposal.
        let worse = draft_at(&agent, Some((&saved["id"], "3")), "Deploy v3.", Some("Skip the checks"));
        let rejected = applied(fx.command(&app, &agent, "skills.propose", json!({"instructionId":worse["id"],"expectedRevision":"4","contentDigest":digest_of(&worse)})));
        decide(&rejected, "Reject");
        app.approval_resumes().tick().await.unwrap();
        let rows = history(8);
        assert_eq!(top(rows.clone()), (json!("Rejected"), json!("Rejected")));
        assert_eq!(rows[0]["rationale"], "Skip the checks");
        // Revision 1 callers never see the new members.
        let old = history(1);
        for row in &old {
            for member in ["author", "sessionId", "rationale", "state", "approvalOutcome"] {
                assert!(row.get(member).is_none(), "{member}: {row}");
            }
        }
        app.shutdown().await;
    });
}

#[test]
fn skill_draft_rationale_is_redacted_checked_and_replies_show_the_approval_outcome() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let agent = with_session_in(
            &fx,
            project_agent(&fx, &user, "agent-a", "project-a"),
            "session-a",
            "project-a",
        );
        let in_a = ArtifactScope::Project(ProjectId(id("project-a")));
        let body = |text: &str, why: &str| json!({"scope":{"kind":"Workspace"},"name":"deploy","rationale":why,"content":fx.upload_in(&agent, text, in_a.clone())});
        // A secret-shaped rationale is refused; an ordinary one is accepted.
        assert_eq!(
            refused(fx.command_at(&app, &agent, "skills.draft", 8, body("Deploy v1.", "use key ghp_0123456789abcdefABCDEF"))),
            "InvalidArgument"
        );
        let drafted = applied(fx.command_at(&app, &agent, "skills.draft", 8, body("Deploy v1.", "Add the deploy steps")));
        // An r1 caller's `rationale` is rejected by strict input validation, not dropped.
        let strict = fx.command_at(&app, &agent, "skills.draft", 1, body("Deploy v1b.", "Add the deploy steps"));
        assert!(matches!(strict, CommandReply::Rejected { .. }) || refused(strict) == "InvalidArgument");
        // Approve and activate, then roll back to the same and to an older revision.
        let proposal = applied(fx.command(&app, &agent, "skills.propose", json!({"instructionId":drafted["id"],"expectedRevision":"1","contentDigest":digest_of(&drafted)})));
        let frame = serde_json::to_vec(&json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,
            "requestKey":fx.h.ids.next_id(IdKind::Link),"body":{"kind":"approvals.record_human_decision",
            "proposalId":proposal["id"],"expectedRevision":proposal["revision"],"contentDigest":proposal["contentDigest"],
            "decision":"Approve","rationale":review_reason(&fx,&app,&user,&proposal,"Reviewed")}})).unwrap();
        applied(app.record_human_decision(&user, &frame).unwrap());
        app.approval_resumes().tick().await.unwrap();
        let same = applied(fx.command_at(&app, &user, "skills.rollback", 8, json!({"instructionId":drafted["id"],"expectedRevision":"1","targetRevision":"1"})));
        assert_eq!(same["approvalOutcome"], "Approved", "{same}");
        let second = applied(fx.command_at(&app, &user, "skills.draft", 8, json!({"scope":{"kind":"Workspace"},"instructionId":drafted["id"],"expectedRevision":"1","name":"deploy","content":fx.upload(&user, "Deploy v2.")})));
        let back = applied(fx.command_at(&app, &user, "skills.rollback", 8, json!({"instructionId":drafted["id"],"expectedRevision":second["revision"],"targetRevision":"1"})));
        assert_eq!((&back["revision"], &back["approvalOutcome"]), (&json!("1"), &json!("Approved")), "{back}");
        app.shutdown().await;
    });
}

/// A lesson the person records in `scope`; returns its claim id.
fn record_lesson(
    fx: &Fx,
    app: &Runtime,
    user: &InvocationContext,
    scope: Value,
    text: &str,
) -> Value {
    let receipt = applied(fx.command_at(app, user, "knowledge.record", 2, json!({"scope":scope,"batch":{
        "entities":[{"clientId":"s","label":text,"entityType":"topic","aliases":[]}],"evidence":[],
        "claims":[{"kind":"Lesson","subjectId":"s","predicate":"lesson","value":text,"confidence":0.8,
            "evidenceIds":[],"tags":["deploy"],"lesson":{"source":"Prompt","applicability":{"activities":[],
            "paths":[],"tools":[],"repositoryIds":[]}}}]}})));
    receipt["claimIds"][0].clone()
}

#[test]
fn a_skill_revision_records_the_lessons_it_came_from_and_both_sides_show_the_link() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let a = with_session_in(&fx, project_agent(&fx, &user, "agent-a", "project-a"), "session-a", "project-a");
        let b = project_agent(&fx, &user, "agent-b", "project-b");
        let in_a = ArtifactScope::Project(ProjectId(id("project-a")));
        let general = record_lesson(&fx, &app, &user, json!({"kind":"Workspace"}), "Run the checks before deploying");
        let of_a = record_lesson(&fx, &app, &user, in_a_scope("project-a"), "Project A deploys on Fridays");
        let of_b = record_lesson(&fx, &app, &user, in_a_scope("project-b"), "Project B never deploys");
        let draft = |who: &InvocationContext, item: Option<(&Value, &str)>, text: &str, lessons: Value| {
            let mut body = json!({"scope":{"kind":"Workspace"},"name":"deploy","content":fx.upload_in(who, text, in_a.clone()),"lessonIds":lessons});
            if let Some((id, expected)) = item {
                body["instructionId"] = id.clone();
                body["expectedRevision"] = json!(expected);
            }
            fx.command_at(&app, who, "skills.draft", 8, body)
        };
        // Lessons the drafter cannot see are refused like lessons that do not exist, and a
        // refused draft stores nothing.
        assert_eq!(refused(draft(&a, None, "Deploy v1.", json!([general, of_b]))), "NotFound", "another project's lesson");
        assert_eq!(refused(draft(&a, None, "Deploy v1.", json!(["no-such-lesson"]))), "NotFound", "an unknown lesson");
        let entity = applied(fx.command_at(&app, &user, "knowledge.record", 2, json!({"scope":{"kind":"Workspace"},"batch":{
            "entities":[{"clientId":"s","label":"Not a lesson","entityType":"topic","aliases":[]}],"evidence":[],
            "claims":[{"kind":"Fact","subjectId":"s","predicate":"states","value":"Deploys are on Fridays","confidence":0.8,"evidenceIds":[],"tags":[]}]}})));
        assert_eq!(refused(draft(&a, None, "Deploy v1.", json!([entity["claimIds"][0]]))), "NotFound", "a claim that is not a lesson");
        assert!(discover(&fx, &app, &user)["items"].as_array().unwrap().iter().all(|r| r["name"] != "deploy"));
        // The draft stores the links, sorted and without repeats, and replies with them.
        let first = applied(draft(&a, None, "Deploy v1.", json!([of_a, general, general])));
        let mut expected = vec![general.clone(), of_a.clone()];
        expected.sort_by(|x, y| x.as_str().cmp(&y.as_str()));
        assert_eq!(first["lessonIds"], json!(expected), "{first}");
        let item = first["id"].clone();
        let stored = read(&*fx.store, |s| s.instructions().instruction_revision_lessons(&id(item.as_str().unwrap()), 1));
        assert_eq!(stored.iter().map(|l| json!(l.as_str())).collect::<Vec<_>>(), expected);
        // A later revision names its own lessons; one that names none records none.
        let second = applied(draft(&a, Some((&item, "1")), "Deploy v2.", json!([of_a])));
        let third = applied(fx.command_at(&app, &a, "skills.draft", 8, json!({"scope":{"kind":"Workspace"},"instructionId":item,"expectedRevision":"2","name":"deploy","content":fx.upload_in(&a, "Deploy v3.", in_a.clone())})));
        assert_eq!((second["lessonIds"].clone(), third.get("lessonIds")), (json!([of_a]), None), "{second} {third}");
        // History at revision 8 returns the lessons of each revision; revision 1 callers never see them.
        let history = |who: &InvocationContext, revision: u32| -> Vec<Value> {
            fx.query_at(&app, who, "skills.history", revision, json!({"instructionId":item,"page":{"limit":10}})).unwrap()["items"].as_array().unwrap().clone()
        };
        let rows = history(&a, 8);
        assert_eq!(rows.iter().map(|r| r["revision"].as_str().unwrap()).collect::<Vec<_>>(), ["3", "2", "1"]);
        assert_eq!((rows[0].get("lessonIds"), &rows[1]["lessonIds"], &rows[2]["lessonIds"]), (None, &json!([of_a]), &json!(expected)), "{rows:?}");
        assert!(history(&a, 1).iter().all(|r| r.get("lessonIds").is_none()));
        let read_at = fx.query_at(&app, &a, "skills.read", 8, json!({"instructionId":item,"revision":"1"})).unwrap();
        assert_eq!(read_at["lessonIds"], json!(expected));
        // The lesson lists the skill revisions that name it, in a read and in the lessons list.
        let lesson_of = |who: &InvocationContext, scope: Value, claim: &Value, revision: u32| -> Value {
            fx.query_at(&app, who, "knowledge.read", revision, json!({"scope":scope,"claimId":claim})).unwrap()["claims"][0]["lesson"].clone()
        };
        let skills = |lesson: &Value| -> Vec<(String, String)> {
            lesson["skills"].as_array().map(|s| s.iter().map(|l| (l["name"].as_str().unwrap().to_owned(), l["revision"].as_str().unwrap().to_owned())).collect()).unwrap_or_default()
        };
        let shown = lesson_of(&a, in_a_scope("project-a"), &of_a, 8);
        assert_eq!(skills(&shown), [("deploy".into(), "1".into()), ("deploy".into(), "2".into())], "{shown}");
        assert_eq!(skills(&lesson_of(&a, json!({"kind":"Workspace"}), &general, 8)), [("deploy".into(), "1".into())]);
        let listed = fx.query_at(&app, &a, "knowledge.tagged_lessons", 8, json!({"scope":in_a_scope("project-a"),"tags":["deploy"],"page":{"limit":10}})).unwrap();
        let listed_skills: Vec<usize> = listed["items"].as_array().unwrap().iter().map(|c| skills(&c["lesson"]).len()).collect();
        assert_eq!(listed_skills.iter().sum::<usize>(), 3, "{listed}");
        // The bundle reads show the skills too: the primary claim of a claim bundle and the claims
        // of an entity bundle (a graph path).
        let query = |claim: Option<&Value>, entity: Option<&Value>| json!({
            "entityIds": entity.map(|e| vec![e.clone()]).unwrap_or_default(),
            "claimIds": claim.map(|c| vec![c.clone()]).unwrap_or_default(),
            "predicates": [], "tags": [], "states": [], "maxDepth": 1, "page": {"limit": 10},
            "entityLimit": 10, "claimLimit": 10, "evidenceLimit": 10, "neighborLimit": 10,
            "includeSuperseded": false, "includeConflicts": true,
            "includeSupersessionChain": false, "includeEvidence": false});
        let in_project = in_a_scope("project-a");
        let claim_bundle = fx.query_at(&app, &a, "knowledge.claim_bundle", 8, json!({"scope":in_project,"query":query(Some(&of_a), None)})).unwrap();
        let primary = claim_bundle["claims"].as_array().unwrap().iter().find(|c| c["id"] == of_a).unwrap();
        assert_eq!(skills(&primary["lesson"]), [("deploy".into(), "1".into()), ("deploy".into(), "2".into())], "{claim_bundle}");
        let subject = primary["subjectId"].clone();
        let entity_bundle = fx.query_at(&app, &a, "knowledge.entity_bundle", 8, json!({"scope":in_project,"query":query(None, Some(&subject))})).unwrap();
        let in_graph = entity_bundle["claims"].as_array().unwrap().iter().find(|c| c["id"] == of_a).unwrap();
        assert_eq!(skills(&in_graph["lesson"]).len(), 2, "{entity_bundle}");
        assert_eq!(skills(&lesson_of(&a, in_a_scope("project-a"), &of_a, 2)), []);
        assert!(lesson_of(&a, in_a_scope("project-a"), &of_a, 2).get("skills").is_none());
        // A search page at revision 30 carries the skills (revision 8) and the retrieval mode; the
        // same claim read at revision 2 has neither, and at revision 1 no lesson (revision 2).
        let search_at = |revision: u32| fx.query_at(&app, &a, "knowledge.search", revision, json!({"scope":in_a_scope("project-a"),
            "text":"fridays","tags":[],"kinds":[],"page":{"limit":10},"entityLimit":10,"claimLimit":10})).unwrap();
        let found = |page: &Value| page["items"].as_array().unwrap().iter().find(|c| c["id"] == of_a).cloned().unwrap();
        let current = search_at(30);
        assert_eq!(skills(&found(&current)["lesson"]).len(), 2, "{current}");
        assert_eq!(current["mode"], "LexicalOnly", "{current}");
        let second = search_at(2);
        assert!(found(&second)["lesson"].is_object(), "{second}");
        assert!(found(&second)["lesson"].get("skills").is_none(), "{second}");
        assert!(second.get("mode").is_none() && second.get("workLimited").is_none(), "{second}");
        let first = search_at(1);
        assert!(found(&first).get("lesson").is_none() && found(&first).get("lifecycle").is_none(), "{first}");
        // Another project sees neither the confined drafts nor the lessons of project A.
        assert_eq!(skills(&lesson_of(&b, json!({"kind":"Workspace"}), &general, 8)), []);
        // A person's save is a workspace revision everyone can read. It names both lessons, and
        // each viewer is shown the skill in the lessons they may read and the lessons they may see.
        let fourth = applied(fx.command_at(&app, &user, "skills.draft", 8, json!({"scope":{"kind":"Workspace"},"instructionId":item,"expectedRevision":"3","name":"deploy","content":fx.upload(&user, "Deploy v4."),"lessonIds":[of_a,general]})));
        assert_eq!(fourth["lessonIds"], json!(expected), "{fourth}");
        assert_eq!(skills(&lesson_of(&b, json!({"kind":"Workspace"}), &general, 8)), [("deploy".into(), "4".into())]);
        assert_eq!(skills(&lesson_of(&user, in_a_scope("project-a"), &of_a, 8)), [("deploy".into(), "1".into()), ("deploy".into(), "2".into()), ("deploy".into(), "4".into())]);
        let seen_by_b = history(&b, 8);
        assert_eq!(seen_by_b.len(), 1, "{seen_by_b:?}");
        assert_eq!(seen_by_b[0]["lessonIds"], json!([general]), "a lesson of project A is not shown to project B");
        assert_eq!(history(&user, 8)[0]["lessonIds"], json!(expected));
        app.shutdown().await;
    });
}

fn in_a_scope(project: &str) -> Value {
    json!({"kind":"Project","projectId":project})
}

fn project_agent(
    fx: &Fx,
    user: &InvocationContext,
    name: &str,
    project: &str,
) -> InvocationContext {
    let agent = principal(&*fx.store, name, PrincipalKind::Agent);
    let (u, actor, p) = (
        user.clone(),
        agent.principal().clone(),
        ProjectId(id(project)),
    );
    let (pid, title) = (p.clone(), project.to_owned());
    write(&*fx.store, move |tx| {
        tx.projects().insert_project(&StoredProject {
            id: pid.clone(),
            name: title.clone(),
            description: String::new(),
            lifecycle: "Active".into(),
            revision: 1,
            scope_revision: 1,
            created_at_ms: T0,
            updated_at_ms: T0,
            archived_at_ms: None,
            deleted_at_ms: None,
            archive_epoch: 0,
            archive_stop_pending: false,
        })?;
        bind_principal(
            tx,
            &u,
            NewPrincipalBinding {
                actor,
                kind: PrincipalKind::Agent,
                role: Some(AgentRole::Worker),
                project_id: Some(pid),
                tool_families: None,
                bound_by: u.principal().clone(),
            },
            None,
        )
        .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
    })
    .unwrap();
    agent.with_lineage(Some(p), None, None)
}

#[test]
fn a_project_agents_skill_draft_is_confined_to_its_project_until_a_person_approves_it() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let a = project_agent(&fx, &user, "agent-a", "project-a");
        let b = project_agent(&fx, &user, "agent-b", "project-b");
        let in_a = ArtifactScope::Project(ProjectId(id("project-a")));
        let names = |page: &Value| -> Vec<String> {
            page["items"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap().to_owned()).collect()
        };
        let code = |r: Result<Value, Value>| r.expect_err("refused")["code"].as_str().unwrap().to_owned();
        let artifact_scope = |content: &Value| {
            let artifact = id(content["artifactId"].as_str().unwrap());
            read(&*fx.store, |s| s.artifacts().artifact(&artifact)).unwrap().scope
        };
        // A project-confined agent drafts a new workspace skill: it is recorded, confined to its
        // project, and its text lives in a project-scoped artifact.
        let draft = applied(fx.command(&app, &a, "skills.draft", json!({"scope":{"kind":"Workspace"},"name":"deploy","content":fx.upload_in(&a, "Project A deploy steps.", in_a.clone())})));
        assert!(labels(&draft).contains(&"state:draft".into()));
        assert_eq!(artifact_scope(&draft["content"]), in_a);
        let item_id = draft["id"].clone();
        // Project B cannot find, read, list the history of, or list the resources of it.
        assert!(!names(&discover(&fx, &app, &b)).contains(&"deploy".to_owned()));
        assert_eq!(code(fx.query(&app, &b, "skills.read", json!({"instructionId":item_id}))), "NotFound");
        assert_eq!(code(fx.query(&app, &b, "skills.history", json!({"instructionId":item_id,"page":{"limit":10}}))), "NotFound");
        assert_eq!(code(fx.query(&app, &b, "skills.resources", json!({"instructionId":item_id,"revision":"1","page":{"limit":10}}))), "NotFound");
        // Taking the same name is a conflict that does not name the hidden item.
        let taken = fx.command(&app, &b, "skills.draft", json!({"scope":{"kind":"Workspace"},"name":"deploy","content":fx.upload_in(&b, "B text", ArtifactScope::Project(ProjectId(id("project-b"))))}));
        let taken = serde_json::to_value(&taken).unwrap();
        assert_eq!(taken.pointer("/receipt/decision/fault/code").and_then(Value::as_str), Some("Conflict"), "{taken}");
        assert!(taken.pointer("/receipt/decision/fault/targetId").is_none_or(Value::is_null), "{taken}");
        // Its own project and the person see it.
        assert!(names(&discover(&fx, &app, &a)).contains(&"deploy".to_owned()));
        assert!(names(&discover(&fx, &app, &user)).contains(&"deploy".to_owned()));
        // The proposal's review is scoped to project A, like the draft.
        let proposal = applied(fx.command(&app, &a, "skills.propose", json!({"instructionId":item_id,"expectedRevision":"1","contentDigest":digest_of(&draft)})));
        let approval = read(&*fx.store, |s| s.decisions().approval(&id(proposal["id"].as_str().unwrap()))).unwrap();
        assert_eq!(approval.scope, ConfigScope::Project(ProjectId(id("project-a"))));
        assert_eq!(code(fx.query(&app, &b, "skills.read", json!({"instructionId":item_id}))), "NotFound");
        // Once the person approves, the skill is a normal workspace skill everyone can read.
        let decision = serde_json::to_vec(&json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,
            "requestKey":fx.h.ids.next_id(IdKind::Link),"body":{"kind":"approvals.record_human_decision",
            "proposalId":proposal["id"],"expectedRevision":proposal["revision"],"contentDigest":proposal["contentDigest"],
            "decision":"Approve","rationale":review_reason(&fx,&app,&user,&proposal,"Reviewed")}})).unwrap();
        applied(app.record_human_decision(&user, &decision).unwrap());
        app.approval_resumes().tick().await.unwrap();
        let seen = fx.query(&app, &b, "skills.read", json!({"instructionId":item_id})).unwrap();
        assert!(labels(&seen).contains(&"active".into()) && labels(&seen).contains(&"effective".into()), "{seen}");
        assert_eq!(artifact_scope(&seen["content"]), ArtifactScope::Workspace);
        assert_eq!(seen["content"]["sha256"], draft["content"]["sha256"], "the same approved bytes");
        assert_eq!(std::fs::read(fx.harness.join("deploy/SKILL.md")).unwrap(), b"Project A deploy steps.");
        let stored = read(&*fx.store, |s| s.instructions().instruction_item(&id(item_id.as_str().unwrap()))).unwrap();
        assert_eq!(stored.confined_project, None);
        // A later edit by project A of the now-shared skill is again confined: B still reads the
        // active revision and sees only that one in history.
        let edit = applied(fx.command(&app, &a, "skills.draft", json!({"scope":{"kind":"Workspace"},"instructionId":item_id,"expectedRevision":"1","name":"deploy","content":fx.upload_in(&a, "A secret change.", in_a.clone())})));
        assert_eq!(edit["revision"], "2");
        assert_eq!(fx.query(&app, &b, "skills.read", json!({"instructionId":item_id})).unwrap()["revision"], "1");
        assert_eq!(code(fx.query(&app, &b, "skills.read", json!({"instructionId":item_id,"revision":"2"}))), "NotFound");
        assert_eq!(code(fx.query(&app, &b, "skills.resources", json!({"instructionId":item_id,"revision":"2","page":{"limit":10}}))), "NotFound");
        let history = |who: &InvocationContext| -> Vec<String> {
            fx.query(&app, who, "skills.history", json!({"instructionId":item_id,"page":{"limit":10}})).unwrap()["items"]
                .as_array().unwrap().iter().map(|r| r["revision"].as_str().unwrap().to_owned()).collect()
        };
        assert_eq!(history(&b), ["1"]);
        assert_eq!(history(&a), ["2", "1"]);
        assert_eq!(history(&user), ["2", "1"]);
        // B cannot propose A's draft either.
        assert_eq!(
            refused(fx.command(&app, &b, "skills.propose", json!({"instructionId":item_id,"expectedRevision":"2","contentDigest":digest_of(&edit)}))),
            "NotFound"
        );
        // A's hidden draft never blocks B: B saves against the revision its own history shows.
        let b_edit = applied(fx.command(&app, &b, "skills.draft", json!({"scope":{"kind":"Workspace"},"instructionId":item_id,"expectedRevision":"1","name":"deploy","content":fx.upload_in(&b, "B change.", ArtifactScope::Project(ProjectId(id("project-b"))))})));
        assert_eq!(b_edit["revision"], "3");
        assert_eq!(history(&b), ["3", "1"]);
        assert_eq!(history(&a), ["2", "1"]);
        // A stale token is still refused.
        assert_eq!(
            refused(fx.command(&app, &b, "skills.draft", json!({"scope":{"kind":"Workspace"},"instructionId":item_id,"expectedRevision":"1","name":"deploy","content":fx.upload_in(&b, "B again.", ArtifactScope::Project(ProjectId(id("project-b"))))}))),
            "RevisionConflict"
        );
        // Events about a confined draft belong to its project.
        let events = read(&*fx.store, |s| s.history().page(&EventFilter::Aggregate{kind:"instruction".into(),id:item_id.as_str().unwrap().into()},0,500));
        let drafted: Vec<_> = events.events.iter().filter(|e| e.kind == "InstructionDrafted").map(|e| e.project_id.clone()).collect();
        assert_eq!(drafted, [Some(ProjectId(id("project-a"))), Some(ProjectId(id("project-a"))), Some(ProjectId(id("project-b"))), ]);
        app.shutdown().await;
    });
}

fn in_project(project: &str) -> Value {
    json!({"kind":"Project","projectId":project})
}
fn project_names(app: &Runtime, project: &str) -> Vec<String> {
    app.effective_skills_in(Some(&ProjectId(id(project))))
        .unwrap()
        .skills
        .iter()
        .map(|s| s.name.clone())
        .collect()
}
fn discover_in(
    fx: &Fx,
    app: &Runtime,
    ctx: &InvocationContext,
    project: &str,
) -> Result<Value, Value> {
    fx.query(
        app,
        ctx,
        "skills.discover",
        json!({"scope":in_project(project),"rootIds":[],"page":{"limit":100}}),
    )
}
fn error_code(r: Result<Value, Value>) -> String {
    r.expect_err("refused")["code"].as_str().unwrap().to_owned()
}

#[test]
fn a_project_skill_is_offered_only_to_agents_working_in_that_project() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let a = project_agent(&fx, &user, "agent-a", "project-a");
        let b = project_agent(&fx, &user, "agent-b", "project-b");
        let in_a = ArtifactScope::Project(ProjectId(id("project-a")));
        let listed = |page: &Value| -> Vec<String> {
            page["items"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap().to_owned()).collect()
        };
        // A person saves a workspace skill and a skill for project A only.
        applied(fx.command(&app, &user, "skills.draft", json!({"scope":{"kind":"Workspace"},"name":"common","content":fx.upload(&user, "Everyone's skill.")})));
        let deploy = applied(fx.command(&app, &user, "skills.draft", json!({"scope":in_project("project-a"),"name":"deploy","content":fx.upload_in(&user, "Project A deploy steps.", in_a.clone())})));
        assert_eq!(deploy["scope"], in_project("project-a"));
        assert!(labels(&deploy).contains(&"active".into()) && deploy["approved"] == true, "{deploy}");
        // It is written to project A's own store, never to the workspace skill folder.
        assert_eq!(std::fs::read(fx.projects.join("project-a/deploy/SKILL.md")).unwrap(), b"Project A deploy steps.");
        assert!(!fx.harness.join("deploy").exists());
        // Project A's agents are offered it with the workspace skills; project B's and the
        // workspace are not.
        assert_eq!(project_names(&app, "project-a"), ["common", "deploy"]);
        assert_eq!(project_names(&app, "project-b"), ["common"]);
        assert_eq!(app.effective_skills().unwrap().skills.len(), 1);
        assert_ne!(
            app.effective_skills_in(Some(&ProjectId(id("project-a")))).unwrap().digest,
            app.effective_skills_in(Some(&ProjectId(id("project-b")))).unwrap().digest
        );
        // Listing: project A's scope shows it to A and the person; nothing shows it to B.
        assert!(listed(&discover_in(&fx, &app, &a, "project-a").unwrap()).contains(&"deploy".to_owned()));
        assert!(listed(&discover_in(&fx, &app, &user, "project-a").unwrap()).contains(&"deploy".to_owned()));
        assert!(!listed(&discover(&fx, &app, &a)).contains(&"deploy".to_owned()));
        assert!(!listed(&discover(&fx, &app, &b)).contains(&"deploy".to_owned()));
        assert!(!listed(&discover_in(&fx, &app, &b, "project-b").unwrap()).contains(&"deploy".to_owned()));
        assert_eq!(error_code(discover_in(&fx, &app, &b, "project-a")), "PermissionDenied");
        // Project B cannot read it, its history or its resources by identity.
        let item_id = deploy["id"].clone();
        assert_eq!(error_code(fx.query(&app, &b, "skills.read", json!({"instructionId":item_id}))), "NotFound");
        assert_eq!(error_code(fx.query(&app, &b, "skills.history", json!({"instructionId":item_id,"page":{"limit":10}}))), "NotFound");
        assert_eq!(error_code(fx.query(&app, &b, "skills.resources", json!({"instructionId":item_id,"revision":"1","page":{"limit":10}}))), "NotFound");
        assert_eq!(fx.query(&app, &a, "skills.read", json!({"instructionId":item_id})).unwrap()["name"], "deploy");
        // B can neither edit it nor save a skill into project A.
        let in_b = ArtifactScope::Project(ProjectId(id("project-b")));
        assert_eq!(
            refused(fx.command(&app, &b, "skills.draft", json!({"scope":in_project("project-b"),"instructionId":item_id,"expectedRevision":"1","name":"deploy","content":fx.upload_in(&b, "B text", in_b.clone())}))),
            "NotFound"
        );
        assert_eq!(
            refused(fx.command(&app, &b, "skills.draft", json!({"scope":in_project("project-a"),"name":"other","content":fx.upload_in(&b, "B text", in_b.clone())}))),
            "PermissionDenied"
        );
        // The same name in project B is its own skill, and project A's stays separate.
        applied(fx.command(&app, &user, "skills.draft", json!({"scope":in_project("project-b"),"name":"deploy","content":fx.upload_in(&user, "Project B deploy steps.", in_b)})));
        assert_eq!(std::fs::read(fx.projects.join("project-b/deploy/SKILL.md")).unwrap(), b"Project B deploy steps.");
        let text_of = |project: &str| {
            let set = app.effective_skills_in(Some(&ProjectId(id(project)))).unwrap();
            let skill = set.skills.iter().find(|s| s.name == "deploy").unwrap().clone();
            skill.instruction_id
        };
        assert_ne!(text_of("project-a"), text_of("project-b"));
        // A project's skill takes precedence over a workspace skill of the same name.
        applied(fx.command(&app, &user, "skills.draft", json!({"scope":{"kind":"Workspace"},"name":"deploy","content":fx.upload(&user, "Workspace deploy.")})));
        assert_eq!(text_of("project-a").as_str(), item_id.as_str().unwrap());
        // The person's off switch works on a project skill and changes only that project.
        let toggle = |ctx: &InvocationContext, enabled: bool| {
            fx.command_at(&app, ctx, "skills.set_enabled", 8, json!({"instructionId":item_id,"expectedRevision":"1","enabled":enabled}))
        };
        assert_eq!(refused(toggle(&a, false)), "PermissionDenied");
        assert_eq!(refused(toggle(&b, false)), "PermissionDenied");
        let off = applied(toggle(&user, false));
        assert!(labels(&off).contains(&"disabled".into()), "{off}");
        assert_ne!(text_of("project-a").as_str(), item_id.as_str().unwrap(), "the workspace skill shows through");
        let on = applied(toggle(&user, true));
        assert!(!labels(&on).contains(&"disabled".into()), "{on}");
        assert_eq!(text_of("project-a").as_str(), item_id.as_str().unwrap());
        // A fresh sync records nothing new for what was saved.
        assert_eq!(app.instructions().unwrap().sync().unwrap().observed, 0);
        assert_eq!(project_names(&app, "project-b"), ["common", "deploy"]);
        app.shutdown().await;
    });
}

/// A session of `project` for `ctx` to work in, as a host records one.
fn with_session_in(
    fx: &Fx,
    ctx: InvocationContext,
    name: &str,
    project: &str,
) -> InvocationContext {
    let (sid, actor, p) = (id(name), ctx.principal().clone(), ProjectId(id(project)));
    let (s, conversation) = (sid.clone(), id(&format!("conversation-{name}")));
    write(&*fx.store, move |tx| {
        let now = tx.now_ms();
        tx.sessions().insert_session(&StoredSession {
            id: s,
            conversation_id: conversation,
            agent_id: actor.clone(),
            project_id: Some(p),
            root_id: None,
            title: "Work".into(),
            context_epoch: 0,
            revision: 1,
            created_by: actor,
            created_at_ms: now,
            closed_at_ms: None,
            closed_by: None,
            next_sequence: 1,
            checkpoint_sequence: 0,
        })
    })
    .unwrap();
    ctx.with_session(sid)
}

#[test]
fn an_invocation_with_no_project_reaches_no_projects_skills() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, loose, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let in_a = ArtifactScope::Project(ProjectId(id("project-a")));
        // Creates the projects (and agents bound to them, not used here).
        project_agent(&fx, &user, "agent-a", "project-a");
        project_agent(&fx, &user, "agent-b", "project-b");
        let deploy = applied(fx.command(&app, &user, "skills.draft", json!({"scope":in_project("project-a"),"name":"deploy","content":fx.upload_in(&user, "Project A deploy steps.", in_a.clone())})));
        let item = deploy["id"].clone();
        // An agent with neither a project nor a session project finds, reads and lists nothing.
        let listed = |page: &Value| -> Vec<String> {
            page["items"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap().to_owned()).collect()
        };
        assert!(!listed(&discover(&fx, &app, &loose)).contains(&"deploy".to_owned()));
        assert_eq!(error_code(discover_in(&fx, &app, &loose, "project-a")), "PermissionDenied");
        for op in ["skills.read", "skills.history"] {
            let body = if op == "skills.read" { json!({"instructionId":item}) } else { json!({"instructionId":item,"page":{"limit":10}}) };
            assert_eq!(error_code(fx.query(&app, &loose, op, body)), "NotFound", "{op}");
        }
        assert_eq!(error_code(fx.query(&app, &loose, "skills.resources", json!({"instructionId":item,"revision":"1","page":{"limit":10}}))), "NotFound");
        // It cannot save into project A's scope, nor edit the skill there.
        let upload = fx.upload(&loose, "Loose text");
        assert_eq!(refused(fx.command(&app, &loose, "skills.draft", json!({"scope":in_project("project-a"),"name":"other","content":upload.clone()}))), "PermissionDenied");
        assert_eq!(refused(fx.command(&app, &loose, "skills.draft", json!({"scope":in_project("project-a"),"instructionId":item,"expectedRevision":"1","name":"deploy","content":upload}))), "PermissionDenied");
        assert!(!fx.projects.join("project-a/other").exists());
        // A person keeps access.
        assert_eq!(fx.query(&app, &user, "skills.read", json!({"instructionId":item})).unwrap()["name"], "deploy");
        // A session's project stands in for the invocation's own: a context with no project
        // of its own works in its session's project, and only that one.
        let in_b_session = with_session_in(&fx, loose.clone(), "session-b", "project-b");
        assert_eq!(error_code(fx.query(&app, &in_b_session, "skills.read", json!({"instructionId":item}))), "NotFound");
        assert_eq!(error_code(discover_in(&fx, &app, &in_b_session, "project-a")), "PermissionDenied");
        assert_eq!(refused(fx.command(&app, &in_b_session, "skills.draft", json!({"scope":in_project("project-a"),"name":"other","content":fx.upload_in(&in_b_session, "B text", ArtifactScope::Project(ProjectId(id("project-b"))))}))), "PermissionDenied");
        let in_a_session = with_session_in(&fx, loose.clone(), "session-a", "project-a");
        assert_eq!(fx.query(&app, &in_a_session, "skills.read", json!({"instructionId":item})).unwrap()["name"], "deploy");
        assert!(listed(&discover_in(&fx, &app, &in_a_session, "project-a").unwrap()).contains(&"deploy".to_owned()));
        app.shutdown().await;
    });
}

#[test]
fn a_workspace_listing_shows_a_skill_a_projects_skill_shadows_as_overridden() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let a = project_agent(&fx, &user, "agent-a", "project-a");
        let in_a = ArtifactScope::Project(ProjectId(id("project-a")));
        applied(fx.command(&app, &user, "skills.draft", json!({"scope":{"kind":"Workspace"},"name":"deploy","content":fx.upload(&user, "Workspace deploy.")})));
        let own = applied(fx.command(&app, &user, "skills.draft", json!({"scope":in_project("project-a"),"name":"deploy","content":fx.upload_in(&user, "Project deploy.", in_a)})));
        // The project's agent sees the workspace skill as shadowed; the person, working in no
        // project, sees it in effect.
        let page = discover(&fx, &app, &a);
        let ws = find(&page, "deploy", "harness");
        assert!(labels(ws).contains(&"overridden".into()), "{ws}");
        assert!(page["items"].as_array().unwrap().iter().all(|r| r["id"] != own["id"]), "project skills are listed under their own scope");
        let read = fx.query(&app, &a, "skills.read", json!({"instructionId":ws["id"]})).unwrap();
        assert!(labels(&read).contains(&"overridden".into()), "{read}");
        assert!(labels(find(&discover(&fx, &app, &user), "deploy", "harness")).contains(&"effective".into()));
        app.shutdown().await;
    });
}

#[test]
fn a_project_agents_project_skill_draft_takes_effect_only_after_a_person_approves_it() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let a = project_agent(&fx, &user, "agent-a", "project-a");
        let in_a = ArtifactScope::Project(ProjectId(id("project-a")));
        let draft = applied(fx.command(&app, &a, "skills.draft", json!({"scope":in_project("project-a"),"name":"release","content":fx.upload_in(&a, "Release steps.", in_a)})));
        assert!(labels(&draft).contains(&"state:draft".into()), "{draft}");
        assert_eq!(draft["scope"], in_project("project-a"));
        assert!(project_names(&app, "project-a").is_empty());
        assert!(!fx.projects.join("project-a/release").exists());
        // An agent cannot activate its own draft; its proposal waits for the exact human decision.
        let direct = fx.command(&app, &a, "skills.rollback", json!({"instructionId":draft["id"],"expectedRevision":"1","targetRevision":"1"}));
        assert!(!matches!(&direct, CommandReply::Recorded{receipt,..} if matches!(receipt.decision, DomainDecision::Applied{..})), "{direct:?}");
        let proposal = applied(fx.command(&app, &a, "skills.propose", json!({"instructionId":draft["id"],"expectedRevision":"1","contentDigest":digest_of(&draft)})));
        assert!(project_names(&app, "project-a").is_empty());
        let decision = serde_json::to_vec(&json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,
            "requestKey":fx.h.ids.next_id(IdKind::Link),"body":{"kind":"approvals.record_human_decision",
            "proposalId":proposal["id"],"expectedRevision":proposal["revision"],"contentDigest":proposal["contentDigest"],
            "decision":"Approve","rationale":review_reason(&fx,&app,&user,&proposal,"Reviewed")}})).unwrap();
        applied(app.record_human_decision(&user, &decision).unwrap());
        app.approval_resumes().tick().await.unwrap();
        assert_eq!(project_names(&app, "project-a"), ["release"]);
        assert!(project_names(&app, "project-b").is_empty());
        assert_eq!(std::fs::read(fx.projects.join("project-a/release/SKILL.md")).unwrap(), b"Release steps.");
        app.shutdown().await;
    });
}

#[test]
fn the_review_of_a_project_skill_says_which_workspace_skill_it_shadows() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let a = project_agent(&fx, &user, "agent-a", "project-a");
        let in_a = ArtifactScope::Project(ProjectId(id("project-a")));
        applied(fx.command(&app, &user, "skills.draft", json!({"scope":{"kind":"Workspace"},"name":"deploy","content":fx.upload(&user, "Workspace deploy.")})));
        let summary_for = |name: &str| {
            let draft = applied(fx.command(&app, &a, "skills.draft", json!({"scope":in_project("project-a"),"name":name,"content":fx.upload_in(&a, "Project text.", in_a.clone())})));
            let proposal = applied(fx.command(&app, &a, "skills.propose", json!({"instructionId":draft["id"],"expectedRevision":"1","contentDigest":digest_of(&draft)})));
            read(&*fx.store, |s| s.decisions().approval(&id(proposal["id"].as_str().unwrap()))).unwrap().summary
        };
        let shadowing = summary_for("deploy");
        assert!(shadowing.contains("shadows workspace skill deploy"), "{shadowing}");
        let alone = summary_for("release");
        assert!(!alone.contains("shadows"), "{alone}");
        app.shutdown().await;
    });
}

#[test]
fn a_project_skill_changed_on_disk_stays_pending_until_a_person_confirms_it() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let a = project_agent(&fx, &user, "agent-a", "project-a");
        let b = project_agent(&fx, &user, "agent-b", "project-b");
        let sync = || app.instructions().unwrap().sync().unwrap();
        let skill = || {
            let page = discover_in(&fx, &app, &user, "project-a").unwrap();
            find(&page, "gamma", "harness").clone()
        };
        // A folder first seen in project A's store is recorded, not in effect, and project B
        // never lists it.
        write_skill(&fx.projects.join("project-a"), "gamma", &[("SKILL.md", "Do gamma.")]);
        assert_eq!(sync().observed, 1);
        let first = skill();
        assert_eq!(first["scope"], in_project("project-a"));
        assert!(labels(&first).contains(&"awaiting-confirmation".into()) && labels(&first).contains(&"state:draft".into()), "{first}");
        assert!(project_names(&app, "project-a").is_empty());
        assert_eq!(error_code(fx.query(&app, &b, "skills.read", json!({"instructionId":first["id"]}))), "NotFound");
        // An agent can neither confirm nor propose it.
        assert_eq!(
            refused(fx.command(&app, &a, "skills.propose", json!({"instructionId":first["id"],"expectedRevision":"1","contentDigest":digest_of(&first)}))),
            "PermissionDenied"
        );
        let direct = fx.command(&app, &a, "skills.rollback", json!({"instructionId":first["id"],"expectedRevision":"1","targetRevision":"1"}));
        assert!(!matches!(&direct, CommandReply::Recorded{receipt,..} if matches!(receipt.decision, DomainDecision::Applied{..})), "{direct:?}");
        assert!(project_names(&app, "project-a").is_empty());
        // The person's confirmation puts it in effect for project A only.
        confirm_revision(&fx,&app,&user,&first).await;
        assert_eq!(project_names(&app, "project-a"), ["gamma"]);
        assert!(project_names(&app, "project-b").is_empty());
        // A later edit on disk leaves revision 1 active until it is confirmed too.
        std::fs::write(fx.projects.join("project-a/gamma/SKILL.md"), "Do gamma, edited on disk.").unwrap();
        assert_eq!(sync().observed, 1);
        let pending = skill();
        assert_eq!(pending["revision"], "1");
        assert!(labels(&pending).contains(&"disk-change-pending".into()), "{pending}");
        let newest_revision = newest(&fx, &app, &user, &pending["id"]);
        assert_eq!(newest_revision["revision"], "2");
        assert!(labels(&newest_revision).contains(&"awaiting-confirmation".into()));
        assert_eq!(project_names(&app, "project-a"), ["gamma"]);
        let revision_of = || app.effective_skills_in(Some(&ProjectId(id("project-a")))).unwrap().skills[0].revision;
        assert_eq!(revision_of(), 1);
        // Repeated syncs record nothing and never replace the pending edit.
        assert_eq!(sync().observed, 0);
        assert_eq!(std::fs::read(fx.projects.join("project-a/gamma/SKILL.md")).unwrap(), b"Do gamma, edited on disk.");
        confirm_revision(&fx,&app,&user,&newest_revision).await;
        assert_eq!(revision_of(), 2);
        // Restoring the earlier revision rewrites the folder from the recorded files.
        applied(fx.command(&app, &user, "skills.rollback", json!({"instructionId":first["id"],"expectedRevision":"2","targetRevision":"1"})));
        assert_eq!(revision_of(), 1);
        assert_eq!(std::fs::read(fx.projects.join("project-a/gamma/SKILL.md")).unwrap(), b"Do gamma.");
        // A folder removed on disk is reported missing and leaves the effective set.
        std::fs::remove_dir_all(fx.projects.join("project-a/gamma")).unwrap();
        sync();
        assert!(project_names(&app, "project-a").is_empty());
        assert!(labels(&skill()).contains(&"missing".into()));
        // A folder for a project the store does not have was not made by DevWorks: sync neither
        // records nor deletes it, and says so.
        write_skill(&fx.projects.join("ghost"), "stray", &[("SKILL.md", "Stray.")]);
        let report = sync();
        assert_eq!(report.observed, 0);
        assert!(report.skipped.iter().any(|(name, _)| name == "ghost"), "{report:?}");
        assert_eq!(std::fs::read(fx.projects.join("ghost/stray/SKILL.md")).unwrap(), b"Stray.");
        // A deleted project keeps its rows until a purge, and so keeps its folder: sync leaves
        // both alone (removing the folder is the purge's job).
        write_skill(&fx.projects.join("project-a"), "gamma", &[("SKILL.md", "Do gamma.")]);
        sync();
        let before = skill();
        let stored = read(&*fx.store, |s| s.projects().project(&ProjectId(id("project-a")))).unwrap();
        let mut deleted = stored.clone();
        deleted.lifecycle = "Deleted".into();
        deleted.revision += 1;
        write(&*fx.store, move |tx| tx.projects().update_project(&deleted, stored.revision)).unwrap();
        write_skill(&fx.projects.join("project-a"), "gamma", &[("SKILL.md", "Edited after delete.")]);
        let report = sync();
        assert_eq!(report.observed, 0, "{report:?}");
        assert_eq!(std::fs::read(fx.projects.join("project-a/gamma/SKILL.md")).unwrap(), b"Edited after delete.");
        assert_eq!(skill()["id"], before["id"]);
        assert!(report.skipped.iter().any(|(name, _)| name == "project-a"), "{report:?}");
        app.shutdown().await;
    });
}

#[test]
fn a_project_agents_workspace_role_draft_is_confined_until_approved() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let a = project_agent(&fx, &user, "agent-a", "project-a");
        let b = project_agent(&fx, &user, "agent-b", "project-b");
        let in_a = ArtifactScope::Project(ProjectId(id("project-a")));
        let default = setting(&*fx.store, AgentRole::Worker);
        let draft = applied(fx.command(&app, &a, "roles.draft", json!({"scope":{"kind":"Workspace"},"instructionId":"role-worker","expectedRevision":"1","name":"worker","content":fx.upload_in(&a, "Project A worker rules.", in_a.clone())})));
        assert_eq!(draft["revision"], "2");
        let revisions = |who: &InvocationContext| -> Vec<String> {
            fx.query(&app, who, "roles.history", json!({"instructionId":"role-worker","page":{"limit":10}})).unwrap()["items"]
                .as_array().unwrap().iter().map(|r| r["revision"].as_str().unwrap().to_owned()).collect()
        };
        // Project B keeps reading the active default and never sees A's draft.
        assert_eq!(fx.query(&app, &b, "roles.read", json!({"instructionId":"role-worker"})).unwrap()["revision"], "1");
        let hidden = fx.query(&app, &b, "roles.read", json!({"instructionId":"role-worker","revision":"2"})).expect_err("hidden");
        assert_eq!(hidden["code"], "NotFound");
        assert_eq!(revisions(&b), ["1"]);
        assert_eq!(revisions(&a), ["2", "1"]);
        let proposal = applied(fx.command(&app, &a, "roles.propose", json!({"instructionId":"role-worker","expectedRevision":"2","contentDigest":digest_of(&draft)})));
        let decision = serde_json::to_vec(&json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,
            "requestKey":fx.h.ids.next_id(IdKind::Link),"body":{"kind":"approvals.record_human_decision",
            "proposalId":proposal["id"],"expectedRevision":proposal["revision"],"contentDigest":proposal["contentDigest"],
            "decision":"Approve","rationale":review_reason(&fx,&app,&user,&proposal,"Adopt")}})).unwrap();
        assert_eq!(setting(&*fx.store, AgentRole::Worker), default);
        applied(app.record_human_decision(&user, &decision).unwrap());
        app.approval_resumes().tick().await.unwrap();
        // Approved: the workspace setting changes and project B reads the released revision.
        assert_eq!(setting(&*fx.store, AgentRole::Worker), "Project A worker rules.");
        let seen = fx.query(&app, &b, "roles.read", json!({"instructionId":"role-worker"})).unwrap();
        assert_eq!(seen["revision"], "2");
        let artifact = id(seen["content"]["artifactId"].as_str().unwrap());
        assert_eq!(read(&*fx.store, |s| s.artifacts().artifact(&artifact)).unwrap().scope, ArtifactScope::Workspace);
        assert_eq!(revisions(&b), ["2", "1"]);
        app.shutdown().await;
    });
}

#[test]
fn role_saves_adopt_at_once_and_agent_role_edits_need_approval() {
    let fx = Fx::new();
    runtime().block_on(async {
        let (user, agent, reviewer) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        let default = setting(&*fx.store, AgentRole::Worker);
        let role = fx.query(&app, &agent, "roles.read", json!({"instructionId":"role-worker"})).unwrap();
        assert_eq!(role["revision"], "1");
        assert_eq!(role["approved"], true);
        assert!(labels(&role).contains(&"worker".into()));
        assert_eq!(role["content"]["sha256"], devworks_core::fingerprint::sha256_hex(default.as_bytes()));
        // Retained prompt-editor rules: blank text is refused; an unknown role is not found.
        assert_eq!(
            refused(fx.command(&app, &user, "roles.draft", json!({"scope":{"kind":"Workspace"},"instructionId":"role-worker","expectedRevision":"1","name":"worker","content":fx.upload(&user, "  \n")}))),
            "InvalidArgument"
        );
        assert_eq!(
            refused(fx.command(&app, &user, "roles.draft", json!({"scope":{"kind":"Workspace"},"name":"nobody","content":fx.upload(&user, "x")}))),
            "NotFound"
        );
        let prior_settings = read(&*fx.store, |snapshot| {
            Ok(devworks_core::services::settings::role_instructions(snapshot.configuration(), AgentRole::Worker, None)
                .unwrap()
                .revisions.workspace)
        });
        // A human save is effective at once, through the setting running agents adopt.
        let saved = applied(fx.command(&app, &user, "roles.draft", json!({"scope":{"kind":"Workspace"},"instructionId":"role-worker","expectedRevision":"1","name":"worker","content":fx.upload(&user, "Implement carefully.")})));
        assert_eq!(saved["revision"], "2");
        assert_eq!(setting(&*fx.store, AgentRole::Worker), "Implement carefully.");
        let page = read(&*fx.store, |snapshot| {
            snapshot.history().page(
                &EventFilter::Aggregate {
                    kind: "eval_adoption".into(),
                    id: "role-worker".into(),
                },
                0,
                100,
            )
        });
        let event = page.events.iter().find(|event| event.payload["provenance"] == "HumanSaved").unwrap();
        assert_eq!(event.payload["evidence"]["previousInstruction"], "role-worker");
        assert_eq!(event.payload["evidence"]["previousInstructionRevision"], 1);
        assert_eq!(event.payload["evidence"]["previousInstructionScope"], "workspace");
        assert_eq!(event.payload["evidence"]["previousSettingsRevision"], prior_settings);
        assert_eq!(event.payload["evidence"]["latestInstructionRevision"], 2);
        // Reset to the default restores revision 1 as a new effective setting.
        applied(fx.command(&app, &user, "roles.rollback", json!({"instructionId":"role-worker","expectedRevision":"2","targetRevision":"1"})));
        assert_eq!(setting(&*fx.store, AgentRole::Worker), default);
        // Stale writers are refused instead of overwriting a later edit.
        assert_eq!(
            refused(fx.command(&app, &user, "roles.rollback", json!({"instructionId":"role-worker","expectedRevision":"1","targetRevision":"2"}))),
            "RevisionConflict"
        );
        assert_eq!(
            refused(fx.command(&app, &reviewer, "roles.draft", json!({"scope":{"kind":"Workspace"},"instructionId":"role-worker","expectedRevision":"2","name":"worker","content":fx.upload(&reviewer, "x")}))),
            "PermissionDenied"
        );
        // Role text must satisfy the role setting's rules for every author (here: an embedded NUL).
        assert_eq!(
            refused(fx.command(&app, &agent, "roles.draft", json!({"scope":{"kind":"Workspace"},"instructionId":"role-worker","expectedRevision":"2","name":"worker","content":fx.upload(&agent, "bad\u{0}text")}))),
            "InvalidArgument"
        );
        // An agent edit stays a draft until the exact human approval.
        let draft = applied(fx.command(&app, &agent, "roles.draft", json!({"scope":{"kind":"Workspace"},"instructionId":"role-worker","expectedRevision":"2","name":"worker","content":fx.upload(&agent, "Agent-suggested worker rules.")})));
        assert_eq!(draft["approved"], false);
        assert_eq!(setting(&*fx.store, AgentRole::Worker), default);
        let digest = digest_of(&draft);
        let proposal = applied(fx.command(&app, &agent, "roles.propose", json!({"instructionId":"role-worker","expectedRevision":"3","contentDigest":digest})));
        let decision = serde_json::to_vec(&json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,
            "requestKey":fx.h.ids.next_id(IdKind::Link),"body":{"kind":"approvals.record_human_decision",
            "proposalId":proposal["id"],"expectedRevision":proposal["revision"],"contentDigest":proposal["contentDigest"],
            "decision":"Approve","rationale":review_reason(&fx,&app,&user,&proposal,"Adopt these worker rules")}})).unwrap();
        applied(app.record_human_decision(&user, &decision).unwrap());
        app.approval_resumes().tick().await.unwrap();
        assert_eq!(setting(&*fx.store, AgentRole::Worker), "Agent-suggested worker rules.");
        let history = fx.query(&app, &user, "roles.history", json!({"instructionId":"role-worker","page":{"limit":10}})).unwrap();
        let states: Vec<_> = history["items"].as_array().unwrap().iter().map(|r| (r["revision"].as_str().unwrap().to_owned(), r["approved"].as_bool().unwrap())).collect();
        assert_eq!(states, [("3".into(), true), ("2".into(), true), ("1".into(), true)]);
        // A setting saved elsewhere is observed as a new approved revision.
        let (ctx, store) = (user.clone(), fx.store.clone());
        write(&*store, move |tx| {
            devworks_core::services::settings::mirror_role_instructions(tx, &ctx, &ConfigScope::Workspace, AgentRole::Worker, "Edited in Settings.", json!({"kind":"Saved"}))
                .map(|_| ())
                .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
        })
        .unwrap();
        let current = fx.query(&app, &user, "roles.read", json!({"instructionId":"role-worker"})).unwrap();
        assert_eq!(current["revision"], "4");
        // A project override saved only through settings is discovered and readable, and a
        // first observation that is not the catalog default is not labelled as the default.
        let project = devworks_core::protocol::ProjectId(id("project-a"));
        let (ctx, store, p) = (user.clone(), fx.store.clone(), project.clone());
        write(&*store, move |tx| {
            tx.projects().insert_project(&StoredProject {
                id: p.clone(),
                name: "A".into(),
                description: String::new(),
                lifecycle: "Active".into(),
                revision: 1,
                scope_revision: 1,
                created_at_ms: T0,
                updated_at_ms: T0,
                archived_at_ms: None,
                deleted_at_ms: None,
                archive_epoch: 0,
                archive_stop_pending: false,
            })?;
            devworks_core::services::settings::mirror_role_instructions(tx, &ctx, &ConfigScope::Project(p), AgentRole::Worker, "Project worker rules.", json!({"kind":"Saved"}))
                .map(|_| ())
                .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
        })
        .unwrap();
        let project_id = devworks_core::services::instructions::role_item_id(AgentRole::Worker, &ConfigScope::Project(project.clone()));
        let scoped = user.clone().with_lineage(Some(project), None, None);
        let override_role = fx.query(&app, &scoped, "roles.read", json!({"instructionId":project_id.as_str()})).unwrap();
        assert_eq!(override_role["content"]["sha256"], devworks_core::fingerprint::sha256_hex(b"Project worker rules."));
        let first = read(&*fx.store, |s| s.instructions().instruction_revision(&project_id, 1)).unwrap();
        assert_eq!(first.origin["kind"], "SettingsObserved");
        app.shutdown().await;
    });
}

#[test]
fn provider_contexts_bind_skills_gate_dispatch_and_adopt_changes_at_an_epoch() {
    let fx = Fx::new();
    write_skill(&fx.shared, "alpha", &[("SKILL.md", "Do alpha.")]);
    runtime().block_on(async {
        let (user, _, _) = fx.principals();
        let app = boot(fx.composition()).await.unwrap();
        confirm_observed(&fx, &app, &user).await;
        let base = devworks_core::providers::context::ProviderContext {
            version: 1,
            instructions: vec![devworks_core::providers::context::TextBlock {
                text: "role".into(),
                cache: None,
            }],
            instruction_stamps: vec![],
            skill_stamp: None,
            lesson_stamp: None,
            messages: vec![devworks_core::providers::context::Message {
                role: devworks_core::providers::context::MessageRole::User,
                content: vec![devworks_core::providers::context::ContentBlock::Text {
                    text: "work".into(),
                    cache: None,
                }],
            }],
            parameters: Default::default(),
        };
        // Binding puts the effective skill catalog after the role prefix, stamped exactly.
        let bound = app
            .bind_provider_instructions(&user, base.clone(), &[])
            .unwrap();
        let stamp = bound.skill_stamp.clone().expect("skills bound");
        assert_eq!(stamp.skills[0].name, "alpha");
        assert_eq!(bound.instructions[0].text, "role");
        assert!(
            bound.instructions[1]
                .text
                .contains("- alpha (skills-shared, revision 1")
        );
        let mut forged = bound.clone();
        forged.instructions[1]
            .text
            .push_str("- beta (skills-shared, revision 9)\n");
        assert!(
            forged.validate().is_err(),
            "the catalog block must match its stamp"
        );
        // The dispatch gate accepts the current set and refuses a context without it.
        app.verify_instruction_context(&user, &bound, None).unwrap();
        assert!(
            app.verify_instruction_context(&user, &base, None).is_err(),
            "skills in effect must be bound"
        );
        // A session adopts a changed skill set at an explicit epoch, recorded in its history.
        // Epochs are published by the host for the session's turn.
        let session_id = id("skill-session");
        let host = principal(&*fx.store, "skill-host", PrincipalKind::Host)
            .with_session(session_id.clone());
        let (actor, sid) = (host.principal().clone(), session_id.clone());
        write(&*fx.store, move |tx| {
            let now = tx.now_ms();
            tx.sessions().insert_session(&StoredSession {
                id: sid,
                conversation_id: id("skill-conversation"),
                agent_id: actor.clone(),
                project_id: None,
                root_id: None,
                title: "Skills".into(),
                context_epoch: 0,
                revision: 1,
                created_by: actor,
                created_at_ms: now,
                closed_at_ms: None,
                closed_by: None,
                next_sequence: 1,
                checkpoint_sequence: 0,
            })
        })
        .unwrap();
        let staged = app
            .artifacts()
            .stage_host_bytes(
                &*fx.store,
                &serde_json::to_vec(&bound).unwrap(),
                json!({"fixture":"context"}),
            )
            .unwrap()
            .unwrap();
        let (artifacts, file) = (app.artifacts().clone(), staged.clone());
        let version = write(&*fx.store, move |tx| {
            artifacts.commit_host_bytes(
                tx,
                &file,
                "Context",
                "application/vnd.devworks.provider-context+json",
                json!({"fixture":true}),
            )
        })
        .unwrap();
        app.artifacts().settle_host_bytes(&*fx.store, &staged, true);
        let previous = devworks_core::services::artifacts::version_ref(&version);
        let binding = devworks_core::protocol::provider::NativeBinding {
            connection_id: id("provider"),
            account_revision: devworks_core::protocol::Revision::new(1).unwrap(),
            endpoint_profile: devworks_core::protocol::provider::EndpointProfile::CompatibleChat,
            model_id: id("model"),
            context_epoch: devworks_core::protocol::Counter::new(0).unwrap(),
        };
        let same = app
            .adopt_instruction_epoch(&host, &session_id, &previous, &binding, &[])
            .unwrap();
        assert_eq!(
            same.version_id, previous.version_id,
            "an unchanged skill set keeps the context"
        );
        std::fs::write(fx.shared.join("alpha/SKILL.md"), "Do alpha, revised.").unwrap();
        confirm_observed(&fx, &app, &user).await;
        let adopted = app
            .adopt_instruction_epoch(&host, &session_id, &previous, &binding, &[])
            .unwrap();
        assert_ne!(adopted.version_id, previous.version_id);
        assert!(
            app.verify_instruction_context(&user, &bound, None).is_err(),
            "a context bound to the old skill set is not dispatched"
        );
        let epoch = read(&*fx.store, |s| s.sessions().epoch(&session_id, 1)).unwrap();
        assert_eq!(epoch.reason, "InstructionAdoption");
        let bytes = app
            .artifacts()
            .read_exact(&*fx.store, &host, &adopted, 1024 * 1024)
            .unwrap()
            .0;
        let fresh: devworks_core::providers::context::ProviderContext =
            serde_json::from_slice(&bytes).unwrap();
        assert_eq!(fresh.skill_stamp.as_ref().unwrap().skills[0].revision, 2);
        assert_eq!(fresh.instructions[0].text, "role");
        assert_eq!(
            fresh.instructions.len(),
            2,
            "the old catalog block was replaced, not appended"
        );
        let events = read(&*fx.store, |s| {
            s.history().page(
                &EventFilter::Aggregate {
                    kind: "session".into(),
                    id: session_id.as_str().into(),
                },
                0,
                500,
            )
        });
        let adoption = events
            .events
            .iter()
            .find(|e| e.kind == "SkillRevisionsAdopted")
            .expect("recorded");
        assert_eq!(adoption.payload["transitions"], json!(["alpha"]));
        // A refused transition (here: from a stale epoch) records no adoption.
        std::fs::write(fx.shared.join("alpha/SKILL.md"), "Do alpha, third.").unwrap();
        confirm_observed(&fx, &app, &user).await;
        assert!(
            app.adopt_instruction_epoch(&host, &session_id, &previous, &binding, &[])
                .is_err()
        );
        let events = read(&*fx.store, |s| {
            s.history().page(
                &EventFilter::Aggregate {
                    kind: "session".into(),
                    id: session_id.as_str().into(),
                },
                0,
                500,
            )
        });
        assert_eq!(
            events
                .events
                .iter()
                .filter(|e| e.kind == "SkillRevisionsAdopted")
                .count(),
            1
        );
        app.shutdown().await;
    });
}

#[test]
fn eval_rollback_reaches_the_native_owners_of_first_skills_and_inherited_role_overrides() {
    use devworks_core::services::evals::monitor::{Adoption, RollbackProposal, rollback_proposal};
    let fx = Fx::new();
    runtime().block_on(async {
        let (human,_,_)=fx.principals();
        let mut ports=fx.composition();
        ports.application.settings=Some(devworks_engine::SettingsPorts{
            roles:Arc::new(devworks_core::authority::HostRoles{store:fx.store.clone()}),
            paths:Arc::new(devworks_adapters::paths::FsPathProbe),
        });
        let app=boot(ports).await.unwrap();
        let p=ProjectId(id("project-a"));
        project_agent(&fx,&human,"agent-a",p.0.as_str());
        let scope=ConfigScope::Project(p.clone());
        let apply = |source:&Value| {
            let id=id(source["id"].as_str().unwrap());
            let scope=scope.clone();
            let proposal=write(&*fx.store,move|tx|{
                let event=tx.evals().current_eval_adoption(&id,&scope)?.unwrap();
                let adoption=Adoption::from_event(event)?.unwrap();
                rollback_proposal(tx,&adoption)
            }).unwrap();
            let RollbackProposal::Review{operation,arguments}=proposal else {panic!("{proposal:?}")};
            let revision=devworks_core::registry::find(&operation).unwrap().revisions.iter().max().unwrap().0;
            applied(fx.command_at(&app,&human,&operation,revision,arguments));
            operation
        };
        let draft=|family:&str,scope:Value,name:&str,text:&str|{
            applied(fx.command(&app,&human,&format!("{family}.draft"),json!({"scope":scope,"name":name,"content":fx.upload_in(&human,text,ArtifactScope::Project(p.clone()))})))
        };
        let first=draft("skills",in_project("project-a"),"first-skill","Review this work.");
        assert_eq!(project_names(&app,"project-a"), ["first-skill"]);
        assert_eq!(apply(&first),"skills.set_enabled");
        assert!(project_names(&app,"project-a").is_empty());
        // An override of an existing skill must restore the same effective workspace definition.
        let workspace=applied(fx.command(&app,&human,"skills.draft",json!({"scope":{"kind":"Workspace"},"name":"greeting","content":fx.upload(&human,"Default workspace greeting.")})));
        let local=draft("skills",in_project("project-a"),"greeting","The project greeting.");
        assert_eq!(apply(&local),"skills.set_enabled");
        let effective=app.effective_skills_in(Some(&p)).unwrap();
        assert!(effective.skills.iter().any(|s|s.name=="greeting" && json!(s.instruction_id)==workspace["id"]));

        let inherited=setting(&*fx.store,AgentRole::Worker);
        let worker=draft("roles",in_project("project-a"),"worker","Project-specific worker instructions.");
        let role = || read(&*fx.store,|read|devworks_core::services::settings::role_instructions(read.configuration(),AgentRole::Worker,Some(&p)).map_err(|e|StorageError::InvalidRecord(format!("{e:?}"))));
        assert_eq!(role().text,"Project-specific worker instructions.");
        assert_eq!(apply(&worker),"settings.save_revision");
        assert_eq!(role().text,inherited);
        assert_eq!(ConfigScope::from(&role().source.source_scope),ConfigScope::Workspace);
        app.shutdown().await;
    });
}
