//! The artifact store end to end on the real SQLite store and real managed files: publication
//! through the gateway with receipts, versions, origin links, scope and reviewer/tool policy,
//! crash recovery at every publication step, tombstone-before-unlink with shared blobs, backup
//! pins and readers, quotas, separately authorized export destinations, refused source links
//! and the retained GetAttachment mapping. Deterministic temporary directories; no inference.
use super::{Harness, T0};
use crate::fs::NativeFilesystem;
use crate::fs::artifacts::{NativeArtifactFiles, Step};
use crate::storage::sqlite::{MIGRATION_0006_SHA256, MIGRATIONS, SqliteStore};
use devworks_core::admission::{self, Selection};
use devworks_core::authority::HostAuthority;
use devworks_core::authority::destructive::BlockReason;
use devworks_core::authority::reads::ReadRoot;
use devworks_core::authority::service as auth;
use devworks_core::context::{HostIngress, InvocationContext, PrincipalKind};
use devworks_core::fingerprint::sha256_hex;
use devworks_core::gateway::Gateway;
use devworks_core::ports::files::{
    ArtifactFiles, ArtifactSources, FileFault, ResolvedSource, SourceOrigin, SourceRefusal,
};
use devworks_core::ports::storage::*;
use devworks_core::ports::{
    AuthorityPort, AuthorityRequest, CommandHandler, Preparation, Prepared,
};
use devworks_core::protocol::data::{ArtifactSource, DataScope};
use devworks_core::protocol::provider::{ArtifactRef, Digest};
use devworks_core::protocol::records::{ArtifactReadContent, ArtifactRecord, MutationSummary};
use devworks_core::protocol::results::{
    DomainCommandReply, DomainDecision, DomainQueryReply, OperationResult,
};
use devworks_core::protocol::shared::Subject;
use devworks_core::protocol::{
    ActorId, CommandReply, Counter, DomainErrorCode, DomainFault, Id, OperationState, ProjectId,
    Rejection, RetryAdvice, Revision, RootId,
};
use devworks_core::registry::{AssignmentScope, Mode};
use devworks_core::services::UseCases;
use devworks_core::services::artifacts::lifecycle::{
    ExportRefusal, RecoveryReport, StreamRefusal, VersionResolution, pin_for_backup, release_backup,
};
use devworks_core::services::artifacts::{
    ArtifactService, INTEGRITY_TARGET, QUOTA_TARGET, SHARED_REFERENCES_REMAIN, STAGE_CAPABILITY,
    StageRequest, StagedFile, Staging, version_ref, versions_digest,
};
use devworks_core::services::projects::managed_files::ManagedFileCustody;
use devworks_core::services::settings::SettingsService;
use devworks_core::settings::catalog::{AgentRole, descriptor};
use devworks_test_support::{FaultFiles, FileOp};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

fn id(s: &str) -> Id {
    Id::new(s).unwrap()
}
fn actor(s: &str) -> ActorId {
    ActorId(id(s))
}
fn project(s: &str) -> ProjectId {
    ProjectId(id(s))
}

/// Host source handles: upload tickets, attachments and work-output handles mapped to files
/// beneath one registered read root.
/// A callback run once while a handle is resolved (inside the save's preparation).
type OnResolve = Box<dyn FnOnce() + Send>;

struct Sources {
    root: ReadRoot,
    handles: Mutex<HashMap<String, (String, SourceOrigin)>>,
    on_resolve: Mutex<HashMap<String, OnResolve>>,
}
impl ArtifactSources for Sources {
    fn resolve(
        &self,
        _: &InvocationContext,
        source: &ArtifactSource,
        _: Option<&ProjectId>,
    ) -> Result<ResolvedSource, SourceRefusal> {
        let key = match source {
            ArtifactSource::Upload { ticket_id } => ticket_id,
            ArtifactSource::Attachment { attachment_id } => attachment_id,
            ArtifactSource::WorkOutput { file_handle } => file_handle,
        };
        if key.as_str() == "denied" {
            return Err(SourceRefusal::PermissionDenied);
        }
        let hook = self.on_resolve.lock().unwrap().remove(key.as_str());
        if let Some(hook) = hook {
            hook();
        }
        let handles = self.handles.lock().unwrap();
        let (relative, origin) = handles.get(key.as_str()).ok_or(SourceRefusal::NotFound)?;
        Ok(ResolvedSource {
            root: self.root.clone(),
            relative: relative.clone(),
            origin: origin.clone(),
        })
    }
}

const ACTORS: [(&str, PrincipalKind); 6] = [
    ("user-a", PrincipalKind::Human),
    ("agent-a", PrincipalKind::Agent),
    ("agent-p", PrincipalKind::Agent),
    ("reviewer-a", PrincipalKind::Agent),
    ("agent-t", PrincipalKind::Agent),
    ("agent-b", PrincipalKind::Agent),
];

struct Fx {
    h: Harness,
    store: Arc<SqliteStore>,
    files: Arc<NativeArtifactFiles>,
    svc: Arc<ArtifactService>,
    cases: UseCases,
    sources: Arc<Sources>,
    n: Arc<AtomicU64>,
}

impl Fx {
    fn new() -> Self {
        let h = Harness::new();
        let store = h.store();
        Self::on_store(h, store)
    }

    fn on_store(h: Harness, store: SqliteStore) -> Self {
        let src = h.root.path().with_extension("sources");
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir_all(&src).unwrap();
        let sources = Arc::new(Sources {
            root: ReadRoot {
                identity: crate::fs::identity_at(&src, &std::fs::metadata(&src).unwrap()),
                location: src,
            },
            handles: Mutex::new(HashMap::new()),
            on_resolve: Mutex::new(HashMap::new()),
        });
        let fx = Self::open(h, store, sources, Arc::new(AtomicU64::new(0)));
        {
            use devworks_test_support::seed::{ProjectSeed, WorkSeed};
            devworks_test_support::seed::rows(
                &*fx.store,
                &[
                    ProjectSeed::new("project-a").name("A"),
                    ProjectSeed::new("project-b").name("B"),
                ],
                &[
                    WorkSeed::feature("root-a", "project-a").title("Feature A"),
                    WorkSeed::task("task-a", "project-a", "root-a").title("Task A"),
                    WorkSeed::feature("root-b", "project-b").title("Feature B"),
                ],
            )
            .unwrap();
        }
        fx.write(|tx| {
            for (a, k) in ACTORS {
                tx.actors().register(&actor(a), k, a)?;
            }
            Ok(())
        });
        let user = fx.ctx("user-a", PrincipalKind::Human, None);
        for (who, role, project, tools) in [
            ("agent-a", AgentRole::Worker, None, None),
            ("agent-p", AgentRole::Worker, Some("project-a"), None),
            ("reviewer-a", AgentRole::CodeReviewer, None, None),
            (
                "agent-t",
                AgentRole::Worker,
                None,
                Some(vec!["settings".to_owned()]),
            ),
            ("agent-b", AgentRole::Worker, Some("project-b"), None),
        ] {
            let (by, binding) = (
                user.clone(),
                NewPrincipalBinding {
                    actor: actor(who),
                    kind: PrincipalKind::Agent,
                    role: Some(role),
                    project_id: project.map(self::project),
                    tool_families: tools,
                    bound_by: actor("user-a"),
                },
            );
            fx.write(move |tx| {
                auth::bind_principal(tx, &by, binding, None)
                    .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
            });
        }
        fx
    }

    /// Opens (or reopens, after a simulated crash) the store and the service over the same data
    /// root and source handles.
    fn open(h: Harness, store: SqliteStore, sources: Arc<Sources>, n: Arc<AtomicU64>) -> Self {
        let store = Arc::new(store);
        let files = Arc::new(NativeArtifactFiles::new(
            h.root.path().to_path_buf(),
            h.root.path().with_extension("cache"),
        ));
        let svc = Arc::new(
            ArtifactService::new(
                files.clone(),
                sources.clone(),
                Arc::new(NativeFilesystem::new()),
                h.clock.clone(),
                h.ids.clone(),
            )
            .with_project_previews(Arc::new(ManagedFileCustody::new(store.clone()))),
        );
        let settings = Arc::new(SettingsService {
            roles: Arc::new(devworks_core::authority::HostRoles {
                store: store.clone(),
            }),
            paths: Arc::new(crate::paths::FsPathProbe),
            ids: h.ids.clone(),
        });
        let cases = UseCases::new()
            .with_artifacts(svc.clone())
            .with_settings(settings);
        Self {
            h,
            store,
            files,
            svc,
            cases,
            sources,
            n,
        }
    }

    /// Simulates a process restart: every handle on the store is dropped, then it is reopened.
    fn restart(self) -> Self {
        let Fx {
            h,
            store,
            files,
            svc,
            cases,
            sources,
            n,
        } = self;
        drop((cases, svc, files, store));
        let store = h.store();
        Self::open(h, store, sources, n)
    }

    fn authority(&self) -> HostAuthority<'_> {
        HostAuthority {
            store: &*self.store,
            clock: &*self.h.clock,
            protected_branches: &[],
        }
    }
    fn ctx(&self, who: &str, kind: PrincipalKind, project: Option<&str>) -> InvocationContext {
        let info = self.store.info();
        HostIngress::new(&*self.store)
            .context(
                actor(who),
                kind,
                id("invocation-1"),
                id("ui-main"),
                Counter::new(info.restore_epoch).unwrap(),
                Revision::new(1).unwrap(),
            )
            .with_lineage(project.map(self::project), None, None)
    }
    fn user(&self) -> InvocationContext {
        self.ctx("user-a", PrincipalKind::Human, None)
    }
    /// An agent working on `root-a` in `project-a` within session `session-1`.
    fn worker(&self, who: &str) -> InvocationContext {
        self.ctx(who, PrincipalKind::Agent, Some("project-a"))
            .with_lineage(Some(project("project-a")), Some(RootId(id("root-a"))), None)
            .with_session(id("session-1"))
    }
    fn write<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut dyn WriteTransaction) -> Result<T, StorageError> + Send + 'static,
    ) -> T {
        run_write(&*self.store, WriteOptions::fixture(), f).expect("write")
    }
    fn read<T>(&self, f: impl FnOnce(&dyn ReadSnapshot) -> Result<T, StorageError>) -> T {
        read_snapshot(&*self.store, &ReadOptions::default(), f).expect("read")
    }
    fn key(&self) -> String {
        format!("key-{}", self.n.fetch_add(1, Ordering::SeqCst))
    }

    /// Writes a source file and registers `handle` for it.
    fn source(&self, handle: &str, relative: &str, bytes: &[u8], origin: SourceOrigin) {
        let path = self.sources.root.location.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        self.sources
            .handles
            .lock()
            .unwrap()
            .insert(handle.to_owned(), (relative.to_owned(), origin));
    }

    fn command_with(
        &self,
        ctx: &InvocationContext,
        op: &str,
        frame: Value,
        options: WriteOptions,
    ) -> DomainCommandReply {
        let authority = self.authority();
        let gateway = Gateway {
            authority: &authority,
            store: &*self.store,
            ids: &*self.h.ids,
        };
        self.cases
            .command_with(&gateway, ctx, op, frame.to_string().as_bytes(), options)
            .expect("addressable")
    }
    fn command(&self, ctx: &InvocationContext, op: &str, frame: Value) -> DomainCommandReply {
        self.command_with(ctx, op, frame, WriteOptions::fixture())
    }
    fn query(
        &self,
        ctx: &InvocationContext,
        op: &str,
        query: Value,
        cursor: Option<&str>,
    ) -> DomainQueryReply {
        let authority = self.authority();
        let gateway = Gateway {
            authority: &authority,
            store: &*self.store,
            ids: &*self.h.ids,
        };
        let mut frame =
            json!({"protocol": "1.0-draft.1", "queryId": "q-1", "query": query, "limit": 50});
        if let Some(c) = cursor {
            frame["cursor"] = json!(c);
        }
        self.cases
            .query(&gateway, ctx, op, frame.to_string().as_bytes())
            .expect("addressable")
    }

    fn save_frame(
        &self,
        key: &str,
        project: &str,
        title: &str,
        media: &str,
        source: Value,
        bytes: &[u8],
    ) -> Value {
        json!({"protocol": "1.0-draft.1", "requestKey": key, "command": {
            "kind": "Save", "projectId": project, "title": title, "mediaType": media,
            "source": source, "expectedDigest": sha256_hex(bytes),
            "expectedBytes": bytes.len().to_string()}})
    }
    /// Saves `bytes` (already registered under `handle`) and returns the reply.
    fn save(
        &self,
        ctx: &InvocationContext,
        project: &str,
        title: &str,
        media: &str,
        handle: &str,
        bytes: &[u8],
    ) -> DomainCommandReply {
        let frame = self.save_frame(
            &self.key(),
            project,
            title,
            media,
            json!({"kind": "Upload", "ticketId": handle}),
            bytes,
        );
        self.command(ctx, "artifacts.save", frame)
    }
    /// Registers a source and saves it as the user in `project-a`.
    fn saved(&self, handle: &str, title: &str, media: &str, bytes: &[u8]) -> ArtifactRecord {
        self.source(
            handle,
            &format!("{handle}.bin"),
            bytes,
            SourceOrigin::default(),
        );
        saved(self.save(&self.user(), "project-a", title, media, handle, bytes))
    }
    fn delete(&self, ctx: &InvocationContext, deletion: Value) -> DomainCommandReply {
        self.command(
            ctx,
            "artifacts.delete",
            json!({"protocol": "1.0-draft.1", "requestKey": self.key(), "deletion": deletion}),
        )
    }
    fn reference(
        &self,
        ctx: &InvocationContext,
        r: &ArtifactRef,
        subject: Value,
        expected: i64,
    ) -> DomainCommandReply {
        self.command(
            ctx,
            "artifacts.reference",
            json!({"protocol": "1.0-draft.1", "requestKey": self.key(), "command": {
                "kind": "Reference", "artifactId": r.artifact_id, "versionId": r.version_id,
                "subject": subject, "expectedRevision": expected.to_string()}}),
        )
    }
    fn artifact(&self, aid: &Id) -> StoredArtifact {
        let aid = aid.clone();
        self.read(|s| s.artifacts().artifact(&aid)).unwrap()
    }
    fn blob(&self, digest: &str) -> Option<BlobRecord> {
        self.read(|s| s.artifacts().blob(digest))
    }
    /// The file of the generation the blob row names; without a row, any generation of the
    /// digest on disk (or a path that does not exist).
    fn blob_file(&self, digest: &str) -> PathBuf {
        let relative = match self.blob(digest) {
            Some(b) => b.relative_path,
            None => self
                .files
                .stored_files()
                .unwrap()
                .into_iter()
                .find(|(d, _)| d == digest)
                .map_or_else(
                    || "artifacts/none".to_owned(),
                    |(d, g)| self.files.managed_path(&d, &g).unwrap(),
                ),
        };
        self.h.root.join(relative)
    }
    fn events(&self) -> Vec<EventRecord> {
        self.read(|s| {
            s.history()
                .page(&EventFilter::All, 0, 500)
                .map(|p| p.events)
        })
    }
    /// Every staging operation in creation order, whatever history references it.
    fn staging_ops_all(&self) -> Vec<OperationRecord> {
        let ids = self
            .store
            .with_writer_connection(|c| {
                let mut s = super::super::conn::db(c.prepare(
                    "SELECT id FROM operations WHERE capability=?1 ORDER BY created_at,rowid",
                ))?;
                let rows = super::super::conn::db(
                    s.query_map([STAGE_CAPABILITY], |r| r.get::<_, String>(0)),
                )?;
                super::super::conn::db(rows.collect::<Result<Vec<_>, _>>())
            })
            .unwrap();
        ids.into_iter()
            .map(|i| {
                let op = devworks_core::protocol::OperationId(id(&i));
                self.read(|s| s.operations().operation(&op)).unwrap()
            })
            .collect()
    }
    fn staging_ops(&self) -> Vec<OperationRecord> {
        let mut out = Vec::new();
        for e in self.events() {
            if let Some(op) = e.operation_id
                && let Some(rec) = self.read(|s| s.operations().operation(&op))
                && rec.capability == STAGE_CAPABILITY
                && !out.iter().any(|o: &OperationRecord| o.id == rec.id)
            {
                out.push(rec);
            }
        }
        out
    }
}

fn recorded(reply: DomainCommandReply) -> (DomainDecision, bool) {
    match reply {
        CommandReply::Recorded {
            receipt, replayed, ..
        } => (receipt.decision, replayed),
        other => panic!("expected a recorded decision, got {other:?}"),
    }
}
fn applied(reply: DomainCommandReply) -> OperationResult {
    match recorded(reply).0 {
        DomainDecision::Applied { result } | DomainDecision::NoChange { result } => result,
        other => panic!("expected an applied decision, got {other:?}"),
    }
}
fn refused(reply: DomainCommandReply) -> DomainFault {
    match recorded(reply).0 {
        DomainDecision::Refused { fault } => fault,
        other => panic!("expected a refusal, got {other:?}"),
    }
}
fn rejected(reply: DomainCommandReply) -> Rejection {
    match reply {
        CommandReply::Rejected { code, .. } => code,
        other => panic!("expected a rejection, got {other:?}"),
    }
}
fn saved(reply: DomainCommandReply) -> ArtifactRecord {
    match applied(reply) {
        OperationResult::ArtifactsSave { value } => value,
        other => panic!("{other:?}"),
    }
}
fn summary(reply: DomainCommandReply) -> MutationSummary {
    match applied(reply) {
        OperationResult::ArtifactsReference { value }
        | OperationResult::ArtifactsDelete { value } => value,
        other => panic!("{other:?}"),
    }
}
fn result(reply: DomainQueryReply) -> OperationResult {
    match reply {
        DomainQueryReply::Result { result, .. } => result,
        other => panic!("expected a result, got {other:?}"),
    }
}
fn fault(reply: DomainQueryReply) -> DomainFault {
    match reply {
        DomainQueryReply::Rejected { fault, .. } => fault,
        other => panic!("expected a fault, got {other:?}"),
    }
}
fn hex(d: &Digest) -> String {
    String::from(d.clone())
}
fn target(f: &DomainFault) -> &str {
    f.target_kind.as_ref().map_or("", |t| t.0.as_str())
}
fn version_query(kind: &str, r: &ArtifactRef) -> Value {
    json!({"kind": kind, "artifactId": r.artifact_id, "versionId": r.version_id})
}
fn delete_version(r: &ArtifactRef, revision: i64, reference: i64) -> Value {
    json!({"kind": "DeleteVersion", "artifactId": r.artifact_id, "versionId": r.version_id,
        "expectedRevision": revision.to_string(), "expectedReferenceRevision": reference.to_string()})
}

#[test]
fn save_list_read_preview_reference_export_and_delete_through_the_gateway() {
    let fx = Fx::new();
    let text = b"# Findings\n\nAll checks pass.\n";
    fx.source(
        "out-1",
        "worktree/report.md",
        text,
        SourceOrigin {
            repository_id: Some(id("repo-a")),
            repository_revision: Some("0123abcd".into()),
            original_name: Some("report.md".into()),
        },
    );
    let worker = fx.worker("agent-a");
    let frame = fx.save_frame(
        "save-1",
        "project-a",
        "Findings",
        "text/markdown",
        json!({"kind": "WorkOutput", "fileHandle": "out-1"}),
        text,
    );
    let record = saved(fx.command(&worker, "artifacts.save", frame.clone()));
    let r = record.artifact.clone();
    assert_eq!(hex(&r.sha256), sha256_hex(text));
    assert_eq!(r.byte_length.get(), text.len() as i64);
    assert_eq!(record.name.0, "Findings");
    // The same command replays its receipt and stages nothing new.
    let (decision, replayed) = recorded(fx.command(&worker, "artifacts.save", frame.clone()));
    // The replayed receipt carries the record byte for byte (redaction leaves names and digests).
    match decision {
        DomainDecision::Applied {
            result: OperationResult::ArtifactsSave { value },
        } if replayed => {
            assert_eq!(
                serde_json::to_value(&value).unwrap(),
                serde_json::to_value(&record).unwrap()
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(fx.staging_ops().len(), 1);
    assert_eq!(fx.staging_ops()[0].state, OperationState::ObservedComplete);
    // A reused key with different content is an idempotency conflict.
    let mut changed = frame;
    changed["command"]["title"] = json!("Other");
    assert_eq!(
        rejected(fx.command(&worker, "artifacts.save", changed)),
        Rejection::IdempotencyConflict
    );

    // Provenance: producing agent, session, origin work and repository revision.
    let stored = fx.artifact(&r.artifact_id);
    assert_eq!(stored.origin_work_id, Some(RootId(id("root-a"))));
    assert_eq!(stored.provenance["producedBy"], "agent-a");
    assert_eq!(stored.provenance["sessionId"], "session-1");
    assert_eq!(stored.provenance["repositoryRevision"], "0123abcd");

    // Listed in its project, with a cursor-bound page.
    let OperationResult::ArtifactsList { value } = result(fx.query(
        &worker,
        "artifacts.list",
        json!({"kind": "List", "projectId": "project-a"}),
        None,
    )) else {
        panic!()
    };
    assert_eq!(value.items.0.len(), 1);
    assert_eq!(value.items.0[0].artifact.version_id, r.version_id);
    assert!(!value.has_more);

    // Read: bounded inline text.
    match result(fx.query(&worker, "artifacts.read", version_query("Read", &r), None)) {
        OperationResult::ArtifactsRead {
            value:
                ArtifactReadContent::Text {
                    content,
                    truncated,
                    next_byte,
                    ..
                },
        } => {
            assert_eq!(content.0.as_bytes(), text);
            assert!(!truncated);
            assert_eq!(next_byte.get(), text.len() as i64);
        }
        other => panic!("{other:?}"),
    }
    // Preview: a derived text preview whose own ID is readable under the same access rules.
    let OperationResult::ArtifactsPreview { value: p } = result(fx.query(
        &worker,
        "artifacts.preview",
        version_query("Preview", &r),
        None,
    )) else {
        panic!()
    };
    assert!(p.preview.version_id.as_str().starts_with("pv-"));
    assert_eq!(p.artifact.version_id, r.version_id);
    match result(fx.query(
        &worker,
        "artifacts.read",
        version_query("Read", &p.preview),
        None,
    )) {
        OperationResult::ArtifactsRead {
            value: ArtifactReadContent::Text { content, .. },
        } => {
            assert_eq!(content.0.as_bytes(), text)
        }
        other => panic!("{other:?}"),
    }
    // Derived previews are a separate collectible class: collecting them leaves the artifact.
    assert!(fx.svc.collect_derived().unwrap() >= 1);
    assert!(matches!(
        result(fx.query(&worker, "artifacts.read", version_query("Read", &r), None)),
        OperationResult::ArtifactsRead { .. }
    ));

    // Reference to a task: navigation both ways, origin preserved.
    let s = summary(fx.reference(&worker, &r, json!({"kind": "root", "id": "task-a"}), 1));
    assert!(s.changed && s.revision.get() == 2);
    let again = summary(fx.reference(&worker, &r, json!({"kind": "root", "id": "task-a"}), 2));
    assert!(!again.changed, "an identical reference is a no-change");
    let stale = refused(fx.reference(&worker, &r, json!({"kind": "root", "id": "root-a"}), 1));
    assert_eq!(stale.code, DomainErrorCode::RevisionConflict);
    let linked = fx.read(|s| {
        fx.svc
            .linked(s, &worker, &Subject::Root(RootId(id("task-a"))))
    });
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].0.id, r.artifact_id);
    let origin = fx.read(|s| {
        fx.svc
            .linked(s, &worker, &Subject::Root(RootId(id("root-a"))))
    });
    assert_eq!(origin.len(), 1, "the origin link survives reuse");
    let detail = fx
        .read(|s| fx.svc.detail(s, &worker, &r.artifact_id))
        .unwrap();
    assert_eq!(detail.artifact.origin_work_id, Some(RootId(id("root-a"))));
    // Work history navigates to the artifact (root-scoped history events).
    let by_root = fx.read(|s| {
        s.history()
            .page(&EventFilter::Root(RootId(id("task-a"))), 0, 50)
            .map(|p| p.events)
    });
    assert!(
        by_root
            .iter()
            .any(|e| e.kind == "ArtifactReferenced" && e.aggregate_id == r.artifact_id.as_str())
    );
    let OperationResult::ArtifactsList { value } = result(fx.query(
        &worker,
        "artifacts.list",
        json!({"kind": "List", "projectId": "project-a"}),
        None,
    )) else {
        panic!()
    };
    assert_eq!(value.items.0[0].reference_count.get(), 1);

    // Export: a stream handle for the caller, with the original name.
    let OperationResult::ArtifactsExport { value: export } = result(fx.query(
        &worker,
        "artifacts.export",
        version_query("Export", &r),
        None,
    )) else {
        panic!()
    };
    assert_eq!(export.suggested_name.0, "report.md");
    let authority = fx.authority();
    let mut stream = fx
        .svc
        .open_stream(&authority, &*fx.store, &worker, &export.stream_id)
        .unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, text);
    drop(stream);
    // Another principal cannot use the handle.
    assert!(matches!(
        fx.svc
            .open_stream(&authority, &*fx.store, &fx.user(), &export.stream_id),
        Err(StreamRefusal::NotFound)
    ));

    // Delete the version: tombstoned first; new reads fail at once.
    let a = fx.artifact(&r.artifact_id);
    let d = summary(fx.delete(
        &worker,
        delete_version(&r, a.revision, a.reference_revision),
    ));
    assert!(d.changed);
    assert_eq!(
        fault(fx.query(&worker, "artifacts.read", version_query("Read", &r), None)).code,
        DomainErrorCode::NotFound
    );
    assert!(matches!(
        fx.svc
            .open_stream(&authority, &*fx.store, &worker, &export.stream_id),
        Err(StreamRefusal::NotFound)
    ));
    assert_eq!(
        fx.blob(&hex(&r.sha256)).unwrap().state,
        BlobState::UnlinkPending
    );
    assert!(
        fx.blob_file(&hex(&r.sha256)).exists(),
        "unlink follows the tombstone"
    );
    let report = fx.svc.collect(&*fx.store).unwrap();
    assert_eq!(report.unlinked, vec![hex(&r.sha256)]);
    assert!(!fx.blob_file(&hex(&r.sha256)).exists());
    assert_eq!(fx.blob(&hex(&r.sha256)).unwrap().state, BlobState::Unlinked);
    let kinds: Vec<String> = fx.events().into_iter().map(|e| e.kind).collect();
    for k in [
        "ArtifactVersionPublished",
        "ArtifactReferenced",
        "ArtifactVersionDeleted",
        "ArtifactBlobUnlinked",
    ] {
        assert!(kinds.iter().any(|x| x == k), "{k} in {kinds:?}");
    }
    // History is attributed with actor, scope and the staging operation.
    let published = fx
        .events()
        .into_iter()
        .find(|e| e.kind == "ArtifactVersionPublished")
        .unwrap();
    assert_eq!(published.actor, actor("agent-a"));
    assert_eq!(published.project_id, Some(project("project-a")));
    assert_eq!(published.root_id, Some(RootId(id("root-a"))));
    assert!(published.operation_id.is_some());
    assert_eq!(published.payload["repositoryRevision"], "0123abcd");
    assert_eq!(published.payload["digest"], sha256_hex(text));
    assert_eq!(published.payload["title"], "Findings");
    assert_eq!(published.payload["source"]["fileHandle"], "out-1");
}

