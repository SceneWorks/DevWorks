//! Post-adoption monitoring reads the owner journal and the exact production measurement.
//! A rollback recommendation is inert. Its owning command still requires human interaction.
pub mod optimization;
pub use optimization::latest_optimization;

use super::{
    comparison::*,
    invalid,
    measurement::{self, ResolvedSuite},
};
use crate::{
    fingerprint::canonical_digest,
    ports::storage::*,
    protocol::{
        Counter, EventId, Id,
        data::DataScope,
        records::{EvalSubjectKind, NotificationLink},
        support::BoundedText,
    },
    services::notifications::{self, NotificationDraft},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub struct Adoption {
    pub event: EventRecord,
    pub scope: ConfigScope,
    pub subject: SubjectComparison,
}

impl Adoption {
    pub fn from_event(event: EventRecord) -> Result<Option<Self>, StorageError> {
        if event.aggregate_kind != "eval_adoption" || event.kind != "EvalSubjectAdopted" {
            return Ok(None);
        }
        let value = &event.payload["subject"];
        if value["baseline"].is_null() {
            return Ok(None);
        }
        let subject: SubjectComparison = serde_json::from_value(value.clone())
            .map_err(|_| invalid("invalid adopted subject comparison"))?;
        let scope = event.payload["scope"]
            .as_str()
            .and_then(ConfigScope::from_key)
            .ok_or_else(|| invalid("invalid adoption scope"))?;
        if scope.project_id() != event.project_id.as_ref()
            || event.aggregate_id != subject.source_id.as_str()
        {
            return Err(invalid("adoption does not match its owner"));
        }
        Ok(Some(Self {
            event,
            scope,
            subject,
        }))
    }
}

pub fn applicable_suites(
    snapshot: &dyn ReadSnapshot,
    scope: &ConfigScope,
    subject: &crate::protocol::records::EvalSubjectRef,
) -> Result<Vec<ResolvedSuite>, StorageError> {
    Ok(suites_and_unbound_cases(snapshot, scope, subject)?.0)
}

pub fn suites_and_unbound_cases(
    snapshot: &dyn ReadSnapshot,
    scope: &ConfigScope,
    subject: &crate::protocol::records::EvalSubjectRef,
) -> Result<(Vec<ResolvedSuite>, usize), StorageError> {
    let mut suites = Vec::new();
    let mut unknown = 0;
    for (item, revision) in super::adoption::applicable_suites(snapshot, scope, subject)? {
        if let Some(suite) = measurement::resolve(&item, &revision)? {
            suites.push(suite);
        } else {
            unknown += revision
                .resources
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| r["path"].as_str().is_some_and(|p| p.starts_with("cases/")))
                .count();
        }
    }
    Ok((suites, unknown))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    tag = "state",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RollbackProposal {
    /// Present this exact request to the owner, who rechecks revision, scope, and approval.
    Review {
        operation: String,
        arguments: Value,
    },
    Conflict {
        reason: String,
    },
    NotRollbackCapable {
        reason: String,
    },
}
fn conflict(reason: &str) -> RollbackProposal {
    RollbackProposal::Conflict {
        reason: reason.into(),
    }
}
fn unavailable(reason: &str) -> RollbackProposal {
    RollbackProposal::NotRollbackCapable {
        reason: reason.into(),
    }
}
fn review(operation: &str, arguments: Value) -> RollbackProposal {
    RollbackProposal::Review {
        operation: operation.into(),
        arguments,
    }
}

/// Additional native command preconditions. The gateway performs the normal operation
/// admission and verifies this evidence in the same writer transaction as the owning service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalWriteFence {
    Rollback {
        notification: EventId,
        reviewed: Value,
    },
    Draft {
        project: crate::protocol::ProjectId,
        assessments: Vec<(String, Id)>,
        drafter: Option<(crate::protocol::ActorId, i64)>,
        subjects: Vec<(Value, Value)>,
    },
}

