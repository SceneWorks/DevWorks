//! An action needs the exact, still-current approval that the provider actually saw.
use devworks_core::{
    context::InvocationContext,
    ports::storage::{StorageError, WriteTransaction},
    protocol::Id,
    services::evals::policy::{self, Applied},
};
pub(crate) fn enabled_in(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    id: &Id,
) -> Result<bool, StorageError> {
    let Some(project) = ctx.project_id() else {
        return Ok(false);
    };
    let Some(value) = tx.evals().eval_evidence(project, id, policy::SENT)? else {
        return Ok(false);
    };
    let sent: Applied = serde_json::from_value(value).map_err(|_| StorageError::ScopeDenied)?;
    let Some(attempt) = tx.usage().inference_attempt(id)? else {
        return Ok(false);
    };
    Ok(sent.policy.guarded
        && policy::current(tx, ctx, &attempt, sent.context.phase.as_str())?.as_ref() == Some(&sent))
}
