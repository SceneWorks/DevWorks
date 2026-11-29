use super::*;
use crate::protocol::{records::EvalSubjectKind, support::BoundedText};
use crate::settings::{
    catalog::AgentRole,
    model::{self, Layer, Plan},
};

pub(crate) fn changes(
    read: &dyn ConfigurationRead,
    current: &Layer,
    planned: &Plan,
) -> Result<Vec<Change>, StorageError> {
    if !planned.changed.iter().any(|d| {
        d.key.starts_with("routing.")
            || (d.key.starts_with("roles.") && d.key.ends_with(".instructions"))
    }) {
        return Ok(Vec::new());
    }
    let mut layers = model::current_chain(read, &current.scope)?;
    let old = model::effective_values(&layers);
    let layer = layers.first_mut().expect("settings chain has a workspace");
    layer.values = planned.values.clone();
    layer.revision = current.revision + 1;
    let new = model::effective_values(&layers);
    let mut changes = Vec::new();
    for d in &planned.changed {
        let (kind, name, source_id) = if let Some(role) = d
            .key
            .strip_prefix("roles.")
            .and_then(|s| s.strip_suffix(".instructions"))
            .and_then(AgentRole::parse)
        {
            (
                EvalSubjectKind::Role,
                role.as_str(),
                crate::services::instructions::role_item_id(role, &current.scope),
            )
        } else if d.key.starts_with("routing.") {
            (
                EvalSubjectKind::Routing,
                d.key,
                Id::new(digest(&json!([current.scope.key(), d.key])))
                    .map_err(|e| StorageError::InvalidRecord(e.into()))?,
            )
        } else {
            continue;
        };
        let baseline = old.get(d.key);
        let candidate = new.get(d.key);
        if baseline == candidate {
            continue;
        }
        changes.push(Change {
            subject: EvalSubjectRef {
                kind,
                name: BoundedText(name.into()),
            },
            source_id,
            baseline: Some(revision(current.revision, &digest(&json!(baseline)))?),
            candidate: revision(current.revision + 1, &digest(&json!(candidate)))?,
        });
    }
    Ok(changes)
}

pub(crate) fn review_for(
    read: &mut Reader<'_>,
    p: &ProposalRecord,
    human: bool,
) -> Result<Option<Value>, StorageError> {
    let current = model::current_layer(read.config(), &p.scope)?;
    let entries = crate::settings::service::proposal_entries(p)?;
    let plan = model::plan(&current, &entries);
    plan_review(read, &current, &plan, human)
}

pub(crate) fn plan_review(
    read: &mut Reader<'_>,
    current: &Layer,
    plan: &Plan,
    human: bool,
) -> Result<Option<Value>, StorageError> {
    let subjects = changes(read.config(), current, plan)?;
    let evidence = subjects
        .iter()
        .map(|change| evaluate(read, &current.scope, change))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(review(evidence, !human))
}