fn suite_versions(rows: Vec<(StoredInstructionItem, StoredInstructionRevision)>) -> Value {
    json!(
        rows.into_iter()
            .map(|(item, rev)| (item.id, rev.revision, rev.content_digest))
            .collect::<Vec<_>>()
    )
}
impl EvalWriteFence {
    pub fn draft(
        read: &dyn ReadSnapshot,
        project: &crate::protocol::ProjectId,
        reviews: &[super::failure_review::ReviewedFailure],
        subjects: &[crate::protocol::records::EvalSubjectRef],
        drafter: Option<(crate::protocol::ActorId, i64)>,
    ) -> Result<Self, StorageError> {
        let scope = ConfigScope::Project(project.clone());
        let mut bindings = Vec::new();
        for subject in subjects {
            bindings.push((
                json!(subject),
                suite_versions(super::adoption::applicable_suites(read, &scope, subject)?),
            ));
        }
        Ok(Self::Draft {
            project: project.clone(),
            drafter,
            assessments: reviews
                .iter()
                .map(|r| (r.fingerprint.as_str().to_owned(), r.id.clone()))
                .collect(),
            subjects: bindings,
        })
    }
    pub(crate) fn holds(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &crate::context::InvocationContext,
        operation: &str,
    ) -> Result<bool, StorageError> {
        let human =
            ctx.principal_kind() == crate::context::PrincipalKind::Human && ctx.root_id().is_none();
        match self {
            Self::Rollback {
                notification: id,
                reviewed,
            } => {
                if !human {
                    return Ok(false);
                }
                let Some(event) = tx.history().event(id)? else {
                    return Ok(false);
                };
                if event.aggregate_kind != "eval_regression"
                    || event.kind != "EvalRegressionObserved"
                    || ctx
                        .project_id()
                        .is_some_and(|scope| event.project_id.as_ref() != Some(scope))
                {
                    return Ok(false);
                }
                Ok(reviewed["operation"] == operation
                    && json!(reviewed_rollback(tx, &event.payload)?) == *reviewed)
            }
            Self::Draft {
                project,
                assessments,
                subjects,
                drafter,
            } => {
                match drafter {
                    None if human => {}
                    Some((actor, revision))
                        if ctx.principal_kind() == crate::context::PrincipalKind::Agent
                            && ctx.principal() == actor
                            && ctx.project_id() == Some(project)
                            && tx.authority().principal(actor)?.is_some_and(|binding| {
                                binding.active
                                    && binding.revision == *revision
                                    && binding.project_id.as_ref().is_none_or(|p| p == project)
                            }) => {}
                    _ => return Ok(false),
                }
                if operation != "knowledge.record" || ctx.project_id().is_some_and(|p| p != project)
                {
                    return Ok(false);
                }
                let scope = ConfigScope::Project(project.clone());
                for (key, id) in assessments {
                    if !tx
                        .configuration()
                        .current(&scope, &format!("eval.failure.assessment.{key}"))?
                        .is_some_and(|r| r.body["review"] == json!(id))
                    {
                        return Ok(false);
                    }
                }
                for (subject, expected) in subjects {
                    let subject = serde_json::from_value(subject.clone())
                        .map_err(|_| invalid("reviewed suite subject"))?;
                    if suite_versions(super::adoption::applicable(
                        &mut super::adoption::Reader::Write(tx),
                        &scope,
                        &subject,
                    )?) != *expected
                    {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    }
}

/// Re-present the inverse from the current owner. The original recommendation remains in history.
pub fn reviewed_rollback(
    tx: &mut dyn WriteTransaction,
    payload: &Value,
) -> Result<RollbackProposal, StorageError> {
    let adoption = serde_json::from_value(payload["adoption"].clone())
        .map_err(|_| invalid("regression adoption"))?;
    let Some(journal) = tx.history().event(&adoption)? else {
        return Ok(unavailable("Adoption record is unavailable"));
    };
    let change =
        Adoption::from_event(journal)?.ok_or_else(|| invalid("invalid monitored adoption"))?;
    if tx
        .evals()
        .current_eval_adoption(&change.subject.source_id, &change.scope)?
        .is_none_or(|current| current.id != change.event.id)
    {
        return Ok(conflict("A later change superseded the adopted subject"));
    }
    rollback_proposal(tx, &change)
}

pub fn rollback_proposal(
    tx: &mut dyn WriteTransaction,
    a: &Adoption,
) -> Result<RollbackProposal, StorageError> {
    if a.event.payload["provenance"] == "optimization" {
        return Ok(unavailable(
            "Review the current scoped revision in Optimization Decisions",
        ));
    }
    let subject = &a.subject;
    let id = &subject.source_id;
    let candidate = subject.candidate.revision.get();
    let mut baseline = subject.baseline.revision.get();
    let scope = DataScope::from(&a.scope);
    Ok(match subject.subject.kind {
        EvalSubjectKind::Skill | EvalSubjectKind::Role => {
            if matches!(subject.subject.kind, EvalSubjectKind::Role)
                && a.event.payload["evidence"]["owner"] == "settings"
                && let Some(role) =
                    crate::settings::catalog::AgentRole::parse(&subject.subject.name.0)
                && crate::services::instructions::role_item_id(role, &a.scope) == *id
            {
                return settings_proposal(tx, a, role.instructions_key());
            }
            let Some(item) = tx.instructions().instruction_item(id)? else {
                return Ok(conflict("Instruction is no longer present in this scope"));
            };
            if item.kind == InstructionKind::Skill
                && matches!(
                    a.event.payload["provenance"].as_str(),
                    Some("InstructionEnabled" | "InstructionDisabled")
                )
            {
                return skill_enablement(tx, a, &item);
            }
            let matches = match item.kind {
                InstructionKind::Skill => matches!(subject.subject.kind, EvalSubjectKind::Skill),
                InstructionKind::Role => matches!(subject.subject.kind, EvalSubjectKind::Role),
                _ => false,
            };
            let adoption_evidence = &a.event.payload["evidence"];
            let latest = adoption_evidence["latestInstructionRevision"]
                .as_i64()
                .unwrap_or(candidate);
            if !matches
                || item.scope != a.scope
                || !item.present
                || !item.enabled
                || item.confined_project.is_some()
                || item.active_revision != Some(candidate)
                || item.latest_revision != latest
            {
                return Ok(conflict("The instruction has changed since adoption"));
            }
            let exact_row =
                |tx: &mut dyn WriteTransaction, n, digest: &str| -> Result<bool, StorageError> {
                    Ok(tx
                        .instructions()
                        .instruction_revision(id, n)?
                        .is_some_and(|row| {
                            row.content_digest == digest
                                && row.state == InstructionRevisionState::Approved
                                && row.confined_project.is_none()
                        }))
                };
            if !exact_row(tx, candidate, subject.candidate.content.as_str())? {
                return Ok(conflict(
                    "The active instruction content differs from the adopted revision",
                ));
            }
            if item.kind == InstructionKind::Skill
                && (subject.baseline == super::adoption::absent_skill_revision(&item)?
                    || adoption_evidence["previousInstruction"]
                        .as_str()
                        .is_some_and(|prior| prior != id.as_str()))
            {
                let rows = crate::services::instructions::skill_items_considering(
                    tx.instructions(),
                    item.scope.project_id(),
                    Some((&item.id, false)),
                    None,
                )?;
                let name = crate::services::instructions::skill_name_key(&item.name);
                let mut selected = None;
                for (entry, standing) in rows.into_iter().filter(|(entry, _)| {
                    crate::services::instructions::skill_name_key(&entry.name) == name
                }) {
                    use crate::services::instructions::Standing;
                    if standing == Standing::Conflict {
                        return Ok(conflict(
                            "The previous skill now has conflicting definitions",
                        ));
                    }
                    if standing == Standing::Effective {
                        selected = Some(entry);
                    }
                }
                let matches = match selected {
                    None => subject.baseline == super::adoption::absent_skill_revision(&item)?,
                    Some(prior) => {
                        adoption_evidence["previousInstruction"] == json!(prior.id)
                            && prior.active_revision == Some(baseline)
                            && tx
                                .instructions()
                                .instruction_revision(&prior.id, baseline)?
                                .is_some_and(|r| {
                                    r.content_digest == subject.baseline.content.as_str()
                                })
                    }
                };
                if !matches {
                    return Ok(conflict(
                        "The prior effective skill is no longer available in this scope",
                    ));
                }
                return Ok(review(
                    "skills.set_enabled",
                    json!({"instructionId":id,"enabled":false,"expectedRevision":latest.to_string()}),
                ));
            }
            if item.kind == InstructionKind::Role {
                if let Some(prior_layer) = adoption_evidence["previousSettingsRevision"].as_i64()
                    && adoption_evidence["previousInstruction"].as_str() != Some(id.as_str())
                {
                    return role_assignment_proposal(tx, a, &item, prior_layer);
                }
                baseline = adoption_evidence["previousInstructionRevision"]
                    .as_i64()
                    .unwrap_or(baseline);
            }
            if !exact_row(tx, baseline, subject.baseline.content.as_str())? {
                return Ok(unavailable(
                    "The instruction owner cannot restore this prior effective revision from its retained rows",
                ));
            }
            review(
                if item.kind == InstructionKind::Role {
                    "roles.rollback"
                } else {
                    "skills.rollback"
                },
                json!({"instructionId":id,"expectedRevision":latest.to_string(),"targetRevision":baseline.to_string()}),
            )
        }
        EvalSubjectKind::Routing
            if subject.subject.name.0 == id.as_str() && a.scope == ConfigScope::Workspace =>
        {
            super::router_rollback::propose(
                tx,
                subject,
                a.event.payload["provenance"].as_str().unwrap_or_default(),
            )?
        }
        EvalSubjectKind::Routing => {
            use crate::settings::catalog::{Category, descriptor};
            let key = subject.subject.name.0.as_str();
            if !descriptor(key).is_some_and(|d| d.category == Category::Routing)
                || canonical_digest(&json!([a.scope.key(), key]))
                    .ok()
                    .as_deref()
                    != Some(id.as_str())
            {
                return Ok(conflict("This setting does not match the routing owner"));
            }
            settings_proposal(tx, a, key)?
        }
        EvalSubjectKind::Convention => {
            let scopes = [KnowledgeScope::from(&scope)];
            let Some(current) = tx.conventions().convention(id, None, &scopes)? else {
                return Ok(conflict("Convention is no longer visible"));
            };
            if current.revision != candidate {
                return Ok(conflict("Convention changed after adoption"));
            }
            let Some(old) = tx.conventions().convention(id, Some(baseline), &scopes)? else {
                return Ok(unavailable("Previous convention revision is unavailable"));
            };
            convention_proposal(tx, &scope, subject, &old, &current)?
        }
        EvalSubjectKind::LessonRule => lesson_proposal(tx, &scope, subject)?,
        EvalSubjectKind::Build
            if a.scope == ConfigScope::Workspace
                && id.as_str() == "devworks-app"
                && subject.subject.name.0 == "DevWorks" =>
        {
            crate::services::update::propose_eval_rollback(tx, a)?
        }
        EvalSubjectKind::Build => {
            unavailable("Only the workspace installer owns application rollback")
        }
        EvalSubjectKind::PackageContribution => unavailable(
            "The package owner has not supplied a guarded rollback for this contribution",
        ),
    })
}

fn skill_enablement(
    tx: &mut dyn WriteTransaction,
    a: &Adoption,
    item: &StoredInstructionItem,
) -> Result<RollbackProposal, StorageError> {
    use crate::services::instructions::{Standing, skill_items_considering};
    let observed = &a.event.payload["evidence"];
    if item.scope != a.scope
        || item.name != a.subject.subject.name.0
        || !item.present
        || item.confined_project.is_some()
        || item.enabled != (a.event.payload["provenance"] == "InstructionEnabled")
    {
        return Ok(conflict("Skill enablement or its ownership changed"));
    }
    let folded = crate::services::instructions::skill_name_key(&item.name);
    for (enabled, expected, version) in [
        (
            item.enabled,
            &observed["activeInstruction"],
            &a.subject.candidate,
        ),
        (
            !item.enabled,
            &observed["previousInstruction"],
            &a.subject.baseline,
        ),
    ] {
        let rows = skill_items_considering(
            tx.instructions(),
            item.scope.project_id(),
            Some((&item.id, enabled)),
            None,
        )?;
        let named = rows.iter().filter(|(other, _)| {
            crate::services::instructions::skill_name_key(&other.name) == folded
        });
        if named
            .clone()
            .any(|(_, status)| *status == Standing::Conflict)
        {
            return Ok(conflict(
                "The scoped skill name now has conflicting definitions",
            ));
        }
        let selected = named
            .filter(|(_, status)| *status == Standing::Effective)
            .map(|(row, _)| row)
            .next();
        if let Some(row) = selected {
            if json!(row.id) != *expected
                || row.active_revision != Some(version.revision.get())
                || !tx
                    .instructions()
                    .instruction_revision(&row.id, version.revision.get())?
                    .is_some_and(|r| r.content_digest == version.content.as_str())
            {
                return Ok(conflict(
                    "Changing enablement would select a different instruction revision",
                ));
            }
        } else {
            let mut disabled = item.clone();
            if item.enabled {
                disabled.version -= 1;
            }
            if !expected.is_null()
                || enabled
                || super::adoption::disabled_skill_revision(&disabled)? != *version
            {
                return Ok(conflict(
                    "The disabled instruction differs from its reviewed state",
                ));
            }
        }
    }
    Ok(review(
        "skills.set_enabled",
        json!({"instructionId":item.id,"enabled":!item.enabled,"expectedRevision":item.latest_revision.to_string()}),
    ))
}

/// A first role override has no previous project instruction row. Restore its exact
/// settings assignment so future workspace edits still reach the project through inheritance.
fn role_assignment_proposal(
    tx: &mut dyn WriteTransaction,
    a: &Adoption,
    item: &StoredInstructionItem,
    prior_layer: i64,
) -> Result<RollbackProposal, StorageError> {
    use crate::settings::{
        catalog::{AgentRole, descriptor},
        model,
    };
    let Some(role) = AgentRole::parse(&item.name) else {
        return Ok(conflict("The role is no longer registered"));
    };
    let key = role.instructions_key();
    let d = descriptor(key).ok_or_else(|| invalid("role setting unavailable"))?;
    let evidence = &a.event.payload["evidence"];
    let mut chain = model::current_chain(tx.configuration(), &a.scope)?;
    let current = chain[0].clone();
    let Some(prior) = model::layer_at(tx.configuration(), &a.scope, prior_layer)? else {
        return Ok(unavailable("The prior role assignment was not retained"));
    };
    let candidate = tx
        .instructions()
        .instruction_revision(&item.id, a.subject.candidate.revision.get())?
        .ok_or_else(|| invalid("missing adopted role revision"))?;
    let active = model::chain(d, &chain)
        .ok()
        .and_then(|rows| rows.into_iter().next());
    if !active.is_some_and(|value| {
        ConfigScope::from(&value.source_scope) == a.scope
            && value.value.value.0.as_str().is_some_and(|v| {
                json!(crate::fingerprint::sha256_hex(v.as_bytes())) == candidate.content["sha256"]
            })
    }) {
        return Ok(conflict(
            "The role's active settings assignment has changed",
        ));
    }
    chain[0] = prior.clone();
    let Some(restored) = model::chain(d, &chain)
        .ok()
        .and_then(|rows| rows.into_iter().next())
    else {
        return Ok(conflict("The prior effective role setting is unavailable"));
    };
    let supplier = ConfigScope::from(&restored.source_scope);
    let Some(text) = restored.value.value.0.as_str() else {
        return Ok(conflict(
            "The prior role setting has an incompatible schema",
        ));
    };
    let sha = crate::fingerprint::sha256_hex(text.as_bytes());
    if evidence["previousInstructionScope"] != json!(supplier.key()) {
        return Ok(conflict(
            "The source of the prior effective role has changed",
        ));
    }
    let prior_content = if let Some(source) = evidence["previousInstruction"].as_str() {
        let source_id = crate::services::instructions::role_item_id(role, &supplier);
        if source != source_id.as_str() {
            return Ok(conflict("The prior role source has changed"));
        }
        let Some(revision) = tx
            .instructions()
            .instruction_item(&source_id)?
            .and_then(|current| current.active_revision)
        else {
            return Ok(conflict("The inherited role instruction is unavailable"));
        };
        let Some(row) = tx
            .instructions()
            .instruction_revision(&source_id, revision)?
            .filter(|row| {
                row.state == InstructionRevisionState::Approved
                    && row.content["sha256"] == sha
                    && Some(row.revision) == evidence["previousInstructionRevision"].as_i64()
            })
        else {
            return Ok(conflict("The inherited role instruction has changed"));
        };
        row.content_digest
    } else {
        crate::services::instructions::scan::revision_digest(&sha, &[])
    };
    if prior_content != a.subject.baseline.content.as_str() {
        return Ok(conflict(
            "The settings assignment would now resolve to different role content",
        ));
    }
    settings_assignment(&a.scope, key, &current, &prior)
}

/// Restore only the single reviewed key, preserving both inheritance and unrelated edits in the layer.
fn settings_proposal(
    tx: &mut dyn WriteTransaction,
    a: &Adoption,
    key: &str,
) -> Result<RollbackProposal, StorageError> {
    use crate::settings::{catalog::descriptor, model};
    let Some(descriptor) = descriptor(key) else {
        return Ok(unavailable("Setting is no longer registered"));
    };
    let layers = model::current_chain(tx.configuration(), &a.scope)?;
    let Some(accepted) = model::layer_at(
        tx.configuration(),
        &a.scope,
        a.subject.candidate.revision.get(),
    )?
    else {
        return Ok(unavailable("Adopted settings revision is unavailable"));
    };
    if layers[0].values.get(key) != accepted.values.get(key) {
        return Ok(conflict("The adopted assignment has changed"));
    }
    let Some(prior) = model::layer_at(
        tx.configuration(),
        &a.scope,
        a.subject.baseline.revision.get(),
    )?
    else {
        return Ok(unavailable("Previous settings revision is unavailable"));
    };
    let mut chain = layers.clone();
    for (layer, version) in [
        (&accepted, &a.subject.candidate),
        (&prior, &a.subject.baseline),
    ] {
        chain[0] = layer.clone();
        let row = model::chain(descriptor, &chain)
            .ok()
            .and_then(|r| r.into_iter().next());
        if row
            .and_then(|r| canonical_digest(&r.value.value.0).ok())
            .as_deref()
            != Some(version.content.as_str())
        {
            return Ok(conflict(
                "The effective assignment or its inherited source has changed",
            ));
        }
    }
    settings_assignment(&a.scope, key, &layers[0], &prior)
}

fn settings_assignment(
    scope: &ConfigScope,
    key: &str,
    current: &crate::settings::model::Layer,
    prior: &crate::settings::model::Layer,
) -> Result<RollbackProposal, StorageError> {
    let Some(entry) = crate::settings::model::restore_assignments(current, prior)
        .into_iter()
        .find(|e| e.key.0 == key)
    else {
        return Ok(conflict("No reviewed assignment remains to restore"));
    };
    let mut args = json!({"scope":DataScope::from(scope),"expectedRevision":current.revision.to_string(),"entries":[entry]});
    if let Some(repo) = scope.repository_id() {
        args["repositoryId"] = json!(repo);
    }
    Ok(review("settings.save_revision", args))
}

fn convention_proposal(
    tx: &mut dyn WriteTransaction,
    scope: &DataScope,
    subject: &SubjectComparison,
    old: &StoredConvention,
    current: &StoredConvention,
) -> Result<RollbackProposal, StorageError> {
    use super::adoption::knowledge::convention_revision;
    if convention_revision(tx.conventions(), old)? != subject.baseline
        || convention_revision(tx.conventions(), current)? != subject.candidate
        || old.scope != current.scope
    {
        return Ok(conflict(
            "Convention revisions do not match the complete source and attachments reviewed",
        ));
    }
    if current.lifecycle == "Deleted" || old.lifecycle == "Deleted" || old.content_ref.is_none() {
        return Ok(unavailable("The selected convention content was deleted"));
    }
    let entries = |tx: &mut dyn WriteTransaction,
                   revision|
     -> Result<
        std::collections::BTreeMap<String, StoredConventionResource>,
        StorageError,
    > {
        let query = ConventionResourceQuery {
            scopes: vec![old.scope.clone()],
            convention_id: Some(old.id.clone()),
            convention_revision: Some(revision),
            lifecycles: vec![],
        };
        let mut after = None;
        let mut all = std::collections::BTreeMap::new();
        loop {
            let rows = tx
                .conventions()
                .convention_resources(&query, after.as_ref(), MAX_PAGE)?;
            after = rows.last().map(|r| r.id.clone());
            let done = rows.len() < MAX_PAGE as usize;
            all.extend(rows.into_iter().map(|r| (r.id.as_str().to_owned(), r)));
            if done {
                return Ok(all);
            }
        }
    };
    let before = entries(tx, old.revision)?;
    let now = entries(tx, current.revision)?;
    let mut resources = Vec::new();
    for (id, r) in &now {
        if let Some(b) = before.get(id) {
            if (b.lifecycle.as_str(), &b.name, &b.media_type, &b.content_ref)
                == (r.lifecycle.as_str(), &r.name, &r.media_type, &r.content_ref)
            {
                continue;
            }
            if r.lifecycle == "Deleted" || b.lifecycle == "Deleted" {
                return Ok(unavailable(
                    "Deleted attachment bytes cannot be restored by the convention owner",
                ));
            }
            resources.push(json!({"kind":"Update","resourceId":id,"expectedRevision":r.revision.to_string(),"name":b.name,"mediaType":b.media_type,"content":b.content_ref,"lifecycle":b.lifecycle}));
        } else if r.lifecycle == "Active" {
            resources.push(json!({"kind":"Update","resourceId":id,"expectedRevision":r.revision.to_string(),"lifecycle":"Retired"}));
        }
    }
    if before
        .iter()
        .any(|(id, r)| r.lifecycle == "Active" && !now.contains_key(id))
    {
        return Ok(unavailable(
            "An attachment from the prior revision is unavailable",
        ));
    }
    let mut args = json!({"scope":scope,"conventionId":old.id,"expectedRevision":current.revision.to_string()});
    if old.applicability != current.applicability || old.lifecycle != current.lifecycle {
        if old.slug != current.slug
            || old.title != current.title
            || old.parent_id != current.parent_id
            || old.sort_order != current.sort_order
            || old.raw_content_ref != current.raw_content_ref
            || old.content_ref != current.content_ref
            || !resources.is_empty()
        {
            return Ok(conflict(
                "These changes require multiple convention operations and cannot be restored atomically",
            ));
        }
        args["applicability"] = json!(old.applicability);
        args["lifecycle"] = json!(old.lifecycle);
        return Ok(review("conventions.applicability", args));
    }
    args["content"] = json!(old.content_ref);
    args["title"] = json!(old.title);
    args["slug"] = json!(old.slug);
    args["sortOrder"] = json!(old.sort_order.to_string());
    if old.parent_id != current.parent_id {
        args["parent"] = old.parent_id.as_ref().map_or_else(
            || json!({"kind":"Root"}),
            |p| json!({"kind":"Child","parentId":p}),
        );
    }
    if old.raw_content_ref != current.raw_content_ref {
        args["rawContent"] = old.raw_content_ref.as_ref().map_or_else(
            || json!({"kind":"Remove"}),
            |r| json!({"kind":"Set","content":r}),
        );
    }
    if !resources.is_empty() {
        args["resources"] = json!(resources);
    }
    Ok(review("conventions.edit", args))
}

fn lesson_proposal(
    tx: &mut dyn WriteTransaction,
    scope: &DataScope,
    subject: &SubjectComparison,
) -> Result<RollbackProposal, StorageError> {
    let id = &subject.source_id;
    let Some(claim) = tx.knowledge().knowledge_claim(id)? else {
        return Ok(conflict("Lesson is no longer available"));
    };
    if claim.revision != subject.candidate.revision.get()
        || claim.scope != KnowledgeScope::from(scope)
    {
        return Ok(conflict("Lesson was edited after adoption"));
    }
    let Some(old) = tx
        .knowledge()
        .knowledge_history_at(id, subject.baseline.revision.get())?
    else {
        return Ok(unavailable("Previous Knowledge revision was not retained"));
    };
    let Some(now) = tx
        .knowledge()
        .knowledge_history_at(id, subject.candidate.revision.get())?
    else {
        return Ok(unavailable("Adopted Knowledge revision was not retained"));
    };
    if super::adoption::knowledge::rule_content(&old.snapshot) != subject.baseline.content.as_str()
        || super::adoption::knowledge::rule_content(&now.snapshot)
            != subject.candidate.content.as_str()
    {
        return Ok(conflict(
            "Stored rule content no longer matches the adoption",
        ));
    }
    if let Some(input) = crate::services::dreaming::review_claim_reversion(
        tx.dreaming()?,
        &claim.scope,
        &now,
        subject.baseline.revision.get(),
    )? {
        return Ok(review("dreaming.revert", json!(input)));
    }
    if old.snapshot["lifecycle"] == now.snapshot["lifecycle"]
        && claim.lifecycle == "Active"
        && old.snapshot["lesson"]["ruleState"] != now.snapshot["lesson"]["ruleState"]
    {
        let mut restored = now.snapshot.clone();
        restored["lesson"]["ruleState"] = old.snapshot["lesson"]["ruleState"].clone();
        if super::adoption::knowledge::rule_content(&restored) == subject.baseline.content.as_str()
        {
            let state = old.snapshot["lesson"]["ruleState"].as_str();
            let action = match state {
                Some("Effective") => Some("Effective"),
                Some("Rejected") => Some("Reject"),
                Some("Proposed") if now.snapshot["lesson"]["ruleState"] == "Candidate" => {
                    Some("Propose")
                }
                _ => None,
            };
            if let Some(action) = action {
                return Ok(review(
                    "knowledge.promote",
                    json!({"claimId":id,"expectedRevision":claim.revision.to_string(),"destination":scope,"action":action,"reason":"Restore the reviewed lesson rule revision after a measured regression"}),
                ));
            }
        }
    }
    if old.snapshot["lifecycle"] != now.snapshot["lifecycle"]
        || old.snapshot["lesson"]["ruleState"] != now.snapshot["lesson"]["ruleState"]
    {
        return Ok(unavailable(
            "This rule changed lifecycle. Its original Knowledge or Dreaming journal must authorize an exact reversal",
        ));
    }
    let mut draft = json!({});
    for key in [
        "kind",
        "subjectId",
        "predicate",
        "objectId",
        "value",
        "confidence",
        "evidenceIds",
        "tags",
        "valueJson",
        "normalizedText",
        "effectiveAtMs",
        "source",
        "entryKind",
        "sourceRevision",
    ] {
        if let Some(val) = old.snapshot.get(key) {
            draft[key] = val.clone();
        }
    }
    let mut lesson = json!({});
    for key in ["source", "sourceRef", "quotedWords", "applicability"] {
        if let Some(val) = old.snapshot["lesson"].get(key) {
            lesson[key] = val.clone();
        }
    }
    draft["lesson"] = lesson;
    Ok(review(
        "knowledge.revise",
        json!({"scope":scope,"claimId":id,"expectedRevision":claim.revision.to_string(),"replacement":draft}),
    ))
}

pub struct MonitorCohorts {
    pub definition: ComparisonDefinition,
    pub cohorts: ComparisonCohorts,
    pub ungraded: Vec<Id>,
}

/// Decisions about cohort membership use the recorded attributions before reading scores.
/// A missing or truncated boundary cannot establish ineligibility and stays in coverage.
fn could_exercise(
    read: &dyn ReadSnapshot,
    a: &Adoption,
    session: &StoredSession,
    report_id: Option<&Id>,
    prior: bool,
    suite: &ResolvedSuite,
) -> Result<bool, StorageError> {
    use crate::protocol::records::EvalRevisionContext;
    let role = matches!(a.subject.subject.kind, EvalSubjectKind::Role);
    if role {
        let filter = UsageAttemptFilter {
            session_id: Some(session.id.clone()),
            ..Default::default()
        };
        let mut after = None;
        let mut any = false;
        let mut known_other = true;
        loop {
            let rows = read
                .usage()
                .inference_attempts(&filter, after.as_ref(), MAX_PAGE)?;
            for attempt in &rows {
                any = true;
                known_other &= super::skill_delivery::provider_role(&attempt.role)
                    .is_some_and(|r| r.as_str() != a.subject.subject.name.0);
            }
            if rows.len() < MAX_PAGE as usize {
                break;
            }
            after = rows.last().map(|r| r.attempt_id.clone());
        }
        if any && known_other {
            return Ok(false);
        }
    }
    let relevant = |context: &EvalRevisionContext| -> Result<bool, StorageError> {
        let EvalRevisionContext::Exact { sources, .. } = context else {
            return Ok(true);
        };
        if sources.0.iter().any(|s| {
            a.subject.is_recorded_kind(&s.kind.0)
                && (s.source_id == a.subject.source_id
                    || (prior
                        && a.event.payload["evidence"]["previousInstruction"].as_str()
                            == Some(s.source_id.as_str())))
        }) {
            return Ok(true);
        }
        if prior
            && matches!(a.subject.subject.kind, EvalSubjectKind::Skill)
            && a.event.payload["evidence"]
                .get("previousInstruction")
                .is_some_and(|v| v.is_null())
            && let Some(item) = read.instructions().instruction_item(&a.subject.source_id)?
            && super::adoption::absent_skill_revision(&item)? == a.subject.baseline
        {
            return Ok(true);
        }
        Ok(false)
    };
    if let Some(report_id) = report_id
        && let Some(row) = read.evals().eval_run(report_id)?
    {
        if row.session_id != session.id {
            return Err(invalid("cohort report session mismatch"));
        }
        let report = super::stored_report(row.report)?;
        let mut any = false;
        for instance in report.runs.0.iter().flat_map(|r| &r.instances.0) {
            if instance.source.is_none() || relevant(&instance.revision)? {
                return Ok(true);
            }
            any = true;
        }
        return Ok(!any);
    }
    // Before a report exists, use the same recorded steps and manifest as its grader.
    // Missing steps and record-based predicates still need grading to determine exposure.
    if suite.snapshot.checks.0.iter().any(|check| {
        matches!(
            check.predicate,
            crate::protocol::records::EvalPredicate::RecordFieldEquals { .. }
        )
    }) {
        return Ok(true);
    }
    let mut seen = vec![false; suite.snapshot.checks.0.len()];
    let mut sequence = 0;
    loop {
        let entries = read.sessions().entries(&session.id, sequence, MAX_PAGE)?;
        for entry in &entries {
            sequence = entry.sequence;
            let mut matched = false;
            for (index, check) in suite.snapshot.checks.0.iter().enumerate() {
                if super::matched(check, entry) {
                    seen[index] = true;
                    matched = true;
                }
            }
            if matched
                && relevant(&super::attribution::revision_context(
                    read.sessions(),
                    session,
                    entry,
                )?)?
            {
                return Ok(true);
            }
        }
        if entries.len() < MAX_PAGE as usize {
            break;
        }
    }
    Ok(seen.contains(&false))
}

fn eligible_sessions(
    snapshot: &dyn ReadSnapshot,
    a: &Adoption,
    suite: &ResolvedSuite,
    binding: &str,
    from: i64,
    until: i64,
    prior: bool,
) -> Result<Vec<EvalMonitorSession>, StorageError> {
    let mut result = Vec::new();
    let mut after = None;
    loop {
        let page = snapshot.evals().eval_monitor_sessions(
            a.scope.project_id(),
            from,
            until,
            binding,
            after.as_ref(),
            64,
        )?;
        let more = page.len() == 64;
        after = page.last().map(|r| r.session.clone());
        for row in page {
            let session = snapshot
                .sessions()
                .session(&row.session)?
                .ok_or_else(|| invalid("unknown production session"))?;
            if !super::automatic::automatically_eligible(snapshot.runs(), &session)? {
                continue;
            }
            if let Some(repo) = a.scope.repository_id()
                && !snapshot
                    .sessions()
                    .session_repository_scope(&row.session)?
                    .contains(repo)
            {
                continue;
            }
            if could_exercise(snapshot, a, &session, row.report.as_ref(), prior, suite)? {
                result.push(row);
                // Only a complete, applicable population can enter the comparison.
                if result.len() > 1000 {
                    return Ok(result);
                }
            }
        }
        if !more {
            break;
        }
    }
    Ok(result)
}

/// Equal before/after windows use actual session start times. DW-75 further checks the
/// effective revision at each graded step, handling sessions that cross a safe-step boundary.
pub fn cohorts(
    snapshot: &dyn ReadSnapshot,
    a: &Adoption,
    suite: &ResolvedSuite,
) -> Result<Option<MonitorCohorts>, StorageError> {
    let adopted = a.event.created_at_ms;
    let end = snapshot.stamp().now_ms;
    let mut duration = (end.saturating_sub(adopted))
        .min(adopted)
        .min(7 * 24 * 60 * 60 * 1000);
    if duration <= 0 {
        return Ok(None);
    }
    let binding = suite.measurement.binding()?;
    if snapshot
        .evals()
        .current_eval_adoption(&a.subject.source_id, &a.scope)?
        .is_none_or(|current| current.id != a.event.id)
    {
        return Ok(None);
    }
    let (before, after) = loop {
        let before = eligible_sessions(
            snapshot,
            a,
            suite,
            binding.as_str(),
            adopted - duration,
            adopted,
            true,
        )?;
        let after = eligible_sessions(
            snapshot,
            a,
            suite,
            binding.as_str(),
            end - duration,
            end,
            false,
        )?;
        if before.len() <= 1000 && after.len() <= 1000 {
            break (before, after);
        }
        duration /= 2;
        if duration == 0 {
            return Ok(None);
        }
    };
    let mut ungraded = Vec::new();
    let mut load =
        |from, until, rows: Vec<EvalMonitorSession>| -> Result<ProductionCohort, StorageError> {
            let mut runs = Vec::new();
            for row in rows {
                if row.report.is_none() {
                    ungraded.push(row.session.clone())
                }
                runs.push(ProductionRun {
                    source: WorkSource::Session {
                        session_id: row.session,
                    },
                    stratum: CohortStratum {
                        task_kind: BoundedText(row.task_kind),
                        task_size: BoundedText(format!("{} transcript steps", row.steps)),
                        model: BoundedText(row.model),
                        routing: BoundedText(row.routing),
                    },
                    report: row.report.map(|report_id| RecordedGrade { report_id }),
                    prior_report: None,
                });
            }
            Ok(ProductionCohort {
                from_ms: Counter::new(from).map_err(invalid)?,
                until_ms: Counter::new(until).map_err(invalid)?,
                runs,
            })
        };
    let baseline = load(adopted - duration, adopted, before)?;
    let candidate = load(end - duration, end, after)?;
    let overlap = if !matches!(a.subject.subject.kind, EvalSubjectKind::Routing)
        && !baseline.runs.is_empty()
        && !candidate.runs.is_empty()
    {
        let models = |runs: &[ProductionRun]| {
            runs.iter()
                .map(|r| (r.stratum.model.0.clone(), r.stratum.routing.0.clone()))
                .collect::<std::collections::BTreeSet<_>>()
        };
        (models(&baseline.runs) != models(&candidate.runs))
            .then(|| BoundedText("Production worker model or route changed".into()))
            .into_iter()
            .collect()
    } else {
        vec![]
    };
    Ok(Some(MonitorCohorts {
        definition: ComparisonDefinition {
            subject: a.subject.clone(),
            measurement: suite.measurement.clone(),
            target_metric: suite.target_metric.clone(),
            metrics: suite.metrics.clone(),
            design: ComparisonDesign::Production,
        },
        cohorts: ComparisonCohorts::Production {
            baseline,
            candidate,
            overlapping_changes: overlap,
        },
        ungraded,
    }))
}

/// Persist the first observed period for each distinct set of source reports, comparison
/// strata and measurement outcomes. Merely moving the wall clock does not create history.
pub fn comparison_id(a: &Adoption, cohorts: &MonitorCohorts) -> Result<EventId, StorageError> {
    let ComparisonCohorts::Production {
        baseline,
        candidate,
        overlapping_changes,
    } = &cohorts.cohorts
    else {
        return Err(invalid("expected production cohorts"));
    };
    // Reports and transcript batches are immutable. Their identities plus the full
    // assignment of runs to strata are enough to avoid reloading unchanged transcripts.
    let key = canonical_digest(&json!([
        "production-comparison",
        a.event.id,
        cohorts.definition.binding()?,
        baseline.runs,
        candidate.runs,
        overlapping_changes
    ]))
    .map_err(|_| invalid("production comparison identity"))?;
    Ok(EventId(Id::new(key).map_err(invalid)?))
}

pub fn publish(
    tx: &mut dyn WriteTransaction,
    a: &Adoption,
    suite: &ResolvedSuite,
    evidence: &ComparisonEvidence,
    observed: EventId,
) -> Result<(), StorageError> {
    if tx.history().event(&observed)?.is_some() {
        return Ok(());
    }
    let actor = tx.store().host_actor.clone();
    tx.history().append(NewEvent {
        id: observed.clone(),
        actor,
        project_id: a.event.project_id.clone(),
        root_id: None,
        operation_id: None,
        aggregate_kind: "eval_monitor".into(),
        aggregate_id: a.subject.source_id.as_str().into(),
        aggregate_revision: a.subject.candidate.revision.get(),
        kind: "EvalProductionComparisonObserved".into(),
        payload: json!({"adoption":a.event.id,"comparison":evidence}),
    })?;
    let regressed: Vec<_> = evidence
        .metrics()
        .iter()
        .filter(|m| m.label == EvidenceLabel::Regressed && m.limitations.is_empty())
        .collect();
    if regressed.is_empty() {
        return Ok(());
    }
    let key = canonical_digest(&json!([
        a.event.id,
        suite.measurement.binding()?,
        regressed
            .iter()
            .map(|m| &m.definition.check_id)
            .collect::<Vec<_>>()
    ]))
    .map_err(|_| invalid("regression identity"))?;
    let event_id = EventId(Id::new(key).map_err(invalid)?);
    if tx.history().event(&event_id)?.is_none() {
        let proposal = rollback_proposal(tx, a)?;
        let host = tx.store().host_actor.clone();
        tx.history().append(NewEvent {
            id: event_id.clone(),
            actor: host,
            project_id: a.event.project_id.clone(),
            root_id: None,
            operation_id: None,
            aggregate_kind: "eval_regression".into(),
            aggregate_id: a.subject.source_id.as_str().into(),
            aggregate_revision: a.subject.candidate.revision.get(),
            kind: "EvalRegressionObserved".into(),
            payload: json!({"adoption":a.event.id,"observation":observed,"comparison":evidence,"rollback":proposal}),
        })?;
    }
    notifications::publish(
        tx,
        &NotificationDraft {
            source: format!("eval-regression-{}", event_id.0.as_str()),
            category: notifications::FAILURE.into(),
            decision_id: None,
            project_id: a.event.project_id.clone(),
            root_id: None,
            title: format!("Evaluation regression in {}", a.subject.subject.name.0),
            body: format!(
                "{} regressed under {}. Review the comparison and rollback recommendation.",
                regressed
                    .iter()
                    .map(|m| m.definition.check_id.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                suite.snapshot.name.0
            ),
            links: vec![NotificationLink {
                kind: BoundedText("HistoryEvent".into()),
                target_id: Some(event_id.0),
                url: None,
                artifact: None,
                project_id: a.event.project_id.clone(),
            }],
            requires_input: true,
            priority: 1,
        },
    )
}
