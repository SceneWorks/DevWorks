//! Effective provider instruction sources at a native turn boundary. Compare the actual
//! encoded material to its immutable owners. Unresolved material breaks previous attribution.
use super::{
    attribution,
    skill_delivery::{RecordedProviderContext, SkillDisposition, SkillEligibility},
};
use crate::{
    fingerprint::{canonical_digest, sha256_hex},
    ports::storage::{ConfigScope, ReadSnapshot, StorageError, StoredInferenceAttempt},
    protocol::{Id, provider::Digest},
    services::{
        instructions::role_item_id,
        sessions::transcript::{ContextSourceInput, SourceDisposition},
        settings::role_instructions,
    },
    settings::catalog::AgentRole,
};

pub fn route_digest(
    model: &Id,
    connection: &Id,
    account: i64,
    profile: &str,
    upstream: &str,
) -> Result<Digest, StorageError> {
    canonical_digest(&serde_json::json!([
        model, connection, account, profile, upstream
    ]))
    .map(Digest)
    .map_err(|_| super::invalid("concrete provider route"))
}

fn source(kind: &str, id: Id, revision: i64) -> ContextSourceInput {
    ContextSourceInput {
        kind: kind.into(),
        source_id: id,
        source_revision: revision,
        artifact: None,
        token_estimate: 0,
        disposition: SourceDisposition::Included,
    }
}
fn absent(kind: &str) -> ContextSourceInput {
    source(
        kind,
        Id::new(format!("none-{}", kind.replace('.', "-"))).expect("static category"),
        1,
    )
}
fn add(out: &mut Vec<ContextSourceInput>, kind: &str, id: Id, revision: i64, digest: &str) {
    out.push(source(kind, id.clone(), revision));
    out.push(source(
        &format!("eval.digest.{kind}.{digest}"),
        id,
        revision,
    ));
}