#[test]
fn assigned_worker_reads_only_own_or_explicitly_referenced_artifacts() {
    let fx = Fx::new();
    devworks_test_support::seed::work(
        &*fx.store,
        &[
            devworks_test_support::seed::WorkSeed::feature("root-c", "project-a")
                .title("Feature C"),
        ],
    )
    .unwrap();
    fx.write(|tx| {
        for (session_id, agent) in [
            ("scope-primary-session", "agent-p"),
            ("scope-worker-session", "agent-a"),
        ] {
            tx.sessions().insert_session(&StoredSession {
                id: id(session_id),
                conversation_id: id(&format!("{session_id}-conversation")),
                agent_id: actor(agent),
                project_id: Some(project("project-a")),
                root_id: Some(RootId(id("root-a"))),
                title: "Artifact scope".into(),
                context_epoch: 0,
                revision: 1,
                created_by: actor("user-a"),
                created_at_ms: T0,
                closed_at_ms: None,
                closed_by: None,
                next_sequence: 1,
                checkpoint_sequence: 0,
            })?;
        }
        for (assignment_id, purpose, work, parent, session_id) in [
            (
                "scope-primary",
                AssignmentPurpose::Primary,
                "root-a",
                None,
                "scope-primary-session",
            ),
            (
                "scope-worker",
                AssignmentPurpose::Child,
                "task-a",
                Some("scope-primary"),
                "scope-worker-session",
            ),
        ] {
            tx.runs().insert_assignment(&StoredAssignment {
                id: devworks_core::protocol::AssignmentId(id(assignment_id)),
                purpose,
                root_id: RootId(id("root-a")),
                work_id: RootId(id(work)),
                parent_id: parent.map(|value| devworks_core::protocol::AssignmentId(id(value))),
                session_id: id(session_id),
                execution_id: None,
                state: AssignmentState::Active,
                generation: 1,
                slot_held: purpose == AssignmentPurpose::Child,
                revision: 1,
                checkpoint: None,
                scope_key: None,
                scope_digest: None,
                plan_revision: None,
                instruction_revision: 0,
                created_at_ms: T0,
            })?;
        }
        tx.runs()
            .insert_agent_assignment_context(&StoredAgentAssignmentContext {
                assignment_id: devworks_core::protocol::AssignmentId(id("scope-worker")),
                project_id: project("project-a"),
                role_id: id("worker"),
                role_instructions: "Work on task A".into(),
                role_revisions: json!({}),
                brief: "Work on task A".into(),
                task_ids: json!(["task-a"]),
                source_checkpoint_id: None,
                created_at_ms: T0,
            })?;
        tx.runs()
            .insert_agent_assignment_context(&StoredAgentAssignmentContext {
                assignment_id: devworks_core::protocol::AssignmentId(id("scope-primary")),
                project_id: project("project-a"),
                role_id: id("coordinator"),
                role_instructions: "Coordinate".into(),
                role_revisions: json!({}),
                brief: "Coordinate".into(),
                task_ids: json!([]),
                source_checkpoint_id: None,
                created_at_ms: T0,
            })
    });
    let boot = fx.store.info().boot_id.clone().unwrap();
    fx.write(move |tx| {
        tx.runs().insert_activation(&StoredActivation {
            id: id("scope-worker-execution"),
            root_id: RootId(id("root-a")),
            boot_id: boot,
            generation: 1,
            phase: ActivationPhase::Running,
            purpose: ActivationPurpose::Implementation,
            owner: Some(id("scope-owner")),
            lease_until_ms: Some(i64::MAX),
            owner_epoch: 1,
            revision: 1,
            attempts: 1,
            ready_at_ms: T0,
            created_at_ms: T0,
            stop_cause: None,
            stop_requested_at_ms: None,
            stop_acknowledged_at_ms: None,
            stopped_at_ms: None,
            outcome: None,
            detail: None,
            plan_revision: None,
        })?;
        let worker_id = devworks_core::protocol::AssignmentId(id("scope-worker"));
        let before = tx.runs().assignment(&worker_id)?.unwrap();
        let mut active = before.clone();
        active.execution_id = Some(id("scope-worker-execution"));
        active.revision += 1;
        tx.runs().update_assignment(&active, before.revision)?;
        let parent_id = devworks_core::protocol::AssignmentId(id("scope-primary"));
        let before = tx.runs().assignment(&parent_id)?.unwrap();
        let mut active = before.clone();
        active.execution_id = Some(id("scope-worker-execution"));
        active.revision += 1;
        tx.runs().update_assignment(&active, before.revision)
    });
    let worker = fx
        .ctx("agent-a", PrincipalKind::Agent, Some("project-a"))
        .with_lineage(
            Some(project("project-a")),
            Some(RootId(id("root-a"))),
            Some(devworks_core::protocol::AssignmentId(id("scope-worker"))),
        )
        .with_session(id("scope-worker-session"))
        .with_activation(id("scope-worker-execution"), 1);
    let sibling_user =
        fx.user()
            .with_lineage(Some(project("project-a")), Some(RootId(id("root-c"))), None);
    fx.source(
        "sibling-source",
        "sibling.txt",
        b"sibling",
        SourceOrigin::default(),
    );
    let sibling = saved(fx.save(
        &sibling_user,
        "project-a",
        "Sibling",
        "text/plain",
        "sibling-source",
        b"sibling",
    ))
    .artifact;
    fx.source(
        "worker-source",
        "worker.txt",
        b"worker",
        SourceOrigin::default(),
    );
    let own = saved(fx.save(
        &worker,
        "project-a",
        "Own",
        "text/plain",
        "worker-source",
        b"worker",
    ))
    .artifact;
    assert!(matches!(
        fx.query(&worker, "artifacts.read", version_query("Read", &own), None),
        DomainQueryReply::Result { .. }
    ));
    assert_eq!(
        fault(fx.query(
            &worker,
            "artifacts.read",
            version_query("Read", &sibling),
            None
        ))
        .code,
        DomainErrorCode::PermissionDenied
    );
    let coordinator = fx
        .ctx("agent-p", PrincipalKind::Agent, Some("project-a"))
        .with_lineage(
            Some(project("project-a")),
            Some(RootId(id("root-a"))),
            Some(devworks_core::protocol::AssignmentId(id("scope-primary"))),
        )
        .with_session(id("scope-primary-session"))
        .with_activation(id("scope-worker-execution"), 1);
    let denied_scope = |ctx: &InvocationContext, operation, mode, frame: Value| {
        let decoded =
            admission::decode(Selection { operation, mode }, frame.to_string().as_bytes()).unwrap();
        let request = AuthorityRequest {
            descriptor: decoded.descriptor,
            binding: decoded.binding,
            effect: decoded.effect,
            action: decoded.action,
            input: &decoded.input,
            fingerprint: &decoded.fingerprint,
        };
        let decision = fx.authority().decide(ctx, &request);
        assert!(
            matches!(
                &decision,
                Err(auth::Denied {
                    reason: devworks_core::authority::DenialReason::OutOfAssignmentScope,
                    ..
                })
            ),
            "{operation}: {decision:?}"
        );
    };
    denied_scope(
        &coordinator,
        "runs.redirect",
        Mode::Command,
        json!({"mode":"Command","protocol":"1.0-draft.1","requestKey":"cross-root-redirect",
            "body":{"kind":"runs.redirect","rootId":"root-a","expectedControlRevision":"1",
            "message":"Inspect attachment","attachments":[sibling.clone()]}}),
    );
    denied_scope(
        &worker,
        "indexing.runs",
        Mode::Query,
        json!({"mode":"Query","protocol":"1.0-draft.1","queryId":"project-index-runs",
            "body":{"kind":"indexing.runs","scope":{"kind":"Project","projectId":"project-a"},
            "page":{"limit":10}}}),
    );
    denied_scope(
        &worker,
        "git.pull_request",
        Mode::Command,
        json!({"protocol":"1.0-draft.1","requestKey":"cross-root-pr",
            "command":{"kind":"OpenPullRequest","repositoryId":"repo-a",
            "headRef":"refs/heads/codex/task-a","baseRef":"refs/heads/main",
            "expectedHead":{"format":"Sha1","hex":"0123456789abcdef0123456789abcdef01234567"},
            "description":sibling.clone()}}),
    );
    let schema = descriptor("tools.overrides").unwrap().schema_ref();
    fx.write(move |tx| {
        tx.configuration().append_revision(
            &ConfigScope::Workspace,
            "settings",
            1,
            1,
            json!({"values":{"tools.overrides":{"schema":schema,"value":{
                "devworks/browser.navigate":true,"devworks/browser.upload":true}}}}),
        )?;
        Ok(())
    });
    denied_scope(
        &worker,
        "browser.navigate",
        Mode::Command,
        json!({"mode":"Command","protocol":"1.0-draft.1","requestKey":"cross-root-browser-page",
            "body":{"kind":"browser.navigate","sessionId":"scope-worker-session",
            "expectedRevision":"1","location":{"kind":"Artifact","artifact":sibling.clone()}}}),
    );
    denied_scope(
        &worker,
        "browser.upload",
        Mode::Command,
        json!({"mode":"Command","protocol":"1.0-draft.1","requestKey":"cross-root-browser-upload",
            "body":{"kind":"browser.upload","node":{"target":{"sessionId":"scope-worker-session",
            "targetId":"browser-target","frameId":"browser-frame","documentRevision":"1"},
            "nodeId":"file-input","snapshotRevision":"1"},"files":[sibling.clone()]}}),
    );
    denied_scope(
        &worker,
        "knowledge.diagnostics",
        Mode::Query,
        json!({"mode":"Query","protocol":"1.0-draft.1","schemaRevision":2,
            "queryId":"cross-root-knowledge-preview","body":{"kind":"knowledge.diagnostics",
            "scope":{"kind":"Project","projectId":"project-a"},
            "importSource":sibling.clone(),"importSchema":{"schemaId":"core/object",
            "revision":"1","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}),
    );
    // An operation whose assignment scope needs its target checked, but whose input the check
    // does not recognise, is outside every assignment: the default is deny.
    let project_read = admission::decode(
        Selection {
            operation: "repositories.list",
            mode: Mode::Query,
        },
        json!({"mode":"Query","protocol":"1.0-draft.1","queryId":"project-repositories",
            "body":{"kind":"repositories.list","scope":{"kind":"Project","projectId":"project-a"},
            "page":{"limit":10}}})
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let decide = |descriptor: &'static devworks_core::registry::OperationDescriptor| {
        fx.authority().decide(
            &worker,
            &AuthorityRequest {
                descriptor,
                binding: project_read.binding,
                effect: project_read.effect,
                action: project_read.action,
                input: &project_read.input,
                fingerprint: &project_read.fingerprint,
            },
        )
    };
    assert_eq!(
        project_read.descriptor.assignment_scope,
        AssignmentScope::Project
    );
    let allowed = decide(project_read.descriptor);
    assert!(allowed.is_ok(), "{allowed:?}");
    let mut unlisted = project_read.descriptor.clone();
    unlisted.assignment_scope = AssignmentScope::Root;
    let refused = decide(Box::leak(Box::new(unlisted)));
    assert!(
        matches!(
            &refused,
            Err(auth::Denied {
                reason: devworks_core::authority::DenialReason::OutOfAssignmentScope,
                ..
            })
        ),
        "{refused:?}"
    );
    let sessions = UseCases::new().with_sessions(Arc::new(
        devworks_core::services::sessions::SessionService::new(fx.h.ids.clone(), fx.store.clone()),
    ));
    let append_attachment = |key: &str, artifact: &ArtifactRef| {
        let authority = fx.authority();
        let gateway = Gateway {
            authority: &authority,
            store: &*fx.store,
            ids: &*fx.h.ids,
        };
        let frame = json!({"protocol":"1.0-draft.1","requestKey":key,
            "sessionId":"scope-worker-session","expectedSessionRevision":"1",
            "content":[{"kind":"Attachment","artifact":artifact}]});
        sessions
            .command(
                &gateway,
                &worker,
                "sessions.append_message",
                frame.to_string().as_bytes(),
            )
            .expect("addressable")
    };
    assert!(matches!(
        append_attachment("sibling-attachment-denied", &sibling),
        DomainCommandReply::Rejected {
            code: Rejection::PermissionDenied,
            ..
        }
    ));
    assert_eq!(
        fx.read(|s| s.sessions().session(&id("scope-worker-session")))
            .unwrap()
            .last_durable_sequence(),
        0
    );
    let blocked_sender = worker.clone();
    let blocked_attachment = sibling.clone();
    assert!(matches!(
        run_write(fx.store.as_ref(), WriteOptions::fixture(), move |tx| {
            Ok(devworks_core::services::agents::post_assignment(
                tx,
                &blocked_sender,
                &devworks_core::operations::agents::MessagesInput {
                    recipient_assignment_id: devworks_core::protocol::AssignmentId(id(
                        "scope-worker",
                    )),
                    message_class: devworks_core::protocol::records::MessageClass::Status,
                    content: devworks_core::protocol::support::BoundedText("Self-send".into()),
                    attachments: devworks_core::protocol::support::BoundedList(vec![
                        blocked_attachment,
                    ]),
                },
            ))
        }),
        Ok(Err(devworks_core::services::kernel::Failure::Refused(
            devworks_core::services::kernel::Refusal {
                code: DomainErrorCode::PermissionDenied,
                ..
            }
        )))
    ));
    assert_eq!(
        fault(fx.query(
            &worker,
            "artifacts.list",
            json!({"kind":"List","projectId":"project-a"}),
            None,
        ))
        .code,
        DomainErrorCode::PermissionDenied
    );
    assert!(matches!(
        fx.delete(&worker, delete_version(&sibling, 1, 1)),
        DomainCommandReply::Rejected {
            code: Rejection::PermissionDenied,
            ..
        }
    ));
    summary(fx.reference(
        &fx.user(),
        &sibling,
        json!({"kind":"assignment","id":"scope-worker"}),
        1,
    ));
    assert!(matches!(
        append_attachment("sibling-attachment-referenced", &sibling),
        DomainCommandReply::Recorded { .. }
    ));
    assert!(matches!(
        fx.query(
            &worker,
            "artifacts.read",
            version_query("Read", &sibling),
            None
        ),
        DomainQueryReply::Result { .. }
    ));
    assert!(matches!(
        fx.delete(&worker, delete_version(&sibling, 1, 2)),
        DomainCommandReply::Rejected {
            code: Rejection::PermissionDenied,
            ..
        }
    ));
    fx.source(
        "delivered-source",
        "delivered.txt",
        b"delivered",
        SourceOrigin::default(),
    );
    let delivered = saved(fx.save(
        &sibling_user,
        "project-a",
        "Delivered",
        "text/plain",
        "delivered-source",
        b"delivered",
    ))
    .artifact;
    assert_eq!(
        fault(fx.query(
            &worker,
            "artifacts.read",
            version_query("Read", &delivered),
            None
        ))
        .code,
        DomainErrorCode::PermissionDenied
    );
    let sender =
        fx.user()
            .with_lineage(Some(project("project-a")), Some(RootId(id("root-a"))), None);
    let attachment = delivered.clone();
    fx.write(move |tx| {
        devworks_core::services::agents::post_assignment(
            tx,
            &sender,
            &devworks_core::operations::agents::MessagesInput {
                recipient_assignment_id: devworks_core::protocol::AssignmentId(id("scope-worker")),
                message_class: devworks_core::protocol::records::MessageClass::Status,
                content: devworks_core::protocol::support::BoundedText("See attachment".into()),
                attachments: devworks_core::protocol::support::BoundedList(vec![attachment]),
            },
        )
        .map_err(|error| StorageError::InvalidRecord(format!("post refused: {error:?}")))
    });
    assert!(matches!(
        fx.query(
            &worker,
            "artifacts.read",
            version_query("Read", &delivered),
            None
        ),
        DomainQueryReply::Result { .. }
    ));
    let coordinator = fx
        .ctx("agent-p", PrincipalKind::Agent, Some("project-a"))
        .with_lineage(
            Some(project("project-a")),
            Some(RootId(id("root-a"))),
            Some(devworks_core::protocol::AssignmentId(id("scope-primary"))),
        )
        .with_session(id("scope-primary-session"))
        .with_activation(id("scope-worker-execution"), 1);
    fx.source(
        "session-delivery-source",
        "session-delivery.txt",
        b"session delivery",
        SourceOrigin::default(),
    );
    let session_delivery = saved(fx.save(
        &sibling_user,
        "project-a",
        "Session delivery",
        "text/plain",
        "session-delivery-source",
        b"session delivery",
    ))
    .artifact;
    assert_eq!(
        fault(fx.query(
            &coordinator,
            "artifacts.read",
            version_query("Read", &session_delivery),
            None
        ))
        .code,
        DomainErrorCode::PermissionDenied
    );
    let delivered_version = session_delivery.version_id.clone();
    fx.write(move |tx| {
        tx.artifacts().add_link(&ArtifactLink {
            version_id: delivered_version,
            subject: SubjectKey::session(&id("scope-primary-session")),
            purpose: LinkPurpose::Reference,
        })
    });
    assert!(matches!(
        fx.query(
            &coordinator,
            "artifacts.read",
            version_query("Read", &session_delivery),
            None
        ),
        DomainQueryReply::Result { .. }
    ));
    assert_eq!(
        fault(fx.query(
            &worker,
            "artifacts.read",
            version_query("Read", &session_delivery),
            None
        ))
        .code,
        DomainErrorCode::PermissionDenied
    );
    let forwarded = session_delivery.clone();
    let sender = coordinator.clone();
    fx.write(move |tx| {
        devworks_core::services::agents::post_assignment(
            tx,
            &sender,
            &devworks_core::operations::agents::MessagesInput {
                recipient_assignment_id: devworks_core::protocol::AssignmentId(id("scope-worker")),
                message_class: devworks_core::protocol::records::MessageClass::Status,
                content: devworks_core::protocol::support::BoundedText(
                    "Use session delivery".into(),
                ),
                attachments: devworks_core::protocol::support::BoundedList(vec![forwarded]),
            },
        )
        .map_err(|error| StorageError::InvalidRecord(format!("post refused: {error:?}")))
    });
    assert!(matches!(
        fx.query(
            &worker,
            "artifacts.read",
            version_query("Read", &session_delivery),
            None
        ),
        DomainQueryReply::Result { .. }
    ));
    fx.source(
        "coordinator-source",
        "coordinator.txt",
        b"coordinator",
        SourceOrigin::default(),
    );
    let from_coordinator = saved(fx.save(
        &coordinator,
        "project-a",
        "Coordinator evidence",
        "text/plain",
        "coordinator-source",
        b"coordinator",
    ))
    .artifact;
    assert_eq!(
        fault(fx.query(
            &worker,
            "artifacts.read",
            version_query("Read", &from_coordinator),
            None
        ))
        .code,
        DomainErrorCode::PermissionDenied
    );
    let coordinator_attachment = from_coordinator.clone();
    fx.write(move |tx| {
        devworks_core::services::agents::post_assignment(
            tx,
            &coordinator,
            &devworks_core::operations::agents::MessagesInput {
                recipient_assignment_id: devworks_core::protocol::AssignmentId(id("scope-worker")),
                message_class: devworks_core::protocol::records::MessageClass::Status,
                content: devworks_core::protocol::support::BoundedText("Use this evidence".into()),
                attachments: devworks_core::protocol::support::BoundedList(vec![
                    coordinator_attachment,
                ]),
            },
        )
        .map_err(|error| StorageError::InvalidRecord(format!("post refused: {error:?}")))
    });
    assert!(matches!(
        fx.query(
            &worker,
            "artifacts.read",
            version_query("Read", &from_coordinator),
            None
        ),
        DomainQueryReply::Result { .. }
    ));
    fx.source(
        "task-evidence-source",
        "task-evidence.txt",
        b"task evidence",
        SourceOrigin::default(),
    );
    let task_evidence = saved(fx.save(
        &sibling_user,
        "project-a",
        "Task evidence",
        "text/plain",
        "task-evidence-source",
        b"task evidence",
    ))
    .artifact;
    summary(fx.reference(
        &fx.user(),
        &task_evidence,
        json!({"kind":"root","id":"task-a"}),
        1,
    ));
    assert!(matches!(
        fx.query(
            &worker,
            "artifacts.read",
            version_query("Read", &task_evidence),
            None
        ),
        DomainQueryReply::Result { .. }
    ));
    let sender = worker.clone();
    fx.write(move |tx| {
        devworks_core::services::agents::post_assignment(
            tx,
            &sender,
            &devworks_core::operations::agents::MessagesInput {
                recipient_assignment_id: devworks_core::protocol::AssignmentId(id("scope-primary")),
                message_class: devworks_core::protocol::records::MessageClass::Evidence,
                content: devworks_core::protocol::support::BoundedText("Task evidence".into()),
                attachments: devworks_core::protocol::support::BoundedList(vec![task_evidence]),
            },
        )
        .map_err(|error| StorageError::InvalidRecord(format!("post refused: {error:?}")))
    });
    // A completed membership handoff keeps the assignment identity and the artifact's
    // original provenance, while moving the live assignment and session to the new root.
    fx.h.raw()
        .execute(
            "UPDATE assignments SET root_id='root-c' WHERE id='scope-worker'",
            [],
        )
        .unwrap();
    fx.h.raw()
        .execute(
            "UPDATE sessions SET root_id='root-c' WHERE id='scope-worker-session'",
            [],
        )
        .unwrap();
    let transferred_worker = worker.clone().with_lineage(
        Some(project("project-a")),
        Some(RootId(id("root-c"))),
        Some(devworks_core::protocol::AssignmentId(id("scope-worker"))),
    );
    assert!(matches!(
        fx.query(
            &transferred_worker,
            "artifacts.read",
            version_query("Read", &own),
            None
        ),
        DomainQueryReply::Result { .. }
    ));
    fx.write(|tx| {
        let id = devworks_core::protocol::AssignmentId(id("scope-worker"));
        let before = tx.runs().assignment(&id)?.unwrap();
        let mut ended = before.clone();
        ended.state = AssignmentState::Completed;
        ended.revision += 1;
        tx.runs().update_assignment(&ended, before.revision)
    });
    assert_eq!(
        fault(fx.query(&worker, "artifacts.read", version_query("Read", &own), None)).code,
        DomainErrorCode::PermissionDenied
    );
}

fn as_failure<T>(
    r: Result<T, devworks_core::services::artifacts::Failure>,
) -> Result<T, StorageError> {
    r.map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
}
fn list(fx: &Fx, ctx: &InvocationContext, p: &str) -> Vec<ArtifactRecord> {
    match result(fx.query(
        ctx,
        "artifacts.list",
        json!({"kind": "List", "projectId": p}),
        None,
    )) {
        OperationResult::ArtifactsList { value } => value.items.0,
        other => panic!("{other:?}"),
    }
}
fn read_text(fx: &Fx, ctx: &InvocationContext, r: &ArtifactRef) -> String {
    match result(fx.query(ctx, "artifacts.read", version_query("Read", r), None)) {
        OperationResult::ArtifactsRead {
            value: ArtifactReadContent::Text { content, .. },
        } => content.0,
        other => panic!("{other:?}"),
    }
}

#[test]
fn versions_are_never_overwritten_and_exact_references_survive() {
    let fx = Fx::new();
    let first = fx.saved("t1", "Notes", "text/plain", b"one").artifact;
    let second = fx.saved("t2", "Notes", "text/plain", b"two").artifact;
    assert_ne!(
        first.artifact_id, second.artifact_id,
        "a save never overwrites"
    );
    // The documents replacement seam appends version 2 to the first artifact.
    let revised = b"one, revised";
    fx.source("t3", "t3.bin", revised, SourceOrigin::default());
    let user = fx.user();
    let env = Preparation::new(&*fx.store, None, None);
    let digest = Digest::try_from(sha256_hex(revised)).unwrap();
    let source = ArtifactSource::Upload {
        ticket_id: id("t3"),
    };
    let request = StageRequest {
        scope: &ArtifactScope::Project(project("project-a")),
        source: &source,
        expected_digest: &digest,
        expected_bytes: revised.len() as i64,
        request_digest: "replace-1",
    };
    let staged = match fx.svc.stage(&env, &user, &request).unwrap() {
        Staging::Staged(s) => s,
        other => panic!("{other:?}"),
    };
    let (svc, aid, ctx, stale) = (
        fx.svc.clone(),
        first.artifact_id.clone(),
        user.clone(),
        staged.clone(),
    );
    // A stale expected revision is a conflict and publishes nothing.
    let conflict = run_write(&*fx.store, WriteOptions::fixture(), move |tx| {
        as_failure(svc.publish_version(
            tx,
            &ctx,
            &aid,
            &Revision::new(7).unwrap(),
            "text/plain",
            &stale,
        ))
    });
    assert!(conflict.is_err());
    let (svc, aid, ctx) = (fx.svc.clone(), first.artifact_id.clone(), user.clone());
    let v2 = fx.write(move |tx| {
        as_failure(svc.publish_version(
            tx,
            &ctx,
            &aid,
            &Revision::new(1).unwrap(),
            "text/plain",
            &staged,
        ))
    });
    assert_eq!(v2.version_no, 2);
    let v2ref = version_ref(&v2);
    let items = list(&fx, &user, "project-a");
    let current = items
        .iter()
        .find(|i| i.artifact.artifact_id == first.artifact_id)
        .unwrap();
    assert_eq!(
        current.artifact.version_id, v2.id,
        "the replacement is current"
    );
    // The exact old reference still reads its own bytes and resolves to itself.
    assert_eq!(read_text(&fx, &user, &first), "one");
    assert_eq!(read_text(&fx, &user, &v2ref), "one, revised");
    let resolve = |r: &ArtifactRef| fx.read(|s| fx.svc.resolve_version(s, &user, r));
    assert!(matches!(resolve(&first), VersionResolution::Available(v) if v.version_no == 1));
    let mut wrong = first.clone();
    wrong.sha256 = second.sha256.clone();
    assert_eq!(
        resolve(&wrong),
        VersionResolution::NotFound,
        "never redirected"
    );
    // Deleting the current version does not reactivate the older one.
    let a = fx.artifact(&first.artifact_id);
    summary(fx.delete(
        &user,
        delete_version(&v2ref, a.revision, a.reference_revision),
    ));
    assert_eq!(fx.artifact(&first.artifact_id).current_version_id, None);
    assert!(
        list(&fx, &user, "project-a")
            .iter()
            .all(|i| i.artifact.artifact_id != first.artifact_id)
    );
    assert!(matches!(
        resolve(&v2ref),
        VersionResolution::Unavailable { .. }
    ));
    assert!(
        matches!(resolve(&first), VersionResolution::Available(_)),
        "retained until explicitly deleted"
    );
    // Explicitly deleting the last version deletes the artifact; the tombstone keeps provenance.
    let a = fx.artifact(&first.artifact_id);
    summary(fx.delete(
        &user,
        delete_version(&first, a.revision, a.reference_revision),
    ));
    assert_eq!(
        fx.artifact(&first.artifact_id).state,
        ArtifactState::Deleted
    );
    match resolve(&first) {
        VersionResolution::Unavailable { version, .. } => {
            assert_eq!(version.blob_digest, hex(&first.sha256))
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn project_scope_reviewers_and_tool_selection_are_enforced() {
    let fx = Fx::new();
    let r = fx.saved("t1", "Doc", "text/plain", b"hello").artifact;
    fx.source("t2", "t2.bin", b"x", SourceOrigin::default());
    let list_a = json!({"kind": "List", "projectId": "project-a"});
    // Code reviewers are read-only: they read but never save.
    let reviewer = fx.ctx("reviewer-a", PrincipalKind::Agent, None);
    assert_eq!(
        rejected(fx.save(&reviewer, "project-a", "x", "text/plain", "t2", b"x")),
        Rejection::PermissionDenied
    );
    assert_eq!(read_text(&fx, &reviewer, &r), "hello");
    // An agent whose selected tools exclude artifacts is refused.
    let tools = fx.ctx("agent-t", PrincipalKind::Agent, None);
    assert_eq!(
        fault(fx.query(&tools, "artifacts.list", list_a.clone(), None)).code,
        DomainErrorCode::PermissionDenied
    );
    // A principal confined to project-b neither sees nor writes project-a artifacts.
    let other = fx.ctx("agent-b", PrincipalKind::Agent, Some("project-b"));
    assert_eq!(
        fault(fx.query(&other, "artifacts.read", version_query("Read", &r), None)).code,
        DomainErrorCode::NotFound
    );
    assert_eq!(
        fault(fx.query(&other, "artifacts.list", list_a.clone(), None)).code,
        DomainErrorCode::PermissionDenied
    );
    let f = refused(fx.save(&other, "project-a", "x", "text/plain", "t2", b"x"));
    assert_eq!(
        (f.code, target(&f)),
        (DomainErrorCode::PermissionDenied, "project")
    );
    assert_eq!(fx.staging_ops().len(), 1, "a refused save stages nothing");
    // A confined principal invoked outside its project is denied by current authority.
    let outside = fx.ctx("agent-b", PrincipalKind::Agent, Some("project-a"));
    assert_eq!(
        fault(fx.query(&outside, "artifacts.list", list_a, None)).code,
        DomainErrorCode::PermissionDenied
    );
    // References only point at work the artifact's projects can see.
    let worker = fx.ctx("agent-a", PrincipalKind::Agent, None);
    let f = refused(fx.reference(&worker, &r, json!({"kind": "root", "id": "root-b"}), 1));
    assert_eq!(f.code, DomainErrorCode::NotFound);
}

#[test]
fn a_crash_at_any_publication_step_is_reconciled_without_visible_metadata() {
    for step in [
        Some(Step::Written),
        Some(Step::Flushed),
        Some(Step::Renamed),
        None,
    ] {
        let fx = Fx::new();
        let bytes = format!("payload {step:?}").into_bytes();
        let digest = sha256_hex(&bytes);
        fx.source("t1", "t1.bin", &bytes, SourceOrigin::default());
        let user = fx.user();
        match step {
            Some(s) => {
                *fx.files.crash_at.lock().unwrap() = Some(s);
                let crashed = catch_unwind(AssertUnwindSafe(|| {
                    fx.save(&user, "project-a", "Crash", "text/plain", "t1", &bytes)
                }));
                assert!(crashed.is_err(), "{s:?}");
            }
            None => {
                // The bytes are published, then the process dies before the unit of work.
                let env = Preparation::new(&*fx.store, None, None);
                let expected = Digest::try_from(digest.clone()).unwrap();
                let source = ArtifactSource::Upload {
                    ticket_id: id("t1"),
                };
                let staged = fx
                    .svc
                    .stage(
                        &env,
                        &user,
                        &StageRequest {
                            scope: &ArtifactScope::Project(project("project-a")),
                            source: &source,
                            expected_digest: &expected,
                            expected_bytes: bytes.len() as i64,
                            request_digest: "crash",
                        },
                    )
                    .unwrap();
                assert!(matches!(staged, Staging::Staged(_)));
                assert!(fx.blob_file(&digest).exists());
            }
        }
        assert!(
            fx.blob(&digest).is_none(),
            "metadata never names an unpublished file"
        );
        let fx = fx.restart();
        let user = fx.user();
        let report = fx.svc.recover(&*fx.store).unwrap();
        assert_eq!(report.failed.len(), 1, "{step:?}: {report:?}");
        match step {
            Some(Step::Written) | Some(Step::Flushed) => {
                assert_eq!(report.removed_staging.len(), 1, "{report:?}")
            }
            _ => assert_eq!(report.removed_orphans, vec![digest.clone()], "{report:?}"),
        }
        assert!(fx.files.staged().unwrap().is_empty());
        assert!(!fx.blob_file(&digest).exists());
        let failed = report.failed[0].clone();
        let op = fx.read(|s| s.operations().operation(&failed)).unwrap();
        assert_eq!(op.state, OperationState::Failed);
        assert!(
            list(&fx, &user, "project-a").is_empty(),
            "nothing became visible"
        );
        // Recovery is idempotent and the same content saves normally afterwards.
        assert_eq!(fx.svc.recover(&*fx.store).unwrap(), Default::default());
        let r = saved(fx.save(&user, "project-a", "Retry", "text/plain", "t1", &bytes)).artifact;
        assert_eq!(hex(&r.sha256), digest);
        assert!(fx.blob_file(&digest).exists());
    }
}

#[test]
fn deletion_tombstones_first_and_unlinks_only_unreferenced_unpinned_unread_blobs() {
    let fx = Fx::new();
    let user = fx.user();
    let bytes = b"\x00\x01binary evidence";
    let a1 = fx
        .saved("t1", "Evidence", "application/octet-stream", bytes)
        .artifact;
    let a2 = fx
        .saved("t2", "Evidence copy", "application/octet-stream", bytes)
        .artifact;
    let d = hex(&a1.sha256);
    assert_eq!(d, hex(&a2.sha256));
    assert_ne!(
        a1.artifact_id, a2.artifact_id,
        "deduplication shares bytes, not identity"
    );
    // Deleting one artifact keeps the bytes another surviving version needs.
    let s = fx.artifact(&a1.artifact_id);
    summary(fx.delete(&user, delete_version(&a1, s.revision, s.reference_revision)));
    assert_eq!(fx.blob(&d).unwrap().state, BlobState::Present);
    assert_eq!(fx.svc.collect(&*fx.store).unwrap(), Default::default());
    assert!(fx.blob_file(&d).exists());
    assert_eq!(
        fault(fx.query(&user, "artifacts.read", version_query("Read", &a1), None)).code,
        DomainErrorCode::NotFound
    );
    // An admitted reader of the surviving artifact.
    let OperationResult::ArtifactsRead {
        value:
            ArtifactReadContent::Binary {
                stream_id,
                byte_length,
                ..
            },
    } = result(fx.query(&user, "artifacts.read", version_query("Read", &a2), None))
    else {
        panic!()
    };
    assert_eq!(byte_length.get(), bytes.len() as i64);
    let authority = fx.authority();
    let mut reader = fx
        .svc
        .open_stream(&authority, &*fx.store, &user, &stream_id)
        .unwrap();
    // Whole-artifact deletion binds the exact version set.
    let s = fx.artifact(&a2.artifact_id);
    let whole = |digest: String| {
        json!({"kind": "DeleteArtifact", "artifactId": a2.artifact_id,
        "expectedRevision": s.revision.to_string(),
        "expectedReferenceRevision": s.reference_revision.to_string(),
        "expectedVersionsDigest": digest})
    };
    let f = refused(fx.delete(&user, whole(sha256_hex(b"stale"))));
    assert_eq!(
        (f.code, target(&f)),
        (DomainErrorCode::Conflict, "artifact_versions")
    );
    let aid = a2.artifact_id.clone();
    let versions = fx.read(|s| s.artifacts().versions(&aid));
    summary(fx.delete(&user, whole(versions_digest(&versions))));
    assert_eq!(fx.blob(&d).unwrap().state, BlobState::UnlinkPending);
    // A backup pin defers removal.
    let holder = id("backup-1");
    let pinned = fx.write(move |tx| pin_for_backup(tx, &holder));
    assert!(pinned.iter().any(|b| b.digest == d));
    let report = fx.svc.collect(&*fx.store).unwrap();
    assert_eq!(report.deferred_pinned, vec![d.clone()]);
    let holder = id("backup-1");
    assert_eq!(
        fx.write(move |tx| release_backup(tx, &holder)),
        pinned.len() as i64
    );
    // The admitted reader defers removal and still finishes its read.
    assert_eq!(
        fx.svc.collect(&*fx.store).unwrap().deferred_reading,
        vec![d.clone()]
    );
    assert!(fx.blob_file(&d).exists());
    let mut got = Vec::new();
    reader.read_to_end(&mut got).unwrap();
    assert_eq!(got, bytes);
    drop(reader);
    assert_eq!(
        fx.svc.collect(&*fx.store).unwrap().unlinked,
        vec![d.clone()]
    );
    assert!(!fx.blob_file(&d).exists());
    assert_eq!(fx.blob(&d).unwrap().state, BlobState::Unlinked);
    assert!(matches!(
        fx.svc
            .open_stream(&authority, &*fx.store, &user, &stream_id),
        Err(StreamRefusal::NotFound)
    ));
    // The same bytes can be saved again later.
    fx.source("t3", "t3.bin", bytes, SourceOrigin::default());
    saved(fx.save(
        &user,
        "project-a",
        "Again",
        "application/octet-stream",
        "t3",
        bytes,
    ));
    assert_eq!(fx.blob(&d).unwrap().state, BlobState::Present);
    assert!(fx.blob_file(&d).exists());
}

#[test]
fn shared_references_outside_the_callers_scope_block_global_deletion() {
    let fx = Fx::new();
    let user = fx.user();
    let r = fx.saved("t1", "Shared", "text/plain", b"shared").artifact;
    let (svc, aid, ctx) = (fx.svc.clone(), r.artifact_id.clone(), user.clone());
    let shared = fx.write(move |tx| {
        as_failure(svc.share(
            tx,
            &ctx,
            &aid,
            &project("project-b"),
            &Revision::new(1).unwrap(),
        ))
    });
    assert!(shared.changed);
    let in_b = fx.ctx("agent-b", PrincipalKind::Agent, Some("project-b"));
    assert_eq!(read_text(&fx, &in_b, &r), "shared");
    // A principal confined to project-a may not delete what project-b still references.
    let in_a = fx.ctx("agent-p", PrincipalKind::Agent, Some("project-a"));
    let before = fx.artifact(&r.artifact_id);
    let f = refused(fx.delete(
        &in_a,
        delete_version(&r, before.revision, before.reference_revision),
    ));
    assert_eq!(
        (f.code, target(&f)),
        (DomainErrorCode::Conflict, SHARED_REFERENCES_REMAIN)
    );
    assert_eq!(fx.artifact(&r.artifact_id), before, "nothing changed");
    // Detaching changes only the named project's reference.
    let detach = |who: &InvocationContext, p: &str, rev: i64| {
        fx.delete(
            who,
            json!({"kind": "DetachProject", "artifactId": r.artifact_id, "projectId": p,
                "expectedReferenceRevision": rev.to_string()}),
        )
    };
    let f = refused(detach(&in_b, "project-a", before.reference_revision));
    assert_eq!(f.code, DomainErrorCode::PermissionDenied);
    assert!(summary(detach(&in_b, "project-b", before.reference_revision)).changed);
    assert_eq!(
        fault(fx.query(&in_b, "artifacts.read", version_query("Read", &r), None)).code,
        DomainErrorCode::NotFound
    );
    let after = fx.artifact(&r.artifact_id);
    assert!(!summary(detach(&user, "project-b", after.reference_revision)).changed);
    assert_eq!(
        refused(detach(&user, "project-a", after.reference_revision)).code,
        DomainErrorCode::Conflict
    );
    // With no reference outside its scope left, the confined principal may delete it.
    assert!(
        summary(fx.delete(
            &in_a,
            delete_version(&r, after.revision, after.reference_revision)
        ))
        .changed
    );
}

#[test]
fn storage_limits_refuse_visibly_and_never_delete() {
    let fx = Fx::new();
    let user = fx.user();
    let first = fx.saved("t1", "Small", "text/plain", &[b'a'; 10]).artifact;
    let schema = serde_json::to_value(
        descriptor("storage.artifactQuotaBytes")
            .unwrap()
            .schema_ref(),
    )
    .unwrap();
    let frame = json!({"mode": "Command", "protocol": "1.0-draft.1", "requestKey": fx.key(), "body": {
        "kind": "settings.save_revision", "scope": {"kind": "Project", "projectId": "project-a"},
        "expectedRevision": "1",
        "entries": [{"key": "storage.artifactQuotaBytes", "value": {"schema": schema, "value": 15}}]}});
    assert!(matches!(
        recorded(fx.command(&user, "settings.save_revision", frame)).0,
        DomainDecision::Applied { .. }
    ));
    fx.source("t2", "t2.bin", &[b'b'; 10], SourceOrigin::default());
    let f = refused(fx.save(
        &user,
        "project-a",
        "Too big",
        "text/plain",
        "t2",
        &[b'b'; 10],
    ));
    assert_eq!(
        (f.code, target(&f)),
        (DomainErrorCode::CapacityWait, QUOTA_TARGET)
    );
    assert!(fx.blob(&sha256_hex(&[b'b'; 10])).is_none());
    // Nothing was deleted to make room, and the status is visible.
    let items = list(&fx, &user, "project-a");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].artifact.artifact_id, first.artifact_id);
    let status = fx.read(|s| {
        as_failure(
            fx.svc
                .storage_status(s, &ArtifactScope::Project(project("project-a"))),
        )
    });
    assert_eq!(
        (status.used_bytes, status.quota_bytes, status.at_limit),
        (10, 15, false)
    );
    // Bytes the project already holds add nothing; other projects inherit no limit.
    fx.source("t3", "t3.bin", &[b'a'; 10], SourceOrigin::default());
    saved(fx.save(
        &user,
        "project-a",
        "Same bytes",
        "text/plain",
        "t3",
        &[b'a'; 10],
    ));
    saved(fx.save(
        &user,
        "project-b",
        "Elsewhere",
        "text/plain",
        "t2",
        &[b'b'; 10],
    ));
}

#[test]
fn export_destinations_are_authorized_separately_and_preflighted() {
    let fx = Fx::new();
    let user = fx.user();
    let bytes = b"exported bytes";
    let r = fx.saved("t1", "Export me", "text/plain", bytes).artifact;
    let export = |ctx: &InvocationContext| match result(fx.query(
        ctx,
        "artifacts.export",
        version_query("Export", &r),
        None,
    )) {
        OperationResult::ArtifactsExport { value } => value,
        other => panic!("{other:?}"),
    };
    let e = export(&user);
    let out = fx.h.root.path().with_extension("out");
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    let resolver = NativeFilesystem::new();
    let authority = fx.authority();
    let app_data = fx.h.root.path().to_string_lossy().into_owned();
    let write = |ctx: &InvocationContext, stream: &Id, dest: &std::path::Path, overwrite: bool| {
        fx.svc.write_export(
            &authority,
            &*fx.store,
            &resolver,
            Some(&app_data),
            ctx,
            stream,
            dest.to_str().unwrap(),
            overwrite,
        )
    };
    let dest = out.join("copy.txt");
    write(&user, &e.stream_id, &dest, false).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), bytes);
    assert!(matches!(
        write(&user, &e.stream_id, &dest, false),
        Err(ExportRefusal::DestinationExists)
    ));
    std::fs::write(&dest, b"user edits").unwrap();
    write(&user, &e.stream_id, &dest, true).unwrap();
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        bytes,
        "overwrite only with explicit intent"
    );
    // An agent can read its own export stream but may not choose a filesystem destination.
    let agent = fx.ctx("agent-a", PrincipalKind::Agent, None);
    let mine = export(&agent);
    let mut stream = fx
        .svc
        .open_stream(&authority, &*fx.store, &agent, &mine.stream_id)
        .unwrap();
    let mut got = Vec::new();
    stream.read_to_end(&mut got).unwrap();
    assert_eq!(got, bytes);
    drop(stream);
    let elsewhere = out.join("agent.txt");
    assert!(matches!(
        write(&agent, &mine.stream_id, &elsewhere, false),
        Err(ExportRefusal::HumanOnly)
    ));
    assert!(matches!(
        write(&agent, &e.stream_id, &elsewhere, false),
        Err(ExportRefusal::Stream(StreamRefusal::NotFound))
    ));
    assert!(!elsewhere.exists());
    // The destination passes the destructive/target preflight.
    assert!(matches!(
        write(&user, &e.stream_id, &fx.h.root.join("exported.txt"), false),
        Err(ExportRefusal::Blocked(BlockReason::ApplicationData))
    ));
    assert!(matches!(
        write(
            &user,
            &e.stream_id,
            &fx.h.root.join("workspace.sqlite"),
            true
        ),
        Err(ExportRefusal::Blocked(BlockReason::ApplicationData))
    ));
    assert!(matches!(
        write(&user, &e.stream_id, &out, true),
        Err(ExportRefusal::NotAFile)
    ));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&dest, out.join("link.txt")).unwrap();
        assert!(matches!(
            write(&user, &e.stream_id, &out.join("link.txt"), true),
            Err(ExportRefusal::Blocked(_))
        ));
    }
    let exported = fx
        .events()
        .into_iter()
        .filter(|ev| ev.kind == "ArtifactExported")
        .count();
    assert_eq!(exported, 2);
    let recorded_path = fx
        .events()
        .into_iter()
        .find(|ev| ev.kind == "ArtifactExported")
        .unwrap()
        .payload["destination"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(recorded_path.ends_with("copy.txt") && !recorded_path.contains('*'));
    assert_eq!(
        std::path::Path::new(&recorded_path),
        std::fs::canonicalize(&dest).unwrap()
    );
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn source_links_escapes_and_changed_content_are_refused_before_staging() {
    let fx = Fx::new();
    let user = fx.user();
    let refusal = |handle: &str, bytes: &[u8]| {
        let f = refused(fx.save(&user, "project-a", "Source", "text/plain", handle, bytes));
        (f.code, target(&f).to_owned())
    };
    let source = |c| (c, "artifact_source".to_owned());
    #[cfg(unix)]
    {
        let secret = fx.h.root.path().with_extension("secret");
        std::fs::write(&secret, b"private").unwrap();
        std::os::unix::fs::symlink(&secret, fx.sources.root.location.join("link.txt")).unwrap();
        fx.sources
            .handles
            .lock()
            .unwrap()
            .insert("link".into(), ("link.txt".into(), SourceOrigin::default()));
        assert_eq!(
            refusal("link", b"private"),
            source(DomainErrorCode::PermissionDenied)
        );
        let _ = std::fs::remove_file(secret);
    }
    fx.sources.handles.lock().unwrap().insert(
        "escape".into(),
        ("../outside.txt".into(), SourceOrigin::default()),
    );
    assert_eq!(
        refusal("escape", b"x"),
        source(DomainErrorCode::PermissionDenied)
    );
    assert_eq!(refusal("unknown", b"x"), source(DomainErrorCode::NotFound));
    assert_eq!(
        refusal("denied", b"x"),
        source(DomainErrorCode::PermissionDenied)
    );
    fx.source("changed", "changed.txt", b"actual", SourceOrigin::default());
    assert_eq!(
        refusal("changed", b"expected"),
        source(DomainErrorCode::SourceChanged)
    );
    let frame = json!({"protocol": "1.0-draft.1", "requestKey": fx.key(), "command": {
        "kind": "Save", "projectId": "project-a", "title": "Huge", "mediaType": "text/plain",
        "source": {"kind": "Upload", "ticketId": "changed"}, "expectedDigest": sha256_hex(b"actual"),
        "expectedBytes": "100000000000"}});
    let f = refused(fx.command(&user, "artifacts.save", frame));
    assert_eq!(
        (f.code, target(&f)),
        (DomainErrorCode::InvalidArgument, "artifact_file_limit")
    );
    assert!(fx.staging_ops().is_empty());
    assert!(fx.files.stored_files().unwrap().is_empty());
}

#[test]
fn retained_get_attachment_maps_to_artifacts_read() {
    let fx = Fx::new();
    let user = fx.user();
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend(2u32.to_be_bytes());
    png.extend(3u32.to_be_bytes());
    png.extend([8, 6, 0, 0, 0, 0xde, 0xad]);
    fx.source(
        "att-1",
        "imports/diagram.png",
        &png,
        SourceOrigin {
            original_name: Some("diagram.png".into()),
            ..SourceOrigin::default()
        },
    );
    let frame = fx.save_frame(
        &fx.key(),
        "project-a",
        "Imported diagram",
        "image/png",
        json!({"kind": "Attachment", "attachmentId": "att-1"}),
        &png,
    );
    let r = saved(fx.command(&user, "artifacts.save", frame)).artifact;
    // The file comes back with its content type and original file name.
    let OperationResult::ArtifactsRead {
        value:
            ArtifactReadContent::Binary {
                artifact,
                stream_id,
                byte_length,
                ..
            },
    } = result(fx.query(&user, "artifacts.read", version_query("Read", &r), None))
    else {
        panic!()
    };
    assert_eq!(
        (artifact.media_type.as_str(), byte_length.get()),
        ("image/png", png.len() as i64)
    );
    let authority = fx.authority();
    let mut stream = fx
        .svc
        .open_stream(&authority, &*fx.store, &user, &stream_id)
        .unwrap();
    assert_eq!(stream.grant.suggested_name, "diagram.png");
    let mut got = Vec::new();
    stream.read_to_end(&mut got).unwrap();
    assert_eq!(got, png);
    drop(stream);
    // An image preview reports its dimensions without decoding pixels.
    let OperationResult::ArtifactsPreview { value: p } = result(fx.query(
        &user,
        "artifacts.preview",
        version_query("Preview", &r),
        None,
    )) else {
        panic!()
    };
    let doc: Value = serde_json::from_str(&read_text(&fx, &user, &p.preview)).unwrap();
    assert_eq!(
        (doc["width"].as_u64(), doc["height"].as_u64()),
        (Some(2), Some(3))
    );
    // An unknown attachment is not found.
    let unknown =
        json!({"kind": "Read", "artifactId": "artifact-none", "versionId": "version-none"});
    assert_eq!(
        fault(fx.query(&user, "artifacts.read", unknown, None)).code,
        DomainErrorCode::NotFound
    );
    // A stored file that cannot be read is also not found (the retained source behavior), and
    // recovery reports the missing file without changing metadata.
    std::fs::remove_file(fx.blob_file(&hex(&r.sha256))).unwrap();
    assert_eq!(
        fault(fx.query(&user, "artifacts.read", version_query("Read", &r), None)).code,
        DomainErrorCode::NotFound
    );
    let report = fx.svc.recover(&*fx.store).unwrap();
    assert_eq!(report.missing, vec![hex(&r.sha256)]);
    assert_eq!(fx.blob(&hex(&r.sha256)).unwrap().state, BlobState::Present);
}

#[test]
fn text_reads_page_by_byte_cursor_on_character_boundaries() {
    let fx = Fx::new();
    let user = fx.user();
    let text = "αβγ".repeat(30_000);
    let r = fx
        .saved("t1", "Long", "text/plain", text.as_bytes())
        .artifact;
    let mut cursor: Option<String> = None;
    let mut all = String::new();
    loop {
        match result(fx.query(
            &user,
            "artifacts.read",
            version_query("Read", &r),
            cursor.as_deref(),
        )) {
            OperationResult::ArtifactsRead {
                value:
                    ArtifactReadContent::Text {
                        content,
                        first_byte,
                        next_byte,
                        truncated,
                        ..
                    },
            } => {
                assert_eq!(first_byte.get() as usize, all.len());
                assert!(content.0.len() <= devworks_core::services::artifacts::READ_WINDOW);
                all.push_str(&content.0);
                assert_eq!(next_byte.get() as usize, all.len());
                if !truncated {
                    break;
                }
                cursor = Some(next_byte.get().to_string());
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(all, text);
    assert_eq!(
        fault(fx.query(
            &user,
            "artifacts.read",
            version_query("Read", &r),
            Some("x")
        ))
        .code,
        DomainErrorCode::InvalidArgument
    );
}

#[test]
fn the_artifact_migration_is_recorded_and_keeps_the_writer_floor() {
    let m = MIGRATIONS
        .iter()
        .find(|m| m.version == 6)
        .expect("artifact migration");
    assert_eq!(
        m.checksum(),
        MIGRATION_0006_SHA256,
        "an applied migration was edited"
    );
    assert_eq!((m.minimum_reader, m.minimum_writer), (5, 5));
}

#[test]
fn a_cancelled_save_stages_nothing_and_unselected_variants_are_rejected() {
    let fx = Fx::new();
    let user = fx.user();
    fx.source("t1", "t1.bin", b"bytes", SourceOrigin::default());
    let cancellation = Cancellation::new();
    cancellation.cancel();
    let frame = fx.save_frame(
        "cancel-1",
        "project-a",
        "Cancelled",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "t1"}),
        b"bytes",
    );
    let options = WriteOptions {
        cancellation: Some(cancellation),
        ..WriteOptions::fixture()
    };
    let reply = fx.command_with(&user, "artifacts.save", frame.clone(), options);
    assert_eq!(rejected(reply), Rejection::StorageUnavailable);
    assert!(fx.staging_ops().is_empty() && fx.files.staged().unwrap().is_empty());
    // No receipt was recorded, so the same command succeeds once it is not cancelled.
    saved(fx.command(&user, "artifacts.save", frame));
    // `Replace` and `ResolveCitation` are recorded wire variants no catalog operation selects:
    // replacement is the documents path and citation resolution the documents/retrieval path.
    let replace = json!({"protocol": "1.0-draft.1", "requestKey": "replace-1", "command": {
        "kind": "Replace", "artifactId": "a", "expectedRevision": "1",
        "source": {"kind": "Upload", "ticketId": "t1"}, "expectedDigest": sha256_hex(b"bytes"),
        "expectedBytes": "5"}});
    assert_eq!(
        rejected(fx.command(&user, "artifacts.save", replace)),
        Rejection::InvalidRequest
    );
    let unselected = json!({"protocol": "1.0-draft.1", "requestKey": "delete-1", "command": {
        "kind": "DeleteVersion", "artifactId": "a", "versionId": "v",
        "expectedRevision": "1", "expectedReferenceRevision": "1"}});
    assert_eq!(
        rejected(fx.command(&user, "artifacts.reference", unselected)),
        Rejection::InvalidRequest
    );
    let authority = fx.authority();
    let gateway = Gateway {
        authority: &authority,
        store: &*fx.store,
        ids: &*fx.h.ids,
    };
    let citation = json!({"protocol": "1.0-draft.1", "queryId": "q-c", "limit": 1, "query": {
        "kind": "ResolveCitation", "citation": {"source": {"kind": "Knowledge", "entryId": "e",
        "revision": "1"}, "blockId": "b", "contentDigest": sha256_hex(b"x"),
        "locator": {"kind": "Knowledge", "entryId": "e", "revision": "1"}}}});
    for op in ["artifacts.read", "artifacts.list"] {
        let reply = fx
            .cases
            .query(&gateway, &user, op, citation.to_string().as_bytes())
            .expect("addressable");
        assert_eq!(fault(reply).code, DomainErrorCode::InvalidArgument, "{op}");
    }
}

/// Saves through a cloned registry and store from inside another save's preparation, so it
/// commits between that save's quota pre-check and its unit of work.
fn concurrent_save(fx: &Fx, handle: &str, bytes: &[u8]) -> OnResolve {
    let (store, cases, ids, clock) = (
        fx.store.clone(),
        fx.cases.clone(),
        fx.h.ids.clone(),
        fx.h.clock.clone(),
    );
    let (user, frame) = (
        fx.user(),
        fx.save_frame(
            &fx.key(),
            "project-a",
            "Concurrent",
            "text/plain",
            json!({"kind": "Upload", "ticketId": handle}),
            bytes,
        ),
    );
    Box::new(move || {
        let authority = HostAuthority {
            store: &*store,
            clock: &*clock,
            protected_branches: &[],
        };
        let gateway = Gateway {
            authority: &authority,
            store: &*store,
            ids: &*ids,
        };
        let reply = cases
            .command(
                &gateway,
                &user,
                "artifacts.save",
                frame.to_string().as_bytes(),
            )
            .unwrap();
        saved(reply);
    })
}

#[test]
fn a_save_refused_after_staging_resolves_its_staging_without_a_restart() {
    let fx = Fx::new();
    let user = fx.user();
    let schema = serde_json::to_value(
        descriptor("storage.artifactQuotaBytes")
            .unwrap()
            .schema_ref(),
    )
    .unwrap();
    let frame = json!({"mode": "Command", "protocol": "1.0-draft.1", "requestKey": fx.key(), "body": {
        "kind": "settings.save_revision", "scope": {"kind": "Project", "projectId": "project-a"},
        "expectedRevision": "1",
        "entries": [{"key": "storage.artifactQuotaBytes", "value": {"schema": schema, "value": 15}}]}});
    assert!(matches!(
        recorded(fx.command(&user, "settings.save_revision", frame)).0,
        DomainDecision::Applied { .. }
    ));
    let (racy, filler) = ([b'r'; 10], [b'f'; 10]);
    fx.source("filler", "filler.bin", &filler, SourceOrigin::default());
    fx.source("racy", "racy.bin", &racy, SourceOrigin::default());
    // The quota pre-check passes (0 + 10 <= 15); a concurrent save then uses 10 bytes before
    // this save's unit of work, whose in-transaction check refuses it after staging.
    let hook = concurrent_save(&fx, "filler", &filler);
    fx.sources
        .on_resolve
        .lock()
        .unwrap()
        .insert("racy".into(), hook);
    let f = refused(fx.save(&user, "project-a", "Racy", "text/plain", "racy", &racy));
    assert_eq!(
        (f.code, target(&f)),
        (DomainErrorCode::CapacityWait, QUOTA_TARGET)
    );
    // Resolved now, not at the next boot: the staging operation failed under its fence and the
    // unreferenced file was collected; the concurrent artifact is untouched.
    let ops = fx.staging_ops_all();
    let racy_digest = sha256_hex(&racy);
    let mine: Vec<_> = ops
        .iter()
        .filter(|o| o.payload["digest"] == racy_digest)
        .collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].state, OperationState::Failed);
    let resolutions = mine[0]
        .latest_attempt()
        .unwrap()
        .observations
        .iter()
        .filter(|o| o.get("abandoned").is_some())
        .count();
    assert_eq!(resolutions, 1);
    assert!(!fx.blob_file(&racy_digest).exists());
    assert!(fx.files.staged().unwrap().is_empty());
    assert!(fx.blob_file(&sha256_hex(&filler)).exists());
    assert_eq!(list(&fx, &user, "project-a").len(), 1);
    // Nothing is resolved twice: recovery in this boot and after a restart finds nothing.
    assert_eq!(fx.svc.recover(&*fx.store).unwrap(), Default::default());
    let fx = fx.restart();
    let report = fx.svc.recover(&*fx.store).unwrap();
    assert_eq!(report, Default::default(), "{report:?}");
    let failed = mine[0].id.clone();
    let op = fx.read(|s| s.operations().operation(&failed)).unwrap();
    assert_eq!(op.revision, mine[0].revision, "not resolved again");
}

// ---------------------------------------------------------------------------------------------
// Review regressions: claims, concurrent recovery, preparation limits, integrity, sources.

/// The real file adapter, through the shared fault-injecting decorator, with one-shot hooks at the
/// interleaving points the reviews probed.
struct HookFiles {
    /// The file store to compose.
    files: Arc<FaultFiles>,
    before_publish: Arc<Mutex<Option<OnResolve>>>,
    /// Runs after the first chunk of the source (the staging file exists, partly written).
    during_publish: Arc<Mutex<Option<OnResolve>>>,
    after_publish: Arc<Mutex<Option<OnResolve>>>,
    on_unlink: Arc<Mutex<Option<OnResolve>>>,
    after_unlink: Arc<Mutex<Option<OnResolve>>>,
}
impl HookFiles {
    fn new(inner: Arc<NativeArtifactFiles>) -> Arc<Self> {
        let files = FaultFiles::over(inner);
        files.refuse_defaults(&[FileOp::OpenControlled, FileOp::ReadRangeControlled]);
        let slot = || Arc::new(Mutex::new(None::<OnResolve>));
        let hook = Self {
            files,
            before_publish: slot(),
            during_publish: slot(),
            after_publish: slot(),
            on_unlink: slot(),
            after_unlink: slot(),
        };
        let (bp, dp, ap) = (
            hook.before_publish.clone(),
            hook.during_publish.clone(),
            hook.after_publish.clone(),
        );
        let (ou, au) = (hook.on_unlink.clone(), hook.after_unlink.clone());
        hook.files.before(FileOp::Publish, move |_| {
            Self::fire(&bp);
            Ok(())
        });
        hook.files.on_source_chunk(move |_| Self::fire(&dp));
        hook.files
            .after(FileOp::Publish, move |_, _| Self::fire(&ap));
        hook.files.before(FileOp::Unlink, move |_| {
            Self::fire(&ou);
            Ok(())
        });
        hook.files
            .after(FileOp::Unlink, move |_, _| Self::fire(&au));
        Arc::new(hook)
    }
    /// `read_range` calls so far.
    fn read_ranges(&self) -> usize {
        self.files.calls(FileOp::ReadRange)
    }
    fn fire(slot: &Mutex<Option<OnResolve>>) {
        let hook = slot.lock().unwrap().take();
        if let Some(h) = hook {
            h();
        }
    }
}

impl Fx {
    /// A second service over the same store and sources with other file/source ports.
    fn service_with(
        &self,
        files: Arc<dyn ArtifactFiles>,
        sources: Arc<dyn ArtifactSources>,
    ) -> (Arc<ArtifactService>, UseCases) {
        let svc = Arc::new(
            ArtifactService::new(
                files,
                sources,
                Arc::new(NativeFilesystem::new()),
                self.h.clock.clone(),
                self.h.ids.clone(),
            )
            .with_project_previews(Arc::new(ManagedFileCustody::new(self.store.clone()))),
        );
        let cases = UseCases::new().with_artifacts(svc.clone());
        (svc, cases)
    }
    fn command_via(
        &self,
        cases: &UseCases,
        authority: &dyn AuthorityPort,
        ctx: &InvocationContext,
        frame: &Value,
        options: WriteOptions,
    ) -> DomainCommandReply {
        let gateway = Gateway {
            authority,
            store: &*self.store,
            ids: &*self.h.ids,
        };
        cases
            .command_with(
                &gateway,
                ctx,
                "artifacts.save",
                frame.to_string().as_bytes(),
                options,
            )
            .unwrap()
    }
    /// Every Present blob still has its file (the invariant the review's race broke).
    fn assert_present_blobs_have_files(&self) {
        let blobs = self.read(|s| s.artifacts().blobs_in(BlobState::Present, None, 500));
        for b in blobs {
            assert!(
                self.blob_file(&b.digest).exists(),
                "Present blob {} has no file",
                b.digest
            );
        }
    }
}

/// A save through the shared registry whose reply lands in `slot` (no assertion inside).
fn save_into(
    fx: &Fx,
    handle: &str,
    bytes: &[u8],
    slot: Arc<Mutex<Option<DomainCommandReply>>>,
) -> OnResolve {
    let (store, cases, ids, clock) = (
        fx.store.clone(),
        fx.cases.clone(),
        fx.h.ids.clone(),
        fx.h.clock.clone(),
    );
    let (user, frame) = (
        fx.user(),
        fx.save_frame(
            &fx.key(),
            "project-a",
            "Concurrent",
            "text/plain",
            json!({"kind": "Upload", "ticketId": handle}),
            bytes,
        ),
    );
    Box::new(move || {
        let authority = HostAuthority {
            store: &*store,
            clock: &*clock,
            protected_branches: &[],
        };
        let gateway = Gateway {
            authority: &authority,
            store: &*store,
            ids: &*ids,
        };
        let reply = cases
            .command(
                &gateway,
                &user,
                "artifacts.save",
                frame.to_string().as_bytes(),
            )
            .unwrap();
        *slot.lock().unwrap() = Some(reply);
    })
}

/// A save whose host lineage names work outside its project is refused by its unit of work
/// after its file was staged.
fn refused_after_staging(fx: &Fx) -> InvocationContext {
    fx.user()
        .with_lineage(None, Some(RootId(id("root-b"))), None)
}

#[test]
fn abandoning_a_staged_file_never_unlinks_bytes_a_concurrent_save_committed() {
    let fx = Fx::new();
    let bytes = b"same bytes for both saves";
    let digest = sha256_hex(bytes);
    fx.source("t1", "t1.bin", bytes, SourceOrigin::default());
    fx.source("t2", "t2.bin", bytes, SourceOrigin::default());
    let hook = HookFiles::new(fx.files.clone());
    let (_, cases) = fx.service_with(hook.files.clone(), fx.sources.clone());
    // Save B (same bytes) runs between A's resolution and its physical removal.
    let slot = Arc::new(Mutex::new(None));
    *hook.on_unlink.lock().unwrap() = Some(save_into(&fx, "t2", bytes, slot.clone()));
    let frame = fx.save_frame(
        &fx.key(),
        "project-a",
        "A",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "t1"}),
        bytes,
    );
    let authority = fx.authority();
    let a = refused_after_staging(&fx);
    let f = refused(fx.command_via(&cases, &authority, &a, &frame, WriteOptions::fixture()));
    assert_eq!(target(&f), "origin_work");
    // B could not commit metadata for a file A had claimed: it is refused as retryable.
    let b = slot
        .lock()
        .unwrap()
        .take()
        .expect("B ran during A's removal");
    // B published its own generation and committed; A removed only its own generation.
    let r = saved(b).artifact;
    assert_eq!(hex(&r.sha256), digest);
    assert_eq!(read_text(&fx, &fx.user(), &r).as_bytes(), bytes);
    let row = fx.blob(&digest).unwrap();
    assert_eq!(fx.generations(&digest), vec![row.generation]);
    fx.assert_present_blobs_have_files();
}

