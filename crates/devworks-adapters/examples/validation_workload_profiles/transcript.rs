use super::id;
use devworks_adapters::{fs::artifacts::NativeArtifactFiles, storage::sqlite::SqliteStore};
use devworks_core::{
    context::{HostIngress, PrincipalKind},
    fingerprint::sha256_hex,
    ports::{
        files::ArtifactFiles,
        storage::{
            ApplicationStore, ArtifactRetention, ArtifactScope, ArtifactState, StorageError,
            StoredArtifact, StoredSession, StoredVersion, WriteOptions, run_write,
        },
    },
    protocol::{
        ActorId, AttemptId, Counter, Id, ProjectId, Protocol, Revision,
        provider::{
            ArtifactRef, Digest, TranscriptBatch, TranscriptBody, TranscriptEntry, UserContent,
        },
    },
    services::sessions::transcript::{
        AppendPath, BatchOutcome, SessionBatch, append_session_batch,
    },
};
use devworks_test_support::{
    T0,
    seed::{self, ProjectSeed},
};
use serde::Deserialize;
use serde_json::json;
use std::{
    error::Error,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    id: String,
    sequence: i64,
    role: String,
    text: String,
    attachment: Option<String>,
}

fn fixture_attachment(
    profile: &Path,
    project: &ProjectId,
    store: &SqliteStore,
    path: &Path,
) -> Result<ArtifactRef, Box<dyn Error>> {
    let mut input = Vec::new();
    File::open(path)?
        .take(1024 * 1024 + 1)
        .read_to_end(&mut input)?;
    if input.is_empty() || input.len() > 1024 * 1024 {
        return Err("transcript attachment outside the fixture size bound".into());
    }
    let sha256 = sha256_hex(&input);
    let byte_count = input.len() as i64;
    let files = NativeArtifactFiles::new(profile, profile.join("cache"));
    let blob = files
        .publish(
            "w03-staging",
            &mut input.as_slice(),
            &sha256,
            byte_count as u64,
            None,
            "w03-attachment",
        )
        .map_err(|error| format!("could not stage transcript attachment: {error:?}"))?;
    let mut artifact = StoredArtifact {
        id: id("w03-attachment"),
        origin_project_id: Some(project.clone()),
        origin_work_id: None,
        title: "Transcript attachment fixture".into(),
        revision: 1,
        scope: ArtifactScope::Project(project.clone()),
        owner: None,
        retention: ArtifactRetention::Explicit,
        scope_revision: 1,
        reference_revision: 1,
        current_version_id: None,
        state: ArtifactState::Live,
        created_at_ms: T0,
        provenance: json!({"fixture":"W03"}),
    };
    let version = StoredVersion {
        id: id("w03-attachment-v1"),
        artifact_id: artifact.id.clone(),
        version_no: 1,
        blob_digest: sha256.clone(),
        byte_count,
        blob_generation: blob.generation.clone(),
        media_type: "application/pdf".into(),
        created_at_ms: T0,
        deleted_at_ms: None,
        source: json!({"fixture":"W03"}),
    };
    let reference = ArtifactRef {
        artifact_id: artifact.id.clone(),
        version_id: version.id.clone(),
        sha256: Digest::try_from(sha256).expect("SHA-256"),
        byte_length: Counter::new(byte_count).expect("attachment bytes"),
        media_type: version.media_type.clone(),
    };
    run_write(store, WriteOptions::fixture(), move |tx| {
        tx.artifacts().put_blob(
            &version.blob_digest,
            byte_count,
            &blob.generation,
            &blob.relative_path,
        )?;
        tx.artifacts().insert_artifact(&artifact)?;
        tx.artifacts().insert_version(&version)?;
        artifact.current_version_id = Some(version.id);
        tx.artifacts().update_artifact(&artifact)
    })?;
    Ok(reference)
}

