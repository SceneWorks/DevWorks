//! Record what the router's edited configuration could select, with the immutable native
//! model, connection and concrete route identities at the instant of the edit.
use super::production::route_digest;
use super::{
    adoption::{Change, routing},
    comparison::{RecordedRevisionChange, SubjectRevision},
};
use crate::{
    fingerprint::canonical_digest,
    ports::storage::*,
    protocol::{Id, provider::Digest},
    settings::{
        catalog::descriptor,
        model::{Layer, Plan},
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Routes {
    baseline: Vec<Route>,
    candidate: Vec<Route>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Route {
    model: Id,
    model_revision: SubjectRevision,
    connection: Id,
    connection_revision: SubjectRevision,
    digest: Digest,
}

fn entries(read: &dyn RouterRead, model: &StoredRouteModel) -> Result<Vec<Route>, StorageError> {
    if !model.enabled {
        return Ok(vec![]);
    }
    let connections = if let Some(id) = &model.connection_id {
        read.connection(id)?.into_iter().collect()
    } else {
        let rows = read.connections(None, MAX_PAGE)?;
        if rows.len() == MAX_PAGE as usize {
            return Ok(vec![]);
        }
        rows
    };
    connections
        .into_iter()
        .filter(|c| c.enabled && c.profile == model.endpoint_profile)
        .map(|c| {
            Ok(Route {
                model: model.id.clone(),
                model_revision: routing::model_revision(model)?,
                digest: route_digest(
                    &model.id,
                    &c.id,
                    c.account_revision,
                    &c.profile,
                    &model.upstream_model_id,
                )?,
                connection_revision: routing::connection_revision(&c)?,
                connection: c.id,
            })
        })
        .collect()
}

pub(super) fn key(
    id: &Id,
    before: &SubjectRevision,
    after: &SubjectRevision,
) -> crate::protocol::EventId {
    crate::protocol::EventId(
        Id::new(
            canonical_digest(&json!(["eval-route-treatment", id, before, after]))
                .expect("route witnesses"),
        )
        .expect("digest id"),
    )
}
pub(super) fn record(
    tx: &mut dyn WriteTransaction,
    id: &Id,
    before: &SubjectRevision,
    after: &SubjectRevision,
    routes: Value,
) -> Result<(), StorageError> {
    let key = key(id, before, after);
    if tx.history().event(&key)?.is_some() {
        return Ok(());
    }
    let actor = tx.store().host_actor.clone();
    tx.history().append(NewEvent {
        id: key,
        actor,
        project_id: None,
        root_id: None,
        operation_id: None,
        aggregate_kind: "eval_route_treatment".into(),
        aggregate_id: id.as_str().into(),
        aggregate_revision: after.revision.get(),
        kind: "AdoptedRouteConfigurationObserved".into(),
        payload: json!({"derivedRoutes":routes}),
    })?;
    Ok(())
}
pub(crate) fn connection_change(
    read: &dyn RouterRead,
    prior: &StoredConnection,
    next: &StoredConnection,
) -> Result<Value, StorageError> {
    let models = read.route_models(None, MAX_PAGE)?;
    if models.len() == MAX_PAGE as usize {
        return Ok(json!(Routes::default()));
    }
    let arm = |c: &StoredConnection| -> Result<Vec<Route>, StorageError> {
        let mut rows = Vec::new();
        for m in models.iter().filter(|m| {
            m.enabled
                && c.enabled
                && m.connection_id.as_ref().is_none_or(|id| id == &c.id)
                && m.endpoint_profile == c.profile
        }) {
            rows.push(Route {
                model: m.id.clone(),
                model_revision: routing::model_revision(m)?,
                connection: c.id.clone(),
                connection_revision: routing::connection_revision(c)?,
                digest: route_digest(
                    &m.id,
                    &c.id,
                    c.account_revision,
                    &c.profile,
                    &m.upstream_model_id,
                )?,
            });
        }
        Ok(rows)
    };
    Ok(json!(Routes {
        baseline: arm(prior)?,
        candidate: arm(next)?
    }))
}
pub(crate) fn model_change(
    read: &dyn RouterRead,
    prior: &StoredRouteModel,
    next: &StoredRouteModel,
) -> Result<Value, StorageError> {
    Ok(json!(Routes {
        baseline: entries(read, prior)?,
        candidate: entries(read, next)?
    }))
}
pub(crate) fn tier_change(
    read: &dyn RouterRead,
    current: &Layer,
    plan: &Plan,
    change: &Change,
) -> Result<Option<Value>, StorageError> {
    let key = &change.subject.name.0;
    if current.scope != ConfigScope::Workspace
        || !crate::services::router::TIERS
            .iter()
            .any(|(_, k)| *k == key)
    {
        return Ok(None);
    }
    let setting = descriptor(key).ok_or_else(|| super::invalid("tier setting"))?;
    let resolved = |layer: &Layer| {
        crate::settings::model::chain(setting, std::slice::from_ref(layer))
            .map_err(|_| super::invalid("invalid stored tier setting"))?
            .into_iter()
            .next()
            .map(|entry| entry.value.value.0)
            .ok_or_else(|| super::invalid("missing effective tier setting"))
    };
    let arm = |value: &Value, expected: &SubjectRevision| -> Result<Vec<Route>, StorageError> {
        if canonical_digest(value).ok().as_deref() != Some(expected.content.as_str()) {
            return Ok(vec![]);
        }
        let mut result = Vec::new();
        for id in value.as_array().into_iter().flatten() {
            let Some(model) = id.as_str().and_then(|v| Id::new(v).ok()) else {
                return Ok(vec![]);
            };
            if let Some(model) = read.route_model(&model)? {
                result.extend(entries(read, &model)?);
            }
            if result.len() > 128 {
                return Ok(vec![]);
            }
        }
        Ok(result)
    };
    let Some(prior) = &change.baseline else {
        return Ok(None);
    };
    let mut next = current.clone();
    next.values = plan.values.clone();
    next.revision += 1;
    Ok(Some(json!(Routes {
        baseline: arm(&resolved(current)?, prior)?,
        candidate: arm(&resolved(&next)?, &change.candidate)?,
    })))
}

impl Routes {
    pub(super) fn explains(&self, change: &RecordedRevisionChange) -> bool {
        let (kind, digest) = change
            .kind
            .0
            .strip_prefix("eval.digest.")
            .and_then(|s| s.rsplit_once('.'))
            .map_or((change.kind.0.as_str(), None), |(k, d)| (k, Some(d)));
        if kind != "eval.routing" || self.baseline.is_empty() || self.candidate.is_empty() {
            return false;
        }
        let fits = |routes: &[Route], versions: &[crate::protocol::Revision]| {
            versions.iter().all(|v| {
                routes.iter().any(|row| {
                    if change.source_id.as_str() == "admitted-provider-route" {
                        return v.get() == 1 && digest.is_none_or(|d| d == row.digest.as_str());
                    }
                    [
                        (&row.model, &row.model_revision),
                        (&row.connection, &row.connection_revision),
                    ]
                    .into_iter()
                    .any(|(id, r)| {
                        id == &change.source_id
                            && &r.revision == v
                            && digest.is_none_or(|d| r.content.as_str() == d)
                    })
                })
            })
        };
        fits(&self.baseline, &change.baseline) && fits(&self.candidate, &change.candidate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Revision, support::BoundedText};
    #[test]
    fn tier_member_changes_explain_the_expected_route_but_keep_independent_edits() {
        let id = |v: &str| Id::new(v).unwrap();
        let hash = |v: &str| Digest(crate::fingerprint::sha256_hex(v.as_bytes()));
        let rev = Revision::new(1).unwrap();
        let route = |name: &str| Route {
            model: id(name),
            model_revision: SubjectRevision {
                content: hash(name),
                revision: rev.clone(),
            },
            connection: id(&format!("connection-{name}")),
            connection_revision: SubjectRevision {
                content: hash(&format!("credential-{name}")),
                revision: rev.clone(),
            },
            digest: route_digest(
                &id(name),
                &id(&format!("connection-{name}")),
                1,
                "CompatibleChat",
                name,
            )
            .unwrap(),
        };
        let old = route("old");
        let new = route("new");
        let treatment = Routes {
            baseline: vec![old.clone()],
            candidate: vec![new.clone()],
        };
        let change = |id: Id, kind: String, baseline: Vec<Revision>, candidate: Vec<Revision>| {
            RecordedRevisionChange {
                source_id: id,
                kind: BoundedText(kind),
                baseline,
                candidate,
            }
        };
        for row in [
            change(
                old.model.clone(),
                "eval.routing".into(),
                vec![rev.clone()],
                vec![],
            ),
            change(
                new.connection.clone(),
                format!(
                    "eval.digest.eval.routing.{}",
                    new.connection_revision.content.as_str()
                ),
                vec![],
                vec![rev.clone()],
            ),
            change(
                id("admitted-provider-route"),
                format!("eval.digest.eval.routing.{}", new.digest.as_str()),
                vec![],
                vec![rev.clone()],
            ),
        ] {
            assert!(treatment.explains(&row));
        }
        for row in [
            change(
                new.model.clone(),
                format!("eval.digest.eval.routing.{}", hash("later model").as_str()),
                vec![],
                vec![rev.clone()],
            ),
            change(
                new.connection.clone(),
                "eval.routing".into(),
                vec![],
                vec![Revision::new(2).unwrap()],
            ),
            change(
                id("admitted-provider-route"),
                format!(
                    "eval.digest.eval.routing.{}",
                    hash("other runtime route").as_str()
                ),
                vec![],
                vec![rev.clone()],
            ),
            change(id("worker"), "eval.role".into(), vec![], vec![rev.clone()]),
        ] {
            assert!(!treatment.explains(&row));
        }
    }
}