#[test]
fn a_digest_another_save_is_staging_is_never_claimed() {
    let fx = Fx::new();
    let bytes = b"staged twice";
    fx.source("t1", "t1.bin", bytes, SourceOrigin::default());
    fx.source("t2", "t2.bin", bytes, SourceOrigin::default());
    let hook = HookFiles::new(fx.files.clone());
    let (_, cases) = fx.service_with(hook.files.clone(), fx.sources.clone());
    // B is mid-staging (journaled, file published) while A is refused and resolved.
    let slot = Arc::new(Mutex::new(None));
    let a_frame = fx.save_frame(
        &fx.key(),
        "project-a",
        "A",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "t1"}),
        bytes,
    );
    let (store, cases_a, ids, clock, a) = (
        fx.store.clone(),
        cases.clone(),
        fx.h.ids.clone(),
        fx.h.clock.clone(),
        refused_after_staging(&fx),
    );
    let a_slot = slot.clone();
    *hook.after_publish.lock().unwrap() = Some(Box::new(move || {
        let authority = HostAuthority {
            store: &*store,
            clock: &*clock,
            protected_branches: &[],
        };
        let gateway = Gateway {
            authority: &authority,
            store: &*store,
            ids: &*ids,
        };
        let reply = cases_a
            .command(
                &gateway,
                &a,
                "artifacts.save",
                a_frame.to_string().as_bytes(),
            )
            .unwrap();
        *a_slot.lock().unwrap() = Some(reply);
    }));
    let authority = fx.authority();
    let b_frame = fx.save_frame(
        &fx.key(),
        "project-a",
        "B",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "t2"}),
        bytes,
    );
    let r = saved(fx.command_via(
        &cases,
        &authority,
        &fx.user(),
        &b_frame,
        WriteOptions::fixture(),
    ))
    .artifact;
    assert_eq!(
        target(&refused(slot.lock().unwrap().take().unwrap())),
        "origin_work"
    );
    assert_eq!(read_text(&fx, &fx.user(), &r).as_bytes(), bytes);
    fx.assert_present_blobs_have_files();
}

