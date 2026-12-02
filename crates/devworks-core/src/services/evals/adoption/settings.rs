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

/// Resolve the exact effective prompt that a pending settings proposal would use. This
/// covers inheritance and clearing an override using the same plan as the actual write.
pub fn trial_role(
    snapshot: &dyn ReadSnapshot,
    ctx: &crate::context::InvocationContext,
    id: &Id,
    role: AgentRole,
    candidate: bool,
) -> Result<(ConfigScope, Change, String), StorageError> {
    let (scope, change, value) =
        trial_value(snapshot, ctx, id, role.instructions_key(), candidate)?;
    let text = value
        .as_str()
        .ok_or(StorageError::ViewUnavailable)?
        .to_owned();
    Ok((scope, change, text))
}

pub fn trial_value(
    snapshot: &dyn ReadSnapshot,
    ctx: &crate::context::InvocationContext,
    id: &Id,
    key: &str,
    candidate: bool,
) -> Result<(ConfigScope, Change, Value), StorageError> {
    if ctx.root_id().is_some()
        || ctx.principal_kind() != crate::context::PrincipalKind::Human
        || ctx.store_id() != &snapshot.stamp().store_id
        || ctx.restore_epoch().get() != snapshot.stamp().restore_epoch
        || snapshot.actors().actor_kind(ctx.principal())?
            != Some(crate::context::PrincipalKind::Human)
    {
        return Err(StorageError::ScopeDenied);
    }
    resolve_trial_value(snapshot.configuration(), ctx, id, key, candidate)
}

/// Identity of the precise pending proposal, independent of equivalent effective changes.
pub fn managed_proposal_binding(
    read: &dyn ConfigurationRead,
    id: &Id,
) -> Result<Option<Digest>, StorageError> {
    let Some(proposal) = read.proposal(id)?.filter(|p| {
        p.scope == ConfigScope::Workspace
            && p.namespace == "settings"
            && p.state == ProposalState::Pending
    }) else {
        return Ok(None);
    };
    let Some(content) = proposal.body["contentDigest"].as_str() else {
        return Ok(None);
    };
    if !crate::fingerprint::is_lower_hex(content, 64) {
        return Ok(None);
    }
    Ok(Some(Digest(digest(&json!([
        id,
        proposal.revision,
        content
    ])))))
}

/// Recheck a prepared settings subject inside the parent provider claim's transaction.
pub fn validate_managed_preparation(
    tx: &mut dyn WriteTransaction,
    person: &crate::context::InvocationContext,
    id: &Id,
    expected: &Digest,
) -> Result<(), StorageError> {
    if person.root_id().is_some()
        || person.store_id() != &tx.store().store_id
        || person.restore_epoch().get() != tx.store().restore_epoch
        || person.principal_kind() != crate::context::PrincipalKind::Human
        || tx.actors().actor_kind(person.principal())? != Some(crate::context::PrincipalKind::Human)
    {
        return Err(StorageError::ScopeDenied);
    }
    let (scope, change, _) = resolve_trial_value(
        tx.configuration(),
        person,
        id,
        crate::settings::catalog::MANAGED_AUTO_KEY,
        true,
    )?;
    if scope != ConfigScope::Workspace
        || preparation_in(&mut Reader::Write(tx), &scope, &change)? != expected.as_str()
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}

fn resolve_trial_value(
    read: &dyn ConfigurationRead,
    ctx: &crate::context::InvocationContext,
    id: &Id,
    key: &str,
    candidate: bool,
) -> Result<(ConfigScope, Change, Value), StorageError> {
    let p = read
        .proposal(id)?
        .filter(|p| {
            p.namespace == "settings"
                && p.state == ProposalState::Pending
                && crate::services::instructions::visible(ctx, &p.scope)
        })
        .ok_or(StorageError::ScopeDenied)?;
    let current = model::current_layer(read, &p.scope)?;
    if current.revision != p.base_revision {
        return Err(StorageError::ViewUnavailable);
    }
    let plan = model::plan(&current, &crate::services::settings::proposal_entries(&p)?);
    let change = changes(read, &current, &plan)?
        .into_iter()
        .find(|c| match &c.subject.kind {
            EvalSubjectKind::Role => AgentRole::parse(&c.subject.name.0)
                .is_some_and(|role| role.instructions_key() == key),
            EvalSubjectKind::Routing => c.subject.name.0 == key,
            _ => false,
        })
        .ok_or(StorageError::ViewUnavailable)?;
    let mut layers = model::current_chain(read, &p.scope)?;
    if candidate {
        layers[0].values = plan.values;
    }
    let value = model::effective_values(&layers)
        .remove(key)
        .ok_or(StorageError::ViewUnavailable)?;
    Ok((p.scope, change, value))
}

pub(crate) fn review_for(
    read: &mut Reader<'_>,
    p: &ProposalRecord,
    human: bool,
    viewer: &crate::context::InvocationContext,
    artifacts: Option<&crate::services::artifacts::ArtifactService>,
) -> Result<Option<Value>, StorageError> {
    let current = model::current_layer(read.config(), &p.scope)?;
    let entries = crate::services::settings::proposal_entries(p)?;
    let plan = model::plan(&current, &entries);
    plan_review(
        read,
        &current,
        &plan,
        human,
        Some(ManagedReview {
            viewer,
            proposal: &p.id,
            artifacts,
        }),
    )
}

pub(crate) fn plan_review(
    read: &mut Reader<'_>,
    current: &Layer,
    plan: &Plan,
    human: bool,
    reviewed: Option<ManagedReview<'_>>,
) -> Result<Option<Value>, StorageError> {
    let subjects = changes(read.config(), current, plan)?;
    let evidence = subjects
        .iter()
        .map(|change| super::evaluate_for(read, &current.scope, change, reviewed))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(review(evidence, !human))
}

/// Resolve the same active, openly applicable suite revisions used by settings approval
/// inside the transaction that is about to spend, dispatch or publish for a trial.
pub fn validate_managed_measurement(
    tx: &mut dyn WriteTransaction,
    expected: &Digest,
    check: &Id,
    key: &crate::services::evals::managed_profile::ProfileKey,
    fixture: &Digest,
    paired: Option<(&Digest, &super::super::trial::BuildEvidence)>,
) -> Result<(), StorageError> {
    if let Some((_, task)) = paired
        && !super::super::managed_profile::evidence::task_is_current(
            tx.artifacts(),
            &key.project,
            task,
        )?
    {
        return Err(StorageError::ViewUnavailable);
    }
    let subject = EvalSubjectRef {
        kind: EvalSubjectKind::Routing,
        name: BoundedText(crate::settings::catalog::MANAGED_AUTO_KEY.into()),
    };
    for (item, revision) in applicable(&mut Reader::Write(tx), &ConfigScope::Workspace, &subject)? {
        let Some(suite) = crate::services::evals::measurement::resolve(&item, &revision)? else {
            continue;
        };
        if suite.measurement.binding()? == *expected
            && suite.metrics.iter().any(|m| m.check_id == *check)
            && suite.case_projects.values().any(|c| {
                c.case_identity == key.case_identity
                    && c.snapshot.as_ref() == Some(&key.snapshot)
                    && c.fixture.as_ref() == Some(fixture)
                    && match paired {
                        Some((scorer, _)) => c.share_with_build_workers && c.permits(check, scorer),
                        None => c.project == key.project,
                    }
            })
        {
            return Ok(());
        }
    }
    Err(StorageError::ScopeDenied)
}
