//! Dreaming sweeps can have no transcript session. Their owner publishes a
//! terminal phase and retains guarded reversions for each action.
use super::*;

impl Population {
    pub(super) fn dream_runs(
        &mut self,
        read: &dyn ReadSnapshot,
        project: &ProjectId,
        b: &Binding,
        candidate: bool,
        from: i64,
        until: i64,
    ) -> Result<(), StorageError> {
        let scope = KnowledgeScope::Project(project.clone());
        let mut cursor: Option<(i64, Id)> = None;
        let mut count = 0;
        loop {
            let page = read.dreaming()?.dream_runs(
                &scope,
                cursor.as_ref().map(|(t, id)| (*t, id)),
                PAGE,
            )?;
            let more = page.len() == usize::from(PAGE);
            cursor = page.last().map(|r| (r.started_at_ms, r.id.clone()));
            for run in page {
                if run.started_at_ms < from {
                    return Ok(());
                }
                if run.started_at_ms >= until || run.scope != scope {
                    continue;
                }
                let Some(end) = run.ended_at_ms else {
                    continue;
                };
                if run.policy.model_id.is_some() || run.policy.effort.is_some() {
                    continue;
                }
                count += 1;
                if count > MAX_SESSIONS {
                    self.coverage.truncated = true;
                    return Ok(());
                }
                let usage_filter = UsageAttemptFilter {
                    project_id: Some(project.clone()),
                    actor_id: Some(run.initiator.clone()),
                    start_ms: Some(run.started_at_ms),
                    end_ms: Some(end.saturating_add(1)),
                    ..Default::default()
                };
                let mut after = None;
                let mut physical = Vec::new();
                let mut contexts = BTreeSet::new();
                let mut eligible = false;
                let mut groups = Vec::new();
                let mut unknown = end >= until || run.continued_from.is_some();
                loop {
                    let rows =
                        read.usage()
                            .inference_attempts(&usage_filter, after.as_ref(), PAGE)?;
                    let more = rows.len() == usize::from(PAGE);
                    after = rows.last().map(|a| a.attempt_id.clone());
                    for a in rows.into_iter().filter(|a| {
                        a.role == "Dreaming" && a.state != AttemptState::CancelledBeforeDispatch
                    }) {
                        let Some(v) = read.evals().eval_evidence(
                            project,
                            &a.attempt_id,
                            production_scope::SENT,
                        )?
                        else {
                            unknown = true;
                            continue;
                        };
                        let d: production_scope::Delivery = serde_json::from_value(v)
                            .map_err(|_| invalid("invalid Dreaming delivery receipt"))?;
                        if d.dream_run.as_ref() != Some(&run.id) {
                            unknown |= d.dream_run.is_none();
                            continue;
                        }
                        let (matched, compatible, key) =
                            compare_delivery(&d, &a, project, b, candidate)?;
                        if matched && !groups.contains(&d.decision) {
                            groups.push(d.decision.clone());
                        }
                        eligible |= matched;
                        unknown |= !compatible;
                        contexts.insert(key);
                        physical.push((a, economics::Expense::Actor));
                    }
                    if !more {
                        break;
                    }
                }
                if unknown {
                    self.coverage.unknown_sessions += 1;
                    continue;
                }
                if !eligible {
                    self.coverage.excluded_sessions += 1;
                    continue;
                }
                let mut passed = match run.phase {
                    DreamPhase::Completed => true,
                    DreamPhase::BudgetExhausted | DreamPhase::Failed => false,
                    _ => {
                        self.coverage.ungraded_sessions += 1;
                        continue;
                    }
                };
                let mut after = None;
                loop {
                    let actions = read.dreaming()?.dream_actions(&run.id, after, PAGE)?;
                    let more = actions.len() == usize::from(PAGE);
                    after = actions.last().map(|a| a.position);
                    for action in actions {
                        if read
                            .dreaming()?
                            .dream_reversion(&run.id, &action.id)?
                            .is_some()
                        {
                            passed = false;
                        }
                    }
                    if !more {
                        break;
                    }
                }
                let attempts = physical
                    .iter()
                    .map(|(a, _)| a.attempt_id.as_str().to_owned())
                    .collect();
                let usage = economics::summarize(
                    read,
                    physical,
                    None,
                    end.checked_sub(run.started_at_ms),
                    Some(passed),
                    vec![],
                )?;
                let Some((cost, basis)) = resource(&usage, b.limits.resource)
                    .filter(|(n, _)| *n <= u64::from(b.limits.max_resource))
                else {
                    self.coverage.unknown_sessions += 1;
                    continue;
                };
                let stratum = canonical_digest(&json!([
                    "Dreaming completion without reverted actions",
                    contexts,
                    run.trigger,
                    run.policy,
                    run.settings_revision,
                    run.cutoffs.base_instruction_revision,
                    run.cutoffs.project_instruction_revision
                ]))
                .map_err(|_| invalid("Dreaming context digest"))?;
                let task = run.id.as_str().to_owned();
                self.cases.insert(
                    format!("dream/{task}"),
                    Case {
                        task,
                        groups,
                        quality_measure: "Dreaming completion without reverted actions",
                        candidate,
                        stratum,
                        reports: vec![],
                        passed,
                        resource: cost,
                        price_basis: basis,
                        attempts,
                    },
                );
            }
            if !more {
                return Ok(());
            }
        }
    }
}