#[test]
fn recovery_running_while_saves_stage_removes_nothing_in_flight() {
    let fx = Fx::new();
    let bytes = b"recover around me";
    fx.source("t1", "t1.bin", bytes, SourceOrigin::default());
    let hook = HookFiles::new(fx.files.clone());
    let (svc, cases) = fx.service_with(hook.files.clone(), fx.sources.clone());
    let reports = Arc::new(Mutex::new(Vec::new()));
    for slot in [
        &hook.before_publish,
        &hook.during_publish,
        &hook.after_publish,
    ] {
        let (svc, store, reports) = (fx.svc.clone(), fx.store.clone(), reports.clone());
        *slot.lock().unwrap() = Some(Box::new(move || {
            reports.lock().unwrap().push(svc.recover(&*store).unwrap());
        }));
    }
    let authority = fx.authority();
    let frame = fx.save_frame(
        &fx.key(),
        "project-a",
        "Concurrent",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "t1"}),
        bytes,
    );
    let r = saved(fx.command_via(
        &cases,
        &authority,
        &fx.user(),
        &frame,
        WriteOptions::fixture(),
    ))
    .artifact;
    let reports = reports.lock().unwrap().clone();
    assert_eq!(reports.len(), 3);
    for report in &reports {
        assert_eq!(
            report,
            &RecoveryReport::default(),
            "touched in-flight staging"
        );
    }
    assert_eq!(read_text(&fx, &fx.user(), &r).as_bytes(), bytes);
    assert_eq!(svc.recover(&*fx.store).unwrap(), RecoveryReport::default());
}

#[test]
fn recovery_in_a_loop_alongside_many_saves_keeps_every_committed_file() {
    let fx = Fx::new();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (svc, store, flag) = (fx.svc.clone(), fx.store.clone(), stop.clone());
    let recoverer = std::thread::spawn(move || {
        let mut runs = 0;
        while !flag.load(Ordering::SeqCst) {
            svc.recover(&*store).unwrap();
            svc.collect(&*store).unwrap();
            runs += 1;
        }
        runs
    });
    let user = fx.user();
    let mut saved_refs = Vec::new();
    for i in 0..24 {
        // Half the saves share bytes with an earlier one.
        let bytes = format!("payload {}", i % 12).into_bytes();
        let handle = format!("h{i}");
        fx.source(
            &handle,
            &format!("{handle}.bin"),
            &bytes,
            SourceOrigin::default(),
        );
        saved_refs.push((
            saved(fx.save(&user, "project-a", "Loop", "text/plain", &handle, &bytes)).artifact,
            bytes,
        ));
    }
    stop.store(true, Ordering::SeqCst);
    assert!(recoverer.join().unwrap() > 0);
    for (r, bytes) in &saved_refs {
        assert_eq!(read_text(&fx, &user, r).as_bytes(), &bytes[..]);
    }
    fx.assert_present_blobs_have_files();
    assert!(fx.svc.recover(&*fx.store).unwrap().missing.is_empty());
}

#[test]
fn recovery_pages_through_every_unresolved_staging_operation() {
    let fx = Fx::new();
    let digest = sha256_hex(b"named by the last operation");
    // 600 operations of an earlier boot plus 1 of this boot naming a digest whose file exists.
    let journal = |n: usize, d: String| {
        fx.write(move |tx| {
            let mut last = None;
            for _ in 0..n {
                let id = devworks_core::protocol::OperationId(
                    tx.new_id(devworks_core::ports::IdKind::Operation),
                );
                tx.operations().record_intent(NewOperation {
                    id: id.clone(),
                    root_id: None,
                    assignment_id: None,
                    capability: STAGE_CAPABILITY.into(),
                    schema_version: 1,
                    args_digest: "x".into(),
                    payload: json!({"digest": d, "byteCount": 27}),
                })?;
                let attempt = tx
                    .operations()
                    .begin_attempt(&id, 1, AttemptBinding::default())?;
                tx.operations().transition(
                    &id,
                    2,
                    Some(&attempt.fence()),
                    OperationState::Dispatching,
                    None,
                )?;
                last = Some(id);
            }
            Ok(last)
        })
    };
    journal(600, sha256_hex(b"other"));
    let fx = fx.restart();
    // In flight in this boot: its digest file must survive recovery.
    let bytes = b"named by the last operation";
    let live = journal_in(&fx, &digest);
    fx.files
        .publish(
            "live.part",
            &mut &bytes[..],
            &digest,
            bytes.len() as u64,
            None,
            live.0.as_str(),
        )
        .unwrap();
    let report = fx.svc.recover(&*fx.store).unwrap();
    assert_eq!(report.failed.len(), 600);
    assert!(fx.blob_file(&digest).exists(), "{report:?}");
}
fn journal_in(fx: &Fx, d: &str) -> devworks_core::protocol::OperationId {
    let d = d.to_owned();
    fx.write(move |tx| {
        let id = devworks_core::protocol::OperationId(
            tx.new_id(devworks_core::ports::IdKind::Operation),
        );
        tx.operations().record_intent(NewOperation {
            id: id.clone(),
            root_id: None,
            assignment_id: None,
            capability: STAGE_CAPABILITY.into(),
            schema_version: 1,
            args_digest: "x".into(),
            payload: json!({"digest": d, "byteCount": 27}),
        })?;
        let attempt = tx
            .operations()
            .begin_attempt(&id, 1, AttemptBinding::default())?;
        tx.operations().transition(
            &id,
            2,
            Some(&attempt.fence()),
            OperationState::Dispatching,
            None,
        )?;
        Ok(id)
    })
}

/// Authority that can only replay receipts.
struct ReplayOnly;
impl AuthorityPort for ReplayOnly {
    fn authorize(
        &self,
        _: &InvocationContext,
        _: &devworks_core::ports::AuthorityRequest<'_>,
    ) -> Result<devworks_core::ports::Authorization, devworks_core::ports::AuthorityDenial> {
        Ok(devworks_core::ports::Authorization::direct().replay_only())
    }
}

#[test]
fn replay_only_and_expired_commands_prepare_nothing() {
    let fx = Fx::new();
    let bytes = b"never read";
    fx.source("t1", "t1.bin", bytes, SourceOrigin::default());
    let resolved = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = resolved.clone();
    fx.sources.on_resolve.lock().unwrap().insert(
        "t1".into(),
        Box::new(move || flag.store(true, Ordering::SeqCst)),
    );
    let frame = fx.save_frame(
        &fx.key(),
        "project-a",
        "Replay",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "t1"}),
        bytes,
    );
    let reply = fx.command_via(
        &fx.cases,
        &ReplayOnly,
        &fx.user(),
        &frame,
        WriteOptions::fixture(),
    );
    assert_eq!(rejected(reply), Rejection::PermissionDenied);
    assert!(!resolved.load(Ordering::SeqCst), "the source was resolved");
    assert!(fx.staging_ops_all().is_empty());
    // An expired command reads no source and stages nothing either.
    let options = WriteOptions {
        deadline_ms: Some(T0 - 1),
        ..WriteOptions::fixture()
    };
    let reply = fx.command_with(&fx.user(), "artifacts.save", frame.clone(), options);
    assert_eq!(rejected(reply), Rejection::StorageUnavailable);
    assert!(!resolved.load(Ordering::SeqCst), "the source was resolved");
    assert!(fx.staging_ops_all().is_empty());
    assert!(fx.files.staged().unwrap().is_empty());
    // A deadline that passes while the file streams stops it and resolves the staging.
    let hook = HookFiles::new(fx.files.clone());
    let (_, cases) = fx.service_with(hook.files.clone(), fx.sources.clone());
    let clock = fx.h.clock.clone();
    *hook.during_publish.lock().unwrap() = Some(Box::new(move || {
        clock.0.store(T0 + 10_000, Ordering::SeqCst);
    }));
    let options = WriteOptions {
        deadline_ms: Some(T0 + 5_000),
        ..WriteOptions::fixture()
    };
    let authority = fx.authority();
    let reply = fx.command_via(&cases, &authority, &fx.user(), &frame, options);
    assert_eq!(rejected(reply), Rejection::StorageUnavailable);
    let ops = fx.staging_ops_all();
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].state, OperationState::Failed);
    assert!(fx.files.staged().unwrap().is_empty());
    assert!(!fx.blob_file(&sha256_hex(bytes)).exists());
}

/// A store that refuses to admit the next `n` writes (a resolution that cannot be written).
struct Flaky {
    inner: Arc<SqliteStore>,
    refuse: AtomicU64,
}
impl ApplicationStore for Flaky {
    fn info(&self) -> StoreInfo {
        self.inner.info()
    }
    fn submit_write(
        &self,
        options: WriteOptions,
        job: Box<dyn WriteJob>,
    ) -> Result<(), StorageError> {
        if self
            .refuse
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(StorageError::Busy);
        }
        self.inner.submit_write(options, job)
    }
    fn read(
        &self,
        options: &ReadOptions,
        work: &mut dyn FnMut(&dyn ReadSnapshot) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        self.inner.read(options, work)
    }
}

fn staged_for(fx: &Fx, handle: &str, bytes: &[u8]) -> StagedFile {
    fx.source(
        handle,
        &format!("{handle}.bin"),
        bytes,
        SourceOrigin::default(),
    );
    let env = Preparation::new(&*fx.store, None, None);
    let digest = Digest::try_from(sha256_hex(bytes)).unwrap();
    let source = ArtifactSource::Upload {
        ticket_id: id(handle),
    };
    match fx
        .svc
        .stage(
            &env,
            &fx.user(),
            &StageRequest {
                scope: &ArtifactScope::Project(project("project-a")),
                source: &source,
                expected_digest: &digest,
                expected_bytes: bytes.len() as i64,
                request_digest: "direct",
            },
        )
        .unwrap()
    {
        Staging::Staged(s) => s,
        other => panic!("{other:?}"),
    }
}
fn op_state(fx: &Fx, op: &devworks_core::protocol::OperationId) -> OperationState {
    let op = op.clone();
    fx.read(|s| s.operations().operation(&op)).unwrap().state
}

#[test]
fn unknown_commit_outcomes_and_unwritable_resolutions_resolve_within_the_boot() {
    let fx = Fx::new();
    let unknown = CommandReply::CommandStatusUnknown {
        protocol: devworks_core::protocol::Protocol::Draft1,
        request_key: devworks_core::protocol::RequestKey(id("k")),
        correlation_id: devworks_core::protocol::CorrelationId(id("c")),
    };
    // The unit of work never committed: the staging fails and its file is collected.
    let s = staged_for(&fx, "t1", b"lost acknowledgment");
    let env = Preparation::new(&*fx.store, None, None);
    let prepared = Prepared::new(Staging::Staged(s.clone()));
    fx.svc
        .settle(&fx.user(), Some(&prepared), Some(&unknown), &env);
    assert_eq!(op_state(&fx, &s.operation_id), OperationState::Failed);
    assert!(!fx.blob_file(&s.digest).exists());
    // The unit of work did commit (the acknowledgment was lost): the staging completes.
    let s = staged_for(&fx, "t2", b"committed after all");
    let st = s.clone();
    fx.write(move |tx| {
        tx.artifacts()
            .put_blob(&st.digest, st.byte_count, &st.generation, &st.relative_path)?;
        let artifact = StoredArtifact {
            id: id("artifact-x"),
            origin_project_id: Some(project("project-a")),
            origin_work_id: None,
            title: "X".into(),
            revision: 1,
            scope: ArtifactScope::Project(project("project-a")),
            owner: None,
            retention: ArtifactRetention::Explicit,
            scope_revision: 1,
            reference_revision: 1,
            current_version_id: None,
            state: ArtifactState::Live,
            created_at_ms: T0,
            provenance: json!({}),
        };
        tx.artifacts().insert_artifact(&artifact)?;
        tx.artifacts().insert_version(&StoredVersion {
            id: id("version-x"),
            artifact_id: id("artifact-x"),
            version_no: 1,
            blob_digest: st.digest.clone(),
            byte_count: st.byte_count,
            blob_generation: st.generation.clone(),
            media_type: "text/plain".into(),
            created_at_ms: T0,
            deleted_at_ms: None,
            source: json!({"operationId": st.operation_id.0.as_str()}),
        })
    });
    let prepared = Prepared::new(Staging::Staged(s.clone()));
    fx.svc
        .settle(&fx.user(), Some(&prepared), Some(&unknown), &env);
    assert_eq!(
        op_state(&fx, &s.operation_id),
        OperationState::ObservedComplete
    );
    assert!(fx.blob_file(&s.digest).exists());
    // A resolution that cannot be written is retried by the next collection in this boot.
    let s = staged_for(&fx, "t3", b"resolution deferred");
    let flaky = Flaky {
        inner: fx.store.clone(),
        refuse: AtomicU64::new(1),
    };
    let env = Preparation::new(&flaky, None, None);
    let prepared = Prepared::new(Staging::Staged(s.clone()));
    fx.svc.settle(&fx.user(), Some(&prepared), None, &env);
    assert_eq!(op_state(&fx, &s.operation_id), OperationState::Dispatching);
    fx.svc.collect(&*fx.store).unwrap();
    assert_eq!(op_state(&fx, &s.operation_id), OperationState::Failed);
    assert!(!fx.blob_file(&s.digest).exists());
}

#[test]
fn a_corrupt_existing_file_is_an_integrity_refusal_and_recovery_quarantines_it() {
    let fx = Fx::new();
    let user = fx.user();
    let bytes = b"0123456789 evidence";
    let first = fx.saved("t1", "First", "text/plain", bytes).artifact;
    let d = hex(&first.sha256);
    // Same length, different content.
    std::fs::write(fx.blob_file(&d), b"9876543210 evidence").unwrap();
    // Corrupt bytes are never served.
    assert_eq!(
        fault(fx.query(&user, "artifacts.read", version_query("Read", &first), None)).code,
        DomainErrorCode::NotFound
    );
    fx.source("t2", "t2.bin", bytes, SourceOrigin::default());
    let f = refused(fx.save(&user, "project-a", "Again", "text/plain", "t2", bytes));
    assert_eq!(
        (f.code, target(&f), f.retry),
        (
            DomainErrorCode::StorageUnavailable,
            INTEGRITY_TARGET,
            devworks_core::protocol::RetryAdvice::RefreshAndNewRequest
        )
    );
    // The corrupt generation is kept as evidence in quarantine, never unlinked.
    assert!(!fx.blob_file(&d).exists());
    assert_eq!(
        std::fs::read_dir(fx.h.root.join("quarantine"))
            .unwrap()
            .count(),
        1
    );
    let report = fx.svc.recover(&*fx.store).unwrap();
    assert_eq!(report.missing, vec![d.clone()]);
    assert_eq!(
        fx.blob(&d).unwrap().state,
        BlobState::Present,
        "metadata unchanged"
    );
    // Saving the bytes again publishes a verified copy; both versions read again.
    fx.source("t3", "t3.bin", bytes, SourceOrigin::default());
    let again = saved(fx.save(&user, "project-a", "Third", "text/plain", "t3", bytes)).artifact;
    assert_eq!(read_text(&fx, &user, &again).as_bytes(), bytes);
    assert_eq!(read_text(&fx, &user, &first).as_bytes(), bytes);
}

#[test]
fn a_stream_whose_file_disappeared_is_not_found() {
    let fx = Fx::new();
    let user = fx.user();
    let r = fx
        .saved("t1", "Binary", "application/octet-stream", b"\x00\x01\x02")
        .artifact;
    let OperationResult::ArtifactsRead {
        value: ArtifactReadContent::Binary { stream_id, .. },
    } = result(fx.query(&user, "artifacts.read", version_query("Read", &r), None))
    else {
        panic!()
    };
    std::fs::remove_file(fx.blob_file(&hex(&r.sha256))).unwrap();
    let authority = fx.authority();
    assert!(matches!(
        fx.svc
            .open_stream(&authority, &*fx.store, &user, &stream_id),
        Err(StreamRefusal::NotFound)
    ));
}

#[test]
fn history_aggregates_never_repeat_a_revision() {
    let fx = Fx::new();
    let user = fx.user();
    let r = fx.saved("t1", "Agg", "text/plain", b"aggregates").artifact;
    summary(fx.reference(&user, &r, json!({"kind": "root", "id": "root-a"}), 1));
    let (svc, aid, ctx) = (fx.svc.clone(), r.artifact_id.clone(), user.clone());
    fx.write(move |tx| {
        as_failure(svc.share(
            tx,
            &ctx,
            &aid,
            &project("project-b"),
            &Revision::new(1).unwrap(),
        ))
    });
    let a = fx.artifact(&r.artifact_id);
    summary(fx.delete(
        &user,
        json!({"kind": "DetachProject", "artifactId": r.artifact_id, "projectId": "project-b",
            "expectedReferenceRevision": a.reference_revision.to_string()}),
    ));
    let a = fx.artifact(&r.artifact_id);
    summary(fx.reference(
        &user,
        &r,
        json!({"kind": "root", "id": "task-a"}),
        a.reference_revision,
    ));
    let mut seen = std::collections::HashSet::new();
    for e in fx.events() {
        if e.aggregate_id == r.artifact_id.as_str() {
            assert!(
                seen.insert((e.aggregate_kind.clone(), e.aggregate_revision)),
                "{} repeats {} revision {}",
                e.kind,
                e.aggregate_kind,
                e.aggregate_revision
            );
        }
    }
    assert!(seen.len() >= 5);
}

#[test]
fn previews_are_served_from_the_derived_cache_until_it_is_collected() {
    let fx = Fx::new();
    let user = fx.user();
    let hook = HookFiles::new(fx.files.clone());
    let (svc, cases) = fx.service_with(hook.files.clone(), fx.sources.clone());
    fx.source("t1", "t1.bin", b"cached preview", SourceOrigin::default());
    let frame = fx.save_frame(
        &fx.key(),
        "project-a",
        "P",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "t1"}),
        b"cached preview",
    );
    let authority = fx.authority();
    let r =
        saved(fx.command_via(&cases, &authority, &user, &frame, WriteOptions::fixture())).artifact;
    let gateway = Gateway {
        authority: &authority,
        store: &*fx.store,
        ids: &*fx.h.ids,
    };
    let preview = || {
        let frame = json!({"protocol": "1.0-draft.1", "queryId": "q-p", "limit": 1,
            "query": version_query("Preview", &r)});
        match result(
            cases
                .query(
                    &gateway,
                    &user,
                    "artifacts.preview",
                    frame.to_string().as_bytes(),
                )
                .unwrap(),
        ) {
            OperationResult::ArtifactsPreview { value } => value.preview,
            other => panic!("{other:?}"),
        }
    };
    let first = preview();
    let reads = hook.read_ranges();
    assert!(reads >= 1);
    let second = preview();
    assert_eq!(hook.read_ranges(), reads, "cache hit reads the source");
    assert_eq!(hex(&first.sha256), hex(&second.sha256));
    assert!(svc.collect_derived().unwrap() >= 1);
    let third = preview();
    assert!(hook.read_ranges() > reads, "rebuilt after collection");
    assert_eq!(hex(&first.sha256), hex(&third.sha256));
}

