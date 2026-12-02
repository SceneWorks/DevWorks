//! Host-produced evidence artifacts and exact-version reads for host services (DW-047).
//!
//! **Evidence** is bytes a host service observed on behalf of a principal — a browser
//! accessibility snapshot, a screenshot, a batch of console or network notifications, what an
//! input did — published as an ordinary, explicitly retained artifact of the producing scope
//! (UIQA-03). It follows the artifact store's own publication protocol (a journaled staging
//! operation, a flushed content-addressed generation, then one write recording the blob, the
//! artifact, its immutable version, origin links and history); the caller's own records (for
//! example an observation index row) commit in that same write, so evidence is either fully
//! recorded or invisible and collectible. The scope's maximum file size and storage limit apply:
//! a refusal is returned, never a partial artifact.
//!
//! **Exact reads** open one immutable version a principal may see, checking the reference's
//! digest and length against the version, holding a reader on the blob while it is read (the
//! collector never removes a blob a reader holds). They back the browser's explicit file grants:
//! only an exact artifact the invocation may see is ever materialized for a page.
use super::lifecycle::ReaderGuard;
use super::publish::Gate;
use super::{
    ArtifactService, Failure, Refusal, StagedFile, Viewer, complete_operation, put_staged_blob,
    version_ref, visible,
};
use crate::context::InvocationContext;
use crate::ports::storage::{
    ApplicationStore, ArtifactLink, ArtifactRetention, ArtifactScope, ArtifactState, LinkPurpose,
    NewEvent, ReadOptions, StorageError, StoredArtifact, StoredVersion, SubjectKey,
    WriteTransaction, read_snapshot,
};
use crate::ports::{Authorization, IdKind};
use crate::protocol::provider::ArtifactRef;
use crate::protocol::{ActorId, AssignmentId, DomainErrorCode, EventId, Id, RootId};
use serde_json::{Value, json};
use std::io::Read;

/// One evidence publication.
#[derive(Clone, Debug)]
pub struct Evidence {
    pub scope: ArtifactScope,
    /// The principal the evidence was produced for (the owner of a workspace artifact).
    pub producer: ActorId,
    /// Its `PrincipalKind` name.
    pub principal_kind: String,
    pub agent_session: Option<Id>,
    pub root: Option<RootId>,
    pub assignment: Option<AssignmentId>,
    pub title: String,
    pub media_type: String,
    pub tags: Vec<String>,
    /// Source description recorded with the version (`{"kind": "BrowserScreenshot", ...}`).
    pub source: Value,
}

/// Why evidence was not published.
#[derive(Debug)]
pub enum EvidenceFailure {
    /// A limit or scope refusal (too large, storage limit reached, missing project).
    Refused(Refusal),
    Storage(StorageError),
}
impl From<StorageError> for EvidenceFailure {
    fn from(e: StorageError) -> Self {
        Self::Storage(e)
    }
}
impl From<Failure> for EvidenceFailure {
    fn from(f: Failure) -> Self {
        match f {
            Failure::Refused(r) => Self::Refused(r),
            Failure::Storage(e) => Self::Storage(e),
        }
    }
}

/// An open exact version and the reader hold on its blob.
pub struct ExactRead {
    pub reference: ArtifactRef,
    /// A safe single-component file name (the recorded original name, else the title).
    pub name: String,
    pub reader: Box<dyn Read + Send>,
    _hold: ReaderGuard,
}

impl ArtifactService {
    /// Publishes `bytes` as a new evidence artifact and runs `then` in the same write that
    /// records it (with the new version's reference), so the caller's index rows commit with
    /// the evidence or not at all. For a caller with no invocation: the write re-checks that the
    /// producer's binding is the one the publication started with and still active. A caller
    /// holding an invocation uses [`Self::publish_evidence_as`].
    pub fn publish_evidence<T, F>(
        &self,
        store: &dyn ApplicationStore,
        evidence: Evidence,
        bytes: &[u8],
        then: F,
    ) -> Result<(ArtifactRef, T), EvidenceFailure>
    where
        T: Send + 'static,
        F: FnOnce(&mut dyn WriteTransaction, &ArtifactRef) -> Result<T, StorageError>
            + Send
            + 'static,
    {
        let gate = Gate::Producer(evidence.producer.clone());
        self.publish_gated(store, gate, evidence, bytes, then)
    }

