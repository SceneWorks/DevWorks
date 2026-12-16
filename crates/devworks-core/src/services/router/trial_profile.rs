//! Selection-only view for a private managed trial. Credentials, endpoints, risk approvals
//! and account identifiers remain with the native provider owner.
use super::*;
use crate::ports::storage::{StoredConnection, StoredDecisionModel};
use crate::{
    ports::router::{ConnectionDirectory, ConnectionStatus},
    protocol::{StoreId, provider::Digest},
};
use serde_json::{Value, json};

#[derive(Clone)]
pub struct FrozenRouting {
    pub digest: Digest,
    statuses: Vec<ConnectionStatus>,
    models: Vec<StoredRouteModel>,
    decisions: Vec<StoredDecisionModel>,
    connections: Vec<ConnectionGeneration>,
    cooldowns: Vec<StoredCooldown>,
    tiers: BTreeMap<&'static str, Vec<Id>>,
    pub captured_at: i64,
}
/// Original native generations for re-admission of a private selection by the parent.
#[derive(Clone, Debug)]
pub struct ConnectionGeneration {
    pub id: Id,
    pub profile: String,
    pub revision: i64,
    pub account: i64,
    pub credential: i64,
}

impl ConnectionDirectory for FrozenRouting {
    fn connections(&self, _: &dyn RouterRead) -> Result<Vec<ConnectionStatus>, StorageError> {
        Ok(self.statuses.clone())
    }
}
impl InferenceRouter {
    /// Private assignments own their own IDs and every mutable selection row. The only
    /// connection directory available in that store is the frozen eligibility image.
    pub fn for_managed_assignment(
        &self,
        ids: std::sync::Arc<dyn crate::ports::IdSource>,
        routing: FrozenRouting,
    ) -> Self {
        Self::new(ids, self.clock.clone(), std::sync::Arc::new(routing))
    }

    /// Never advance a production cursor while preparing an experiment. Each pristine case
    /// explicitly models the fresh host's zero cursor for SystemOne, Low and all four tiers.
    pub fn freeze_managed_routing(
        &self,
        read: &dyn ReadSnapshot,
    ) -> Result<FrozenRouting, StorageError> {
        let statuses = self.connections.connections(read.router())?;
        let models = all_models(read.router())?;
        let decisions = connections::all_decision_models(read.router())?;
        let configs = connections::all_connections(read.router())?;
        let tiers = tier_members(read.configuration())?;
        let now = read.stamp().now_ms;
        let cooldowns = read
            .router()
            .cooldowns()?
            .into_iter()
            .filter(|c| c.until_ms > now)
            .collect::<Vec<_>>();
        let digest = selection_digest(read.router(), now, &tiers, &statuses)?;
        Ok(FrozenRouting {
            digest,
            statuses,
            models,
            decisions,
            connections: configs
                .into_iter()
                .map(|c| ConnectionGeneration {
                    id: c.id,
                    profile: c.profile,
                    revision: c.revision,
                    account: c.account_revision,
                    credential: c.credential_revision,
                })
                .collect(),
            cooldowns,
            tiers,
            captured_at: now,
        })
    }
}
fn selection_digest(
    read: &dyn RouterRead,
    now: i64,
    tiers: &BTreeMap<&'static str, Vec<Id>>,
    statuses: &[ConnectionStatus],
) -> Result<Digest, StorageError> {
    let status = statuses
        .iter()
        .map(|s| {
            json!([
                s.id,
                s.profile,
                s.state.as_str(),
                s.discovered,
                s.allowed,
                s.excluded
            ])
        })
        .collect::<Vec<_>>();
    Ok(Digest(crate::fingerprint::canonical_digest_or_text(
        &json!([
            trial_environment(read, now)?,
            tiers,
            status,
            "fresh-local-cursors"
        ]),
    )))
}
impl InferenceRouter {
    pub fn validate_managed_selection(
        &self,
        tx: &mut dyn WriteTransaction,
        expected: &Digest,
    ) -> Result<(), StorageError> {
        let now = tx.now_ms();
        let statuses = self.connections.connections(tx.router())?;
        let tiers = tier_members(tx.configuration())?;
        if &selection_digest(tx.router(), now, &tiers, &statuses)? != expected {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }
}
impl FrozenRouting {
    pub fn connection_generation(&self, id: &Id) -> Option<&ConnectionGeneration> {
        self.connections.iter().find(|c| &c.id == id)
    }
    pub fn model_revision(&self, id: &Id) -> Option<i64> {
        self.models.iter().find(|m| &m.id == id).map(|m| m.revision)
    }
    /// The disposable store gives catalog rows their own CAS revision. Compare the
    /// immutable selected model material while retaining the parent revision separately.
    pub fn matches_local_model(&self, model: &StoredRouteModel) -> bool {
        self.models
            .iter()
            .find(|entry| entry.id == model.id)
            .is_some_and(|source| {
                let mut source = source.clone();
                source.revision = model.revision;
                source.updated_at_ms = model.updated_at_ms;
                source == *model
            })
    }