#[test]
fn host_issued_sources_resolve_only_for_their_binding() {
    use crate::fs::sources::{HostArtifactSources, IssueRefusal};
    let fx = Fx::new();
    let sources = Arc::new(HostArtifactSources::new(
        fx.h.clock.clone(),
        fx.h.ids.clone(),
    ));
    let (_, cases) = fx.service_with(fx.files.clone(), sources.clone());
    let authority = fx.authority();
    let dir = fx.h.root.path().with_extension("picked");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("picked.txt");
    std::fs::write(&file, b"picked by the user").unwrap();
    let bytes = b"picked by the user";
    let save = |ctx: &InvocationContext, p: &str, source: Value| {
        let frame = fx.save_frame(&fx.key(), p, "Picked", "text/plain", source, bytes);
        fx.command_via(&cases, &authority, ctx, &frame, WriteOptions::fixture())
    };
    let in_a = fx
        .user()
        .with_lineage(Some(project("project-a")), None, None);
    // Only user ingress mints upload tickets, and only for regular files.
    assert_eq!(
        sources.mint_upload(
            &fx.ctx("agent-a", PrincipalKind::Agent, None),
            &file,
            60_000
        ),
        Err(IssueRefusal::HumanOnly)
    );
    assert_eq!(
        sources.mint_upload(&in_a, &dir, 60_000),
        Err(IssueRefusal::NotAFile)
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&file, dir.join("link.txt")).unwrap();
        assert_eq!(
            sources.mint_upload(&in_a, &dir.join("link.txt"), 60_000),
            Err(IssueRefusal::NotAFile)
        );
    }
    // A ticket is always bound to a project.
    assert_eq!(
        sources.mint_upload(&fx.user(), &file, 60_000),
        Err(IssueRefusal::Invalid(
            "an upload ticket is bound to a project"
        ))
    );
    let ticket = sources.mint_upload(&in_a, &file, 60_000).unwrap();
    let upload = json!({"kind": "Upload", "ticketId": ticket});
    // Another principal, another project and an expired ticket are refused.
    let agent = fx.ctx("agent-a", PrincipalKind::Agent, Some("project-a"));
    assert_eq!(
        refused(save(&agent, "project-a", upload.clone())).code,
        DomainErrorCode::NotFound
    );
    assert_eq!(
        refused(save(&fx.user(), "project-b", upload.clone())).code,
        DomainErrorCode::PermissionDenied
    );
    let r = saved(save(&in_a, "project-a", upload.clone())).artifact;
    assert_eq!(read_text(&fx, &in_a, &r).as_bytes(), bytes);
    let stored = fx.artifact(&r.artifact_id);
    assert_eq!(stored.provenance["originalName"], "picked.txt");
    fx.h.clock.0.store(T0 + 61_000, Ordering::SeqCst);
    assert_eq!(
        refused(save(&in_a, "project-a", upload)).code,
        DomainErrorCode::NotFound
    );
    fx.h.clock.0.store(T0, Ordering::SeqCst);
    // Attachments and work outputs are registered by the host for their owning records.
    let host = fx.ctx("host", PrincipalKind::Host, None);
    assert_eq!(
        sources.register_attachment(
            &fx.user(),
            &id("att-1"),
            &project("project-a"),
            &dir,
            "picked.txt",
            None
        ),
        Err(IssueRefusal::HostOnly)
    );
    sources
        .register_attachment(
            &host,
            &id("att-1"),
            &project("project-a"),
            &dir,
            "picked.txt",
            Some("orig.txt".into()),
        )
        .unwrap();
    let attachment = json!({"kind": "Attachment", "attachmentId": "att-1"});
    assert_eq!(
        refused(save(&fx.user(), "project-b", attachment.clone())).code,
        DomainErrorCode::PermissionDenied
    );
    saved(save(&fx.user(), "project-a", attachment.clone()));
    // A handle of another kind is unknown.
    assert_eq!(
        refused(save(
            &fx.user(),
            "project-a",
            json!({"kind": "WorkOutput", "fileHandle": "att-1"})
        ))
        .code,
        DomainErrorCode::NotFound
    );
    sources
        .register_work_output(
            &host,
            &id("out-1"),
            &actor("agent-a"),
            &project("project-a"),
            Some(RootId(id("root-a"))),
            &dir,
            "picked.txt",
            SourceOrigin {
                repository_revision: Some("abc123".into()),
                ..SourceOrigin::default()
            },
        )
        .unwrap();
    let output = json!({"kind": "WorkOutput", "fileHandle": "out-1"});
    let worker = fx.worker("agent-a");
    let r = saved(save(&worker, "project-a", output.clone())).artifact;
    assert_eq!(
        fx.artifact(&r.artifact_id).provenance["repositoryRevision"],
        "abc123"
    );
    assert_eq!(
        refused(save(&fx.worker("agent-p"), "project-a", output.clone())).code,
        DomainErrorCode::NotFound
    );
    // A root-bound handle needs exactly that root: an invocation without one does not qualify.
    let rootless = fx.ctx("agent-a", PrincipalKind::Agent, Some("project-a"));
    assert_eq!(
        refused(save(&rootless, "project-a", output)).code,
        DomainErrorCode::PermissionDenied
    );
    // A registration never overwrites an existing handle of its kind; kinds are separate.
    assert_eq!(
        sources.register_work_output(
            &host,
            &id("out-1"),
            &actor("agent-p"),
            &project("project-a"),
            None,
            &dir,
            "picked.txt",
            SourceOrigin::default(),
        ),
        Err(IssueRefusal::Duplicate)
    );
    sources
        .register_work_output(
            &host,
            &id("att-1"),
            &actor("agent-a"),
            &project("project-a"),
            Some(RootId(id("root-a"))),
            &dir,
            "picked.txt",
            SourceOrigin::default(),
        )
        .unwrap();
    saved(save(
        &worker,
        "project-a",
        json!({"kind": "WorkOutput", "fileHandle": "att-1"}),
    ));
    assert_eq!(
        refused(save(
            &fx.user(),
            "project-a",
            json!({"kind": "Upload", "ticketId": "unknown"})
        ))
        .code,
        DomainErrorCode::NotFound
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------------------------
// Generation-qualified blob files: no stale remover can reach a newer incarnation.

/// A store that runs a hook before admitting its next write.
struct HookStore {
    inner: Arc<SqliteStore>,
    before_write: Mutex<Option<OnResolve>>,
}
impl ApplicationStore for HookStore {
    fn info(&self) -> StoreInfo {
        self.inner.info()
    }
    fn submit_write(
        &self,
        options: WriteOptions,
        job: Box<dyn WriteJob>,
    ) -> Result<(), StorageError> {
        HookFiles::fire(&self.before_write);
        self.inner.submit_write(options, job)
    }
    fn read(
        &self,
        options: &ReadOptions,
        work: &mut dyn FnMut(&dyn ReadSnapshot) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        self.inner.read(options, work)
    }
}

impl Fx {
    /// Every file generation of `digest` on disk.
    fn generations(&self, digest: &str) -> Vec<String> {
        self.files
            .stored_files()
            .unwrap()
            .into_iter()
            .filter(|(d, _)| d == digest)
            .map(|(_, g)| g)
            .collect()
    }
    /// Saves and then deletes `bytes`, leaving its generation `UnlinkPending`.
    fn deleted(&self, handle: &str, bytes: &[u8]) -> BlobRecord {
        let r = self.saved(handle, "Deleted", "text/plain", bytes).artifact;
        let a = self.artifact(&r.artifact_id);
        summary(self.delete(
            &self.user(),
            delete_version(&r, a.revision, a.reference_revision),
        ));
        let b = self.blob(&hex(&r.sha256)).unwrap();
        assert_eq!(b.state, BlobState::UnlinkPending);
        b
    }
    /// Claims an `UnlinkPending` generation as `owner` (a claimant that then stops).
    fn claim(&self, b: &BlobRecord, owner: &str) {
        let (d, g, o) = (b.digest.clone(), b.generation.clone(), owner.to_owned());
        assert!(self.write(move |tx| tx.artifacts().claim_blob(&d, &g, &o)));
    }
}

#[test]
fn a_stale_claim_finished_meanwhile_never_removes_the_newer_generation() {
    // The review's ABA: recovery lists a claim; its owner finishes it; a save publishes and
    // commits a fresh incarnation; recovery's stale step must not reach the new file.
    let fx = Fx::new();
    let bytes = b"probe bytes for the stale claim";
    let old = fx.deleted("t1", bytes);
    fx.claim(&old, "earlier-boot.claimant");
    fx.source("t2", "t2.bin", bytes, SourceOrigin::default());
    let slot = Arc::new(Mutex::new(None));
    let save = save_into(&fx, "t2", bytes, slot.clone());
    let (files, store, b) = (fx.files.clone(), fx.store.clone(), old.clone());
    let hooked = HookStore {
        inner: fx.store.clone(),
        before_write: Mutex::new(Some(Box::new(move || {
            // Between recovery's listing and its adoption: the owner finishes, then the save.
            files.unlink(&b.digest, &b.generation).unwrap();
            let (d, g) = (b.digest.clone(), b.generation.clone());
            run_write(&*store, WriteOptions::fixture(), move |tx| {
                tx.artifacts()
                    .finish_claim(&d, &g, "earlier-boot.claimant", None)
            })
            .unwrap();
            save();
        }))),
    };
    let report = fx.svc.recover(&hooked).unwrap();
    let new = saved(slot.lock().unwrap().take().expect("save ran")).artifact;
    assert!(report.finished_unlinks.is_empty(), "{report:?}");
    let row = fx.blob(&old.digest).unwrap();
    assert_eq!(row.state, BlobState::Present);
    assert_ne!(row.generation, old.generation, "a fresh generation");
    assert_eq!(read_text(&fx, &fx.user(), &new).as_bytes(), bytes);
    assert_eq!(fx.generations(&old.digest), vec![row.generation]);
    fx.assert_present_blobs_have_files();
}

#[test]
fn a_stale_remover_mid_unlink_never_reaches_the_newer_generation() {
    // Recovery has adopted the claim and is removing the file when a second recovery adopts
    // it, finishes it and a save commits a fresh generation; the first remover's removal is of
    // its exact (old) generation only.
    let fx = Fx::new();
    let bytes = b"mid-unlink bytes";
    let old = fx.deleted("t1", bytes);
    fx.claim(&old, "earlier-boot.claimant");
    fx.source("t2", "t2.bin", bytes, SourceOrigin::default());
    let hook = HookFiles::new(fx.files.clone());
    let (r1, _) = fx.service_with(hook.files.clone(), fx.sources.clone());
    let slot = Arc::new(Mutex::new(None));
    let save = save_into(&fx, "t2", bytes, slot.clone());
    let second = Arc::new(Mutex::new(None));
    let (svc, store, out) = (fx.svc.clone(), fx.store.clone(), second.clone());
    *hook.on_unlink.lock().unwrap() = Some(Box::new(move || {
        *out.lock().unwrap() = Some(svc.recover(&*store).unwrap());
        save();
    }));
    let first = r1.recover(&*fx.store).unwrap();
    let second = second.lock().unwrap().take().unwrap();
    // Exactly one holder finished the claim (adoption is a compare-and-set).
    assert_eq!(
        first.finished_unlinks.len() + second.finished_unlinks.len(),
        1,
        "{first:?} {second:?}"
    );
    let new = saved(slot.lock().unwrap().take().unwrap()).artifact;
    assert_eq!(read_text(&fx, &fx.user(), &new).as_bytes(), bytes);
    let row = fx.blob(&old.digest).unwrap();
    assert_eq!(fx.generations(&old.digest), vec![row.generation]);
    fx.assert_present_blobs_have_files();
}

#[test]
fn a_stale_adopter_never_takes_over_a_newer_claim() {
    let fx = Fx::new();
    let bytes = b"stale adopter";
    let old = fx.deleted("t1", bytes);
    fx.claim(&old, "earlier-boot.claimant");
    let (svc, store, sources, files) = (
        fx.svc.clone(),
        fx.store.clone(),
        fx.sources.clone(),
        fx.files.clone(),
    );
    let cases = fx.cases.clone();
    let (ids, clock, user) = (fx.h.ids.clone(), fx.h.clock.clone(), fx.user());
    let frame = fx.save_frame(
        &fx.key(),
        "project-a",
        "Again",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "t2"}),
        bytes,
    );
    fx.source("t2", "t2.bin", bytes, SourceOrigin::default());
    let newer = Arc::new(Mutex::new(None));
    let out = newer.clone();
    let hooked = HookStore {
        inner: fx.store.clone(),
        before_write: Mutex::new(Some(Box::new(move || {
            let _ = (&sources, &files);
            // Before the stale adopter's compare-and-set: another recovery finishes the old
            // claim, the bytes are saved again (new generation), deleted again, and a live
            // collector claims the new generation.
            svc.recover(&*store).unwrap();
            let authority = HostAuthority {
                store: &*store,
                clock: &*clock,
                protected_branches: &[],
            };
            let gateway = Gateway {
                authority: &authority,
                store: &*store,
                ids: &*ids,
            };
            let reply = cases
                .command(
                    &gateway,
                    &user,
                    "artifacts.save",
                    frame.to_string().as_bytes(),
                )
                .unwrap();
            let r = saved(reply).artifact;
            let (aid, vid) = (r.artifact_id.clone(), r.version_id.clone());
            let d = String::from(r.sha256.clone());
            let row = run_write(&*store, WriteOptions::fixture(), move |tx| {
                let now = tx.now_ms();
                tx.artifacts().tombstone_version(&vid, now)?;
                tx.artifacts().set_blob_state(
                    &d,
                    BlobState::Present,
                    BlobState::UnlinkPending,
                    None,
                )?;
                let b = tx.artifacts().blob(&d)?.unwrap();
                assert!(
                    tx.artifacts()
                        .claim_blob(&d, &b.generation, "live.collector")?
                );
                let _ = aid;
                Ok(b)
            })
            .unwrap();
            *out.lock().unwrap() = Some(row);
        }))),
    };
    let report = fx.svc.recover(&hooked).unwrap();
    let newer = newer.lock().unwrap().take().unwrap();
    assert!(report.finished_unlinks.is_empty(), "{report:?}");
    let row = fx.blob(&old.digest).unwrap();
    assert_ne!(newer.generation, old.generation);
    assert_eq!(
        (
            row.state,
            row.generation.as_str(),
            row.claim_owner.as_deref()
        ),
        (
            BlobState::Unlinking,
            newer.generation.as_str(),
            Some("live.collector")
        ),
        "the live claim is untouched"
    );
    assert_eq!(fx.generations(&old.digest), vec![newer.generation]);
}

#[test]
fn abandon_recovery_and_a_save_of_the_same_bytes_interleave_safely() {
    let fx = Fx::new();
    let bytes = b"abandoned, recovered, saved";
    fx.source("t1", "t1.bin", bytes, SourceOrigin::default());
    fx.source("t2", "t2.bin", bytes, SourceOrigin::default());
    let hook = HookFiles::new(fx.files.clone());
    let (_, cases) = fx.service_with(hook.files.clone(), fx.sources.clone());
    let slot = Arc::new(Mutex::new(None));
    let save = save_into(&fx, "t2", bytes, slot.clone());
    let (svc, store) = (fx.svc.clone(), fx.store.clone());
    // While save A's abandon removes its own generation: recovery runs and save B commits.
    *hook.on_unlink.lock().unwrap() = Some(Box::new(move || {
        svc.recover(&*store).unwrap();
        save();
    }));
    let frame = fx.save_frame(
        &fx.key(),
        "project-a",
        "A",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "t1"}),
        bytes,
    );
    let authority = fx.authority();
    let f = refused(fx.command_via(
        &cases,
        &authority,
        &refused_after_staging(&fx),
        &frame,
        WriteOptions::fixture(),
    ));
    assert_eq!(target(&f), "origin_work");
    let b = saved(slot.lock().unwrap().take().unwrap()).artifact;
    assert_eq!(read_text(&fx, &fx.user(), &b).as_bytes(), bytes);
    let row = fx.blob(&hex(&b.sha256)).unwrap();
    assert_eq!(fx.generations(&row.digest), vec![row.generation]);
    fx.assert_present_blobs_have_files();
}

#[test]
fn collection_recovery_and_a_save_of_the_same_bytes_interleave_safely() {
    let fx = Fx::new();
    let bytes = b"collected, recovered, saved";
    let old = fx.deleted("t1", bytes);
    fx.source("t2", "t2.bin", bytes, SourceOrigin::default());
    let hook = HookFiles::new(fx.files.clone());
    let (collector, _) = fx.service_with(hook.files.clone(), fx.sources.clone());
    let slot = Arc::new(Mutex::new(None));
    let save = save_into(&fx, "t2", bytes, slot.clone());
    let (svc, store) = (fx.svc.clone(), fx.store.clone());
    // While the collector removes the old generation: recovery adopts and finishes its claim,
    // then a save of the same bytes commits a fresh generation.
    *hook.on_unlink.lock().unwrap() = Some(Box::new(move || {
        svc.recover(&*store).unwrap();
        save();
    }));
    let report = collector.collect(&*fx.store).unwrap();
    assert!(report.unlinked.is_empty(), "adopted meanwhile: {report:?}");
    let new = saved(slot.lock().unwrap().take().unwrap()).artifact;
    assert_eq!(read_text(&fx, &fx.user(), &new).as_bytes(), bytes);
    let row = fx.blob(&old.digest).unwrap();
    assert_eq!(row.state, BlobState::Present);
    assert_ne!(row.generation, old.generation);
    assert_eq!(fx.generations(&old.digest), vec![row.generation]);
}

#[test]
fn a_crash_between_claim_and_removal_is_finished_by_recovery() {
    for after_unlink in [false, true] {
        let fx = Fx::new();
        let bytes = format!("crash around removal {after_unlink}").into_bytes();
        let old = fx.deleted("t1", &bytes);
        let hook = HookFiles::new(fx.files.clone());
        let (collector, _) = fx.service_with(hook.files.clone(), fx.sources.clone());
        let slot = if after_unlink {
            &hook.after_unlink
        } else {
            &hook.on_unlink
        };
        *slot.lock().unwrap() = Some(Box::new(|| panic!("simulated crash")));
        let crashed = catch_unwind(AssertUnwindSafe(|| collector.collect(&*fx.store)));
        assert!(crashed.is_err());
        drop((collector, hook));
        let row = fx.blob(&old.digest).unwrap();
        assert_eq!(row.state, BlobState::Unlinking, "the claim committed");
        assert_eq!(fx.generations(&old.digest).is_empty(), after_unlink);
        let fx = fx.restart();
        let report = fx.svc.recover(&*fx.store).unwrap();
        assert_eq!(
            report.finished_unlinks,
            vec![old.digest.clone()],
            "{report:?}"
        );
        let row = fx.blob(&old.digest).unwrap();
        assert_eq!((row.state, row.claim_owner), (BlobState::Unlinked, None));
        assert!(fx.generations(&old.digest).is_empty());
        // The bytes can be saved again as a new generation.
        let r = fx.saved("t2", "Again", "text/plain", &bytes).artifact;
        assert_eq!(read_text(&fx, &fx.user(), &r).as_bytes(), &bytes[..]);
    }
}

#[test]
fn an_orphaned_claim_of_this_boot_is_finished_by_the_next_collection() {
    let fx = Fx::new();
    let bytes = b"orphaned claim";
    let old = fx.deleted("t1", bytes);
    fx.claim(&old, "this-boot.stopped-claimant");
    // A save meanwhile is refused as retryable instead of waiting for a restart.
    fx.source("t2", "t2.bin", bytes, SourceOrigin::default());
    assert_eq!(
        rejected(fx.save(&fx.user(), "project-a", "Busy", "text/plain", "t2", bytes)),
        Rejection::StorageUnavailable
    );
    let report = fx.svc.collect(&*fx.store).unwrap();
    assert_eq!(report.unlinked, vec![old.digest.clone()]);
    assert_eq!(fx.blob(&old.digest).unwrap().state, BlobState::Unlinked);
    let r = saved(fx.save(&fx.user(), "project-a", "Again", "text/plain", "t2", bytes)).artifact;
    assert_eq!(read_text(&fx, &fx.user(), &r).as_bytes(), bytes);
}

#[test]
fn claims_beyond_one_page_are_all_finished() {
    let fx = Fx::new();
    // 501 claims left by an earlier boot.
    let rows: Vec<BlobRecord> = (0..501)
        .map(|i| {
            let bytes = format!("claim page {i}").into_bytes();
            let digest = sha256_hex(&bytes);
            let generation = format!("gen-{i}");
            fx.files
                .publish(
                    &format!("p{i}.part"),
                    &mut &bytes[..],
                    &digest,
                    bytes.len() as u64,
                    None,
                    &generation,
                )
                .unwrap();
            let path = fx.files.managed_path(&digest, &generation).unwrap();
            let n = bytes.len() as i64;
            let (d, g) = (digest.clone(), generation.clone());
            fx.write(move |tx| {
                tx.artifacts().put_blob(&d, n, &g, &path)?;
                tx.artifacts().set_blob_state(
                    &d,
                    BlobState::Present,
                    BlobState::UnlinkPending,
                    None,
                )?;
                assert!(tx.artifacts().claim_blob(&d, &g, "earlier-boot.claimant")?);
                tx.artifacts().blob(&d).map(Option::unwrap)
            })
        })
        .collect();
    let report = fx.svc.recover(&*fx.store).unwrap();
    assert_eq!(report.finished_unlinks.len(), 501);
    for b in rows {
        assert_eq!(fx.blob(&b.digest).unwrap().state, BlobState::Unlinked);
    }
    assert!(fx.files.stored_files().unwrap().is_empty());
}

#[test]
fn recovery_quarantines_a_corrupt_present_generation_and_a_save_heals_it() {
    let fx = Fx::new();
    let user = fx.user();
    let bytes = b"bit rot after first verification";
    let r = fx.saved("t1", "Rot", "text/plain", bytes).artifact;
    let d = hex(&r.sha256);
    let before = fx.blob(&d).unwrap();
    std::fs::write(fx.blob_file(&d), b"BIT ROT AFTER FIRST VERIFICATION").unwrap();
    let report = fx.svc.recover(&*fx.store).unwrap();
    assert_eq!(report.quarantined, vec![d.clone()]);
    assert_eq!(fx.blob(&d).unwrap(), before, "metadata unchanged");
    assert_eq!(
        fault(fx.query(&user, "artifacts.read", version_query("Read", &r), None)).code,
        DomainErrorCode::NotFound
    );
    fx.source("t2", "t2.bin", bytes, SourceOrigin::default());
    saved(fx.save(&user, "project-a", "Heal", "text/plain", "t2", bytes));
    assert_ne!(fx.blob(&d).unwrap().generation, before.generation, "healed");
    assert_eq!(read_text(&fx, &user, &r).as_bytes(), bytes);
}

// ---------------------------------------------------------------------------------------------
// Retire on claim: a generation ever claimed for removal is permanently dead.

impl Fx {
    /// The native adapter with injectable removal and quarantine failures (a transient sharing
    /// violation or EIO).
    fn faulty(&self, fail_unlink: bool, fail_quarantine_of: Option<String>) -> Arc<FaultFiles> {
        let files = FaultFiles::over(self.files.clone());
        files.refuse_defaults(&[FileOp::OpenControlled, FileOp::ReadRangeControlled]);
        if fail_unlink {
            files.before(FileOp::Unlink, |_| {
                Err(FileFault::Io("sharing violation".into()))
            });
        }
        if let Some(digest) = fail_quarantine_of {
            files.before(FileOp::Quarantine, move |call| {
                if call.digest == digest {
                    Err(FileFault::Io("quarantine refused".into()))
                } else {
                    Ok(())
                }
            });
        }
        files
    }
}

#[test]
fn an_adopted_claim_whose_removal_failed_is_retired_and_never_reused() {
    // Collector A claims G and is about to remove it. Recovery B adopts A's live claim, its
    // removal fails transiently, so G is retired. A save of the same bytes must bind a fresh
    // generation, and A's late removal of G can then only remove dead bytes.
    let fx = Fx::new();
    let bytes = b"adopted live claim, failed retry";
    let old = fx.deleted("t1", bytes);
    fx.source("t2", "t2.bin", bytes, SourceOrigin::default());
    let hook = HookFiles::new(fx.files.clone());
    let (collector_a, _) = fx.service_with(hook.files.clone(), fx.sources.clone());
    let (recovery_b, _) = fx.service_with(fx.faulty(true, None), fx.sources.clone());
    let slot = Arc::new(Mutex::new(None));
    let save = save_into(&fx, "t2", bytes, slot.clone());
    let (store, b_report) = (fx.store.clone(), Arc::new(Mutex::new(None)));
    let out = b_report.clone();
    *hook.on_unlink.lock().unwrap() = Some(Box::new(move || {
        *out.lock().unwrap() = Some(recovery_b.recover(&*store).unwrap());
        save();
    }));
    let a = collector_a.collect(&*fx.store).unwrap();
    assert!(a.unlinked.is_empty(), "adopted meanwhile: {a:?}");
    let b = b_report.lock().unwrap().take().unwrap();
    assert_eq!(
        b.failed_unlinks.len(),
        1,
        "the adopted failure is reported: {b:?}"
    );
    let new = saved(slot.lock().unwrap().take().expect("save ran")).artifact;
    let row = fx.blob(&old.digest).unwrap();
    assert_eq!(row.state, BlobState::Present);
    assert_ne!(
        row.generation, old.generation,
        "a retired generation is never reused"
    );
    assert_eq!(read_text(&fx, &fx.user(), &new).as_bytes(), bytes);
    assert_eq!(fx.generations(&old.digest), vec![row.generation]);
    assert!(fx.svc.recover(&*fx.store).unwrap().missing.is_empty());
}

#[test]
fn a_failed_removal_retires_the_generation_and_a_later_pass_removes_it() {
    let fx = Fx::new();
    let bytes = b"retired, then removed";
    let old = fx.deleted("t1", bytes);
    let (failing, _) = fx.service_with(fx.faulty(true, None), fx.sources.clone());
    let report = failing.collect(&*fx.store).unwrap();
    assert_eq!(report.failed.len(), 1);
    let row = fx.blob(&old.digest).unwrap();
    assert_eq!(
        (row.state, row.generation.as_str()),
        (BlobState::Retired, old.generation.as_str())
    );
    // Never offered for reuse: a save binds a fresh generation.
    fx.source("t2", "t2.bin", bytes, SourceOrigin::default());
    let r = saved(fx.save(&fx.user(), "project-a", "Again", "text/plain", "t2", bytes)).artifact;
    let row = fx.blob(&old.digest).unwrap();
    assert_ne!(row.generation, old.generation);
    assert_eq!(read_text(&fx, &fx.user(), &r).as_bytes(), bytes);
    // The dead generation's file is removed by the next recovery.
    assert_eq!(fx.generations(&old.digest).len(), 2);
    fx.svc.recover(&*fx.store).unwrap();
    assert_eq!(fx.generations(&old.digest), vec![row.generation]);
    // Without a new save, a retired generation is retried by the next collection.
    let other = fx.deleted("t3", b"retired then collected");
    failing.collect(&*fx.store).unwrap();
    assert_eq!(fx.blob(&other.digest).unwrap().state, BlobState::Retired);
    let report = fx.svc.collect(&*fx.store).unwrap();
    assert_eq!(report.unlinked, vec![other.digest.clone()]);
    assert!(fx.generations(&other.digest).is_empty());
}

#[test]
fn reusing_a_pending_generation_while_collection_claims_it_is_refused() {
    // A save verifies and reuses UnlinkPending G; a full collection claims and removes G before
    // the save binds. The bind refuses (Busy) instead of naming the removed generation.
    let fx = Fx::new();
    let bytes = b"reuse vs claim";
    let old = fx.deleted("t1", bytes);
    fx.source("t2", "t2.bin", bytes, SourceOrigin::default());
    let hook = HookFiles::new(fx.files.clone());
    let (_, cases) = fx.service_with(hook.files.clone(), fx.sources.clone());
    let (svc, store) = (fx.svc.clone(), fx.store.clone());
    *hook.after_publish.lock().unwrap() = Some(Box::new(move || {
        assert_eq!(svc.collect(&*store).unwrap().unlinked.len(), 1);
    }));
    let frame = fx.save_frame(
        &fx.key(),
        "project-a",
        "Reuse",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "t2"}),
        bytes,
    );
    let authority = fx.authority();
    let reply = fx.command_via(
        &cases,
        &authority,
        &fx.user(),
        &frame,
        WriteOptions::fixture(),
    );
    assert_eq!(rejected(reply), Rejection::StorageUnavailable);
    let row = fx.blob(&old.digest).unwrap();
    assert_eq!(row.state, BlobState::Unlinked);
    fx.assert_present_blobs_have_files();
    // The retry publishes a fresh generation.
    let r = saved(fx.command_via(
        &cases,
        &authority,
        &fx.user(),
        &frame,
        WriteOptions::fixture(),
    ))
    .artifact;
    assert_eq!(read_text(&fx, &fx.user(), &r).as_bytes(), bytes);
    assert_ne!(fx.blob(&old.digest).unwrap().generation, old.generation);
}

#[test]
fn healing_past_a_wrong_length_generation_quarantines_it() {
    let fx = Fx::new();
    let bytes = b"wrong length theirs";
    let old = fx.deleted("t1", bytes);
    fx.svc.collect(&*fx.store).unwrap();
    assert_eq!(fx.blob(&old.digest).unwrap().state, BlobState::Unlinked);
    fx.source("ta", "ta.bin", bytes, SourceOrigin::default());
    fx.source("tb", "tb.bin", bytes, SourceOrigin::default());
    let hook = HookFiles::new(fx.files.clone());
    let (_, cases) = fx.service_with(hook.files.clone(), fx.sources.clone());
    // After A published its own generation, B commits its own and B's file is truncated.
    let slot = Arc::new(Mutex::new(None));
    let save_b = save_into(&fx, "tb", bytes, slot.clone());
    let (store, root) = (fx.store.clone(), fx.h.root.path().to_path_buf());
    let digest = old.digest.clone();
    *hook.after_publish.lock().unwrap() = Some(Box::new(move || {
        save_b();
        let d = digest.clone();
        let b = read_snapshot(&*store, &ReadOptions::default(), |s| s.artifacts().blob(&d))
            .unwrap()
            .unwrap();
        std::fs::write(root.join(b.relative_path), b"short").unwrap();
    }));
    let frame = fx.save_frame(
        &fx.key(),
        "project-a",
        "A",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "ta"}),
        bytes,
    );
    let authority = fx.authority();
    let a = saved(fx.command_via(
        &cases,
        &authority,
        &fx.user(),
        &frame,
        WriteOptions::fixture(),
    ))
    .artifact;
    let b = saved(slot.lock().unwrap().take().unwrap()).artifact;
    // The corrupt generation was moved into quarantine (evidence), not swept away.
    assert_eq!(
        std::fs::read_dir(fx.h.root.join("quarantine"))
            .unwrap()
            .count(),
        1
    );
    let row = fx.blob(&old.digest).unwrap();
    assert_eq!(fx.generations(&old.digest), vec![row.generation]);
    assert_eq!(read_text(&fx, &fx.user(), &a).as_bytes(), bytes);
    assert_eq!(read_text(&fx, &fx.user(), &b).as_bytes(), bytes);
}

#[test]
fn one_failed_quarantine_does_not_stop_verification() {
    let fx = Fx::new();
    let first = fx
        .saved("t1", "One", "text/plain", b"first rotting file")
        .artifact;
    let second = fx
        .saved("t2", "Two", "text/plain", b"second rotting file")
        .artifact;
    let (d1, d2) = (hex(&first.sha256), hex(&second.sha256));
    std::fs::write(fx.blob_file(&d1), b"FIRST ROTTING FILE").unwrap();
    std::fs::write(fx.blob_file(&d2), b"SECOND ROTTING FILE").unwrap();
    let (svc, _) = fx.service_with(fx.faulty(false, Some(d1.clone())), fx.sources.clone());
    let report = svc.recover(&*fx.store).unwrap();
    assert_eq!(report.quarantine_failed.len(), 1);
    assert_eq!(report.quarantine_failed[0].0, d1);
    assert_eq!(report.quarantined, vec![d2]);
}

/// A list query frame at an optional negotiated revision.
fn list_frame(
    revision: Option<u64>,
    tags: Option<Value>,
    cursor: Option<&str>,
    limit: u16,
) -> Value {
    let mut frame = json!({"protocol": "1.0-draft.1", "queryId": "q-tags",
        "query": {"kind": "List", "projectId": "project-a"}, "limit": limit});
    if let Some(r) = revision {
        frame["schemaRevision"] = json!(r);
    }
    if let Some(t) = tags {
        frame["query"]["tags"] = t;
    }
    if let Some(c) = cursor {
        frame["cursor"] = json!(c);
    }
    frame
}
impl Fx {
    fn query_frame(&self, ctx: &InvocationContext, op: &str, frame: &Value) -> DomainQueryReply {
        let authority = self.authority();
        let gateway = Gateway {
            authority: &authority,
            store: &*self.store,
            ids: &*self.h.ids,
        };
        self.cases
            .query(&gateway, ctx, op, frame.to_string().as_bytes())
            .expect("addressable")
    }
    /// The listed records as wire JSON, with the page's continuation cursor.
    fn listed(&self, frame: &Value) -> (Vec<Value>, Option<String>) {
        let value = serde_json::to_value(result(self.query_frame(
            &self.user(),
            "artifacts.list",
            frame,
        )))
        .unwrap()["value"]
            .clone();
        (
            value["items"].as_array().unwrap().clone(),
            value["nextCursor"].as_str().map(str::to_owned),
        )
    }
    /// Saves `bytes` under `handle` at schema revision 2 with `tags`.
    fn save_tagged(
        &self,
        handle: &str,
        title: &str,
        bytes: &[u8],
        tags: Value,
    ) -> DomainCommandReply {
        self.source(
            handle,
            &format!("{handle}.bin"),
            bytes,
            SourceOrigin::default(),
        );
        let mut frame = self.save_frame(
            &self.key(),
            "project-a",
            title,
            "text/plain",
            json!({"kind": "Upload", "ticketId": handle}),
            bytes,
        );
        frame["schemaRevision"] = json!(2);
        frame["command"]["tags"] = tags;
        self.command(&self.user(), "artifacts.save", frame)
    }
    fn receipts(&self) -> i64 {
        self.store
            .with_writer_connection(|c| {
                super::super::conn::db(c.query_row(
                    "SELECT COUNT(*) FROM command_receipts",
                    [],
                    |r| r.get(0),
                ))
            })
            .unwrap()
    }
}
fn titles(items: &[Value]) -> Vec<&str> {
    items.iter().map(|i| i["name"].as_str().unwrap()).collect()
}
/// The exact revision-1 `ArtifactRecord` members: a strict revision-1 reader refuses any other.
const REVISION_1_RECORD: [&str; 5] = ["artifact", "createdAtMs", "name", "referenceCount", "scope"];
fn members(item: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = item
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    keys
}

