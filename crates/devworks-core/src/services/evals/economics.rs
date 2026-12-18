//! Whole-task accounting over immutable grades and canonical physical usage.
//! This projection never dispatches work or prices historical calls at today's rate.
pub mod trial;
use super::{invalid, stored_report};
use crate::{
    context::InvocationContext,
    ports::storage::{
        ActivationFilter, AttemptState, ReadSnapshot, StorageError, StoredInferenceAttempt,
    },
    protocol::{
        Id,
        records::{EvalOutcome, EvalRevisionContext},
    },
    services::{
        kernel::visible_session,
        usage::{AttemptEconomics, attempt_economics},
    },
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Expense {
    Actor,
    Judge,
    Optimization,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Attempt {
    expense: Expense,
    #[serde(flatten)]
    usage: AttemptEconomics,
}

fn sum<'a>(
    rows: impl Iterator<Item = &'a Attempt>,
    metric: impl Fn(&AttemptEconomics) -> Option<i64>,
) -> Option<i64> {
    rows.map(|row| metric(&row.usage))
        .try_fold(0i64, |total, n| total.checked_add(n.filter(|v| *v >= 0)?))
}
fn price(a: &AttemptEconomics) -> Option<i64> {
    a.priced_micro_usd
        .filter(|_| a.monetary_complete && !a.unknown_tail)
}

/// Supply only comparable paired task costs, including failures. Frequency is
/// observed on a separate production window, never inferred from trial repetitions.
pub fn break_even(
    pairs: &[(i64, i64)],
    investment_micro_usd: i64,
    observed_tasks: u64,
    window_ms: u64,
) -> Option<(u64, f64)> {
    if pairs.is_empty() || investment_micro_usd < 0 || observed_tasks == 0 || window_ms == 0 {
        return None;
    }
    let savings = pairs.iter().try_fold(0i128, |s, (a, b)| {
        if *a < 0 || *b < 0 {
            return None;
        }
        s.checked_add(i128::from(*a) - i128::from(*b))
    })?;
    if savings <= 0 {
        return None;
    }
    let cost = i128::from(investment_micro_usd).checked_mul(pairs.len() as i128)?;
    let tasks = u64::try_from(cost.checked_add(savings - 1)? / savings).ok()?;
    Some((
        tasks,
        tasks as f64 * window_ms as f64 / 86_400_000.0 / observed_tasks as f64,
    ))
}

pub fn summarize(
    read: &dyn ReadSnapshot,
    attempts: Vec<(StoredInferenceAttempt, Expense)>,
    tools: Option<u64>,
    elapsed_ms: Option<i64>,
    passed: Option<bool>,
    gaps: Vec<String>,
) -> Result<Value, StorageError> {
    let mut seen = HashMap::new();
    let mut rows = Vec::new();
    for (a, expense) in attempts {
        if let Some(previous) = seen.insert(a.attempt_id.clone(), expense) {
            if previous != expense {
                return Err(invalid("conflicting cost attribution"));
            }
            continue;
        }
        rows.push(Attempt {
            expense,
            usage: attempt_economics(read, a)?,
        });
    }
    Ok(aggregate(&rows, tools, elapsed_ms, passed, gaps))
}

fn aggregate(
    rows: &[Attempt],
    tools: Option<u64>,
    elapsed_ms: Option<i64>,
    passed: Option<bool>,
    mut gaps: Vec<String>,
) -> Value {
    if rows.is_empty() {
        gaps.push("No physical attempt receipts".into())
    }
    let sent = || {
        rows.iter().filter(|r| {
            !matches!(
                r.usage.state,
                AttemptState::CancelledBeforeDispatch | AttemptState::Admitted
            )
        })
    };
    if rows.iter().any(|a| {
        matches!(
            a.usage.state,
            AttemptState::Admitted | AttemptState::Dispatched | AttemptState::UnknownTail
        )
    }) {
        gaps.push("Unsettled attempts or unknown tails".into());
    }
    let complete = gaps.is_empty();
    let classes = sent()
        .map(|r| {
            r.usage
                .cost_classification
                .map_or("Unknown", |c| c.as_str())
        })
        .collect::<HashSet<_>>();
    if classes.len() > 1 {
        gaps.push("Mixed pricing classifications — inspect each attempt".into())
    }
    let priced = sum(sent(), price).filter(|_| complete);
    if priced.is_none() {
        gaps.push("Complete priced cost unavailable".into())
    }
    let recovery = sum(
        sent().filter(|r| r.usage.is_retry || r.usage.recovery_reason.is_some()),
        price,
    )
    .filter(|_| complete);
    let by_kind = |kind| {
        let mut matches = sent().filter(|r| r.expense == kind).peekable();
        matches.peek()?;
        sum(matches, price).filter(|_| complete)
    };
    let actor = by_kind(Expense::Actor);
    let cost_per_success =
        actor.filter(|_| passed == Some(true) && sent().any(|r| r.expense == Expense::Actor));
    if cost_per_success.is_none() {
        gaps.push("Cost per success needs a priced successful task".into())
    }
    gaps.push(
        "Break-even requires a comparable cohort, optimization expense and observed task frequency"
            .into(),
    );
    let known = |value: Option<i64>| value.filter(|_| complete);
    let basis = match classes.len() {
        0 => "Unknown",
        1 => classes.iter().copied().next().unwrap_or("Unknown"),
        _ => "Mixed",
    };
    json!({
        "attributionComplete":complete,
        "totals":{"priceBasis":basis,"calls":sent().count(),"tools":tools,"elapsedMs":elapsed_ms,
            "localInferenceMs":known(sum(sent().filter(|r|r.usage.is_local),|a|a.local_inference_ms)),
            "inputTokens":known(sum(sent(),|a|a.input_tokens)),"outputTokens":known(sum(sent(),|a|a.output_tokens)),
            "cacheReadTokens":known(sum(sent(),|a|a.cache_read_tokens)),"cacheWriteTokens":known(sum(sent(),|a|a.cache_write_tokens)),
            "pricedMicroUsd":priced, "pricedCalls":sent().filter(|a|price(&a.usage).is_some()).count()},
        "economics":{"actorMicroUsd":actor,"judgingMicroUsd":by_kind(Expense::Judge),
            "optimizationMicroUsd":by_kind(Expense::Optimization),"recoveryMicroUsd":recovery,
            "costPerSuccessMicroUsd":cost_per_success,"breakEvenTasks":null,"breakEvenDays":null},
        "attempts":rows,"gaps":gaps
    })
}

const PAGE: u16 = 128;

/// Count issued calls, including refusals. Neither results nor retries of
/// delivery of an already issued call create a second invocation.
pub fn tool_count(
    read: &dyn ReadSnapshot,
    session_id: &Id,
    until_ms: i64,
) -> Result<u64, StorageError> {
    let mut after = 0;
    let mut count = 0;
    loop {
        let page = read
            .sessions()
            .eval_entries(session_id, 0, until_ms, after, PAGE)?;
        count += page.iter().filter(|e| e.kind == "ToolCallRecorded").count() as u64;
        if page.len() < usize::from(PAGE) {
            return Ok(count);
        }
        after = page
            .last()
            .ok_or_else(|| invalid("missing tool page"))?
            .sequence;
    }
}

/// Bind a session grade to its entire execution root. The outcome still belongs to
/// the selected grade. Never reprice a historical grade from a later balance.
pub fn recorded(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    id: &Id,
) -> Result<Value, StorageError> {
    let row = read
        .evals()
        .eval_run(id)?
        .ok_or(StorageError::ScopeDenied)?;
    let mut body = row.report;
    let snapshot = match row.project_id.as_ref() {
        Some(project) => read.evals().eval_evidence(project, id, KEY)?,
        None => body.as_object_mut().and_then(|m| m.remove(KEY)),
    }
    .ok_or_else(|| invalid("This grade has no retained task cost snapshot"))?;
    let report = stored_report(body)?;
    let source = visible_session(read.sessions(), ctx, &row.session_id)
        .map_err(|_| StorageError::ScopeDenied)?;
    if report.id != *id
        || report.session_id != source.id
        || report.project_id != source.project_id
        || ctx
            .root_id()
            .is_some_and(|r| source.root_id.as_ref() != Some(r))
    {
        return Err(StorageError::ScopeDenied);
    }
    if snapshot["reportId"] != json!(id)
        || snapshot["sourceWatermark"] != json!(report.source_watermark)
    {
        return Err(StorageError::ScopeDenied);
    }
    for member in snapshot["sessions"]
        .as_array()
        .ok_or(StorageError::ScopeDenied)?
    {
        let session_id: Id =
            serde_json::from_value(member.clone()).map_err(|_| StorageError::ScopeDenied)?;
        let session = visible_session(read.sessions(), ctx, &session_id)
            .map_err(|_| StorageError::ScopeDenied)?;
        if session.project_id != source.project_id || session.root_id != source.root_id {
            return Err(StorageError::ScopeDenied);
        }
    }
    Ok(snapshot)
}

pub(super) const KEY: &str = "task/economics-v1";

/// Read all task membership and balances at the exact grading watermark before
/// leaving its read transaction, even if a worker settles before persistence.
pub(super) fn capture(
    read: &dyn ReadSnapshot,
    source: &crate::ports::storage::StoredSession,
    report: &crate::protocol::records::EvalReport,
) -> Result<Value, StorageError> {
    let id = &report.id;
    let created = report.created_at_ms.get();
    let task = members(read, source, Some(created))?;
    let passed = match report.outcome {
        EvalOutcome::Passed => Some(true),
        EvalOutcome::Failed | EvalOutcome::BudgetExhausted => Some(false),
        _ => None,
    };
    let elapsed = task
        .end
        .filter(|t| *t >= task.start && *t <= created && task.gaps.is_empty())
        .map(|t| t - task.start);
    let mut summary = summarize(
        read,
        task.attempts,
        Some(task.tools),
        elapsed,
        passed,
        task.gaps,
    )?;
    let mixed = report
        .runs
        .0
        .iter()
        .flat_map(|r| &r.instances.0)
        .any(|r| matches!(r.revision, EvalRevisionContext::Mixed { .. }));
    let root = source.root_id.as_ref();
    summary["taskId"] = json!(root.map_or(&source.id, |r| &r.0));
    summary["sessions"] = json!(task.sessions);
    summary["reportId"] = json!(id);
    summary["sourceWatermark"] = json!(report.source_watermark);
    summary["outcome"] = json!(report.outcome);
    summary["coverage"] = json!(report.coverage);
    summary["revision"] = json!({"session":report.session_revision,"suite":report.suite.revision,"measurement":report.measurement_digest,"mixed":mixed});
    Ok(summary)
}

/// A worker can be graded while a sibling still runs, so its retained snapshot stops at that
/// boundary. Read the whole task as it is now, once every activation of its root has stopped,
/// for monitoring only. The grade and its retained snapshot are never changed. None while the
/// task can still add work.
pub(super) fn settled(
    read: &dyn ReadSnapshot,
    source: &crate::ports::storage::StoredSession,
) -> Result<Option<Value>, StorageError> {
    let task = members(read, source, None)?;
    if !task.gaps.is_empty() || (source.root_id.is_none() && source.closed_at_ms.is_none()) {
        return Ok(None);
    }
    let elapsed = task
        .end
        .filter(|t| *t >= task.start)
        .map(|t| t - task.start);
    let mut summary = summarize(read, task.attempts, Some(task.tools), elapsed, None, vec![])?;
    let root = source.root_id.as_ref();
    summary["taskId"] = json!(root.map_or(&source.id, |r| &r.0));
    summary["sessions"] = json!(task.sessions);
    Ok(Some(summary))
}

struct Members {
    sessions: Vec<Id>,
    attempts: Vec<(StoredInferenceAttempt, Expense)>,
    tools: u64,
    start: i64,
    end: Option<i64>,
    gaps: Vec<String>,
}

/// Every session and physical attempt of the task, as of `until` when given. A running
/// activation of the root at that point is a gap.
fn members(
    read: &dyn ReadSnapshot,
    source: &crate::ports::storage::StoredSession,
    until: Option<i64>,
) -> Result<Members, StorageError> {
    let before = |t: i64| until.is_none_or(|u| t <= u);
    let mut sessions = HashSet::from([source.id.clone()]);
    let mut gaps = Vec::new();
    let mut start = source.created_at_ms;
    let mut end = source.closed_at_ms;
    let root = source.root_id.as_ref();
    if let Some(root) = root {
        let mut cursor = None;
        loop {
            let page = read
                .runs()
                .assignments(root, false, cursor.as_ref(), PAGE)?;
            cursor = page.last().map(|a| a.id.clone());
            sessions.extend(
                page.iter()
                    .filter(|a| before(a.created_at_ms))
                    .map(|a| a.session_id.clone()),
            );
            if page.len() < usize::from(PAGE) {
                break;
            }
        }
        let mut cursor = None;
        loop {
            let page = read.runs().activations(
                &ActivationFilter::Root(root.clone()),
                cursor.as_ref(),
                PAGE,
            )?;
            cursor = page.last().map(|a| a.id.clone());
            for a in page.iter().filter(|a| before(a.created_at_ms)) {
                start = start.min(a.created_at_ms);
                if let Some(stop) = a.stopped_at_ms.filter(|t| before(*t)) {
                    end = Some(end.map_or(stop, |e| e.max(stop)));
                } else {
                    gaps.push("Task was still running at the grading boundary".into())
                }
            }
            if page.len() < usize::from(PAGE) {
                break;
            }
        }
    }
    let mut attempts = Vec::new();
    let mut tools = 0u64;
    let mut session_ids = sessions.into_iter().collect::<Vec<_>>();
    session_ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    for session_id in &session_ids {
        let session = read
            .sessions()
            .session(session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        if session.project_id != source.project_id || session.root_id != source.root_id {
            return Err(StorageError::ScopeDenied);
        }
        start = start.min(session.created_at_ms);
        if let Some(t) = session.closed_at_ms.filter(|t| before(*t)) {
            end = Some(end.map_or(t, |e| e.max(t)))
        }
        tools += tool_count(
            read,
            session_id,
            until.map_or(i64::MAX, |u| u.saturating_add(1)),
        )?;
        let mut cursor = None;
        loop {
            let page = read.usage().task_attempts(
                if session_id == &source.id { root } else { None },
                session_id,
                cursor.as_ref(),
                PAGE,
            )?;
            cursor = page.last().map(|a| a.attempt_id.clone());
            let more = page.len() == usize::from(PAGE);
            for a in page {
                if !before(a.created_at_ms) {
                    continue;
                }
                if a.project_id != source.project_id
                    || a.execution_root_id
                        .as_ref()
                        .is_some_and(|r| Some(r) != root)
                {
                    return Err(StorageError::ScopeDenied);
                }
                attempts.push((a, Expense::Actor));
            }
            if !more {
                break;
            }
        }
    }
    Ok(Members {
        sessions: session_ids,
        attempts,
        tools,
        start,
        end,
        gaps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_workers_count_each_attempt_and_charge_recovery_once() {
        let row = |id: &str, expense, retry, cost| Attempt {
            expense,
            usage: AttemptEconomics {
                attempt_id: Id::new(id).unwrap(),
                request_id: Id::new("request").unwrap(),
                session_id: Some(Id::new(id).unwrap()),
                purpose: "Review".into(),
                role: "worker".into(),
                model_id: Id::new("model").unwrap(),
                provider_model_id: None,
                state: AttemptState::Settled,
                outcome: Some("Completed".into()),
                attempt_number: if retry { 2 } else { 1 },
                input_tokens: Some(100),
                output_tokens: Some(10),
                cache_read_tokens: Some(80),
                cache_write_tokens: Some(0),
                priced_micro_usd: cost,
                cost_classification: Some(crate::ports::usage::CostClassification::ReportedCharge),
                monetary_complete: cost.is_some(),
                incomplete: false,
                unknown_tail: false,
                gaps: vec![],
                is_local: false,
                is_retry: retry,
                recovery_reason: None,
                created_at_ms: 100,
                dispatched_at_ms: Some(101),
                finished_at_ms: Some(200),
                elapsed_ms: Some(100),
                local_inference_ms: None,
            },
        };
        let mut rows = vec![
            row("one", Expense::Actor, false, Some(3)),
            row("two", Expense::Actor, true, Some(5)),
            row("judge", Expense::Judge, false, Some(7)),
            row("proposer", Expense::Optimization, false, Some(11)),
        ];
        let report = aggregate(&rows, Some(1), Some(100), Some(true), vec![]);
        assert_eq!(report["totals"]["inputTokens"], 400);
        assert_eq!(report["totals"]["cacheReadTokens"], 320);
        assert_eq!(report["totals"]["elapsedMs"], 100);
        assert_eq!(report["totals"]["pricedMicroUsd"], 26);
        assert_eq!(report["economics"]["costPerSuccessMicroUsd"], 8);
        assert_eq!(report["economics"]["recoveryMicroUsd"], 5);
        assert_eq!(report["economics"]["optimizationMicroUsd"], 11);
        assert_eq!(report["economics"]["judgingMicroUsd"], 7);
        assert!(aggregate(&rows,None,None,Some(false),vec![])["economics"]["costPerSuccessMicroUsd"].is_null());
        rows.push(row("unpriced", Expense::Actor, false, None));
        assert!(
            aggregate(&rows, None, None, Some(true), vec![])["totals"]["pricedMicroUsd"].is_null()
        );
    }

    #[test]
    fn investment_uses_paired_savings_including_losses_and_observed_frequency() {
        assert_eq!(
            break_even(&[(100, 60), (80, 90)], 100, 7, 86_400_000),
            Some((7, 1.0))
        );
        assert_eq!(break_even(&[(10, 10)], 100, 4, 1), None);
        assert_eq!(break_even(&[(10, 8)], 100, 0, 1), None);
        assert_eq!(break_even(&[], 100, 5, 1), None);
    }
}
