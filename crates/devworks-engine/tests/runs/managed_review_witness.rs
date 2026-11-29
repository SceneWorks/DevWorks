//! Script the provider boundary while keeping native session and context publication.
use super::*;
use devworks_core::{
    ports::IdKind,
    protocol::{AttemptId, provider::TranscriptBody},
    services::{
        artifacts::host::HostArtifactPublication,
        sessions::{
            transcript::{BatchOutcome, SessionBatch, SessionWriter},
            turn::batch_of,
        },
    },
};
use devworks_engine::trials::native::managed_assignment::{ManagedOutbound, ManagedProfile};

pub(super) fn pin(profile: &ManagedProfile) {
    let session = profile.actor().session_id().unwrap().clone();
    write(&**profile.store(), move |tx| {
        let now = tx.now_ms();
        tx.router().put_session_pin(
            &StoredPin {
                session_id: session,
                pin_id: id("scripted-review-pin"),
                revision: 1,
                model_id: id("watch-model"),
                connection_id: id("watch-connection"),
                upstream_model_id: Some("fixture-model".into()),
                endpoint_profile: Some("CompatibleChat".into()),
                identity_origin: "Resolved".into(),
                intent: json!({"kind":"Tier","tier":"High"}).to_string(),
                requested_effort: "Default".into(),
                effective_effort: "Default".into(),
                required_capabilities: Vec::new(),
                replaced_pin_id: None,
                reason: "Initial".into(),
                updated_at_ms: now,
            },
            None,
        )?;
        Ok(())
    })
    .unwrap();
}

pub(super) fn record_report(
    profile: &ManagedProfile,
    outbound: &ManagedOutbound,
    needs_source: bool,
) {
    let actor = profile.actor().clone();
    let session_id = actor.session_id().unwrap().clone();
    let files = profile.artifacts().clone();
    let staged = files
        .stage_host_bytes(
            &**profile.store(),
            br#"{"reasoning_content":"scripted-provider-native-item"}"#,
            json!({"kind":"ScriptedProvider"}),
        )
        .unwrap()
        .unwrap();
    let commit_stage = staged.clone();
    let service = files.clone();
    let binding = outbound.binding.clone();
    write(&**profile.store(), move |tx| {
        let now = tx.now_ms();
        let suffix = if needs_source { "initial" } else { "final" };
        let request_id = id(&format!("managed-review-request-{suffix}"));
        let operation_id = OperationId(id(&format!("managed-review-operation-{suffix}")));
        let project = actor.project_id().unwrap().clone();
        let operation = tx.operations().record_intent(NewOperation {
            id: operation_id.clone(),
            root_id: None,
            assignment_id: None,
            capability: "router.inference".into(),
            schema_version: 1,
            args_digest: "scripted provider response".into(),
            payload: json!({}),
        })?;
        let journal = tx.operations().begin_attempt(
            &operation_id,
            operation.revision,
            AttemptBinding::default(),
        )?;
        tx.router().record_route_request(&StoredRouteRequest {
            request_id: request_id.clone(),
            operation_id: operation_id.clone(),
            purpose: "Conversation".into(),
            session_id: Some(session_id.clone()),
            project_id: Some(project.clone()),
            model_id: binding.model_id.clone(),
            connection_id: binding.connection_id.clone(),
            pin_id: Some(id("scripted-review-pin")),
            created_at_ms: now,
        })?;
        let connection = tx.router().connection(&binding.connection_id)?.unwrap();
        let mut attempt = StoredInferenceAttempt {
            attempt_id: journal.id.0.clone(),
            request_id: request_id.clone(),
            operation_id,
            attempt_number: journal.attempt_no,
            project_id: Some(project.clone()),
            feature_id: None,
            work_id: None,
            assignment_id: None,
            execution_root_id: None,
            execution_id: None,
            session_id: Some(session_id.clone()),
            job_run_id: None,
            actor_id: actor.principal().clone(),
            role: "PlanReviewer".into(),
            purpose: "Conversation".into(),
            catalog_model_id: binding.model_id.clone(),
            connection_id: binding.connection_id.clone(),
            endpoint_profile: connection.profile,
            access_mode: "Custom".into(),
            provider_model_id: Some("fixture-model".into()),
            pricing_snapshot: json!({"quote":{"connection_revision":connection.revision}}),
            state: AttemptState::Admitted,
            revision: 1,
            created_at_ms: now,
        };
        tx.usage().insert_inference_attempt(&attempt)?;
        attempt.state = AttemptState::Dispatched;
        attempt.revision = 2;
        tx.usage().update_inference_attempt(&attempt, 1)?;
        attempt.state = AttemptState::Settled;
        attempt.revision = 3;
        tx.usage().update_inference_attempt(&attempt, 2)?;
        let native_item = service.commit_host_bytes_in_scope(
            tx,
            &commit_stage,
            HostArtifactPublication {
                title: "Scripted native provider item",
                media_type: "application/json",
                provenance: json!({"kind":"ProviderNativeContinuation","attemptId":journal.id,
                    "nativeBinding":binding, "sessionId":session_id}),
                scope: ArtifactScope::Project(project),
                owner: actor.principal().clone(),
            },
        )?;
        let session = tx.sessions().session(&session_id)?.unwrap();
        let batch = batch_of(
            &session.id,
            tx.new_id(IdKind::TranscriptBatch),
            session.context_epoch,
            session.next_sequence,
            vec![
                TranscriptBody::NativeItem {
                    binding,
                    artifact: version_ref(&native_item),
                },
                TranscriptBody::AssistantAttempt {
                    request_id,
                    attempt_id: AttemptId(attempt.attempt_id),
                    visible_text: json!({"needsSource":needs_source,"findings":[]}).to_string(),
                    interrupted: false,
                },
            ],
            || tx.new_id(IdKind::TranscriptEntry),
        );
        match SessionWriter::append_in(tx, &actor, &SessionBatch::entries(batch))? {
            BatchOutcome::Accepted(_) => Ok(()),
            _ => Err(StorageError::ScopeDenied),
        }
    })
    .unwrap();
    files.settle_host_bytes(&**profile.store(), &staged, true);
}