#[test]
fn revision_two_tags_are_saved_filtered_returned_only_at_revision_two_and_survive_restart() {
    let fx = Fx::new();
    // Revision-2 saves with tag sets; the stored and returned set is sorted, an empty set is none.
    let a = saved(fx.save_tagged("t-a", "Alpha", b"alpha", json!(["release", "evidence"])));
    assert_eq!(a.tags.as_ref().unwrap().0, ["evidence", "release"]);
    let b = saved(fx.save_tagged("t-b", "Beta", b"beta", json!(["evidence"])));
    let c = saved(fx.save_tagged("t-c", "Gamma", b"gamma", json!([])));
    assert_eq!(c.tags.as_ref().unwrap().0, Vec::<String>::new());
    // A revision-1 save is unaffected and its record has the exact revision-1 shape.
    let d = fx.saved("t-d", "Delta", "text/plain", b"delta");
    assert!(d.tags.is_none());
    // A revision-1 receipt is stored in the revision-1 shape and replays under it although the
    // revision-2 binding exists; the same key at revision 2 is a different intent.
    fx.source("t-e", "t-e.bin", b"epsilon", SourceOrigin::default());
    let r1 = fx.save_frame(
        "r1-key",
        "project-a",
        "Epsilon",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "t-e"}),
        b"epsilon",
    );
    let first =
        serde_json::to_value(saved(fx.command(&fx.user(), "artifacts.save", r1.clone()))).unwrap();
    assert_eq!(members(&first), REVISION_1_RECORD);
    let (decision, replayed) = recorded(fx.command(&fx.user(), "artifacts.save", r1.clone()));
    assert!(replayed);
    let DomainDecision::Applied {
        result: OperationResult::ArtifactsSave { value },
    } = decision
    else {
        panic!("{decision:?}")
    };
    assert_eq!(serde_json::to_value(value).unwrap(), first);
    let stored: String = fx
        .store
        .with_writer_connection(|c| {
            super::super::conn::db(c.query_row(
                "SELECT result_json FROM command_receipts WHERE idempotency_key='r1-key'",
                [],
                |r| r.get(0),
            ))
        })
        .unwrap();
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["schemaRevision"], json!(1));
    assert!(!stored.to_string().contains("\"tags\""));
    let mut r2 = r1;
    r2["schemaRevision"] = json!(2);
    assert_eq!(
        rejected(fx.command(&fx.user(), "artifacts.save", r2)),
        Rejection::IdempotencyConflict
    );
    let tags_of = |aid: &Id| {
        let aid = aid.clone();
        fx.read(move |s| s.artifacts().tags(&aid))
    };
    assert_eq!(tags_of(&a.artifact.artifact_id), ["evidence", "release"]);
    assert!(tags_of(&c.artifact.artifact_id).is_empty());

    // Revision-2 list: every record carries tags; the filter is all-of.
    let (all, _) = fx.listed(&list_frame(Some(2), None, None, 50));
    assert_eq!(titles(&all), ["Epsilon", "Delta", "Gamma", "Beta", "Alpha"]);
    assert_eq!(all[0]["tags"], json!([]));
    assert_eq!(all[4]["tags"], json!(["evidence", "release"]));
    let (evidence, _) = fx.listed(&list_frame(Some(2), Some(json!(["evidence"])), None, 50));
    assert_eq!(titles(&evidence), ["Beta", "Alpha"]);
    let (both, _) = fx.listed(&list_frame(
        Some(2),
        Some(json!(["release", "evidence"])),
        None,
        50,
    ));
    assert_eq!(titles(&both), ["Alpha"]);
    let (none, _) = fx.listed(&list_frame(
        Some(2),
        Some(json!(["evidence", "absent"])),
        None,
        50,
    ));
    assert!(none.is_empty());
    // An empty filter is no filter.
    let (unfiltered, _) = fx.listed(&list_frame(Some(2), Some(json!([])), None, 50));
    assert_eq!(titles(&unfiltered), titles(&all));

    // Revision-1 list: the same artifacts in the exact revision-1 shape (no tags member), which
    // strict revision-1 readers decode; a revision-1 tag filter is refused, not ignored.
    for frame in [
        list_frame(None, None, None, 50),
        list_frame(Some(1), None, None, 50),
    ] {
        let (items, _) = fx.listed(&frame);
        assert_eq!(titles(&items), titles(&all));
        for item in &items {
            assert_eq!(members(item), REVISION_1_RECORD);
        }
    }
    assert!(matches!(
        fault(fx.query_frame(
            &fx.user(),
            "artifacts.list",
            &list_frame(None, Some(json!(["evidence"])), None, 50)
        ))
        .code,
        DomainErrorCode::InvalidArgument
    ));

    // The cursor binds the tag filter: paging the filtered list works, a changed filter expires it.
    let (page, cursor) = fx.listed(&list_frame(Some(2), Some(json!(["evidence"])), None, 1));
    assert_eq!(titles(&page), ["Beta"]);
    let cursor = cursor.expect("more evidence");
    let (rest, _) = fx.listed(&list_frame(
        Some(2),
        Some(json!(["evidence"])),
        Some(&cursor),
        1,
    ));
    assert_eq!(titles(&rest), ["Alpha"]);
    assert!(matches!(
        fault(fx.query_frame(
            &fx.user(),
            "artifacts.list",
            &list_frame(Some(2), None, Some(&cursor), 1)
        ))
        .code,
        DomainErrorCode::CursorExpired
    ));

    // Tags persist with the artifact and survive a restart.
    let fx = fx.restart();
    let (after, _) = fx.listed(&list_frame(Some(2), Some(json!(["release"])), None, 50));
    assert_eq!(titles(&after), ["Alpha"]);
    assert_eq!(after[0]["tags"], json!(["evidence", "release"]));
    assert_eq!(
        after[0]["artifact"]["artifactId"],
        json!(a.artifact.artifact_id.as_str())
    );
    let (r1, _) = fx.listed(&list_frame(None, None, None, 50));
    assert!(r1.iter().all(|i| members(i) == REVISION_1_RECORD));
    // The publication history records the tags it saved.
    let published: Vec<Value> = fx
        .events()
        .into_iter()
        .filter(|e| e.kind == "ArtifactVersionPublished")
        .map(|e| e.payload["tags"].clone())
        .collect();
    assert!(published.contains(&json!(["evidence", "release"])));
    // Each decision's history records the negotiated revision beside its decision subject.
    let decided: Vec<Value> = fx
        .events()
        .into_iter()
        .filter(|e| e.kind == "CommandDecided")
        .map(|e| e.payload)
        .collect();
    assert!(decided.iter().all(|p| p.get("subject").is_some()));
    let revisions: Vec<&Value> = decided.iter().map(|p| &p["schemaRevision"]).collect();
    assert!(revisions.contains(&&json!(1)) && revisions.contains(&&json!(2)));
    let _ = (b, d);
}

#[test]
fn tag_bounds_duplicates_and_unregistered_revisions_are_refused_without_receipts() {
    let fx = Fx::new();
    let before = fx.receipts();
    let too_many: Vec<String> = (0..33).map(|i| format!("t{i}")).collect();
    for tags in [
        json!(too_many),
        json!(["dup", "dup"]),
        json!([""]),
        json!(["x".repeat(65)]),
        json!(null),
    ] {
        assert_eq!(
            rejected(fx.save_tagged("t-bad", "Bad", b"bad", tags.clone())),
            Rejection::InvalidRequest,
            "{tags}"
        );
    }
    // Tags at revision 1 are refused rather than silently dropped.
    fx.source("t-r1", "t-r1.bin", b"r1", SourceOrigin::default());
    let mut frame = fx.save_frame(
        &fx.key(),
        "project-a",
        "R1",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "t-r1"}),
        b"r1",
    );
    frame["command"]["tags"] = json!(["evidence"]);
    assert_eq!(
        rejected(fx.command(&fx.user(), "artifacts.save", frame.clone())),
        Rejection::InvalidRequest
    );
    // A revision the operation does not register is refused before authority.
    frame["schemaRevision"] = json!(5);
    assert_eq!(
        rejected(fx.command(&fx.user(), "artifacts.save", frame)),
        Rejection::UnsupportedSchema
    );
    let mut reference = json!({"protocol": "1.0-draft.1", "requestKey": fx.key(), "command": {
        "kind": "Reference", "artifactId": "artifact-x", "versionId": "version-x",
        "subject": {"kind": "root", "id": "root-a"}, "expectedRevision": "1"}});
    reference["schemaRevision"] = json!(2);
    assert_eq!(
        rejected(fx.command(&fx.user(), "artifacts.reference", reference)),
        Rejection::UnsupportedSchema
    );
    assert!(matches!(
        fault(fx.query_frame(
            &fx.user(),
            "artifacts.list",
            &list_frame(Some(9), None, None, 50)
        ))
        .code,
        DomainErrorCode::SchemaMismatch
    ));
    // None of these minted a receipt, staged a file or created an artifact.
    assert_eq!(fx.receipts(), before);
    assert!(fx.staging_ops_all().is_empty());
    assert!(list(&fx, &fx.user(), "project-a").is_empty());
}

#[test]
fn revision_one_commands_on_a_tagged_artifact_keep_its_tags_and_never_read_them() {
    let fx = Fx::new();
    let a = saved(fx.save_tagged("t-a", "Alpha", b"alpha", json!(["release", "evidence"])));
    let r = a.artifact.clone();
    // artifacts.reference stays at revision 1; referencing the artifact changes only its
    // reference set, never its tags.
    let worker = fx.worker("agent-a");
    let s = summary(fx.reference(&worker, &r, json!({"kind": "root", "id": "task-a"}), 1));
    assert!(s.changed);
    let (items, _) = fx.listed(&list_frame(
        Some(2),
        Some(json!(["evidence", "release"])),
        None,
        50,
    ));
    assert_eq!(titles(&items), ["Alpha"]);
    assert_eq!(items[0]["tags"], json!(["evidence", "release"]));
    assert_eq!(items[0]["referenceCount"], json!("1"));
    // A later revision-1 save and revision-1 lists leave its stored tags intact.
    fx.saved("t-b", "Beta", "text/plain", b"beta");
    let (r1, _) = fx.listed(&list_frame(None, None, None, 50));
    assert!(r1.iter().all(|i| members(i) == REVISION_1_RECORD));
    let aid = r.artifact_id.clone();
    assert_eq!(
        fx.read(move |s| s.artifacts().tags(&aid)),
        ["evidence", "release"]
    );

    // Revision-1 callers never read stored tags: a stored tag outside the contract fails only a
    // revision-2 read, which cannot receive it truthfully.
    let id = r.artifact_id.as_str().to_owned();
    fx.store
        .with_writer_connection(move |c| {
            super::super::conn::db(c.execute(
                "INSERT INTO artifact_tags(artifact_id,tag) VALUES(?1,?2)",
                rusqlite::params![id, "x".repeat(65)],
            ))
        })
        .unwrap();
    let (r1, _) = fx.listed(&list_frame(None, None, None, 50));
    assert_eq!(titles(&r1), ["Beta", "Alpha"]);
    assert!(matches!(
        fault(fx.query_frame(
            &fx.user(),
            "artifacts.list",
            &list_frame(Some(2), None, None, 50)
        ))
        .code,
        DomainErrorCode::StorageUnavailable
    ));
}

#[test]
fn a_stored_receipt_under_an_unregistered_revision_is_a_visible_hold_on_sqlite() {
    let fx = Fx::new();
    fx.source("t-h", "t-h.bin", b"held", SourceOrigin::default());
    let mut frame = fx.save_frame(
        "held-key",
        "project-a",
        "Held",
        "text/plain",
        json!({"kind": "Upload", "ticketId": "t-h"}),
        b"held",
    );
    frame["schemaRevision"] = json!(2);
    frame["command"]["tags"] = json!(["evidence"]);
    saved(fx.command(&fx.user(), "artifacts.save", frame.clone()));
    // The stored receipt now names a revision artifacts.save does not register (as if recorded
    // by a later build, or by a revision since withdrawn).
    fx.store
        .with_writer_connection(|c| {
            super::super::conn::db(c.execute(
                "UPDATE command_receipts SET result_json=json_set(result_json,'$.schemaRevision',7)
                 WHERE idempotency_key='held-key'",
                [],
            ))
        })
        .unwrap();
    let staged = fx.staging_ops_all().len();
    for _ in 0..2 {
        match fx.command(&fx.user(), "artifacts.save", frame.clone()) {
            CommandReply::Rejected { code, retry, .. } => {
                assert_eq!(code, Rejection::UnsupportedSchema);
                assert_eq!(retry, RetryAdvice::ResolveReceipt);
            }
            other => panic!("expected a hold, got {other:?}"),
        }
    }
    // Never replayed, rewritten or redispatched: one hold record, no new receipt or staging.
    let holds: Vec<Value> = fx
        .events()
        .into_iter()
        .filter(|e| e.kind == "ReceiptIncompatible")
        .map(|e| e.payload)
        .collect();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0]["storedSchemaRevision"], json!(7));
    assert_eq!(holds[0]["schemaRevision"], json!(2));
    assert_eq!(fx.receipts(), 1);
    assert_eq!(fx.staging_ops_all().len(), staged);
    let (items, _) = fx.listed(&list_frame(Some(2), None, None, 50));
    assert_eq!(titles(&items), ["Held"]);
}

// ---------------------------------------------------------------------------------------------
#[test]
fn workspace_upload_tickets_resolve_only_for_a_workspace_save() {
    use crate::fs::sources::{HostArtifactSources, IssueRefusal};
    let fx = Fx::new();
    let sources = Arc::new(HostArtifactSources::new(
        fx.h.clock.clone(),
        fx.h.ids.clone(),
    ));
    let (_, cases) = fx.service_with(fx.files.clone(), sources.clone());
    let authority = fx.authority();
    let dir = fx.h.root.path().with_extension("pasted");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("pasted.txt");
    let bytes = b"attached to a Home conversation";
    std::fs::write(&file, bytes).unwrap();
    let save = |ctx: &InvocationContext, project: Option<&str>, ticket: &Id| {
        let mut frame = fx.save_frame(
            &fx.key(),
            project.unwrap_or("project-a"),
            "Pasted",
            "text/plain",
            json!({"kind": "Upload", "ticketId": ticket}),
            bytes,
        );
        if project.is_none() {
            frame["command"]
                .as_object_mut()
                .unwrap()
                .remove("projectId");
            frame["command"]["workspace"] = json!(true);
            frame["schemaRevision"] = json!(3);
        }
        fx.command_via(&cases, &authority, ctx, &frame, WriteOptions::fixture())
    };
    // User ingress from a workspace invocation only.
    assert_eq!(
        sources.mint_workspace_upload(
            &fx.ctx("agent-a", PrincipalKind::Agent, None),
            &file,
            60_000
        ),
        Err(IssueRefusal::HumanOnly)
    );
    let in_a = fx
        .user()
        .with_lineage(Some(project("project-a")), None, None);
    assert!(matches!(
        sources.mint_workspace_upload(&in_a, &file, 60_000),
        Err(IssueRefusal::Invalid(_))
    ));
    let ticket = sources
        .mint_workspace_upload(&fx.user(), &file, 60_000)
        .unwrap();
    // Never into a project, and never for another principal.
    assert_eq!(
        refused(save(&fx.user(), Some("project-a"), &ticket)).code,
        DomainErrorCode::PermissionDenied
    );
    let agent = fx.ctx("agent-a", PrincipalKind::Agent, None);
    assert_eq!(
        refused(save(&agent, None, &ticket)).code,
        DomainErrorCode::NotFound
    );
    let record = saved(save(&fx.user(), None, &ticket));
    assert!(matches!(record.scope, DataScope::Workspace));
    let stored = fx.artifact(&record.artifact.artifact_id);
    assert_eq!(stored.provenance["originalName"], "pasted.txt");
}

// Schema revision 3: the workspace scope, and artifacts.tag

impl Fx {
    /// Saves `bytes` under `handle` into the workspace at revision 3 (with `tags`).
    fn save_workspace(
        &self,
        ctx: &InvocationContext,
        handle: &str,
        title: &str,
        bytes: &[u8],
        tags: Value,
        revision: u64,
    ) -> DomainCommandReply {
        self.source(
            handle,
            &format!("{handle}.bin"),
            bytes,
            SourceOrigin::default(),
        );
        let mut frame = self.save_frame(
            &self.key(),
            "project-a",
            title,
            "text/plain",
            json!({"kind": "Upload", "ticketId": handle}),
            bytes,
        );
        frame["command"]
            .as_object_mut()
            .unwrap()
            .remove("projectId");
        frame["command"]["workspace"] = json!(true);
        frame["command"]["tags"] = tags;
        frame["schemaRevision"] = json!(revision);
        self.command(ctx, "artifacts.save", frame)
    }
    fn workspace_list(
        &self,
        ctx: &InvocationContext,
        tags: Option<Value>,
        cursor: Option<&str>,
        limit: u16,
    ) -> DomainQueryReply {
        let mut frame = list_frame(Some(3), tags, cursor, limit);
        frame["query"].as_object_mut().unwrap().remove("projectId");
        frame["query"]["workspace"] = json!(true);
        self.query_frame(ctx, "artifacts.list", &frame)
    }
    fn retag(
        &self,
        ctx: &InvocationContext,
        artifact: &Id,
        expected: i64,
        tags: Value,
    ) -> DomainCommandReply {
        self.command(
            ctx,
            "artifacts.tag",
            json!({"mode": "Command", "protocol": "1.0-draft.1", "requestKey": self.key(),
                "body": {"kind": "artifacts.tag", "artifactId": artifact,
                    "expectedRevision": expected.to_string(), "tags": tags}}),
        )
    }
    /// A receipt's reply (system-owned, workspace-scoped, owned by `owner`).
    fn receipt_reply(&self, artifact: &str, owner: &str) {
        let (artifact, owner) = (id(artifact), actor(owner));
        self.write(move |tx| {
            tx.artifacts().insert_artifact(&StoredArtifact {
                id: artifact,
                origin_project_id: None,
                origin_work_id: None,
                title: "Reply".into(),
                revision: 1,
                scope: ArtifactScope::Workspace,
                owner: Some(owner),
                retention: ArtifactRetention::Receipt,
                scope_revision: 1,
                reference_revision: 1,
                current_version_id: None,
                state: ArtifactState::Live,
                created_at_ms: T0,
                provenance: json!({}),
            })
        });
    }
}
fn tagged(reply: DomainCommandReply) -> MutationSummary {
    match applied(reply) {
        OperationResult::ArtifactsTag { value } => value,
        other => panic!("{other:?}"),
    }
}
fn listed_items(reply: DomainQueryReply) -> (Vec<Value>, Option<String>) {
    let value = serde_json::to_value(result(reply)).unwrap()["value"].clone();
    (
        value["items"].as_array().unwrap().clone(),
        value["nextCursor"].as_str().map(str::to_owned),
    )
}

#[test]
fn revision_three_saves_and_lists_workspace_artifacts_for_their_audience() {
    let fx = Fx::new();
    let user = fx.user();
    // An unconfined agent invoked from the workspace (no project, no work lineage).
    let agent = fx.ctx("agent-a", PrincipalKind::Agent, None);
    let mine = saved(fx.save_workspace(&user, "w-user", "Notes", b"user", json!(["home"]), 3));
    assert!(matches!(mine.scope, DataScope::Workspace));
    assert_eq!(mine.tags.as_ref().unwrap().0, ["home"]);
    let stored = fx.artifact(&mine.artifact.artifact_id);
    assert_eq!(
        (
            stored.scope.clone(),
            stored.owner.clone(),
            stored.origin_project_id.clone()
        ),
        (ArtifactScope::Workspace, Some(actor("user-a")), None)
    );
    let theirs = saved(fx.save_workspace(&agent, "w-agent", "Scratch", b"agent", json!([]), 3));
    assert_eq!(
        fx.artifact(&theirs.artifact.artifact_id).owner,
        Some(actor("agent-a"))
    );
    fx.saved("p-1", "Project file", "text/plain", b"project");
    fx.receipt_reply("reply-a", "user-a");
    // The user sees every workspace artifact; the agent only its own. Receipt replies and
    // project artifacts are never in the workspace listing, nor workspace artifacts in a
    // project's.
    let (all, _) = listed_items(fx.workspace_list(&user, None, None, 50));
    assert_eq!(titles(&all), ["Scratch", "Notes"]);
    let (own, _) = listed_items(fx.workspace_list(&agent, None, None, 50));
    assert_eq!(titles(&own), ["Scratch"]);
    let (homes, _) = listed_items(fx.workspace_list(&user, Some(json!(["home"])), None, 50));
    assert_eq!(titles(&homes), ["Notes"]);
    let (project_items, _) = fx.listed(&list_frame(Some(3), None, None, 50));
    assert_eq!(titles(&project_items), ["Project file"]);
    // Revision 3 lists a project exactly as revision 2 does.
    assert_eq!(
        fx.listed(&list_frame(Some(3), None, None, 50)).0,
        fx.listed(&list_frame(Some(2), None, None, 50)).0
    );
    // The cursor is bound to the listing principal and the scope.
    let (first, cursor) = listed_items(fx.workspace_list(&user, None, None, 1));
    assert_eq!(titles(&first), ["Scratch"]);
    let cursor = cursor.unwrap();
    let (rest, _) = listed_items(fx.workspace_list(&user, None, Some(&cursor), 1));
    assert_eq!(titles(&rest), ["Notes"]);
    assert_eq!(
        fault(fx.workspace_list(&agent, None, Some(&cursor), 1)).code,
        DomainErrorCode::CursorExpired
    );
    assert_eq!(
        fault(fx.query_frame(
            &user,
            "artifacts.list",
            &list_frame(Some(3), None, Some(&cursor), 1)
        ))
        .code,
        DomainErrorCode::CursorExpired
    );
    // A project-confined principal, or any project or work invocation, has no workspace scope.
    let confined = fx.ctx("agent-p", PrincipalKind::Agent, Some("project-a"));
    let in_project = fx.ctx("user-a", PrincipalKind::Human, Some("project-a"));
    for ctx in [&confined, &in_project, &fx.worker("agent-a")] {
        let f = fault(fx.workspace_list(ctx, None, None, 50));
        assert_eq!(
            (f.code, target(&f)),
            (DomainErrorCode::PermissionDenied, "workspace_scope")
        );
        let f = refused(fx.save_workspace(ctx, "w-denied", "No", b"no", json!([]), 3));
        assert_eq!(
            (f.code, target(&f)),
            (DomainErrorCode::PermissionDenied, "workspace_scope")
        );
    }
    let (all_after, _) = listed_items(fx.workspace_list(&user, None, None, 50));
    assert_eq!(all_after.len(), 2);
    // Earlier revisions cannot name the workspace; a scope is exactly one of the two.
    assert_eq!(
        rejected(fx.save_workspace(&user, "w-r2", "R2", b"r2", json!([]), 2)),
        Rejection::InvalidRequest
    );
    let mut r1 = list_frame(None, None, None, 50);
    r1["query"]["workspace"] = json!(true);
    r1["query"].as_object_mut().unwrap().remove("projectId");
    assert_eq!(
        fault(fx.query_frame(&user, "artifacts.list", &r1)).code,
        DomainErrorCode::InvalidArgument
    );
    let mut both = list_frame(Some(3), None, None, 50);
    both["query"]["workspace"] = json!(true);
    assert_eq!(
        fault(fx.query_frame(&user, "artifacts.list", &both)).code,
        DomainErrorCode::InvalidArgument
    );
    assert_eq!(
        fault(fx.query_frame(
            &user,
            "artifacts.list",
            &list_frame(Some(5), None, None, 50)
        ))
        .code,
        DomainErrorCode::SchemaMismatch
    );
    // Workspace artifacts survive a restart with their owner.
    let fx = fx.restart();
    let (again, _) = listed_items(fx.workspace_list(&fx.user(), None, None, 50));
    assert_eq!(titles(&again), ["Scratch", "Notes"]);
}

#[test]
fn artifacts_tag_replaces_the_tag_set_under_the_artifact_revision() {
    let fx = Fx::new();
    let user = fx.user();
    let record = saved(fx.save_tagged("t-1", "Report", b"report", json!(["draft"])));
    let aid = record.artifact.artifact_id.clone();
    let before = fx.receipts();
    // Unsorted input is the same set; the revision advances once per change.
    let changed = tagged(fx.retag(&user, &aid, 1, json!(["release", "evidence"])));
    assert!(changed.changed && changed.revision.get() == 2);
    let (items, _) = fx.listed(&list_frame(Some(2), None, None, 50));
    assert_eq!(items[0]["tags"], json!(["evidence", "release"]));
    let (found, _) = fx.listed(&list_frame(Some(2), Some(json!(["release"])), None, 50));
    assert_eq!(titles(&found), ["Report"]);
    let same = tagged(fx.retag(&user, &aid, 2, json!(["evidence", "release"])));
    assert!(!same.changed && same.revision.get() == 2);
    // A stale revision conflicts and changes nothing.
    let f = refused(fx.retag(&user, &aid, 1, json!(["other"])));
    assert_eq!(f.code, DomainErrorCode::RevisionConflict);
    assert_eq!(f.current_revision.unwrap().get(), 2);
    // An empty set clears the tags.
    assert!(tagged(fx.retag(&user, &aid, 2, json!([]))).changed);
    let (items, _) = fx.listed(&list_frame(Some(2), None, None, 50));
    assert_eq!(items[0]["tags"], json!([]));
    let changes: Vec<_> = fx
        .events()
        .into_iter()
        .filter(|e| e.kind == "ArtifactTagsChanged")
        .collect();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].payload["previous"], json!(["draft"]));
    assert_eq!(changes[0].payload["tags"], json!(["evidence", "release"]));
    assert_eq!(fx.artifact(&aid).revision, 3);
    // A project-a worker owns project-a metadata; another project does not see it.
    let confined = fx.ctx("agent-p", PrincipalKind::Agent, Some("project-a"));
    assert!(tagged(fx.retag(&confined, &aid, 3, json!(["worker"]))).changed);
    let outsider = fx.ctx("agent-b", PrincipalKind::Agent, Some("project-b"));
    assert_eq!(
        refused(fx.retag(&outsider, &aid, 4, json!(["x"]))).code,
        DomainErrorCode::NotFound
    );
    // Workspace artifacts: only their audience may retag them; a confined principal never.
    let ws = saved(fx.save_workspace(&user, "w-t", "Home", b"home", json!([]), 3));
    let wid = ws.artifact.artifact_id.clone();
    let agent = fx.ctx("agent-a", PrincipalKind::Agent, None);
    for ctx in [&agent, &confined] {
        assert_eq!(
            refused(fx.retag(ctx, &wid, 1, json!(["x"]))).code,
            DomainErrorCode::NotFound
        );
    }
    assert!(tagged(fx.retag(&user, &wid, 1, json!(["home"]))).changed);
    // A receipt's reply is never retagged.
    fx.receipt_reply("reply-a", "user-a");
    let f = refused(fx.retag(&user, &id("reply-a"), 1, json!(["x"])));
    assert_eq!(
        (f.code, target(&f)),
        (DomainErrorCode::Conflict, "artifact_receipt_retained")
    );
    assert!(fx.read(|s| s.artifacts().tags(&id("reply-a"))).is_empty());
    // The tag bounds of saves apply; a malformed request mints no receipt.
    let after = fx.receipts();
    for tags in [
        json!(["a", "a"]),
        json!((0..33).map(|i| format!("t{i}")).collect::<Vec<_>>()),
        json!([""]),
        json!(["x".repeat(65)]),
    ] {
        assert_eq!(
            rejected(fx.retag(&user, &aid, 4, tags)),
            Rejection::InvalidRequest
        );
    }
    assert_eq!(fx.receipts(), after);
    assert!(after > before);
}

impl Fx {
    /// Shares `artifact` with `target` as the user (the documents share path).
    fn share_with(&self, artifact: &Id, target: &str) {
        let (svc, aid, ctx, target) = (
            self.svc.clone(),
            artifact.clone(),
            self.user(),
            project(target),
        );
        let revision = self.artifact(artifact).scope_revision;
        let shared = self.write(move |tx| {
            as_failure(svc.share(tx, &ctx, &aid, &target, &Revision::new(revision).unwrap()))
        });
        assert!(shared.changed);
    }
}

#[test]
fn seeing_an_artifact_through_a_share_never_allows_retagging_it() {
    let fx = Fx::new();
    let user = fx.user();
    let unconfined = |p: Option<&str>| fx.ctx("agent-a", PrincipalKind::Agent, p);
    let confined_a = fx.ctx("agent-p", PrincipalKind::Agent, Some("project-a"));
    let confined_b = fx.ctx("agent-b", PrincipalKind::Agent, Some("project-b"));
    let user_in = |p: &str| fx.ctx("user-a", PrincipalKind::Human, Some(p));
    let code = |reply| refused(reply).code;
    let rev = |a: &Id| fx.artifact(a).revision;
    // The user's workspace artifact, shared with project-a.
    let w = saved(fx.save_workspace(&user, "w-s", "Home", b"home", json!([]), 3))
        .artifact
        .artifact_id;
    fx.share_with(&w, "project-a");
    // Through the share an unconfined non-owner and a confined principal see it, never own it.
    for ctx in [&unconfined(Some("project-a")), &confined_a] {
        assert_eq!(
            code(fx.retag(ctx, &w, rev(&w), json!(["hijack"]))),
            DomainErrorCode::PermissionDenied
        );
    }
    // From the workspace the non-owner is not in its audience at all.
    assert_eq!(
        code(fx.retag(&unconfined(None), &w, rev(&w), json!(["x"]))),
        DomainErrorCode::NotFound
    );
    assert!(fx.read(|s| s.artifacts().tags(&w)).is_empty());
    // Its audience may: the owner (the user) here.
    assert!(tagged(fx.retag(&user, &w, rev(&w), json!(["home"]))).changed);
    // A workspace artifact an agent owns: the owner retags it from the workspace.
    let mine = saved(fx.save_workspace(&unconfined(None), "w-o", "Mine", b"mine", json!([]), 3))
        .artifact
        .artifact_id;
    assert!(tagged(fx.retag(&unconfined(None), &mine, 1, json!(["own"]))).changed);
    // A project-a artifact shared with project-b: nobody acting from project-b owns it.
    let p = fx
        .saved("p-s", "Plan", "text/plain", b"plan")
        .artifact
        .artifact_id;
    fx.share_with(&p, "project-b");
    for ctx in [
        &confined_b,
        &unconfined(Some("project-b")),
        &user_in("project-b"),
    ] {
        assert_eq!(
            code(fx.retag(ctx, &p, rev(&p), json!(["hijack"]))),
            DomainErrorCode::PermissionDenied
        );
    }
    assert!(fx.read(|s| s.artifacts().tags(&p)).is_empty());
    // The owner project, or the workspace, may.
    assert!(tagged(fx.retag(&unconfined(Some("project-a")), &p, rev(&p), json!(["a"]))).changed);
    assert!(tagged(fx.retag(&confined_a, &p, rev(&p), json!(["b"]))).changed);
    assert!(tagged(fx.retag(&user, &p, rev(&p), json!(["c"]))).changed);
}

