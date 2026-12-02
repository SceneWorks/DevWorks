//! Exact persistent router configuration used for direct adoption and later attribution.
use super::*;
use crate::protocol::{records::EvalSubjectKind, support::BoundedText};

pub fn model_revision(m: &StoredRouteModel) -> Result<SubjectRevision, StorageError> {
    revision(
        m.revision,
        &digest(&json!([
            m.id,
            m.display_name,
            m.endpoint_profile,
            m.upstream_model_id,
            m.enabled,
            m.efforts,
            m.image_input,
            m.tools,
            m.context_tokens,
            m.connection_id,
            m.position
        ])),
    )
}
pub fn decision_revision(m: &StoredDecisionModel) -> Result<SubjectRevision, StorageError> {
    revision(
        m.revision,
        &digest(&json!([
            m.id,
            m.display_name,
            m.connection_id,
            m.upstream_model_id,
            m.question_types,
            m.accepts_images,
            m.accepts_videos,
            m.enabled,
            m.extension_schemas,
            m.result_schema,
            m.decision_policy
        ])),
    )
}
pub fn connection_revision(c: &StoredConnection) -> Result<SubjectRevision, StorageError> {
    revision(
        c.revision,
        &digest(&json!([
            c.id,
            c.name,
            c.profile,
            c.endpoint,
            c.enabled,
            c.local_free,
            c.open_router,
            c.credential_revision,
            c.credential_epoch,
            c.account_revision,
            c.account_digest,
            c.risk
                .as_ref()
                .map(|r| (&r.binding, &r.notice_sha256, r.restore_epoch))
        ])),
    )
}
pub(crate) fn adopt(
    tx: &mut dyn WriteTransaction,
    actor: &ActorId,
    id: &Id,
    prior: Option<SubjectRevision>,
    next: SubjectRevision,
    provenance: &str,
) -> Result<(), StorageError> {
    let scope = ConfigScope::Workspace;
    let change = Change {
        subject: EvalSubjectRef {
            kind: EvalSubjectKind::Routing,
            name: BoundedText(id.as_str().into()),
        },
        source_id: id.clone(),
        baseline: prior,
        candidate: next,
    };
    let evidence = evaluate(&mut Reader::Write(tx), &scope, &change)?;
    adopted(tx, actor, &scope, &change, evidence, provenance)?;
    // Existing installations have no watermark. The first persistent edit advances it in
    // the very same transaction, invalidating any comparisons prepared before the edit.
    save(
        tx,
        &scope,
        "eval.routing.inputs",
        json!({"lastChange":change}),
    )
}
