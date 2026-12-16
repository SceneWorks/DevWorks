//! Scoped lesson delivery changes only the rendered rule line in a physical request.
use super::*;
use crate::{
    ports::AuthorityFence,
    protocol::provider::{Digest, NativeBinding},
    providers::{context::ProviderContext, instructions::*},
    services::evals::{
        adoption,
        applicability::{self, DecisionContext, Treatment},
    },
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LessonWitness {
    decision: DecisionContext,
    connection: Id,
    pub(crate) claim: Id,
    revision: i64,
    generation: usize,
    baseline: Digest,
}

fn binding(
    k: &dyn KnowledgeRead,
    claim: &Id,
    revision: i64,
) -> Result<Option<Digest>, StorageError> {
    let Some(history) = k.knowledge_history_at(claim, revision)? else {
        return Ok(None);
    };
    let subject = adoption::revision(
        revision,
        &adoption::knowledge::rule_content(&history.snapshot),
    )?;
    adoption::knowledge::delivery_binding(claim, &subject).map(Some)
}

pub(crate) fn current_rule(
    k: &dyn KnowledgeRead,
    row: &StoredClaim,
    threshold: i64,
    project: &ProjectId,
) -> Result<Option<LessonRule>, StorageError> {
    if row.lifecycle != "Active" || row.scope.project().is_some_and(|p| p != project) {
        return Ok(None);
    }
    let (Some(lesson), Some(text)) = (&row.lesson, &row.body.value) else {
        return Ok(None);
    };
    if model::effective_rule_state(
        &lesson.rule_state,
        row.body.lesson_effect.as_deref(),
        k.knowledge_lesson_event_count(&row.id)?,
        threshold,
    )
    .0 != "Effective"
    {
        return Ok(None);
    }
    let a: Applicability = serde_json::from_value(lesson.applicability.clone())
        .map_err(|_| StorageError::InvalidRecord("stored applicability".into()))?;
    Ok(Some(delivery_rule(
        row,
        text,
        &model::fold_applicability(&a),
    )))
}

/// Render approved replacements in the existing stamped lesson block. Keep the exact
/// claim IDs, revisions, applicability and omission notice selected by the knowledge owner.
/// The caller publishes only this request's copy and checks the returned fences at egress.
pub fn apply_scoped_lessons(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    phase: &str,
    route: &NativeBinding,
    context: &mut ProviderContext,
) -> Result<Vec<AuthorityFence>, StorageError> {
    let Some(stamp) = &context.lesson_stamp else {
        return Ok(vec![]);
    };
    let Some(d) = applicability::assignment_decision(read, ctx, Some(phase))? else {
        return Ok(vec![]);
    };
    if route.model_id != d.context.model || route.connection_id != d.connection {
        return Ok(vec![]);
    }
    let suffix: usize = context
        .instruction_stamps
        .iter()
        .map(|s| s.sources.len())
        .sum();
    let Some(at) = context
        .instructions
        .len()
        .checked_sub(suffix + usize::from(context.skill_stamp.is_some()) + 1)
    else {
        return Ok(vec![]);
    };
    let original = &context.instructions[at];
    if !stamp.validate(original) {
        return Ok(vec![]);
    }
    let mut lines: Vec<_> = original
        .text
        .split_inclusive('\n')
        .map(std::borrow::Cow::Borrowed)
        .collect();
    if lines.len() != 1 + stamp.rules.len() + usize::from(stamp.truncated) {
        return Ok(vec![]);
    }
    let mut fences = Vec::new();
    for (entry, line) in stamp.rules.iter().zip(&mut lines[1..]) {
        if !applicability::has_decisions(read.evals(), &d.context.project, &entry.claim_id)? {
            continue;
        }
        let Some(row) = read
            .knowledge()
            .knowledge_claim(&entry.claim_id)?
            .filter(|r| r.revision == entry.revision)
        else {
            continue;
        };
        let threshold = recurrence_threshold(read.configuration(), &row.scope)?;
        let Some(mut rule) = current_rule(read.knowledge(), &row, threshold, &d.context.project)?
        else {
            continue;
        };
        if rule.line() != *line {
            continue;
        }
        let Some(baseline) = binding(read.knowledge(), &row.id, row.revision)? else {
            continue;
        };
        let Some((generation, approved)) =
            applicability::matched_approval(read, &row.id, &d.context, &d.connection, &baseline)?
        else {
            continue;
        };
        let Treatment::Text(text) = approved.treatment else {
            continue;
        };
        rule.text = text;
        *line = std::borrow::Cow::Owned(rule.line());
        fences.push(AuthorityFence::ScopedLesson {
            witness: Box::new(LessonWitness {
                decision: d.context.clone(),
                connection: d.connection.clone(),
                claim: row.id,
                revision: row.revision,
                generation,
                baseline,
            }),
        });
    }
    if !fences.is_empty() {
        let bytes: usize = lines[1..1 + stamp.rules.len()]
            .iter()
            .map(|line| line.len())
            .sum();
        if bytes > MAX_LESSON_TEXT_BYTES {
            return Ok(vec![]);
        }
        let text = lines.concat();
        context.lesson_stamp.as_mut().expect("bound stamp").digest =
            crate::fingerprint::sha256_hex(text.as_bytes());
        context.instructions[at].text = text;
    }
    Ok(fences)
}

pub(crate) fn lesson_still_current(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    w: &LessonWitness,
) -> Result<bool, StorageError> {
    let Some(d) = applicability::assignment_decision_in(tx, ctx, Some(w.decision.phase.as_str()))?
    else {
        return Ok(false);
    };
    if w.decision != d.context || w.connection != d.connection {
        return Ok(false);
    }
    let Some(row) = tx
        .knowledge()
        .knowledge_claim(&w.claim)?
        .filter(|r| r.revision == w.revision)
    else {
        return Ok(false);
    };
    let threshold = recurrence_threshold(tx.configuration(), &row.scope)?;
    if current_rule(tx.knowledge(), &row, threshold, &d.context.project)?.is_none()
        || binding(tx.knowledge(), &row.id, row.revision)?.as_ref() != Some(&w.baseline)
    {
        return Ok(false);
    }
    Ok(matches!(
        applicability::matched_approval_in(tx, &w.claim, &d.context, &d.connection, &w.baseline)?,
        Some((generation, approved)) if generation == w.generation && matches!(approved.treatment,Treatment::Text(_))
    ))
}
