//! Controlled physical inference and optional delivery receipt for monitor tests.
use super::*;
use devworks_core::fingerprint::sha256_hex;
use devworks_core::protocol::OperationId;
use devworks_core::protocol::provider::Digest;
use devworks_core::services::evals::{applicability::ApprovedRevision, production_scope};

pub(crate) fn attempt(
    tx: &mut dyn WriteTransaction,
    session: &Id,
    approval: &ApprovedRevision,
    subject: (&Id, usize),
    receipt: bool,
    explicit: bool,
    ordinal: usize,
) -> Result<Id, StorageError> {
    let (source, generation) = subject;
    let row = tx.sessions().session(session)?.unwrap();
    let project = approval.scope.groups[0].project.clone();
    let now = row.created_at_ms;
    let assignment_id = row
        .root_id
        .as_ref()
        .map(|_| AssignmentId(id(&format!("asg-{}", session.as_str()))));
    let execution_id = row.root_id.as_ref().map(|_| id("activation"));
    let request = id(&format!("request-{}-{ordinal}", session.as_str()));
    let operation = tx.operations().record_intent(NewOperation {
        id: OperationId(request.clone()),
        root_id: row.root_id.clone(),
        assignment_id: assignment_id.clone(),
        capability: "router.inference".into(),
        schema_version: 1,
        args_digest: "controlled".into(),
        payload: json!({}),
    })?;
    let physical = tx.operations().begin_attempt(
        &operation.id,
        operation.revision,
        AttemptBinding::default(),
    )?;
    tx.router().record_route_request(&StoredRouteRequest {
        request_id: request.clone(),
        operation_id: operation.id.clone(),
        purpose: "Conversation".into(),
        session_id: Some(session.clone()),
        project_id: Some(project.clone()),
        model_id: approval.route.model.clone(),
        connection_id: approval.route.connection.clone(),
        pin_id: None,
        created_at_ms: now,
    })?;
    let intent = if explicit {
        json!({"kind":"Model","modelId":approval.route.model})
    } else {
        json!({"kind":"DevWorksAuto"})
    };
    let connection = tx.router().connection(&approval.route.connection)?.unwrap();
    let override_revision = tx
        .usage()
        .price_override(&approval.route.model)?
        .map_or(1, |price| price.revision);
    let classification = if connection.local_free {
        "LocalFree"
    } else {
        // The fixture exercises the Calls metric and records no monetary charge.
        "Untracked"
    };
    let pricing = json!({"admission_key":request,"intent_digest":"a".repeat(64),"quote":{"classification":classification,"currency":"USD","connection_revision":approval.route.connection_revision,"override_revision":override_revision,"rates":null,"tariffs":[]},
        "query":{"catalog_model_id":approval.route.model,"connection_id":approval.route.connection,"endpoint_profile":"CompatibleChat","access_mode":"Custom","required_modalities":["Text"]},
        "price_generation":tx.usage().price_revision()?,"override_revision":override_revision,"pricing":{"input_semantics":"Inclusive","cache_read_possible":false,"cache_write_possible":false},
        "selection":{"Conversation":{"intent":intent,"effort":"Default","required_capabilities":[]}},
        "admitted_boot_id":tx.store().boot_id,"cache_diagnostics":[]});
    let mut a = StoredInferenceAttempt {
        attempt_id: physical.id.0,
        request_id: request,
        operation_id: operation.id,
        attempt_number: 1,
        project_id: Some(project.clone()),
        feature_id: None,
        work_id: row.root_id.as_ref().map(|root| root.0.clone()),
        assignment_id,
        execution_root_id: row.root_id,
        execution_id,
        session_id: Some(session.clone()),
        job_run_id: None,
        actor_id: ActorId(id("host")),
        role: "worker".into(),
        purpose: "Conversation".into(),
        catalog_model_id: approval.route.model.clone(),
        connection_id: approval.route.connection.clone(),
        endpoint_profile: "CompatibleChat".into(),
        access_mode: "Custom".into(),
        provider_model_id: None,
        pricing_snapshot: pricing,
        state: AttemptState::Admitted,
        revision: 1,
        created_at_ms: now,
    };
    tx.usage().insert_inference_attempt(&a)?;
    for state in [AttemptState::Dispatched, AttemptState::Settled] {
        a.state = state;
        a.revision += 1;
        tx.usage().update_inference_attempt(&a, a.revision - 1)?;
    }
    if receipt {
        let delivery = production_scope::Delivery {
            inputs: Digest::try_from(sha256_hex(b"stable inputs")).unwrap(),
            decision: approval.scope.groups[0].clone(),
            build: approval.build.clone(),
            route: approval.route.clone(),
            dream_run: None,
            sources: vec![production_scope::Source {
                id: source.clone(),
                baseline: approval.baseline.clone(),
                run: (generation > 0).then(|| approval.run.clone()),
                generation,
            }],
        };
        tx.evals().insert_eval_evidence(&EvalEvidence {
            project_id: project,
            run_id: a.attempt_id.clone(),
            key: production_scope::SENT.into(),
            body: json!(delivery),
            calibration: None,
        })?;
    }
    Ok(a.attempt_id)
}
