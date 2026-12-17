use super::*;
use crate::protocol::{records::EvalSubjectKind, support::BoundedText};

/// The authority for scoped delivery binds both the content and the exact owner revision.
pub fn delivery_binding(id: &Id, revision: &SubjectRevision) -> Result<Digest, StorageError> {
    crate::fingerprint::canonical_digest(&json!(["knowledge-delivery-v1", id, revision]))
        .map_err(|_| StorageError::ScopeDenied)?
        .try_into()
        .map_err(|_| StorageError::ScopeDenied)
}

fn effective_rule(snapshot: &Value) -> bool {
    snapshot["lifecycle"] == "Active" && snapshot["lesson"]["ruleState"] == "Effective"
}
pub fn rule_content(snapshot: &Value) -> String {
    digest(&json!([
        snapshot["scope"],
        snapshot["subjectId"],
        snapshot["predicate"],
        snapshot["objectId"],
        snapshot["value"],
        snapshot["valueJson"],
        snapshot["normalizedText"],
        snapshot["lesson"]["applicability"],
        snapshot["lifecycle"],
        snapshot["lesson"]["ruleState"],
        snapshot["$entities"]
    ]))
}
pub(crate) fn lesson(
    tx: &mut dyn WriteTransaction,
    actor: &ActorId,
    row: &StoredClaim,
    previous: Option<i64>,
    snapshot: &Value,
    provenance: &str,
) -> Result<(), StorageError> {
    if row.lesson.is_none() {
        return Ok(());
    }
    let prior = previous
        .map(|r| tx.knowledge().knowledge_history_at(&row.id, r))
        .transpose()?
        .flatten();
    if !effective_rule(snapshot) && !prior.as_ref().is_some_and(|r| effective_rule(&r.snapshot)) {
        return Ok(());
    }
    let now = rule_content(snapshot);
    if prior
        .as_ref()
        .is_some_and(|r| rule_content(&r.snapshot) == now)
    {
        return Ok(());
    }
    let scope = ConfigScope::from(&row.scope);
    let change = Change {
        subject: EvalSubjectRef {
            kind: EvalSubjectKind::LessonRule,
            name: BoundedText(row.id.as_str().into()),
        },
        source_id: row.id.clone(),
        baseline: prior
            .map(|r| revision(r.revision, &rule_content(&r.snapshot)))
            .transpose()?,
        candidate: revision(row.revision, &now)?,
    };
    let evidence = evaluate(&mut Reader::Write(tx), &scope, &change)?;
    adopted(tx, actor, &scope, &change, evidence, provenance)
}

pub fn convention_revision(
    read: &dyn ConventionRead,
    row: &StoredConvention,
) -> Result<SubjectRevision, StorageError> {
    use sha2::{Digest as _, Sha256};
    let mut hash = Sha256::new();
    hash.update(digest(&json!([
        row.scope.key(),
        row.slug,
        row.title,
        row.parent_id,
        row.sort_order,
        row.lifecycle,
        row.content_ref,
        row.raw_content_ref,
        row.applicability
    ])));
    let query = ConventionResourceQuery {
        scopes: vec![row.scope.clone()],
        convention_id: Some(row.id.clone()),
        convention_revision: Some(row.revision),
        lifecycles: vec!["Active".into()],
    };
    let mut after = None;
    loop {
        let rows = read.convention_resources(&query, after.as_ref(), MAX_PAGE)?;
        after = rows.last().map(|r| r.id.clone());
        for resource in &rows {
            hash.update(digest(&json!([
                resource.id,
                resource.name,
                resource.media_type,
                resource.content_ref
            ])));
        }
        if rows.len() < MAX_PAGE as usize {
            break;
        }
    }
    revision(
        row.revision,
        &hash
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
    )
}

pub(crate) fn convention(
    tx: &mut dyn WriteTransaction,
    actor: &ActorId,
    prior: Option<&StoredConvention>,
    row: &StoredConvention,
    provenance: &str,
) -> Result<(), StorageError> {
    let scope = ConfigScope::from(&row.scope);
    let change = Change {
        subject: EvalSubjectRef {
            kind: EvalSubjectKind::Convention,
            name: BoundedText(row.slug.clone()),
        },
        source_id: row.id.clone(),
        baseline: prior
            .map(|p| convention_revision(tx.conventions(), p))
            .transpose()?,
        candidate: convention_revision(tx.conventions(), row)?,
    };
    let evidence = evaluate(&mut Reader::Write(tx), &scope, &change)?;
    adopted(tx, actor, &scope, &change, evidence, provenance)
}