    pub fn decision_revision(&self, id: &Id) -> Option<i64> {
        self.decisions
            .iter()
            .find(|m| &m.id == id)
            .map(|m| m.revision)
    }

    pub fn initialize(
        &self,
        tx: &mut dyn WriteTransaction,
        parent: &StoreId,
        managed_auto: bool,
        frozen_at: i64,
    ) -> Result<(), StorageError> {
        let initial = tx.router().connections(None, 2)?;
        let bootstrap = match initial.as_slice() {
            [] => None,
            [c] if c.profile == "EmbeddedLocal"
                && c.state_reason.as_deref() == Some("RegisteredLocalSnapshots")
                && c.endpoint == "embedded-local"
                && c.local_free
                && c.credential_ref.is_none()
                && c.revision == 1
                && tx.router().local_snapshots()?.is_empty() =>
            {
                Some(c)
            }
            _ => return Err(StorageError::ScopeDenied),
        };
        if &tx.store().store_id == parent || !tx.router().decision_models(None, 1)?.is_empty() {
            return Err(StorageError::ScopeDenied);
        }
        let now = tx.now_ms();
        // A migrated source can have reserved the ordinary bootstrap ID for a different
        // account. Reproduce its exact IDs in the private store, including a suffixed local ID.
        if let Some(c) = bootstrap
            && self.connection_generation(&c.id).is_none()
        {
            tx.router().delete_connection(&c.id, c.revision)?;
        }
        for connection in &self.connections {
            let id = &connection.id;
            let profile = &connection.profile;
            let seeded = bootstrap.filter(|c| &c.id == id);
            let local = profile == "EmbeddedLocal";
            if local && seeded.is_some() {
                continue;
            }
            // No child provider can make a connection. Routing resolves its eligibility via the
            // frozen ConnectionDirectory; actual access and its parent generations stay outside.
            tx.router().put_connection(
                &StoredConnection {
                    id: id.clone(),
                    name: id.as_str().into(),
                    profile: profile.clone(),
                    endpoint: if local {
                        "embedded-local"
                    } else {
                        "https://invalid.invalid"
                    }
                    .into(),
                    enabled: false,
                    local_free: local,
                    open_router: None,
                    credential_ref: None,
                    credential_revision: 0,
                    account_revision: seeded.map_or(1, |c| c.account_revision + 1),
                    refresh_operation_id: None,
                    credential_epoch: None,
                    lifecycle: "Disconnected".into(),
                    state_reason: None,
                    account_digest: None,
                    access_expires_at_ms: None,
                    risk: None,
                    discovered: None,
                    discovered_at_ms: None,
                    healthy: None,
                    checked_at_ms: None,
                    revision: 1,
                    created_at_ms: now,
                    updated_at_ms: now,
                },
                seeded.map(|c| c.revision),
            )?;
        }
        // Native migrations install the built-in catalog before provisioning. A source may
        // have changed one of those models; use its local CAS and retain the parent generation
        // separately for dispatch. Any unexpected extra local model disqualifies this profile.
        if all_models(tx.router())?
            .iter()
            .any(|m| !self.models.iter().any(|s| s.id == m.id))
        {
            return Err(StorageError::ScopeDenied);
        }
        for model in &self.models {
            let existing = tx.router().route_model(&model.id)?;
            if existing.as_ref() != Some(model) {
                tx.router()
                    .put_route_model(model, existing.map(|m| m.revision))?;
            }
        }
        for decision in &self.decisions {
            tx.router().put_decision_model(decision, None)?;
        }
        for source in &self.cooldowns {
            let mut local = source.clone();
            local.observed_at_ms = now;
            local.until_ms = now.saturating_add(source.until_ms.saturating_sub(frozen_at));
            tx.router().record_cooldown(&local)?;
        }
        let mut values = serde_json::Map::new();
        for (tier, key) in TIERS {
            values.insert(key.into(), setting(key, json!(self.tiers.get(tier)))?);
        }
        let auto = crate::settings::catalog::MANAGED_AUTO_KEY;
        values.insert(auto.into(), setting(auto, json!(managed_auto))?);
        let current =
            crate::settings::model::current_layer(tx.configuration(), &ConfigScope::Workspace)?;
        if !current.values.is_empty() {
            return Err(StorageError::ScopeDenied);
        }
        tx.configuration().append_revision(
            &ConfigScope::Workspace,
            crate::settings::model::NAMESPACE,
            current.revision,
            1,
            json!({"values":values}),
        )?;
        Ok(())
    }
}
fn setting(key: &str, value: Value) -> Result<Value, StorageError> {
    let d = crate::settings::catalog::descriptor(key).ok_or(StorageError::ViewUnavailable)?;
    Ok(json!({"schema":d.schema_ref(),"value":value}))
}