    /// [`Self::publish_evidence`] for a caller holding the invocation's authorization: the write
    /// re-checks the whole authorization (store and restore epoch, every fence and grant).
    pub fn publish_evidence_as<T, F>(
        &self,
        store: &dyn ApplicationStore,
        ctx: &InvocationContext,
        authorization: &Authorization,
        evidence: Evidence,
        bytes: &[u8],
        then: F,
    ) -> Result<(ArtifactRef, T), EvidenceFailure>
    where
        T: Send + 'static,
        F: FnOnce(&mut dyn WriteTransaction, &ArtifactRef) -> Result<T, StorageError>
            + Send
            + 'static,
    {
        let gate = Gate::Authorization(ctx.clone(), authorization.clone());
        self.publish_gated(store, gate, evidence, bytes, then)
    }

    fn publish_gated<T, F>(
        &self,
        store: &dyn ApplicationStore,
        gate: Gate,
        evidence: Evidence,
        bytes: &[u8],
        then: F,
    ) -> Result<(ArtifactRef, T), EvidenceFailure>
    where
        T: Send + 'static,
        F: FnOnce(&mut dyn WriteTransaction, &ArtifactRef) -> Result<T, StorageError>
            + Send
            + 'static,
    {
        let scope = evidence.scope.clone();
        let source = evidence.source.clone();
        Ok(self.publish_bytes(
            store,
            scope,
            &source,
            gate,
            super::publish::Input::Bytes(bytes),
            move |tx, files, staged| Ok(commit(tx, files, &evidence, staged)?),
            then,
        )?)
    }

    /// Retain only the specific project, role and image named by the host's
    /// executable selection. The storage owner still enforces the configured project
    /// quota and existing ordinary uploads use their unchanged file-size policy.
    pub fn publish_build_image(
        &self,
        store: &dyn ApplicationStore,
        ctx: &InvocationContext,
        authority: &crate::services::evals::builds::AuthorizedPair,
        role: crate::services::evals::trial::BuildArm,
        input: &mut dyn Read,
    ) -> Result<ArtifactRef, EvidenceFailure> {
        let project = authority.project();
        let pin = authority
            .image(role)
            .ok_or(EvidenceFailure::Storage(StorageError::ScopeDenied))?;
        let authorized = read_snapshot(store, &ReadOptions::default(), |s| {
            Ok(ctx.project_id() == Some(project)
                && ctx.root_id().is_none()
                && ctx.principal_kind() == crate::context::PrincipalKind::Human
                && ctx.store_id() == &s.stamp().store_id
                && ctx.restore_epoch().get() == s.stamp().restore_epoch
                && authority
                    .bundled_evaluator()
                    .is_none_or(|expected| s.running_image().as_ref() == Some(expected))
                && s.actors().actor_kind(ctx.principal())?
                    == Some(crate::context::PrincipalKind::Human)
                && s.projects()
                    .project(project)?
                    .is_some_and(|p| p.lifecycle == crate::ports::storage::ACTIVE))
        })?;
        if !authorized || !(1..=1_073_741_824).contains(&pin.byte_length) {
            return Err(EvidenceFailure::Storage(StorageError::ScopeDenied));
        }
        let evidence = Evidence {
            scope: ArtifactScope::Project(project.clone()),
            producer: ctx.principal().clone(),
            principal_kind: "Human".into(),
            agent_session: None,
            root: None,
            assignment: None,
            title: if authority.bundled_evaluator().is_some() {
                "DevWorks Managed Auto evaluation worker".into()
            } else {
                format!("DevWorks {role:?} build")
            },
            media_type: pin.media_type.clone(),
            tags: vec![],
            source: json!({"kind":"VerifiedBuildTrialImage","role":role,"sourceCommit":pin.source_commit,"selection":authority.commitment()}),
        };
        let source = evidence.source.clone();
        let project_id = project.clone();
        let selection = authority.commitment().clone();
        let (version, ()) = self.publish_bytes(
            store,
            evidence.scope.clone(),
            &source,
            Gate::Build(ctx.clone(), project.clone()),
            super::publish::Input::Release(input, pin),
            move |tx, files, staged| {
                // The released byte stream was just verified. Reuse the live project version
                // under the writer lock so retries and concurrent clicks resolve the same arms.
                if let Some(version) = tx.artifacts().build_trial_version(
                    &project_id,
                    &staged.digest,
                    selection.as_str(),
                )? {
                    put_staged_blob(tx, files, staged)?;
                    complete_operation(
                        tx,
                        &staged.operation_id,
                        json!({"artifactId":version.artifact_id,"versionId":version.id}),
                    )?;
                    return Ok(version_ref(&version));
                }
                Ok(commit(tx, files, &evidence, staged)?)
            },
            |_, _| Ok(()),
        )?;
        Ok(version)
    }