/// A use case that tries every artifact write the handler view must refuse, and the one receipt
/// reply write it must keep serving (linking advances only the reference revision).
struct ArtifactForger {
    digest: String,
    explicit: StoredArtifact,
    receipt: StoredArtifact,
    receipt_version: StoredVersion,
    outcomes: Mutex<Vec<(&'static str, Result<(), String>)>>,
}
impl CommandHandler for ArtifactForger {
    fn decide(
        &self,
        _: &InvocationContext,
        _: &devworks_core::gateway::AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<devworks_core::ports::Decided, devworks_core::ports::HandlerFailure> {
        let mut out = Vec::new();
        let d = self.digest.as_str();
        let generation = tx.artifacts().blob(d)?.unwrap().generation;
        let g = generation.as_str();
        let holder = id("forger");
        let (r, rv) = (&self.receipt, &self.receipt_version);
        let mut outcome = |what, result: Result<(), StorageError>| {
            out.push((what, result.map_err(|e| format!("{e:?}"))));
        };
        outcome("pin", tx.artifacts().pin(&holder, d));
        outcome(
            "release pins",
            tx.artifacts().release_pins(&holder).map(drop),
        );
        outcome("claim", tx.artifacts().claim_blob(d, g, "forger").map(drop));
        outcome(
            "adopt",
            tx.artifacts()
                .adopt_claim(d, g, "other", "forger")
                .map(drop),
        );
        outcome(
            "finish",
            tx.artifacts().finish_claim(d, g, "forger", None).map(drop),
        );
        outcome(
            "unlink state",
            tx.artifacts()
                .set_blob_state(d, BlobState::Present, BlobState::Unlinked, None)
                .map(drop),
        );
        let forged = StoredArtifact {
            id: id("forged-reply"),
            retention: ArtifactRetention::Receipt,
            owner: Some(actor("user-a")),
            current_version_id: None,
            ..self.explicit.clone()
        };
        outcome(
            "insert receipt artifact",
            tx.artifacts().insert_artifact(&forged),
        );
        let replacement = StoredVersion {
            id: id("forged-version"),
            version_no: rv.version_no + 1,
            ..rv.clone()
        };
        outcome(
            "replace receipt version",
            tx.artifacts().insert_version(&replacement),
        );
        let retired = StoredArtifact {
            state: ArtifactState::Deleted,
            current_version_id: None,
            revision: r.revision + 1,
            ..r.clone()
        };
        outcome(
            "retire receipt artifact",
            tx.artifacts().update_artifact(&retired),
        );
        outcome(
            "tombstone receipt version",
            tx.artifacts().tombstone_version(&rv.id, T0),
        );
        outcome(
            "tag receipt artifact",
            tx.artifacts().set_tags(&r.id, &["forged".to_owned()]),
        );
        outcome(
            "share receipt artifact",
            tx.artifacts()
                .add_share(&r.id, &project("project-b"))
                .map(drop),
        );
        outcome(
            "unshare receipt artifact",
            tx.artifacts()
                .remove_share(&r.id, &project("project-a"))
                .map(drop),
        );
        let linked = StoredArtifact {
            reference_revision: r.reference_revision + 1,
            ..r.clone()
        };
        outcome(
            "link receipt artifact",
            tx.artifacts().update_artifact(&linked),
        );
        *self.outcomes.lock().unwrap() = out;
        let op = devworks_core::protocol::OperationId(
            tx.new_id(devworks_core::ports::IdKind::Operation),
        );
        tx.operations().record_intent(NewOperation {
            id: op.clone(),
            root_id: Some(RootId(id("root-a"))),
            assignment_id: None,
            capability: "runs.start".into(),
            schema_version: 1,
            args_digest: "d".into(),
            payload: json!({}),
        })?;
        Ok(devworks_core::ports::Decided {
            decision: DomainDecision::Accepted {
                operation_id: op.clone(),
            },
            operation_id: Some(op),
        })
    }
}

#[test]
fn a_use_case_cannot_pin_collect_or_write_receipt_reply_records() {
    use devworks_core::services::artifacts::replies::{
        REPLY_CONSUMER, ReceiptReplies, ReplyOutcome,
    };
    let fx = Fx::new();
    let saved = fx.saved(
        "t1",
        "Evidence",
        "application/octet-stream",
        b"explicitly retained",
    );
    let d = hex(&saved.artifact.sha256);
    // Publish the save's receipt reply: a receipt-retained artifact.
    let replies = ReceiptReplies::new(fx.svc.clone());
    let claimed = fx.write(|tx| {
        tx.queue().claim_ready(&ClaimRequest {
            consumer: REPLY_CONSUMER.into(),
            owner: id("publisher-1"),
            lease_ms: 60_000,
            limit: 10,
        })
    });
    assert_eq!(claimed.len(), 1);
    assert!(matches!(
        replies.publish(&*fx.store, &claimed[0]),
        ReplyOutcome::Published(_)
    ));
    let rid = fx
        .store
        .with_writer_connection(|c| {
            super::super::conn::db(c.query_row(
                "SELECT id FROM artifacts WHERE retention='Receipt'",
                [],
                |r| r.get::<_, String>(0),
            ))
        })
        .unwrap();
    let receipt = fx.artifact(&id(&rid));
    let receipt_version = {
        let v = receipt.current_version_id.clone().unwrap();
        fx.read(move |s| s.artifacts().version(&v)).unwrap()
    };
    let handler = Arc::new(ArtifactForger {
        digest: d.clone(),
        explicit: fx.artifact(&saved.artifact.artifact_id),
        receipt: receipt.clone(),
        receipt_version: receipt_version.clone(),
        outcomes: Mutex::new(Vec::new()),
    });
    let authority = fx.authority();
    let gateway = Gateway {
        authority: &authority,
        store: &*fx.store,
        ids: &*fx.h.ids,
    };
    let reply = gateway
        .command(
            &fx.user(),
            "runs.start",
            super::start("forge-1").as_bytes(),
            handler.clone(),
        )
        .unwrap();
    assert!(matches!(reply, CommandReply::Recorded { .. }), "{reply:?}");
    let outcomes = handler.outcomes.lock().unwrap().clone();
    assert_eq!(outcomes.len(), 14);
    for (what, result) in &outcomes {
        if *what == "link receipt artifact" {
            assert!(result.is_ok(), "{what}: {result:?}");
        } else {
            assert!(
                matches!(result, Err(m) if m.contains("artifact store's own paths")),
                "{what} was not refused by the handler view: {result:?}"
            );
        }
    }
    // Nothing refused was written; the one permitted link committed with the command.
    let pinned = {
        let d = d.clone();
        fx.read(move |s| s.artifacts().pinned(&d))
    };
    assert!(!pinned);
    assert_eq!(fx.blob(&d).unwrap().state, BlobState::Present);
    assert_eq!(
        fx.artifact(&receipt.id),
        StoredArtifact {
            reference_revision: receipt.reference_revision + 1,
            ..receipt.clone()
        }
    );
    assert!(
        fx.read(|s| s.artifacts().artifact(&id("forged-reply")))
            .is_none()
    );
    let versions = {
        let rid = receipt.id.clone();
        fx.read(move |s| s.artifacts().versions(&rid))
    };
    assert_eq!(versions, vec![receipt_version]);
}

#[test]
fn signed_dw62_published_reply_survives_migration_and_is_purgeable_only_with_its_schema() {
    use devworks_core::services::artifacts::replies::{
        REPLY_CONSUMER, ReceiptReplies, ReplyOutcome,
    };
    // Native artifacts.save r2 reply digest from 23751f08; protected main bound different bytes.
    const DW62_REPLY: &str = "896afbbf0afa8233b4d491f88777e40858829745e68f1ed2b63c9faecda26a31";
    const ANOTHER_DW62_REPLY: &str =
        "a10fb6bde840c31317bb92692b51478f77f8e0aa2671245d2fb5698cee93e745";
    let h = Harness::new();
    let store = SqliteStore::open_with(h.config(), &super::dw62_test_migrations()).unwrap();
    let fx = Fx::on_store(h, store);
    let bytes = b"signed profile attachment";
    fx.source(
        "signed-upload",
        "signed.txt",
        bytes,
        SourceOrigin::default(),
    );
    let mut frame = fx.save_frame(
        "signed-save",
        "project-a",
        "Signed attachment",
        "text/plain",
        json!({"kind":"Upload","ticketId":"signed-upload"}),
        bytes,
    );
    frame["schemaRevision"] = json!(2);
    saved(fx.command(&fx.user(), "artifacts.save", frame.clone()));
    let claims = fx.write(|tx| {
        tx.queue().claim_ready(&ClaimRequest {
            consumer: REPLY_CONSUMER.into(),
            owner: id("signed-reply-publisher"),
            lease_ms: 60_000,
            limit: 10,
        })
    });
    let publisher = ReceiptReplies::new(fx.svc.clone());
    assert_eq!(claims.len(), 1);
    assert!(matches!(
        publisher.publish(fx.store.as_ref(), &claims[0]),
        ReplyOutcome::Published(_)
    ));
    drop(publisher);
    let set_digest = |fx: &Fx, digest: &str| {
        assert_eq!(fx.h.raw().execute("UPDATE receipt_replies SET schema_json=json_set(schema_json,'$.sha256',?1) WHERE idempotency_key='signed-save' AND json_extract(schema_json,'$.revision')='2'", [digest]).unwrap(),1);
    };
    set_digest(&fx, DW62_REPLY);
    let fx = fx.restart();
    assert_eq!(
        fx.store.compatibility().unwrap().store_schema_version,
        MIGRATIONS.last().unwrap().version
    );
    let plan = || {
        read_snapshot(fx.store.as_ref(), &ReadOptions::default(), |r| {
            r.projects().purge_planning(&project("project-a"))
        })
        .unwrap()
        .unwrap()
    };
    let original = plan();
    assert!(original.is_resolved(), "{:?}", original.unresolved);
    assert!(
        original
            .rows
            .iter()
            .any(|r| r.table == "receipt_replies" && r.action == ProjectPurgeRowAction::Delete)
    );
    assert!(matches!(
        fx.command(&fx.user(), "artifacts.save", frame),
        CommandReply::Recorded { replayed: true, .. }
    ));
    for bad in [ANOTHER_DW62_REPLY, &"a".repeat(64)] {
        set_digest(&fx, bad);
        assert!(
            plan()
                .unresolved
                .iter()
                .any(|r| r.table == "receipt_replies")
        );
    }
}

/// Purge resolves the original installer revision and schema digest of a published reply.
#[test]
fn published_f8_receipt_replies_stay_purgeable() {
    use devworks_core::registry::SchemaRevision;
    use devworks_core::services::artifacts::replies::{
        REPLY_CONSUMER, ReceiptReplies, ReplyOutcome, reply_schema,
    };
    use devworks_core::services::documents::DocumentLibrary;
    let fx = Fx::new();
    let source = fx.saved("f8-reply-source", "Notes", "text/plain", b"plain notes");
    let cases = UseCases::new()
        .with_artifacts(fx.svc.clone())
        .with_document_library(Arc::new(DocumentLibrary::new(
            fx.svc.clone(),
            fx.h.ids.clone(),
            fx.h.clock.clone(),
        )));
    let authority = fx.authority();
    let gateway = Gateway {
        authority: &authority,
        store: &*fx.store,
        ids: &*fx.h.ids,
    };
    let frame = json!({"protocol": "1.0-draft.1", "mode": "Command", "schemaRevision": 10,
        "requestKey": "f8-import", "body": {"kind": "documents.import",
            "scope": {"kind": "Project", "projectId": "project-a"},
            "source": source.artifact, "title": "Notes"}});
    applied(
        cases
            .command_with(
                &gateway,
                &fx.user(),
                "documents.import",
                frame.to_string().as_bytes(),
                WriteOptions::fixture(),
            )
            .expect("addressable"),
    );
    let claims = fx.write(|tx| {
        tx.queue().claim_ready(&ClaimRequest {
            consumer: REPLY_CONSUMER.into(),
            owner: id("f8-reply-publisher"),
            lease_ms: 60_000,
            limit: 10,
        })
    });
    let publisher = ReceiptReplies::new(fx.svc.clone());
    for claim in &claims {
        assert!(matches!(
            publisher.publish(fx.store.as_ref(), claim),
            ReplyOutcome::Published(_)
        ));
    }
    let assess = || {
        read_snapshot(fx.store.as_ref(), &ReadOptions::default(), |r| {
            r.projects().purge_planning(&project("project-a"))
        })
        .unwrap()
        .unwrap()
    };
    assert!(assess().is_resolved(), "{:?}", assess().unresolved);
    let descriptor = devworks_core::registry::find("documents.import").unwrap();
    let expected = serde_json::to_value(reply_schema(descriptor, SchemaRevision(10))).unwrap();
    let schema: String =
        fx.h.raw()
            .query_row(
                "SELECT rr.schema_json FROM receipt_replies rr JOIN command_receipts r
         USING(actor_id,scope_key,idempotency_key) WHERE r.command_kind='documents.import'",
                [],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&schema).unwrap(), expected);
    let plan = assess();
    assert!(plan.is_resolved(), "{:?}", plan.unresolved);
    assert!(
        plan.rows
            .iter()
            .any(|r| r.table == "receipt_replies" && r.action == ProjectPurgeRowAction::Delete)
    );
}

#[test]
fn purge_planning_compacts_only_the_validated_published_receipt_and_its_content_lineage() {
    use devworks_core::services::artifacts::replies::{
        REPLY_CONSUMER, ReceiptReplies, ReplyOutcome,
    };
    let fx = Fx::new();
    let saved = fx.saved(
        "purge-reply-source",
        "private receipt title",
        "text/plain",
        b"private source bytes",
    );
    let claims = fx.write(|tx| {
        tx.queue().claim_ready(&ClaimRequest {
            consumer: REPLY_CONSUMER.into(),
            owner: id("purge-reply-publisher"),
            lease_ms: 60_000,
            limit: 10,
        })
    });
    assert_eq!(claims.len(), 1);
    let publisher = ReceiptReplies::new(fx.svc.clone());
    let reply = match publisher.publish(fx.store.as_ref(), &claims[0]) {
        ReplyOutcome::Published(value) => value,
        other => panic!("native publication: {other:?}"),
    };
    let assess = || {
        read_snapshot(fx.store.as_ref(), &ReadOptions::default(), |r| {
            r.projects().purge_planning(&project("project-a"))
        })
        .unwrap()
        .unwrap()
    };
    let plan = assess();
    for table in [
        "command_receipts",
        "receipt_replies",
        "artifacts",
        "artifact_versions",
    ] {
        assert!(
            !plan.unresolved.iter().any(|r| r.table == table),
            "{table}: {:?}",
            plan.unresolved
        );
    }
    let artifact_key = sha256_hex(
        serde_json::to_string(&[reply.artifact_id.as_str()])
            .unwrap()
            .as_bytes(),
    );
    assert!(plan.rows.iter().any(|r| r.table == "artifacts"
        && r.key_digest == artifact_key
        && r.action == ProjectPurgeRowAction::Delete));
    assert!(
        plan.rows
            .iter()
            .any(|r| r.table == "receipt_replies" && r.action == ProjectPurgeRowAction::Delete)
    );
    let before =
        fx.h.raw()
            .query_row(
                "SELECT schema_json FROM receipt_replies WHERE artifact_id=?1",
                [reply.artifact_id.as_str()],
                |r| r.get::<_, String>(0),
            )
            .unwrap();
    let mut malformed: Value = serde_json::from_str(&before).unwrap();
    malformed["unmappedPrivateCopy"] = json!("unrecognized reply schema");
    fx.h.raw()
        .execute(
            "UPDATE receipt_replies SET schema_json=?1 WHERE artifact_id=?2",
            rusqlite::params![malformed.to_string(), reply.artifact_id.as_str()],
        )
        .unwrap();
    let held = assess();
    assert!(held.unresolved.iter().any(|r| r.table == "receipt_replies"));
    assert!(
        !serde_json::to_string(&held.unresolved)
            .unwrap()
            .contains("unrecognized reply schema")
    );
    assert_eq!(
        fx.artifact(&saved.artifact.artifact_id).state,
        ArtifactState::Live
    );
    assert_eq!(
        fx.artifact(&reply.artifact_id).state,
        ArtifactState::Live,
        "assessment never removes the published private content"
    );
}

#[test]
fn purge_planning_blob_generations_preserve_surviving_versions_and_unproved_pins() {
    let fx = Fx::new();
    let private = fx.saved(
        "purge-private-blob",
        "private bytes",
        "text/plain",
        b"unshared project bytes",
    );
    let shared = fx.saved(
        "purge-shared-blob",
        "shared bytes",
        "text/plain",
        b"same content two owners",
    );
    fx.source(
        "purge-other-blob",
        "purge-other-blob.bin",
        b"same content two owners",
        SourceOrigin::default(),
    );
    let other = saved(fx.save(
        &fx.user(),
        "project-b",
        "independent other project",
        "text/plain",
        "purge-other-blob",
        b"same content two owners",
    ));
    assert_eq!(shared.artifact.sha256, other.artifact.sha256);
    let private_digest = hex(&private.artifact.sha256);
    let shared_digest = hex(&shared.artifact.sha256);
    let assess = || {
        read_snapshot(fx.store.as_ref(), &ReadOptions::default(), |r| {
            r.projects().purge_planning(&project("project-a"))
        })
        .unwrap()
        .unwrap()
    };
    let decision = |plan: &ProjectPurgePlanning, digest: &str| {
        let key = sha256_hex(serde_json::to_string(&[digest]).unwrap().as_bytes());
        plan.rows
            .iter()
            .find(|r| r.table == "blobs" && r.key_digest == key)
            .unwrap()
            .action
            .clone()
    };
    let before = assess();
    assert_eq!(
        decision(&before, &private_digest),
        ProjectPurgeRowAction::Scrub,
        "only the selected generation becomes a physical-effect candidate"
    );
    assert_eq!(
        decision(&before, &shared_digest),
        ProjectPurgeRowAction::Keep
    );
    let pinned = private_digest.clone();
    fx.write(move |tx| tx.artifacts().pin(&id("unknown-backup-holder"), &pinned));
    let held = assess();
    assert_ne!(
        before.digest, held.digest,
        "new keepers invalidate the reviewed business snapshot"
    );
    assert_eq!(
        decision(&held, &private_digest),
        ProjectPurgeRowAction::Keep
    );
    assert!(
        held.rows
            .iter()
            .any(|r| r.table == "artifact_blob_pins" && r.action == ProjectPurgeRowAction::Keep)
    );
    fx.write(|tx| tx.artifacts().release_pins(&id("unknown-backup-holder")));
    assert_eq!(
        decision(&assess(), &private_digest),
        ProjectPurgeRowAction::Scrub
    );
    // An unknown legacy source carrying a typed version reference is a hold,
    // never permission to remove its bytes while its owning format is unresolved.
    let legacy = json!({
        "configuration_revision": 1,
        "connection": {
            "id": "legacy-independent-source",
            "revision": "1",
            "config": {"caCertificate": private.artifact}
        },
        "owner_id": "user-a"
    });
    fx.h.raw()
        .execute(
            "INSERT INTO schema_sources(id,revision,configuration_revision,owner_id,\
        deleted,body_json) VALUES('legacy-independent-source',1,1,'user-a',0,?1)",
            [legacy.to_string()],
        )
        .unwrap();
    let legacy_plan = assess();
    assert!(
        legacy_plan
            .unresolved
            .iter()
            .any(|r| r.table == "artifact_versions")
    );
    assert_eq!(
        decision(&legacy_plan, &private_digest),
        ProjectPurgeRowAction::Keep,
        "retention closure must run before byte eligibility"
    );
    assert_eq!(
        fx.artifact(&private.artifact.artifact_id).state,
        ArtifactState::Live
    );
    assert_eq!(
        fx.artifact(&other.artifact.artifact_id).state,
        ArtifactState::Live
    );
    assert_eq!(
        fx.h.raw()
            .query_row(
                "SELECT state FROM blobs WHERE digest=?1",
                [private_digest],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "Present",
        "planning neither claims nor unlinks bytes"
    );
}

#[test]
fn purge_planning_minimal_control_publication_does_not_stale_business_review() {
    use devworks_core::services::artifacts::replies::{
        REPLY_CONSUMER, ReceiptReplies, ReplyOutcome,
    };
    struct Preview(devworks_core::protocol::records::ProjectPurgeManifest);
    impl CommandHandler for Preview {
        fn decide(
            &self,
            _: &InvocationContext,
            _: &devworks_core::gateway::AdmittedCommand,
            _: &mut dyn WriteTransaction,
        ) -> Result<devworks_core::ports::Decided, devworks_core::ports::HandlerFailure> {
            Ok(devworks_core::ports::Decided {
                decision: DomainDecision::Applied {
                    result: OperationResult::ProjectsPreparePurge {
                        value: self.0.clone(),
                    },
                },
                operation_id: None,
            })
        }
    }
    let fx = Fx::new();
    fx.h.raw()
        .execute(
            "UPDATE projects SET lifecycle='Deleted' WHERE id='project-a'",
            [],
        )
        .unwrap();
    let assess = || {
        read_snapshot(fx.store.as_ref(), &ReadOptions::default(), |r| {
            r.projects().purge_planning(&project("project-a"))
        })
        .unwrap()
        .unwrap()
    };
    let before = assess();
    let manifest = serde_json::from_value(json!({
        "id": "minimal-control-manifest",
        "projectId": "project-a",
        "revision": "1",
        "projectRevision": "1",
        "digest": "a".repeat(64),
        "phase": "Prepared",
        "recordCount": "2",
        "managedByteCount": "0",
        "keptRecordCount": "1",
        "keptByteCount": "0",
        "pendingEffects": "0",
        "createdAtMs": T0.to_string()
    }))
    .unwrap();
    let frame = json!({
        "protocol": "1.0-draft.1",
        "mode": "Command",
        "schemaRevision": 6,
        "requestKey": "minimal-control-preview",
        "body": {
            "kind": "projects.prepare_purge",
            "projectId": "project-a",
            "expectedRevision": "1"
        }
    });
    let authority = fx.authority();
    let gateway = Gateway {
        authority: &authority,
        store: fx.store.as_ref(),
        ids: fx.h.ids.as_ref(),
    };
    let reply = gateway
        .command(
            &fx.user(),
            "projects.prepare_purge",
            frame.to_string().as_bytes(),
            Arc::new(Preview(manifest)),
        )
        .unwrap();
    assert!(
        matches!(reply,CommandReply::Recorded{receipt,..} if matches!(receipt.decision,DomainDecision::Applied{..}))
    );
    assert_eq!(
        before.digest,
        assess().digest,
        "gateway control bookkeeping is minimal"
    );
    let claims = fx.write(|tx| {
        tx.queue().claim_ready(&ClaimRequest {
            consumer: REPLY_CONSUMER.into(),
            owner: id("control-publisher"),
            lease_ms: 60_000,
            limit: 10,
        })
    });
    assert_eq!(claims.len(), 1);
    let publisher = ReceiptReplies::new(fx.svc.clone());
    let reference = match publisher.publish(fx.store.as_ref(), &claims[0]) {
        ReplyOutcome::Published(value) => value,
        other => panic!("actual publication: {other:?}"),
    };
    let after = assess();
    assert_eq!(
        before.digest, after.digest,
        "actual minimal control publication cannot invalidate its own business review"
    );
    assert!(
        !after.unresolved.iter().any(|r| matches!(
            r.table.as_str(),
            "receipt_replies" | "artifacts" | "artifact_versions" | "blobs"
        )),
        "{:?}",
        after.unresolved
    );
    for table in ["receipt_replies", "artifacts", "artifact_versions", "blobs"] {
        assert!(
            after.rows.iter().any(|r| r.table == table
                && r.action == ProjectPurgeRowAction::Keep
                && r.reason == ProjectPurgeRowReason::PurgeControlAudit),
            "{table}"
        );
    }
    let original =
        fx.h.raw()
            .query_row(
                "SELECT provenance_json FROM artifacts WHERE id=?1",
                [reference.artifact_id.as_str()],
                |r| r.get::<_, String>(0),
            )
            .unwrap();
    let mut unknown: Value = serde_json::from_str(&original).unwrap();
    unknown["privateCopy"] = json!("unknown control artifact content");
    fx.h.raw()
        .execute(
            "UPDATE artifacts SET provenance_json=?1 WHERE id=?2",
            rusqlite::params![unknown.to_string(), reference.artifact_id.as_str()],
        )
        .unwrap();
    let held = assess();
    assert!(held.unresolved.iter().any(|r| r.table == "artifacts"));
    assert_ne!(before.digest, held.digest);
}

#[test]
fn purge_planning_rootless_project_sessions_own_conversations_and_keep_only_referenced_headers() {
    let fx = Fx::new();
    fx.write(|tx| {
        tx.sessions().insert_session(&StoredSession {
            id: id("private-rootless-session"),
            conversation_id: id("rootless-conversation"),
            agent_id: actor("user-a"),
            project_id: Some(project("project-a")),
            root_id: None,
            title: "private session title".into(),
            context_epoch: 0,
            revision: 1,
            created_by: actor("user-a"),
            created_at_ms: T0,
            closed_at_ms: None,
            closed_by: None,
            next_sequence: 1,
            checkpoint_sequence: 0,
        })
    });
    let assess = || {
        read_snapshot(fx.store.as_ref(), &ReadOptions::default(), |r| {
            r.projects().purge_planning(&project("project-a"))
        })
        .unwrap()
        .unwrap()
    };
    let conversation_key = sha256_hex(
        serde_json::to_string(&["rootless-conversation"])
            .unwrap()
            .as_bytes(),
    );
    let session_key = sha256_hex(
        serde_json::to_string(&["private-rootless-session"])
            .unwrap()
            .as_bytes(),
    );
    let before = assess();
    assert!(
        before.rows.iter().any(|r| r.table == "conversations"
            && r.key_digest == conversation_key
            && r.action == ProjectPurgeRowAction::Delete),
        "rootless project sessions still own their native conversation"
    );
    let kept = saved(fx.save_workspace(
        &fx.user(),
        "rootless-reference-source",
        "independent workspace bytes",
        b"independent workspace bytes",
        json!([]),
        3,
    ));
    let version = kept.artifact.version_id.clone();
    fx.write(move |tx| {
        tx.artifacts().add_link(&ArtifactLink {
            version_id: version,
            subject: SubjectKey::session(&id("private-rootless-session")),
            purpose: LinkPurpose::Reference,
        })
    });
    let after = assess();
    for (table, key) in [
        ("sessions", &session_key),
        ("conversations", &conversation_key),
    ] {
        assert!(
            after.rows.iter().any(|r| r.table == table
                && &r.key_digest == key
                && r.action == ProjectPurgeRowAction::Scrub
                && r.reason == ProjectPurgeRowReason::MinimalDeletedIdentity),
            "{table}: {:?}",
            after.unresolved
        );
    }
    assert!(
        !after
            .unresolved
            .iter()
            .any(|r| matches!(r.table.as_str(), "sessions" | "conversations")),
        "{:?}",
        after.unresolved
    );
    assert_ne!(
        before.digest, after.digest,
        "surviving artifact history changes the exact keeper set"
    );
    assert_eq!(
        fx.artifact(&kept.artifact.artifact_id).state,
        ArtifactState::Live
    );
    assert_eq!(
        fx.h.raw()
            .query_row(
                "SELECT title FROM sessions WHERE id='private-rootless-session'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "private session title",
        "assessment remains read-only"
    );
}

#[test]
fn purge_planning_kept_artifact_subjects_retain_minimal_assignment_resource_and_blocker_headers() {
    let fx = Fx::new();
    fx.write(|tx| {
        tx.sessions().insert_session(&StoredSession {
            id: id("keeper-session"),
            conversation_id: id("keeper-conversation"),
            agent_id: actor("user-a"),
            project_id: Some(project("project-a")),
            root_id: Some(RootId(id("root-a"))),
            title: "private keeper session".into(),
            context_epoch: 0,
            revision: 1,
            created_by: actor("user-a"),
            created_at_ms: T0,
            closed_at_ms: Some(T0),
            closed_by: Some(actor("user-a")),
            next_sequence: 1,
            checkpoint_sequence: 0,
        })?;
        tx.runs().insert_assignment(&StoredAssignment {
            purpose: devworks_core::ports::storage::AssignmentPurpose::Primary,
            id: devworks_core::protocol::AssignmentId(id("kept-assignment")),
            root_id: RootId(id("root-a")),
            work_id: RootId(id("task-a")),
            parent_id: None,
            session_id: id("keeper-session"),
            execution_id: None,
            state: AssignmentState::Completed,
            generation: 1,
            slot_held: false,
            revision: 1,
            checkpoint: Some(json!({"private":"assignment checkpoint"})),
            scope_key: Some("private scope".into()),
            scope_digest: Some("a".repeat(64)),
            plan_revision: None,
            instruction_revision: 0,
            created_at_ms: T0,
        })?;
        tx.resources().insert_resource(NewResource {
            id: id("kept-resource"),
            name: "private-resource-name".into(),
            scope: ResourceScopeKind::Project,
            project_id: Some(project("project-a")),
            physical: false,
            capacity: 1,
            labels: vec!["private label".into()],
        })?;
        tx.runs().insert_blocker(&StoredBlocker {
            id: id("kept-blocker"),
            root_id: Some(RootId(id("root-a"))),
            assignment_id: None,
            operation_id: None,
            cause: HoldCause::HumanPause,
            origin_id: "private origin".into(),
            origin_revision: 1,
            state: BlockerState::Cleared,
            revision: 1,
            reason: "private blocker reason".into(),
            clearance: json!({"private":"clearance"}),
            created_at_ms: T0,
            cleared_at_ms: Some(T0),
            cleared_by: Some(actor("user-a")),
        })?;
        Ok(())
    });
    let assess = || {
        read_snapshot(fx.store.as_ref(), &ReadOptions::default(), |r| {
            r.projects().purge_planning(&project("project-a"))
        })
        .unwrap()
        .unwrap()
    };
    let subjects = [
        ("assignment", "assignments", "kept-assignment"),
        ("resource", "resources", "kept-resource"),
        ("blocker", "blockers", "kept-blocker"),
    ];
    let before = assess();
    for (_, table, key) in subjects {
        let digest = devworks_core::fingerprint::sha256_hex(
            serde_json::to_string(&[key]).unwrap().as_bytes(),
        );
        assert!(before.rows.iter().any(|r| r.table == table
            && r.key_digest == digest
            && r.action == ProjectPurgeRowAction::Delete));
    }
    let kept = saved(fx.save_workspace(
        &fx.user(),
        "finite-subject-keepers",
        "independent workspace history",
        b"independent workspace history",
        json!([]),
        3,
    ));
    let version = kept.artifact.version_id.clone();
    fx.write(move |tx| {
        for (kind, _, key) in subjects {
            tx.artifacts().add_link(&ArtifactLink {
                version_id: version.clone(),
                subject: SubjectKey { kind, id: id(key) },
                purpose: LinkPurpose::Reference,
            })?;
        }
        Ok(())
    });
    let after = assess();
    for (_, table, key) in subjects {
        let digest = devworks_core::fingerprint::sha256_hex(
            serde_json::to_string(&[key]).unwrap().as_bytes(),
        );
        assert!(
            after.rows.iter().any(|r| r.table == table
                && r.key_digest == digest
                && r.action == ProjectPurgeRowAction::Scrub
                && r.reason == ProjectPurgeRowReason::MinimalDeletedIdentity),
            "{table} keeper: {:?}",
            after.unresolved
        );
        assert!(
            !after
                .unresolved
                .iter()
                .any(|r| r.table == table && r.key_digest == digest)
        );
    }
    assert!(!format!("{:?}", after.rows).contains("private"));
    assert_ne!(before.digest, after.digest);
    // Execute the native logical/physical owners too: retained polymorphic subjects must
    // remain readable through ordinary typed repositories, with no copied private fields.
    use devworks_core::{
        operations::projects::{PreparePurgeInput, PurgeInput},
        ports::project_purge::*,
        services::projects::purge::{PurgeCoordinator, PurgeWorker},
    };
    struct EmptyClient;
    impl ProjectPurgeClient for EmptyClient {
        fn inspect(
            &self,
            _: &ProjectPurgeClientScope,
        ) -> Result<PurgeClientSnapshot, PurgeFileFault> {
            Ok(PurgeClientSnapshot {
                digest: "e".repeat(64),
                surviving_artifacts: vec![],
                pending: false,
                removing_drafts: 0,
                confirmation_ready: true,
                surviving_paths: vec![],
            })
        }
        fn remove_reviewed(
            &self,
            _: &ProjectPurgeClientScope,
            digest: &str,
        ) -> Result<(), PurgeFileFault> {
            if digest == "e".repeat(64) {
                Ok(())
            } else {
                Err(PurgeFileFault::Changed)
            }
        }
    }
    fx.store
        .with_writer_connection(|c| {
            super::super::conn::db(c.execute(
                "UPDATE projects SET lifecycle='Deleted' WHERE id='project-a'",
                [],
            ))
            .map(|_| ())
        })
        .unwrap();
    let files = Arc::new(
        crate::fs::purge::NativeProjectPurgeFiles::new(
            fx.h.root.path().to_path_buf(),
            fx.h.root.path().with_extension("cache"),
        )
        .with_read_fence(fx.svc.clone()),
    );
    let client = Arc::new(EmptyClient);
    let coordinator = Arc::new(PurgeCoordinator::new(
        fx.store.clone(),
        fx.h.ids.clone(),
        files.clone(),
        client.clone(),
    ));
    let (svc, ctx) = (coordinator.clone(), fx.user());
    let reviewed = fx.write(move |tx| {
        svc.prepare(
            tx,
            &ctx,
            &PreparePurgeInput {
                project_id: project("project-a"),
                expected_revision: Revision::new(1).unwrap(),
            },
        )
        .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
    });
    let input = PurgeInput {
        project_id: project("project-a"),
        manifest_id: reviewed.id.clone(),
        expected_revision: reviewed.revision.clone(),
        expected_digest: reviewed.digest.clone(),
        expected_project_revision: reviewed.project_revision.clone(),
        confirm: true,
    };
    let ctx = HostIngress::new(&*fx.store)
        .project_purge_context(&fx.user(), &input)
        .unwrap();
    fx.write(move |tx| {
        let permit = coordinator
            .authorize(tx, &ctx, &input)
            .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))?;
        tx.projects().apply_project_purge(&permit)
    });
    let worker = PurgeWorker::new(fx.store.clone(), fx.h.ids.clone(), files, client);
    assert_eq!(worker.step(&mut || false).unwrap(), 1);
    let assignment = fx
        .read(|r| {
            r.runs()
                .assignment(&devworks_core::protocol::AssignmentId(id(
                    "kept-assignment",
                )))
        })
        .unwrap();
    assert_eq!(assignment.state, AssignmentState::Superseded);
    assert!(assignment.checkpoint.is_none() && assignment.scope_key.is_none());
    let session = fx
        .read(|r| r.sessions().session(&id("keeper-session")))
        .unwrap();
    assert_eq!(session.title, "Deleted session");
    let root = fx.read(|r| r.work().work(&id("root-a"))).unwrap();
    assert_eq!(root.title, "Deleted work");
    let blocker = fx.read(|r| r.runs().blocker(&id("kept-blocker"))).unwrap();
    assert_eq!(blocker.cause, HoldCause::Policy);
    assert_eq!(blocker.reason, "Deleted blocker");
    assert_eq!(blocker.clearance, json!({}));
    let encoded = serde_json::to_string(
        &fx.read(|r| {
            r.projects()
                .purge_manifest(&project("project-a"), &reviewed.id)
        })
        .unwrap()
        .manifest,
    )
    .unwrap();
    assert!(!encoded.contains("private"));
    assert_eq!(
        read_text(&fx, &fx.user(), &kept.artifact),
        "independent workspace history"
    );
    assert_eq!(
        fx.read(|r| r.work().work(&id("root-b"))).unwrap().title,
        "Feature B"
    );
    let violations: i64 =
        fx.h.raw()
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
    assert_eq!(violations, 0);
}

/// Marks project A deleted and runs its reviewed purge to completion.
fn execute_project_a_purge(fx: &Fx) {
    use devworks_core::services::projects::purge::PurgeCoordinator;
    use devworks_core::{
        operations::projects::{PreparePurgeInput, PurgeInput},
        ports::project_purge::*,
    };
    struct EmptyClient;
    impl ProjectPurgeClient for EmptyClient {
        fn inspect(
            &self,
            _: &ProjectPurgeClientScope,
        ) -> Result<PurgeClientSnapshot, PurgeFileFault> {
            Ok(PurgeClientSnapshot {
                digest: "e".repeat(64),
                surviving_artifacts: vec![],
                pending: false,
                removing_drafts: 0,
                confirmation_ready: true,
                surviving_paths: vec![],
            })
        }
        fn remove_reviewed(
            &self,
            _: &ProjectPurgeClientScope,
            digest: &str,
        ) -> Result<(), PurgeFileFault> {
            if digest == "e".repeat(64) {
                Ok(())
            } else {
                Err(PurgeFileFault::Changed)
            }
        }
    }
    let c = fx.h.raw();
    c.execute(
        "UPDATE projects SET lifecycle='Deleted' WHERE id='project-a'",
        [],
    )
    .unwrap();
    let files = Arc::new(
        crate::fs::purge::NativeProjectPurgeFiles::new(
            fx.h.root.path().to_path_buf(),
            fx.h.root.path().with_extension("cache"),
        )
        .with_read_fence(fx.svc.clone()),
    );
    let coordinator = Arc::new(PurgeCoordinator::new(
        fx.store.clone(),
        fx.h.ids.clone(),
        files,
        Arc::new(EmptyClient),
    ));
    let (svc, ctx) = (coordinator.clone(), fx.user());
    let reviewed = fx.write(move |tx| {
        svc.prepare(
            tx,
            &ctx,
            &PreparePurgeInput {
                project_id: project("project-a"),
                expected_revision: Revision::new(1).unwrap(),
            },
        )
        .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
    });
    let input = PurgeInput {
        project_id: project("project-a"),
        manifest_id: reviewed.id.clone(),
        expected_revision: reviewed.revision.clone(),
        expected_digest: reviewed.digest.clone(),
        expected_project_revision: reviewed.project_revision.clone(),
        confirm: true,
    };
    let ctx = HostIngress::new(&*fx.store)
        .project_purge_context(&fx.user(), &input)
        .unwrap();
    fx.write(move |tx| {
        let permit = coordinator
            .authorize(tx, &ctx, &input)
            .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))?;
        tx.projects().apply_project_purge(&permit)
    });
}

