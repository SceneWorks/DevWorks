//! Post-adoption monitoring reads the owner journal and the exact production measurement.
//! A rollback recommendation is inert. Its owning command still requires human interaction.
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
    let mut suites = Vec::new();
    let mut after = None;
    loop {
        let page = snapshot.instructions().instruction_items(
            &InstructionFilter {
                kind: Some(InstructionKind::Suite),
                scopes: vec![ConfigScope::Workspace],
                name: None,
            },
            after.as_ref(),
            MAX_PAGE,
        )?;
        let more = page.len() == usize::from(MAX_PAGE);
        after = page.last().map(|item| item.id.clone());
        for item in &page {
            let Some(number) = item.active_revision else {
                continue;
            };
            let Some(revision) = snapshot
                .instructions()
                .instruction_revision(&item.id, number)?
            else {
                continue;
            };
            if item.origin == InstructionOrigin::Package {
                let package: &Value = &revision.origin["packageOrigin"];
                let Some(owner) = package["packageId"].as_str() else {
                    continue;
                };
                let Some(installed) = snapshot.packages().package(owner)? else {
                    continue;
                };
                if !installed.installed
                    || !installed.enabled
                    || installed.active_digest.as_deref() != package["manifestDigest"].as_str()
                    || scope.project_id().is_none_or(|p| {
                        crate::services::packages::policy::project_disabled(
                            &installed,
                            p.0.as_str(),
                        )
                    })
                {
                    continue;
                }
            }
            let Some(suite) = measurement::resolve(item, &revision)? else {
                continue;
            };
            if suite.measures.iter().any(|s| json!(s) == json!(subject)) {
                suites.push(suite)
            }
        }
        if !more {
            break;
        }
    }
    Ok(suites)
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

pub fn rollback_proposal(
    tx: &mut dyn WriteTransaction,
    a: &Adoption,
) -> Result<RollbackProposal, StorageError> {
    let subject = &a.subject;
    let id = &subject.source_id;
    let candidate = subject.candidate.revision.get();
    let baseline = subject.baseline.revision.get();
    let scope = DataScope::from(&a.scope);
    Ok(match subject.subject.kind {
        EvalSubjectKind::Skill | EvalSubjectKind::Role => {
            if matches!(subject.subject.kind, EvalSubjectKind::Role)
                && matches!(
                    a.event.payload["provenance"].as_str(),
                    Some("HumanSaved" | "HumanRestore")
                )
                && let Some(role) =
                    crate::settings::catalog::AgentRole::parse(&subject.subject.name.0)
                && crate::services::instructions::role_item_id(role, &a.scope) == *id
            {
                return settings_proposal(tx, a, role.instructions_key());
            }
            let Some(item) = tx.instructions().instruction_item(id)? else {
                return Ok(conflict("Instruction is no longer present in this scope"));
            };
            let matches = match item.kind {
                InstructionKind::Skill => matches!(subject.subject.kind, EvalSubjectKind::Skill),
                InstructionKind::Role => matches!(subject.subject.kind, EvalSubjectKind::Role),
                _ => false,
            };
            if !matches
                || item.scope != a.scope
                || !item.present
                || !item.enabled
                || item.confined_project.is_some()
                || item.active_revision != Some(candidate)
                || item.latest_revision != candidate
            {
                return Ok(conflict("The instruction has changed since adoption"));
            }
            for version in [&subject.baseline, &subject.candidate] {
                let Some(row) = tx
                    .instructions()
                    .instruction_revision(id, version.revision.get())?
                else {
                    return Ok(unavailable(
                        "The owner no longer has both reviewed instruction revisions",
                    ));
                };
                if row.content_digest != version.content.as_str()
                    || row.state != InstructionRevisionState::Approved
                    || row.confined_project.is_some()
                {
                    return Ok(conflict(
                        "Instruction content does not match the adopted revision",
                    ));
                }
            }
            review(
                if item.kind == InstructionKind::Role {
                    "roles.rollback"
                } else {
                    "skills.rollback"
                },
                json!({"instructionId":id,"expectedRevision":candidate.to_string(),"targetRevision":baseline.to_string()}),
            )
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
            // The owner must reconstruct resource and lifecycle changes too. Never describe a
            // content-only edit as reverting a transition that included them.
            if old.lifecycle != current.lifecycle
                || old.parent_id != current.parent_id
                || old.raw_content_ref != current.raw_content_ref
                || old.applicability != current.applicability
                || old.content_ref.is_none()
                || old.scope != current.scope
                || convention_has_resource_changes(tx, &scopes[0], id, baseline, candidate)?
            {
                return Ok(unavailable(
                    "A complete convention rollback requires restoring its historical lifecycle, applicability or resources",
                ));
            }
            review(
                "conventions.edit",
                json!({"scope":scope,"conventionId":id,"expectedRevision":candidate.to_string(),"content":old.content_ref,"title":old.title,"slug":old.slug,"sortOrder":old.sort_order.to_string()}),
            )
        }
        EvalSubjectKind::LessonRule => {
            let Some(claim) = tx.knowledge().knowledge_claim(id)? else {
                return Ok(conflict("Lesson is no longer available"));
            };
            if claim.scope != KnowledgeScope::from(&scope) || claim.revision != candidate {
                return Ok(conflict("Lesson was edited after adoption"));
            }
            unavailable(
                "The exact revision-aware Knowledge or Dreaming reversal is unavailable for this adoption",
            )
        }
        EvalSubjectKind::Build => unavailable(
            "No signed prior build and compatible stored migration history have been verified by the installer",
        ),
        EvalSubjectKind::PackageContribution => unavailable(
            "The package owner has not supplied a guarded rollback for this contribution",
        ),
    })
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
    let Some(entry) = model::restore_assignments(&layers[0], &prior)
        .into_iter()
        .find(|e| e.key.0 == key)
    else {
        return Ok(conflict("No reviewed assignment remains to restore"));
    };
    let mut args = json!({"scope":DataScope::from(&a.scope),"expectedRevision":layers[0].revision.to_string(),"entries":[entry]});
    if let Some(repo) = a.scope.repository_id() {
        args["repositoryId"] = json!(repo);
    }
    Ok(review("settings.save_revision", args))
}