/// The durable source set is determined while constructing the provider request. An unbound
/// turn or historical tool material without exact source provenance cannot attest absence.
#[allow(
    clippy::too_many_arguments,
    reason = "Capture the exact provider decision and its source scope together"
)]
pub fn prepared_sources(
    read: &dyn ReadSnapshot,
    attempt: &StoredInferenceAttempt,
    role: Option<AgentRole>,
    delivery: &RecordedProviderContext,
    policy: Option<&super::policy::Applied>,
    fences: &[crate::ports::AuthorityFence],
    eligibility: Option<&SkillEligibility>,
    route: &str,
    tools: &str,
    persistent_routes: &[(Id, super::comparison::SubjectRevision)],
    selection: &crate::services::router::accounting::AttemptSelection,
) -> Result<Option<Vec<ContextSourceInput>>, StorageError> {
    let Some(qualified) = eligibility.filter(|e| e.project_id == attempt.project_id) else {
        return Ok(None);
    };
    if !delivery.instruction_sources_complete || qualified.revisions.len() != delivery.sources.len()
    {
        return Ok(None);
    }
    let mut out = Vec::new();
    let mut delivered = std::collections::BTreeMap::new();
    for entry in &delivery.sources {
        if !matches!(entry.disposition, SkillDisposition::Included)
            || !qualified.revisions.contains(&entry.skill)
        {
            return Ok(None);
        }
        // The guard compared the full submitted catalog, including its digests. A
        // scoped revision exists only in this catalog. Older receipts used installed rows.
        let content_digest = match qualified
            .content_digests
            .get(entry.skill.instruction_id.as_str())
        {
            Some(digest) => digest.clone(),
            None => {
                let Some(row) = read.instructions().instruction_revision(
                    &entry.skill.instruction_id,
                    entry.skill.revision.get(),
                )?
                else {
                    return Ok(None);
                };
                row.content_digest
            }
        };
        add(
            &mut out,
            "eval.skill",
            entry.skill.instruction_id.clone(),
            entry.skill.revision.get(),
            &content_digest,
        );
        delivered.insert(
            entry.skill.instruction_id.as_str(),
            (entry.skill.revision.get(), content_digest),
        );
    }
    // A disabled item may expose a lower-precedence definition of the same name. Record
    // what the native selection actually delivered for this logical source.
    use crate::services::instructions::{Standing, skill_items_considering};
    let catalog =
        skill_items_considering(read.instructions(), attempt.project_id.as_ref(), None, None)?;
    let mut effective = std::collections::BTreeMap::new();
    let mut conflicts = std::collections::BTreeSet::new();
    for (item, standing) in &catalog {
        match standing {
            Standing::Effective => {
                effective.insert(
                    crate::services::instructions::skill_name_key(&item.name),
                    &item.id,
                );
            }
            Standing::Conflict => {
                conflicts.insert(crate::services::instructions::skill_name_key(&item.name));
            }
            _ => {}
        }
    }
    for (item, status) in &catalog {
        if *status != Standing::Inactive || item.confined_project.is_some() {
            continue;
        }
        let name = crate::services::instructions::skill_name_key(&item.name);
        if conflicts.contains(&name) {
            return Ok(None);
        }
        if let Some(effective_id) = effective.get(&name) {
            let Some((n, digest)) = delivered.get(effective_id.as_str()) else {
                return Ok(None);
            };
            add(&mut out, "eval.skill", item.id.clone(), *n, digest);
        } else if item.enabled {
            let absent = super::adoption::absent_skill_revision(item)?;
            add(
                &mut out,
                "eval.skill",
                item.id.clone(),
                absent.revision.get(),
                absent.content.as_str(),
            );
        } else {
            let disabled = super::adoption::disabled_skill_revision(item)?;
            add(
                &mut out,
                "eval.skill",
                item.id.clone(),
                disabled.revision.get(),
                disabled.content.as_str(),
            );
        }
    }
    // Any applied policy changes the delivered context; a guarded one also changes the
    // instructions and tool dispatch.
    if let Some(applied) = policy.filter(|p| !p.policy.unchanged()) {
        let Ok(generation @ 1..) = i64::try_from(applied.revision) else {
            return Ok(None);
        };
        let digest = serde_json::to_value(applied.policy)
            .ok()
            .and_then(|v| canonical_digest(&v).ok())
            .ok_or_else(|| super::invalid("applied policy"))?;
        add(
            &mut out,
            "eval.policy",
            super::policy::Policy::source(),
            generation,
            &digest,
        );
    }
    let guarded = policy.is_some_and(|p| p.policy.guarded);
    // Delivered lesson rules follow the role prefix, stamped by claim and revision.
    for lesson in &delivery.lessons {
        // An approved scoped replacement delivers other text under the same claim revision.
        if fences.iter().any(|fence| {
            matches!(fence, crate::ports::AuthorityFence::ScopedLesson { witness }
                if witness.claim == lesson.claim_id)
        }) {
            return Ok(None);
        }
        let Some(record) = read
            .knowledge()
            .knowledge_history_at(&lesson.claim_id, lesson.revision)?
        else {
            return Ok(None);
        };
        add(
            &mut out,
            "eval.rule",
            lesson.claim_id.clone(),
            lesson.revision,
            &super::adoption::knowledge::rule_content(&record.snapshot),
        );
    }
    if let Some(role) = role {
        let Ok(actual) = role_instructions(read.configuration(), role, attempt.project_id.as_ref())
        else {
            return Ok(None);
        };
        if !delivery.role_prefix_is(Some(&actual.text), guarded) {
            return Ok(None);
        }
        let role_digest = sha256_hex(actual.text.as_bytes());
        let scope = ConfigScope::from(&actual.source.source_scope);
        let id = role_item_id(role, &scope);
        let row = if let Some(n) = read
            .instructions()
            .instruction_item(&id)?
            .and_then(|i| i.active_revision)
        {
            read.instructions()
                .instruction_revision(&id, n)?
                .filter(|r| r.content["sha256"].as_str() == Some(&role_digest))
        } else {
            None
        };
        // Instruction approval and a direct settings save can both mirror the same text.
        // The native owner journal distinguishes their independently numbered revisions.
        let setting_digest = canonical_digest(&actual.source.value.value.0)
            .map_err(|_| super::invalid("role material"))?;
        let latest = read
            .evals()
            .current_eval_adoption(&id, &scope)?
            .map(|e| e.payload);
        let (rev, digest) = if let Some(event) = latest {
            let candidate: super::comparison::SubjectRevision =
                serde_json::from_value(event["subject"]["candidate"].clone())
                    .map_err(|_| super::invalid("role adoption"))?;
            let exact = if event["evidence"]["owner"] == "settings" {
                candidate.revision.get() <= actual.source.revision.get()
                    && candidate.content.as_str() == setting_digest
            } else {
                row.as_ref().is_some_and(|r| {
                    r.revision == candidate.revision.get()
                        && r.content_digest == candidate.content.as_str()
                })
            };
            if !exact {
                return Ok(None);
            }
            (
                candidate.revision.get(),
                candidate.content.as_str().to_owned(),
            )
        } else if let Some(row) = row {
            (row.revision, row.content_digest)
        } else {
            (actual.source.revision.get(), setting_digest)
        };
        add(&mut out, "eval.role", id, rev, &digest);
    } else if delivery.role_prefix_is(None, guarded) {
        out.push(absent("eval.role"));
    } else {
        return Ok(None);
    }
    for (repo, digest) in &delivery.repository_revisions {
        add(&mut out, "eval.override", repo.clone(), 1, digest);
    }
    if delivery.repository_revisions.is_empty() {
        out.push(absent("eval.override"));
    }
    if delivery.tool_results.len() > 64 {
        return Ok(None);
    }
    for (call, digest) in &delivery.tool_results {
        let Some(session) = &attempt.session_id else {
            return Ok(None);
        };
        let Some(witness) = read
            .history()
            .event(&super::production_tools::event_id(session, call, digest))?
        else {
            return Ok(None);
        };
        if witness.aggregate_kind != "eval_tool_source"
            || witness.aggregate_id != session.as_str()
            || witness.project_id != attempt.project_id
        {
            return Ok(None);
        }
        let material: Vec<super::production_tools::LoadedRevision> =
            serde_json::from_value(witness.payload["sources"].clone())
                .map_err(|_| super::invalid("tool revision receipt"))?;
        for revision in material {
            if !out.iter().any(|s| {
                s.kind == revision.category
                    && s.source_id == revision.id
                    && s.source_revision == revision.revision.revision.get()
            }) {
                add(
                    &mut out,
                    &revision.category,
                    revision.id,
                    revision.revision.revision.get(),
                    revision.revision.content.as_str(),
                );
            }
        }
    }
    for kind in ["eval.skill", "eval.convention", "eval.rule"] {
        if !out.iter().any(|s| s.kind == kind) {
            out.push(absent(kind));
        }
    }
    for (id, revision) in persistent_routes {
        add(
            &mut out,
            "eval.routing",
            id.clone(),
            revision.revision.get(),
            revision.content.as_str(),
        );
    }
    use crate::services::router::accounting::AttemptSelection;
    let inner = match selection {
        AttemptSelection::NativeGeneration { route, .. } => route.as_ref(),
        s => s,
    };
    if let AttemptSelection::Conversation { intent, pin, .. } = inner
        && matches!(
            intent,
            crate::protocol::records::RouteIntent::Tier { .. }
                | crate::protocol::records::RouteIntent::DevWorksAuto {}
        )
    {
        let (Some(session), Some(pin)) = (&attempt.session_id, pin) else {
            return Ok(None);
        };
        let Some(entry) = read
            .history()
            .event(&pin_event(session, &pin.id, pin.revision))?
        else {
            return Ok(None);
        };
        let material: Vec<super::production_tools::LoadedRevision> =
            serde_json::from_value(entry.payload["sources"].clone())
                .map_err(|_| super::invalid("pinned routing setting"))?;
        for row in material {
            add(
                &mut out,
                "eval.routing",
                row.id,
                row.revision.revision.get(),
                row.revision.content.as_str(),
            );
        }
    }
    add(
        &mut out,
        "eval.routing",
        Id::new("admitted-provider-route").unwrap(),
        1,
        route,
    );
    add(
        &mut out,
        "eval.tools",
        Id::new("selected-tools").unwrap(),
        1,
        tools,
    );
    Ok(Some(out))
}