/// Purging project A removes the links between its lessons or skills and the workspace's, child
/// first, without a foreign-key error and without touching the workspace skill, its revision or
/// the workspace lesson.
#[test]
fn executed_project_purge_removes_lesson_links_across_the_workspace_boundary() {
    let fx = Fx::new();
    let c = fx.h.raw();
    for (lesson, project) in [("lesson-ws", None), ("lesson-a", Some("project-a"))] {
        let scope = project.map_or("workspace".to_owned(), |p| format!("project:{p}"));
        c.execute(
            "INSERT INTO knowledge_entities(id,scope_key,project_id,revision,label,\
            entity_type,aliases_json,canonical_key,author_id,created_at,updated_at) \
            VALUES(?1,?2,?3,1,?1,'topic','[]',?1,'user-a',1,1)",
            rusqlite::params![format!("entity-{lesson}"), scope, project],
        )
        .unwrap();
        c.execute(
            "INSERT INTO knowledge_claims(id,scope_key,project_id,revision,kind,\
            entry_kind,lifecycle,subject_id,predicate,author_id,created_at,\
            updated_at,body_json,rule_state,lesson_source) VALUES(?1,?2,?3,1,\
            'Lesson','Lesson','Active',?4,'lesson','user-a',1,1,'{}','Candidate',\
            'Prompt')",
            rusqlite::params![lesson, scope, project, format!("entity-{lesson}")],
        )
        .unwrap();
    }
    for (skill, project) in [("skill-ws", None), ("skill-a", Some("project-a"))] {
        let scope = project.map_or("workspace".to_owned(), |p| format!("project:{p}"));
        c.execute(
            "INSERT INTO instructions(id,kind,name,scope_key,project_id,origin,\
            root_path,source_path,latest_revision,active_revision,enabled,present,\
            version,created_at,updated_at,confined_project_id) VALUES(?1,'Skill',?1,\
            ?2,?3,'Harness','/r',?4,1,1,1,1,1,0,0,NULL)",
            rusqlite::params![skill, scope, project, format!("/r/{skill}")],
        )
        .unwrap();
        c.execute(
            "INSERT INTO instruction_revisions(instruction_id,revision,content_json,\
            content_digest,state,author,origin_json,resources_json,\
            applicability_json,created_at,confined_project_id) VALUES(?1,1,'{}',?2,\
            'Approved','user-a','{}','[]','[]',0,NULL)",
            rusqlite::params![skill, "a".repeat(64)],
        )
        .unwrap();
    }
    for (skill, lesson) in [("skill-ws", "lesson-a"), ("skill-a", "lesson-ws")] {
        c.execute("INSERT INTO instruction_revision_lessons(instruction_id,revision,lesson_id) VALUES(?1,1,?2)",
            rusqlite::params![skill, lesson]).unwrap();
    }
    execute_project_a_purge(&fx);
    let count = |sql: &str| -> i64 { fx.h.raw().query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(
        count("SELECT count(*) FROM instruction_revision_lessons"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM instructions WHERE id='skill-ws'"),
        1
    );
    assert_eq!(
        count("SELECT count(*) FROM instruction_revisions WHERE instruction_id='skill-ws'"),
        1
    );
    assert_eq!(
        count("SELECT count(*) FROM knowledge_claims WHERE id='lesson-ws'"),
        1
    );
    assert_eq!(
        count("SELECT count(*) FROM instructions WHERE id='skill-a'"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM knowledge_claims WHERE id='lesson-a'"),
        0
    );
    assert_eq!(count("SELECT count(*) FROM pragma_foreign_key_check"), 0);
}

/// Purging project A removes its claims' vectors before the claims, and keeps the vector of a
/// general claim and the shared embedding space.
#[test]
fn executed_project_purge_removes_the_projects_claim_vectors_only() {
    let fx = Fx::new();
    let c = fx.h.raw();
    c.execute(
        "INSERT INTO embedding_spaces(id,model_digest,dimensions,metric,element_type) \
         VALUES('space-1','m',2,'Cosine','Float32')",
        [],
    )
    .unwrap();
    for (claim, project) in [("claim-ws", None), ("claim-a", Some("project-a"))] {
        let scope = project.map_or("workspace".to_owned(), |p| format!("project:{p}"));
        c.execute(
            "INSERT INTO knowledge_entities(id,scope_key,project_id,revision,label,\
            entity_type,aliases_json,canonical_key,author_id,created_at,updated_at) \
            VALUES(?1,?2,?3,1,?1,'topic','[]',?1,'user-a',1,1)",
            rusqlite::params![format!("entity-{claim}"), scope, project],
        )
        .unwrap();
        c.execute(
            "INSERT INTO knowledge_claims(id,scope_key,project_id,revision,kind,\
            entry_kind,lifecycle,subject_id,predicate,author_id,created_at,\
            updated_at,body_json) VALUES(?1,?2,?3,1,'Fact','Fact','Active',?4,'states',\
            'user-a',1,1,'{}')",
            rusqlite::params![claim, scope, project, format!("entity-{claim}")],
        )
        .unwrap();
        c.execute(
            "INSERT INTO knowledge_claim_vectors(claim_id,space_id,dimensions,text_digest,\
            vector) VALUES(?1,'space-1',2,?2,zeroblob(8))",
            rusqlite::params![claim, "a".repeat(64)],
        )
        .unwrap();
    }
    execute_project_a_purge(&fx);
    let count = |sql: &str| -> i64 { fx.h.raw().query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(
        count("SELECT count(*) FROM knowledge_claim_vectors WHERE claim_id='claim-a'"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM knowledge_claims WHERE id='claim-a'"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM knowledge_claim_vectors WHERE claim_id='claim-ws'"),
        1
    );
    assert_eq!(
        count("SELECT count(*) FROM embedding_spaces WHERE id='space-1'"),
        1
    );
    assert_eq!(count("SELECT count(*) FROM pragma_foreign_key_check"), 0);
}

#[test]
fn purge_planning_staging_scope_comes_from_the_native_journal_and_kept_version_provenance() {
    let fx = Fx::new();
    let artifact = fx.saved(
        "scoped-stage-owner",
        "private staged title",
        "text/plain",
        b"private stage bytes",
    );
    let version_id = artifact.artifact.version_id.clone();
    let stage = read_snapshot(fx.store.as_ref(), &ReadOptions::default(), |s| {
        let version = s.artifacts().version(&version_id)?.unwrap();
        let operation_id = devworks_core::protocol::OperationId(
            serde_json::from_value(version.source["operationId"].clone()).unwrap(),
        );
        s.operations().operation(&operation_id)
    })
    .unwrap()
    .unwrap();
    assert!(stage.root_id.is_none() && stage.assignment_id.is_none());
    assert_eq!(stage.payload["projectId"], "project-a");
    let key = sha256_hex(
        serde_json::to_string(&[stage.id.0.as_str()])
            .unwrap()
            .as_bytes(),
    );
    let assess = || {
        read_snapshot(fx.store.as_ref(), &ReadOptions::default(), |s| {
            s.projects().purge_planning(&project("project-a"))
        })
        .unwrap()
        .unwrap()
    };
    let owned = assess();
    assert!(
        owned.rows.iter().any(|r| r.table == "operations"
            && r.key_digest == key
            && matches!(
                r.action,
                ProjectPurgeRowAction::Delete | ProjectPurgeRowAction::Scrub
            )),
        "scope journal rows={:?}, unresolved={:?}",
        owned
            .rows
            .iter()
            .filter(|r| r.table == "operations" && r.key_digest == key)
            .collect::<Vec<_>>(),
        owned.unresolved
    );
    let artifact_id = artifact.artifact.artifact_id.clone();
    fx.write(move |tx| {
        tx.artifacts()
            .add_share(&artifact_id, &project("project-b"))?;
        Ok(())
    });
    let kept = assess();
    assert!(
        kept.snapshot.references.iter().any(|edge| edge.kind
            == ProjectPurgeReferenceKind::ArtifactVersionOperation
            && edge.from_table == "artifact_versions"
            && edge.to_table == "operations"
            && edge.to_key_digest == key),
        "the native kept-version provenance is explicit"
    );
    assert!(
        kept.rows.iter().any(|r| r.table == "operations"
            && r.key_digest == key
            && r.action == ProjectPurgeRowAction::Scrub
            && r.reason == ProjectPurgeRowReason::MinimalDeletedIdentity),
        "kept version provenance requires only the staging operation identity: {:?}",
        kept.unresolved
    );
    assert!(
        !kept
            .unresolved
            .iter()
            .any(|r| r.table == "operations" && r.key_digest == key)
    );
    assert_ne!(owned.digest, kept.digest);
    let mut unknown = stage.payload.clone();
    unknown["futureOwnership"] = json!({"private": "unrecognized copied content"});
    fx.write(move |tx| {
        tx.operations()
            .record_intent(NewOperation {
                id: devworks_core::protocol::OperationId(id("unknown-stage-payload")),
                root_id: None,
                assignment_id: None,
                capability: STAGE_CAPABILITY.into(),
                schema_version: 1,
                args_digest: sha256_hex(unknown.to_string().as_bytes()),
                payload: unknown,
            })
            .map(|_| ())
    });
    let unknown = assess();
    let key = sha256_hex(
        serde_json::to_string(&["unknown-stage-payload"])
            .unwrap()
            .as_bytes(),
    );
    assert!(unknown.unresolved.iter().any(|r| r.table == "operations"
        && r.key_digest == key
        && r.reason == ProjectPurgeUnresolvedReason::AutomaticSnapshot));
    assert!(
        !unknown
            .rows
            .iter()
            .any(|r| r.table == "operations" && r.key_digest == key)
    );
}

#[test]
fn purge_inventory_materializes_exact_file_and_client_owners_without_deleting_shared_content() {
    use devworks_core::ports::project_purge::PurgeFileOwner;
    let fx = Fx::new();
    let artifact = fx.saved(
        "inventory-source",
        "private inventory artifact",
        "text/plain",
        b"inventory bytes",
    );
    let version_id = artifact.artifact.version_id.clone();
    let stage = read_snapshot(fx.store.as_ref(), &ReadOptions::default(), |s| {
        let version = s.artifacts().version(&version_id)?.unwrap();
        let id = serde_json::from_value(version.source["operationId"].clone()).unwrap();
        s.operations().operation(&id)
    })
    .unwrap()
    .unwrap();
    fx.write(|tx| {
        for (name, scope) in [
            ("inventory-project-session", Some(project("project-a"))),
            ("inventory-home-session", None),
        ] {
            tx.sessions().insert_session(&StoredSession {
                id: id(name),
                conversation_id: id(&format!("{name}-conversation")),
                agent_id: actor("user-a"),
                project_id: scope,
                root_id: None,
                title: "private draft owner".into(),
                context_epoch: 0,
                revision: 1,
                created_by: actor("user-a"),
                created_at_ms: T0,
                closed_at_ms: None,
                closed_by: None,
                next_sequence: 1,
                checkpoint_sequence: 0,
            })?;
        }
        Ok(())
    });
    let independent = saved(fx.save_workspace(
        &fx.user(),
        "independent-inventory-reference",
        "workspace keeper",
        b"independent workspace keeper bytes",
        json!([]),
        3,
    ));
    let independent_version = independent.artifact.version_id.clone();
    fx.write(move |tx| {
        tx.artifacts()
            .add_link(&ArtifactLink {
                version_id: independent_version,
                subject: SubjectKey::session(&id("inventory-project-session")),
                purpose: LinkPurpose::Reference,
            })
            .map(|_| ())
    });
    let inventory = || {
        read_snapshot(fx.store.as_ref(), &ReadOptions::default(), |s| {
            s.projects().purge_inventory(&project("project-a"))
        })
        .unwrap()
        .unwrap()
    };
    let owned = inventory();
    assert!(owned.planning.is_resolved());
    assert!(
        owned.kept_files.owners.contains(&PurgeFileOwner::Preview {
            version_id: independent.artifact.version_id.clone()
        }),
        "a workspace attachment referenced by P must appear among the kept files"
    );
    assert_eq!(owned.removing_files.store_id, fx.store.info().store_id);
    assert_eq!(
        owned.removing_files.restore_epoch,
        fx.store.info().restore_epoch
    );
    assert_eq!(
        owned.client.session_ids,
        vec![id("inventory-project-session")]
    );
    assert_eq!(
        owned.client.conversation_ids,
        vec![id("inventory-project-session-conversation")]
    );
    assert!(
        owned
            .client
            .deleted_artifact_ids
            .contains(&artifact.artifact.artifact_id)
    );
    assert!(owned.unsettled_operations.is_empty());
    let staging = PurgeFileOwner::ArtifactStaging {
        operation_id: stage.id.clone().0,
    };
    assert!(
        owned.removing_files.owners.contains(&staging),
        "a retained replay header does not retain temporary bytes"
    );
    let artifact_id = artifact.artifact.artifact_id.clone();
    fx.write(move |tx| {
        tx.artifacts()
            .add_share(&artifact_id, &project("project-b"))?;
        Ok(())
    });
    let shared = inventory();
    assert!(
        !shared
            .client
            .deleted_artifact_ids
            .contains(&artifact.artifact.artifact_id)
    );
    assert!(shared.kept_files.owners.contains(&PurgeFileOwner::Preview {
        version_id: artifact.artifact.version_id.clone()
    }));
    assert!(
        !shared
            .removing_files
            .owners
            .contains(&PurgeFileOwner::Preview {
                version_id: artifact.artifact.version_id.clone()
            })
    );
    assert!(shared.removing_files.owners.contains(&staging));
    assert!(
        shared
            .removing_files
            .owners
            .iter()
            .all(|o| !shared.kept_files.owners.contains(o))
    );
    let payload = stage.payload;
    fx.write(move |tx| {
        tx.operations()
            .record_intent(NewOperation {
                id: devworks_core::protocol::OperationId(id("inventory-inflight-stage")),
                root_id: None,
                assignment_id: None,
                capability: STAGE_CAPABILITY.into(),
                schema_version: 1,
                args_digest: sha256_hex(payload.to_string().as_bytes()),
                payload,
            })
            .map(|_| ())
    });
    let active = inventory();
    assert_eq!(
        active.unsettled_operations,
        vec![devworks_core::protocol::OperationId(id(
            "inventory-inflight-stage"
        ))]
    );
}

#[test]
fn purge_client_keeper_retains_only_its_exact_version_and_minimal_artifact_header() {
    let fx = Fx::new();
    let first = fx
        .saved(
            "client-keeper-first",
            "private header",
            "text/plain",
            b"independent draft reference",
        )
        .artifact;
    let bytes = b"other private project version";
    fx.source(
        "client-keeper-second",
        "second.bin",
        bytes,
        SourceOrigin::default(),
    );
    let user = fx.user();
    let source = ArtifactSource::Upload {
        ticket_id: id("client-keeper-second"),
    };
    let digest = Digest::try_from(sha256_hex(bytes)).unwrap();
    let scope = ArtifactScope::Project(project("project-a"));
    let request_digest = sha256_hex(b"client-keeper-replacement");
    let staged = match fx
        .svc
        .stage(
            &Preparation::new(&*fx.store, None, None),
            &user,
            &StageRequest {
                scope: &scope,
                source: &source,
                expected_digest: &digest,
                expected_bytes: bytes.len() as i64,
                request_digest: &request_digest,
            },
        )
        .unwrap()
    {
        Staging::Staged(s) => s,
        other => panic!("{other:?}"),
    };
    let (svc, ctx, artifact) = (fx.svc.clone(), user.clone(), first.artifact_id.clone());
    let second = fx.write(move |tx| {
        as_failure(svc.publish_version(
            tx,
            &ctx,
            &artifact,
            &Revision::new(1).unwrap(),
            "text/plain",
            &staged,
        ))
    });
    let native = rusqlite::Connection::open(fx.h.root.join("workspace.sqlite")).unwrap();
    super::super::project_purge::guard::register(&native, false).unwrap();
    let planning = super::super::project_purge::classification::planning_with_client_keepers(
        &native,
        &project("project-a"),
        std::slice::from_ref(&first),
    )
    .unwrap()
    .unwrap();
    assert!(planning.is_resolved(), "{:?}", planning.unresolved);
    let inventory = read_snapshot(fx.store.as_ref(), &ReadOptions::default(), |s| {
        s.projects().purge_inventory_with_client_keepers(
            &project("project-a"),
            std::slice::from_ref(&first),
        )
    })
    .unwrap()
    .unwrap();
    assert!(
        inventory.planning.is_resolved(),
        "{:?}",
        inventory.planning.unresolved
    );
    let action = |table: &str, key: &Id| {
        let key = sha256_hex(serde_json::to_vec(&[key.as_str()]).unwrap().as_slice());
        inventory
            .planning
            .rows
            .iter()
            .find(|r| r.table == table && r.key_digest == key)
            .unwrap()
            .action
            .clone()
    };
    assert_eq!(
        action("artifact_versions", &first.version_id),
        ProjectPurgeRowAction::Keep
    );
    assert_eq!(
        action("artifact_versions", &second.id),
        ProjectPurgeRowAction::Delete
    );
    assert_eq!(
        action("artifacts", &first.artifact_id),
        ProjectPurgeRowAction::Scrub
    );
    use devworks_core::ports::project_purge::PurgeFileOwner;
    assert!(
        inventory
            .kept_files
            .owners
            .contains(&PurgeFileOwner::Preview {
                version_id: first.version_id.clone()
            })
    );
    assert!(
        inventory
            .removing_files
            .owners
            .contains(&PurgeFileOwner::Preview {
                version_id: second.id
            })
    );
    assert!(
        fx.read(|s| s.artifacts().version(&first.version_id))
            .is_some()
    );
    let mut forged = first;
    forged.sha256 = Digest::try_from("f".repeat(64)).unwrap();
    assert!(
        read_snapshot(fx.store.as_ref(), &ReadOptions::default(), |s| s
            .projects()
            .purge_inventory_with_client_keepers(&project("project-a"), &[forged]))
        .is_err()
    );
}

/// Revision 19 lists the artifact, reference and live-version identities, and they are exactly
/// what `artifacts.tag` and a whole-artifact `artifacts.delete` expect; earlier revisions omit
/// them.
#[test]
fn listed_identities_are_the_ones_tag_and_delete_expect() {
    let fx = Fx::new();
    let user = fx.user();
    saved(fx.save_tagged("i-1", "Report", b"report", json!(["draft"])));
    let (items, _) = fx.listed(&list_frame(Some(4), None, None, 50));
    for member in ["revision", "referenceRevision", "versionsDigest"] {
        assert!(items[0].get(member).is_none(), "{member} at revision 4");
    }
    let (items, _) = fx.listed(&list_frame(Some(19), None, None, 50));
    let item = &items[0];
    let aid = id(item["artifact"]["artifactId"].as_str().unwrap());
    let revision: i64 = item["revision"].as_str().unwrap().parse().unwrap();
    let stored = fx.artifact(&aid);
    assert_eq!(revision, stored.revision);
    assert_eq!(
        item["referenceRevision"].as_str().unwrap(),
        stored.reference_revision.to_string()
    );
    // Tagging under the listed revision applies; the next list shows the advanced revision.
    assert!(tagged(fx.retag(&user, &aid, revision, json!(["release"]))).changed);
    let (items, _) = fx.listed(&list_frame(Some(19), None, None, 50));
    let item = &items[0];
    assert_eq!(item["tags"], json!(["release"]));
    // The whole artifact is deleted under the listed identities.
    let deletion = json!({"kind": "DeleteArtifact", "artifactId": aid,
        "expectedRevision": item["revision"], "expectedReferenceRevision": item["referenceRevision"],
        "expectedVersionsDigest": item["versionsDigest"]});
    summary(fx.delete(&user, deletion));
    let (items, _) = fx.listed(&list_frame(Some(19), None, None, 50));
    assert!(items.is_empty(), "{items:?}");
}