pub(super) fn seed_transcript(
    store: &SqliteStore,
    profile: &Path,
    full: bool,
) -> Result<(), Box<dyn Error>> {
    let parent = profile.parent().ok_or("transcript profile has no parent")?;
    let source = File::open(parent.join("messages.jsonl"))?;
    if source.metadata()?.len() > 64 * 1024 * 1024 {
        return Err("transcript input exceeds 64 MiB".into());
    }
    let user = ActorId(id("local-user"));
    let project = ProjectId(id("w03-project"));
    let session_id = id("w03-session");
    seed::projects(
        store,
        &[ProjectSeed::new(project.0.as_str()).created_at(T0)],
    )?;
    let attachment = fixture_attachment(profile, &project, store, &parent.join("attachment.pdf"))?;
    let session = StoredSession {
        id: session_id.clone(),
        conversation_id: id("w03-conversation"),
        agent_id: user.clone(),
        project_id: Some(project.clone()),
        root_id: None,
        title: "Transcript workload".into(),
        context_epoch: 0,
        revision: 1,
        created_by: user.clone(),
        created_at_ms: T0,
        closed_at_ms: None,
        closed_by: None,
        next_sequence: 1,
        checkpoint_sequence: 0,
    };
    run_write(store, WriteOptions::fixture(), move |tx| {
        tx.actors().register(
            &session.created_by,
            PrincipalKind::Human,
            "DevWorks workload user",
        )?;
        tx.sessions().insert_session(&session)
    })?;
    let ctx = HostIngress::new(store)
        .context(
            user.clone(),
            PrincipalKind::Human,
            id("w03-seed"),
            id("validation"),
            Counter::new(store.info().restore_epoch)?,
            Revision::new(1)?,
        )
        .with_lineage(Some(project), None, None)
        .with_session(session_id.clone());
    let amount = if full { 100_000 } else { 1000 };
    let mut lines = BufReader::new(source).lines();
    for start in (1..=amount).step_by(100) {
        let mut entries = Vec::new();
        for sequence in start..=(start + 99).min(amount) {
            let message: Message = serde_json::from_str(&lines.next().ok_or("missing message")??)?;
            if message.sequence != sequence || message.text.len() > 1024 {
                return Err("unexpected message sequence or body length".into());
            }
            let body = match (message.role.as_str(), message.attachment.as_deref()) {
                ("user", name @ (None | Some("attachment.pdf"))) => {
                    let mut content = vec![UserContent::Text { text: message.text }];
                    if name.is_some() {
                        content.push(UserContent::Attachment {
                            artifact: attachment.clone(),
                        });
                    }
                    TranscriptBody::UserMessage { content }
                }
                ("assistant", None) => TranscriptBody::AssistantAttempt {
                    request_id: id(&format!("w03-request-{sequence}")),
                    attempt_id: AttemptId(id(&format!("w03-attempt-{sequence}"))),
                    visible_text: message.text,
                    interrupted: false,
                },
                _ => return Err("unexpected message fixture shape".into()),
            };
            entries.push(TranscriptEntry {
                entry_id: Id::new(message.id)?,
                sequence: Revision::new(sequence)?,
                body,
            });
        }
        let batch = SessionBatch::entries(TranscriptBatch {
            protocol: Protocol::Draft1,
            batch_id: id(&format!("w03-batch-{start}")),
            session_id: session_id.clone(),
            context_epoch: Counter::new(0)?,
            expected_next_sequence: Revision::new(start)?,
            entries,
        });
        let ctx = ctx.clone();
        let user = user.clone();
        run_write(store, WriteOptions::fixture(), move |tx| {
            let outcome = append_session_batch(tx, &ctx, &user, &batch, AppendPath::Runtime)?;
            if !matches!(outcome, BatchOutcome::Accepted(_)) {
                return Err(StorageError::InvalidRecord(format!(
                    "transcript seed refused: {outcome:?}"
                )));
            }
            Ok(())
        })?;
    }
    if lines.next().is_some() {
        return Err("unexpected transcript fixture entries after the adopted count".into());
    }
    Ok(())
}