fn pin_event(session: &Id, pin: &Id, revision: i64) -> crate::protocol::EventId {
    crate::protocol::EventId(
        Id::new(
            canonical_digest(&serde_json::json!([
                "eval-selected-routing",
                session,
                pin,
                revision
            ]))
            .expect("pin locator"),
        )
        .expect("digest id"),
    )
}
/// The router, in the transaction that selected the concrete pin, attests only the setting
/// it actually consulted. A legacy pin has no retrospective settings witness.
pub fn record_pin(
    tx: &mut dyn crate::ports::storage::WriteTransaction,
    session: &crate::ports::storage::StoredSession,
    pin: &crate::ports::storage::StoredPin,
    intent: &crate::protocol::records::RouteIntent,
) -> Result<(), StorageError> {
    use crate::{
        protocol::records::RouteIntent,
        services::router::{TIERS, auto_routing},
        settings::{catalog::descriptor, model},
    };
    let Some(RouteIntent::Tier { tier }) =
        auto_routing::effective_intent(tx.router(), Some(&session.id), intent)?
    else {
        return Ok(());
    };
    let Some((_, key)) = TIERS
        .into_iter()
        .find(|(name, _)| serde_json::json!(tier) == *name)
    else {
        return Ok(());
    };
    let layers = model::current_chain(tx.configuration(), &ConfigScope::Workspace)?;
    let value = model::chain(descriptor(key).expect("tier setting"), &layers)
        .map_err(|_| super::invalid("tier settings schema"))?
        .into_iter()
        .next()
        .ok_or_else(|| super::invalid("tier setting"))?;
    let digest = canonical_digest(&value.value.value.0)
        .map_err(|_| super::invalid("tier settings digest"))?;
    let id = Id::new(
        canonical_digest(&serde_json::json!([ConfigScope::Workspace.key(), key]))
            .expect("tier setting key"),
    )
    .expect("digest id");
    let row = super::production_tools::LoadedRevision {
        category: "eval.routing".into(),
        id,
        revision: super::comparison::SubjectRevision {
            revision: value.revision,
            content: Digest(digest),
        },
    };
    let actor = tx.store().host_actor.clone();
    tx.history().append(crate::ports::storage::NewEvent {
        id: pin_event(&session.id, &pin.pin_id, pin.revision),
        actor,
        project_id: session.project_id.clone(),
        root_id: session.root_id.clone(),
        operation_id: None,
        aggregate_kind: "eval_route_pin".into(),
        aggregate_id: session.id.as_str().into(),
        aggregate_revision: pin.revision,
        kind: "EvaluationRoutePinned".into(),
        payload: serde_json::json!({"sources":[row]}),
    })?;
    Ok(())
}

pub fn boundary(
    prepared: Option<Vec<ContextSourceInput>>,
    image: Option<Digest>,
) -> Vec<ContextSourceInput> {
    if let (Some(mut rows), Some(image)) = (prepared, image) {
        add(
            &mut rows,
            "eval.app",
            Id::new("devworks-app").unwrap(),
            1,
            image.as_str(),
        );
        if let Ok(manifest) = attribution::revision_manifest(&rows) {
            rows.push(manifest);
            return rows;
        }
    }
    vec![ContextSourceInput {
        disposition: SourceDisposition::Omitted,
        ..source(
            "eval.unresolved",
            Id::new("native-provider-context").unwrap(),
            1,
        )
    }]
}