    /// Opens the exact immutable version `reference` names, when `ctx` may see it now: the
    /// artifact is live and visible, the version is live and belongs to it, and the reference's
    /// digest, length and media type match. Anything else is `NotFound` (existence is not
    /// disclosed). The stream is bounded to the version's length.
    pub fn open_exact_version(
        &self,
        store: &dyn ApplicationStore,
        ctx: &InvocationContext,
        reference: &ArtifactRef,
    ) -> Result<ExactRead, Refusal> {
        let not_found = || {
            Refusal::new(
                DomainErrorCode::NotFound,
                "artifact_version",
                Some(reference.version_id.clone()),
            )
        };
        let hold = self.readers.acquire(&reference.sha256.0);
        let (aid, vid) = (reference.artifact_id.clone(), reference.version_id.clone());
        let found = read_snapshot(store, &ReadOptions::default(), |s| {
            let read = s.artifacts();
            let viewer = Viewer::resolve(s.authority(), ctx)?;
            let Some(a) = read.artifact(&aid)? else {
                return Ok(None);
            };
            if a.state != ArtifactState::Live || !visible(read, &viewer, &a)? {
                return Ok(None);
            }
            Ok(read
                .version(&vid)?
                .filter(|v| v.live() && v.artifact_id == a.id)
                .map(|v| (a, v)))
        })
        .map_err(|e| Refusal::of_storage(&e, "artifact_version"))?;
        let Some((artifact, version)) = found else {
            return Err(not_found());
        };
        if version.blob_digest != reference.sha256.0
            || version.byte_count != reference.byte_length.get()
            || version.media_type != reference.media_type
        {
            return Err(not_found());
        }
        let reader = self
            .files
            .open(
                &version.blob_digest,
                &version.blob_generation,
                version.byte_count as u64,
            )
            .map_err(|_| not_found())?;
        Ok(ExactRead {
            reference: version_ref(&version),
            name: safe_name(&super::lifecycle::suggested_name(&artifact, &version)),
            reader,
            _hold: hold,
        })
    }
}

/// A single safe path component: no separators, no leading dot, no control characters, at most
/// 120 characters; empty becomes `file`.
pub fn safe_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .take(120)
        .collect();
    let trimmed = cleaned
        .trim()
        .trim_start_matches('.')
        .trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        "file".into()
    } else {
        trimmed.to_owned()
    }
}