fn convention_has_resource_changes(
    tx: &mut dyn WriteTransaction,
    scope: &KnowledgeScope,
    id: &Id,
    baseline: i64,
    candidate: i64,
) -> Result<bool, StorageError> {
    let list = |tx: &mut dyn WriteTransaction, revision| {
        let query = ConventionResourceQuery {
            scopes: vec![scope.clone()],
            convention_id: Some(id.clone()),
            convention_revision: Some(revision),
            lifecycles: vec![],
        };
        tx.conventions()
            .convention_resources(&query, None, MAX_PAGE)
    };
    let old = list(tx, baseline)?;
    let current = list(tx, candidate)?;
    Ok(old.len() == usize::from(MAX_PAGE)
        || current.len() == usize::from(MAX_PAGE)
        || old != current)
}

pub struct MonitorCohorts {
    pub definition: ComparisonDefinition,
    pub cohorts: ComparisonCohorts,
    pub ungraded: Vec<Id>,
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
    let start = adopted.saturating_sub(end.saturating_sub(adopted)).max(0);
    if start >= adopted || adopted >= end {
        return Ok(None);
    }
    let binding = suite.measurement.binding()?;
    let mut ungraded = Vec::new();
    let mut load = |from, until| -> Result<Option<ProductionCohort>, StorageError> {
        let rows = snapshot.evals().eval_monitor_sessions(
            a.scope.project_id(),
            from,
            until,
            binding.as_str(),
        )?;
        if rows.len() > 1000 {
            return Ok(None);
        }
        let mut runs = Vec::new();
        for row in rows {
            let Some(session) = snapshot.sessions().session(&row.session)? else {
                return Err(invalid("unknown production session"));
            };
            if !super::automatic::automatically_eligible(snapshot.runs(), &session)? {
                continue;
            }
            if let Some(repo) = a.scope.repository_id() {
                if !snapshot
                    .sessions()
                    .session_repository_scope(&row.session)?
                    .contains(repo)
                {
                    continue;
                }
            }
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
        Ok(Some(ProductionCohort {
            from_ms: Counter::new(from).map_err(invalid)?,
            until_ms: Counter::new(until).map_err(invalid)?,
            runs,
        }))
    };
    let (Some(baseline), Some(candidate)) = (load(start, adopted)?, load(adopted, end)?) else {
        return Ok(None);
    };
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

pub fn publish(
    tx: &mut dyn WriteTransaction,
    a: &Adoption,
    suite: &ResolvedSuite,
    evidence: &ComparisonEvidence,
) -> Result<(), StorageError> {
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
            payload: json!({"adoption":a.event.id,"comparison":evidence,"rollback":proposal}),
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
