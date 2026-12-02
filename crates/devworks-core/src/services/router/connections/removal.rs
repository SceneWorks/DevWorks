//! Preview and verify the catalog deletion authorized by a connection removal.
use super::*;
use crate::protocol::records::ConnectionRemovalPreview;

pub(super) struct RemovalPlan {
    pub preview: ConnectionRemovalPreview,
    pub models: Vec<(Id, i64)>,
}

/// Discovery generates its own IDs, with a positive suffix if the canonical ID was occupied.
/// Manual writes through router.configure always append a global RouteModelConfigured event,
/// including for a manually chosen discovery-shaped ID. Initial seeds use known fixed IDs.
fn discovery_identity(model: &StoredRouteModel, connection: &StoredConnection) -> bool {
    if model.endpoint_profile != connection.profile {
        return false;
    }
    let canonical = discovered_model_id(
        &connection.profile,
        &connection.id,
        &model.upstream_model_id,
    );
    model.id == canonical
        || model
            .id
            .as_str()
            .strip_prefix(canonical.as_str())
            .and_then(|rest| rest.strip_prefix('_'))
            .is_some_and(|suffix| {
                suffix
                    .parse::<u64>()
                    .is_ok_and(|n| n > 0 && n.to_string() == suffix)
            })
}

pub(super) fn plan(
    read: &dyn RouterRead,
    connection: &StoredConnection,
    restore_epoch: i64,
    tier_models: &BTreeSet<String>,
    decisions: &[StoredDecisionModel],
) -> Result<RemovalPlan, StorageError> {
    let bindings = read.connection_model_bindings(&connection.id)?;
    let protected_decisions = decisions
        .iter()
        .filter(|m| m.connection_id == connection.id)
        .count();
    let models: Vec<_> = bindings
        .iter()
        .filter(|(model, has_discovery_history)| {
            *has_discovery_history
                && discovery_identity(model, connection)
                && !tier_models.contains(model.id.as_str())
        })
        .map(|(model, _)| (model.id.clone(), model.revision))
        .collect();
    let protected_count = bindings.len() - models.len() + protected_decisions;
    // The account generation is retained even if a connection ID is deleted and reused.
    let binding_digest = crate::fingerprint::canonical_digest_or_text(&json!({
        "connection": connection.id,
        "profile": connection.profile,
        "revision": connection.revision,
        "accountRevision": connection.account_revision,
        "restoreEpoch": restore_epoch,
        "models": models,
        "protectedCount": protected_count,
    }));
    Ok(RemovalPlan {
        preview: ConnectionRemovalPreview {
            discovered_model_count: counter(models.len() as i64),
            protected_model_count: counter(protected_count as i64),
            binding_digest: Digest::try_from(binding_digest).expect("canonical digest"),
        },
        models,
    })
}

pub(super) fn tier_models(
    config: &dyn crate::ports::storage::ConfigurationRead,
) -> Result<BTreeSet<String>, StorageError> {
    Ok(super::super::tier_members(config)?
        .into_values()
        .flatten()
        .map(|id| id.as_str().to_owned())
        .collect())
}
