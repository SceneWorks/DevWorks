//! The router keeps its own reviewed inverse when it changes a mutable configuration row.
//! Credential changes and subscription-risk consent need fresh, dedicated owner decisions.
use super::{
    adoption::routing,
    comparison::{SubjectComparison, SubjectRevision},
    monitor::RollbackProposal,
};
use crate::{
    fingerprint::canonical_digest,
    ports::storage::*,
    protocol::{EventId, Id},
};
use serde_json::{Value, json};
fn key(id: &Id, before: &SubjectRevision, after: &SubjectRevision) -> EventId {
    EventId(
        Id::new(
            canonical_digest(&json!(["eval_router_rollback", id, before, after]))
                .expect("route change"),
        )
        .expect("digest id"),
    )
}
fn save(
    tx: &mut dyn WriteTransaction,
    id: &Id,
    before: SubjectRevision,
    after: SubjectRevision,
    action: Value,
) -> Result<(), StorageError> {
    let event = key(id, &before, &after);
    if tx.history().event(&event)?.is_none() {
        let actor = tx.store().host_actor.clone();
        tx.history().append(NewEvent {
            id: event,
            actor,
            project_id: None,
            root_id: None,
            operation_id: None,
            aggregate_kind: "eval_route_rollback".into(),
            aggregate_id: id.as_str().into(),
            aggregate_revision: after.revision.get(),
            kind: "NativeRouteRollbackPrepared".into(),
            payload: json!({"action":action}),
        })?;
    }
    Ok(())
}
pub(crate) fn model(
    tx: &mut dyn WriteTransaction,
    prior: &StoredRouteModel,
    next: &StoredRouteModel,
) -> Result<(), StorageError> {
    let prior_record = crate::services::router::route_model(prior, &Default::default())?;
    let routes = super::treatment::model_change(tx.router(), prior, next)?;
    super::treatment::record(
        tx,
        &next.id,
        &routing::model_revision(prior)?,
        &routing::model_revision(next)?,
        routes,
    )?;
    save(
        tx,
        &next.id,
        routing::model_revision(prior)?,
        routing::model_revision(next)?,
        json!({"kind":"Model","expectedRevision":next.revision.to_string(),"model":prior_record}),
    )
}
pub(crate) fn decision(
    tx: &mut dyn WriteTransaction,
    prior: &StoredDecisionModel,
    next: &StoredDecisionModel,
) -> Result<(), StorageError> {
    if prior.decision_policy.is_none() && next.decision_policy.is_some() {
        return Ok(());
    }
    let parse = |s: &str| {
        serde_json::from_str::<Value>(s)
            .map_err(|_| super::invalid("stored decision configuration"))
    };
    let mut record = json!({"id":prior.id,"revision":prior.revision.to_string(),"displayName":prior.display_name,"connectionId":prior.connection_id,
        "upstreamModelId":prior.upstream_model_id,"questionTypes":prior.question_types,"acceptsImages":prior.accepts_images,"acceptsVideos":prior.accepts_videos,"enabled":prior.enabled,
        "extensionQuestionSchemas":parse(&prior.extension_schemas)?,"resultSchema":parse(&prior.result_schema)?});
    if let Some(p) = &prior.decision_policy {
        record["decisionPolicy"] = parse(p)?;
    }
    save(
        tx,
        &next.id,
        routing::decision_revision(prior)?,
        routing::decision_revision(next)?,
        json!({"kind":"DecisionModel","model":record,"expectedRevision":next.revision.to_string()}),
    )
}
pub(crate) fn connection(
    tx: &mut dyn WriteTransaction,
    prior: &StoredConnection,
    next: &StoredConnection,
) -> Result<(), StorageError> {
    let routes = super::treatment::connection_change(tx.router(), prior, next)?;
    super::treatment::record(
        tx,
        &next.id,
        &routing::connection_revision(prior)?,
        &routing::connection_revision(next)?,
        routes,
    )?;
    if prior.credential_revision != next.credential_revision
        || prior.account_revision != next.account_revision
        || prior.risk != next.risk
        || (prior.open_router.is_none() && next.open_router.is_some())
    {
        return Ok(());
    }
    let mut action = json!({"kind":"Connection","connectionId":prior.id,"expectedRevision":next.revision.to_string(),"name":prior.name,
        "profile":prior.profile,"endpoint":prior.endpoint,"enabled":prior.enabled,"localFree":prior.local_free});
    if let Some(value) = &prior.open_router {
        action["openRouter"] = serde_json::from_str(value)
            .map_err(|_| super::invalid("stored OpenRouter constraints"))?;
    }
    save(
        tx,
        &next.id,
        routing::connection_revision(prior)?,
        routing::connection_revision(next)?,
        action,
    )
}
pub(crate) fn propose(
    tx: &mut dyn WriteTransaction,
    subject: &SubjectComparison,
    provenance: &str,
) -> Result<RollbackProposal, StorageError> {
    let id = &subject.source_id;
    let current = match provenance {
        "RouteModelConfigured" => tx
            .router()
            .route_model(id)?
            .as_ref()
            .map(routing::model_revision)
            .transpose()?,
        "DecisionModelConfigured" => tx
            .router()
            .decision_model(id)?
            .as_ref()
            .map(routing::decision_revision)
            .transpose()?,
        _ => tx
            .router()
            .connection(id)?
            .as_ref()
            .map(routing::connection_revision)
            .transpose()?,
    };
    if current.as_ref() != Some(&subject.candidate) {
        return Ok(RollbackProposal::Conflict {
            reason: "The router configuration row changed after adoption".into(),
        });
    }
    let Some(row) = tx
        .history()
        .event(&key(id, &subject.baseline, &subject.candidate))?
    else {
        return Ok(RollbackProposal::NotRollbackCapable{reason:"The router has no retained inverse. Credentials and risk consent require a fresh native decision.".into()});
    };
    let mut action = row.payload["action"].clone();
    if action["kind"] == "Model" {
        let membership = crate::services::router::tier_members(tx.configuration())?;
        action["model"]["tierMemberships"] = json!(
            crate::services::router::TIERS
                .iter()
                .filter_map(|(tier, _)| membership
                    .get(tier)
                    .is_some_and(|ids| ids.contains(id))
                    .then_some(tier))
                .collect::<Vec<_>>()
        );
    }
    Ok(RollbackProposal::Review {
        operation: "router.configure".into(),
        arguments: json!({"action":action}),
    })
}