/// The publishing write: blob, artifact, version, origin links, quota and history.
fn commit(
    tx: &mut dyn WriteTransaction,
    files: &dyn crate::ports::files::ArtifactFiles,
    e: &Evidence,
    staged: &StagedFile,
) -> Result<ArtifactRef, StorageError> {
    if let ArtifactScope::Project(p) = &e.scope
        && !tx.artifacts().project_exists(p)?
    {
        return Err(StorageError::NotFound {
            kind: "project",
            id: p.0.as_str().to_owned(),
        });
    }
    let generation = put_staged_blob(tx, files, staged)?;
    let now = tx.now_ms();
    let artifact_id = tx.new_id(IdKind::Artifact);
    let host = tx.store().host_actor.clone();
    let mut artifact = StoredArtifact {
        id: artifact_id.clone(),
        origin_project_id: e.scope.project().cloned(),
        origin_work_id: e.root.clone(),
        title: e.title.chars().take(256).collect(),
        revision: 1,
        owner: match &e.scope {
            ArtifactScope::Workspace => Some(e.producer.clone()),
            ArtifactScope::Project(_) => None,
        },
        scope: e.scope.clone(),
        retention: ArtifactRetention::Explicit,
        scope_revision: 1,
        reference_revision: 1,
        current_version_id: None,
        state: ArtifactState::Live,
        created_at_ms: now,
        provenance: json!({
            "producedBy": e.producer.0.as_str(),
            "principalKind": e.principal_kind,
            "sessionId": e.agent_session.as_ref().map(Id::as_str),
            "assignmentId": e.assignment.as_ref().map(|a| a.0.as_str()),
            "recordedBy": host.0.as_str(),
            "sourceKind": e.source.get("kind"),
            "source": e.source,
            "derived": e.source,
        }),
    };
    tx.artifacts().insert_artifact(&artifact)?;
    tx.artifacts().set_tags(&artifact_id, &e.tags)?;
    let version = StoredVersion {
        id: tx.new_id(IdKind::ArtifactVersion),
        artifact_id: artifact_id.clone(),
        version_no: 1,
        blob_digest: staged.digest.clone(),
        byte_count: staged.byte_count,
        blob_generation: generation,
        media_type: e.media_type.clone(),
        created_at_ms: now,
        deleted_at_ms: None,
        source: json!({
            "source": e.source,
            "operationId": staged.operation_id.0.as_str(),
            "producedBy": e.producer.0.as_str(),
            "principalKind": e.principal_kind,
            "sessionId": e.agent_session.as_ref().map(Id::as_str),
        }),
    };
    tx.artifacts().insert_version(&version)?;
    artifact.current_version_id = Some(version.id.clone());
    tx.artifacts().update_artifact(&artifact)?;
    if let Some(root) = &e.root {
        tx.artifacts().add_link(&ArtifactLink {
            version_id: version.id.clone(),
            subject: SubjectKey::root(root),
            purpose: LinkPurpose::Origin,
        })?;
    }
    if let Some(a) = &e.assignment {
        tx.artifacts().add_link(&ArtifactLink {
            version_id: version.id.clone(),
            subject: SubjectKey {
                kind: "assignment",
                id: a.0.clone(),
            },
            purpose: LinkPurpose::Origin,
        })?;
    }
    complete_operation(
        tx,
        &staged.operation_id,
        json!({"artifactId": artifact_id.as_str(), "versionId": version.id.as_str()}),
    )?;
    let id = EventId(tx.new_id(IdKind::Event));
    tx.history().append(NewEvent {
        id,
        actor: e.producer.clone(),
        project_id: e.scope.project().cloned(),
        root_id: e.root.clone(),
        operation_id: Some(staged.operation_id.clone()),
        aggregate_kind: super::ARTIFACT_AGGREGATE.into(),
        aggregate_id: artifact_id.as_str().to_owned(),
        aggregate_revision: 1,
        kind: "ArtifactVersionPublished".into(),
        payload: json!({
            "versionId": version.id.as_str(), "versionNo": 1, "digest": staged.digest,
            "byteCount": staged.byte_count, "mediaType": e.media_type, "title": artifact.title,
            "tags": e.tags, "source": e.source,
        }),
    })?;
    Ok(version_ref(&version))
}
