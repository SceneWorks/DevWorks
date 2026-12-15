//! Attempt admission reuses the router's current pool/capability/connection assessment. A
//! retry may select another eligible route without rewriting its logical request's first route.
use super::*;
use crate::services::runs::ControlService;
use crate::services::usage::accounting::{Admission, AttemptRequest};

/// Actual native entry point captured by its trusted host owner, independent of purpose/role.
#[derive(Clone, Copy, Debug, Serialize, serde::Deserialize)]
pub enum ReportCategory {
    Assistant,
    /// Inference of an agent bound to the code-review role ([`Self::for_agent_role`]).
    CodeReview,
    /// Attributed requests from native repository analysis.
    RepositoryAnalysis,
    Mcp,
    Other,
    Unknown,
}
impl ReportCategory {
    /// The report path of a managed agent turn, from the role recorded as its usage owner
    /// (`AuxiliaryOwnership::role`): code-review agents report code review usage, every other
    /// agent role assistant usage.
    pub fn for_agent_role(role: &str) -> Self {
        if role == format!("{:?}", crate::settings::catalog::AgentRole::CodeReviewer) {
            Self::CodeReview
        } else {
            Self::Assistant
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Assistant => "Assistant",
            Self::CodeReview => "CodeReview",
            Self::RepositoryAnalysis => "RepositoryAnalysis",
            Self::Mcp => "Mcp",
            Self::Other => "Other",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct PinFence {
    pub id: Id,
    pub revision: i64,
}
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub enum AttemptSelection {
    /// Trusted native normalization retained alongside the existing exact route eligibility.
    NativeGeneration {
        route: Box<AttemptSelection>,
        requested_effort: Option<String>,
        effective_effort: Option<String>,
    },
    Conversation {
        intent: RouteIntent,
        effort: EffortName,
        required_capabilities: Vec<String>,
        pin: Option<PinFence>,
    },
    /// A pinless Low attempt qualifies the precise catalog and billing identities it saved.
    TierClassifier {
        model_revision: i64,
        account_revision: i64,
        required_capabilities: Vec<String>,
    },
    /// Exact discovered embedding model and explicitly qualified native host space; no pin.
    Embedding {
        embedding_space_id: Id,
        dimensions: u32,
        upstream_model_id: String,
        connection_revision: i64,
        registration_digest: String,
    },
    Decision {
        model_revision: i64,
        connection_revision: i64,
        account_revision: i64,
        credential_revision: i64,
        endpoint_digest: String,
        requirements: crate::providers::systemone::Requirements,
        pooled: bool,
    },
}

impl AttemptSelection {
    pub fn conversation_intent(&self) -> Option<&RouteIntent> {
        match self.route() {
            Self::Conversation { intent, .. } => Some(intent),
            _ => None,
        }
    }

    pub fn session_pin(&self) -> Option<&PinFence> {
        match self.route() {
            Self::Conversation { pin, .. } => pin.as_ref(),
            _ => None,
        }
    }

    pub fn classifier_binding(&self) -> Option<(i64, i64)> {
        match self.route() {
            Self::TierClassifier {
                model_revision,
                account_revision,
                ..
            } => Some((*model_revision, *account_revision)),
            _ => None,
        }
    }

    fn route(&self) -> &Self {
        match self {
            Self::NativeGeneration { route, .. } => route,
            _ => self,
        }
    }
}
impl InferenceRouter {
    pub(crate) fn attempt_route_current(
        &self,
        tx: &mut dyn WriteTransaction,
        session: Option<&Id>,
        selection: &AttemptSelection,
        query: &crate::ports::usage::PriceQuery,
    ) -> Result<Option<String>, StorageError> {
        if is_retired_claude_subscription(&query.endpoint_profile) {
            return Ok(Some(CLAUDE_SUBSCRIPTION_RETIRED_TARGET.into()));
        }
        if let Some(block) = historical_session_block(tx.router(), session)? {
            return Ok(Some(block.target().into()));
        }
        let connections = self.connections.connections(tx.router())?;
        if let AttemptSelection::NativeGeneration {
            route,
            effective_effort,
            ..
        } = selection
        {
            if matches!(route.as_ref(), AttemptSelection::TierClassifier { .. }) {
                if effective_effort
                    .as_deref()
                    .is_some_and(|effort| effort != "none")
                {
                    return Err(StorageError::ScopeDenied);
                }
                return self.attempt_route_current(tx, session, route, query);
            }
            let mut selected = route.as_ref().clone();
            let AttemptSelection::Conversation { effort, .. } = &mut selected else {
                return Err(StorageError::ScopeDenied);
            };
            if let Some(level) = effective_effort.as_deref() {
                *effort = match level {
                    "none" => EffortName::Default,
                    "minimal" => EffortName::Minimal,
                    "low" => EffortName::Low,
                    "medium" => EffortName::Medium,
                    "high" => EffortName::High,
                    "xhigh" => EffortName::XHigh,
                    "max" => EffortName::Max,
                    _ => return Err(StorageError::ScopeDenied),
                };
            }
            return self.attempt_route_current(tx, session, &selected, query);
        }
        match selection {
            AttemptSelection::NativeGeneration { .. } => unreachable!("handled above"),
            AttemptSelection::Conversation {
                intent,
                effort,
                required_capabilities,
                pin,
            } => {
                let need = Need::parse(
                    &wire(effort),
                    required_capabilities.iter().map(String::as_str),
                )
                .map_err(StorageError::InvalidRecord)?;
                let members = tier_members(tx.configuration())?;
                let now = tx.now_ms();
                let facts = facts_from_tx(members, tx, now)?;
                let current_pin = session
                    .map(|id| tx.router().session_pin(id))
                    .transpose()?
                    .flatten();
                if let Some(expected) = pin
                    && !current_pin.as_ref().is_some_and(|current| {
                        current.pin_id == expected.id
                            && current.revision == expected.revision
                            && current.model_id == query.catalog_model_id
                            && current.connection_id == query.connection_id
                            && current.intent == intent_key(intent)
                    })
                {
                    return Ok(Some(
                        "session route pin changed before inference admission".into(),
                    ));
                }
                let Some(effective) =
                    super::auto_routing::effective_intent(tx.router(), session, intent)?
                else {
                    return Ok(Some("DevWorks Auto has no assigned tier".into()));
                };
                let pinned = current_pin
                    .as_ref()
                    .filter(|current| pin.as_ref().is_some_and(|p| p.id == current.pin_id))
                    .and_then(|pin| facts.assess_pin(&effective, pin, &connections, &need));
                let pool = facts.assess_pool(
                    &effective,
                    &connections,
                    &need,
                    Some((&query.catalog_model_id, &query.connection_id)),
                );
                let chosen = pinned
                    .as_ref()
                    .filter(|assessment| {
                        assessment.model_id == query.catalog_model_id
                            && assessment
                                .connection
                                .as_ref()
                                .is_some_and(|connection| *connection == query.connection_id)
                    })
                    .or_else(|| {
                        pool.iter().find(|assessment| {
                            assessment.model_id == query.catalog_model_id
                                && assessment
                                    .connection
                                    .as_ref()
                                    .is_some_and(|connection| *connection == query.connection_id)
                        })
                    });
                let Some(chosen) = chosen.filter(|assessment| assessment.eligible()) else {
                    return Ok(Some(format!(
                        "selected inference route is not currently eligible: {}",
                        select::block_codes(&pool).join(", ")
                    )));
                };
                let model = chosen.model.as_ref().expect("eligible model");
                if model.endpoint_profile != query.endpoint_profile {
                    return Ok(Some("selected model endpoint profile changed".into()));
                }
                // An upstream auto route is unresolved until the provider responds. It cannot
                // borrow a concrete model's tariff merely because both share a connection.
                if model.endpoint_profile == select::OPEN_ROUTER_PROFILE
                    && crate::ports::router::is_open_router_auto(&model.upstream_model_id)
                {
                    if query.provider_model_id.is_some() {
                        return Ok(Some(
                            "upstream auto model is not resolved at admission".into(),
                        ));
                    }
                } else if query.provider_model_id.as_ref() != Some(&model.upstream_model_id) {
                    return Ok(Some(
                        "concrete upstream identity changed before admission".into(),
                    ));
                }
            }
            AttemptSelection::TierClassifier {
                model_revision,
                account_revision,
                required_capabilities,
            } => {
                let model = tx.router().route_model(&query.catalog_model_id)?;
                let connection = tx.router().connection(&query.connection_id)?;
                if !model.is_some_and(|model| model.revision == *model_revision)
                    || !connection
                        .is_some_and(|connection| connection.account_revision == *account_revision)
                {
                    return Ok(Some(
                        "Low classifier model or billing account changed".into(),
                    ));
                }
                return self.attempt_route_current(
                    tx,
                    session,
                    &AttemptSelection::Conversation {
                        intent: RouteIntent::Tier {
                            tier: TierName::Low,
                        },
                        effort: EffortName::Default,
                        required_capabilities: required_capabilities.clone(),
                        pin: None,
                    },
                    query,
                );
            }
            AttemptSelection::Embedding {
                dimensions,
                upstream_model_id,
                connection_revision,
                registration_digest,
                ..
            } => {
                let connection = tx.router().connection(&query.connection_id)?;
                let eligible = connection.as_ref().is_some_and(|c| {
                    c.enabled
                        && c.lifecycle == "Connected"
                        && c.profile == "Embedding"
                        && c.revision == *connection_revision
                        && *dimensions > 0
                        && *dimensions <= 65536
                        && c.discovered
                            .as_ref()
                            .is_some_and(|models| models.iter().any(|m| m.id == *upstream_model_id))
                        && query.catalog_model_id
                            == super::connections::discovered_model_id(
                                "Embedding",
                                &c.id,
                                upstream_model_id,
                            )
                }) && query.endpoint_profile == "Embedding"
                    && query.provider_model_id.as_ref() == Some(upstream_model_id)
                    && crate::fingerprint::is_sha256_hex(registration_digest);
                if !eligible
                    || tx
                        .router()
                        .cooldowns()?
                        .iter()
                        .any(|c| c.model_id == query.catalog_model_id && c.until_ms > tx.now_ms())
                {
                    return Ok(Some(
                        "embedding model, connection or qualified native space changed".into(),
                    ));
                }
            }
            AttemptSelection::Decision {
                model_revision,
                connection_revision,
                account_revision,
                credential_revision,
                endpoint_digest,
                requirements,
                pooled,
            } => {
                let Some(model) = tx.router().decision_model(&query.catalog_model_id)? else {
                    return Ok(Some("decision model is unavailable".into()));
                };
                let now = tx.now_ms();
                let cooldowns = select::active_cooldowns(&tx.router().cooldowns()?, now);
                let connection = tx.router().connection(&model.connection_id)?;
                let eligible = model.connection_id == query.connection_id
                    && query.endpoint_profile == decision_models::PROFILE
                    && query.provider_model_id.as_ref() == Some(&model.upstream_model_id)
                    && model.revision == *model_revision
                    && connection.is_some_and(|connection| {
                        connection.revision == *connection_revision
                            && connection.account_revision == *account_revision
                            && connection.credential_revision == *credential_revision
                            && crate::fingerprint::sha256_hex(connection.endpoint.as_bytes())
                                == *endpoint_digest
                    })
                    && decisions::supports(&model, requirements, *pooled)?
                    && decision_models::availability(&model, &connections, &cooldowns).is_ok();
                if !eligible {
                    return Ok(Some("decision model does not meet the current question, media or connection constraints".into()));
                }
            }
        }
        Ok(None)
    }

    /// Host-only native accounting seam. It never calls a provider or consumes another routing
    /// cursor; the selected route is rechecked and the journal creates the actual attempt ID.
    pub fn admit_attempt(
        &self,
        tx: &mut dyn WriteTransaction,
        control: &ControlService,
        ctx: &InvocationContext,
        request: &AttemptRequest,
    ) -> Result<Admission, StorageError> {
        self.admit_attempt_with_process(tx, control, ctx, request, None)
    }
    pub(crate) fn admit_attempt_with_process(
        &self,
        tx: &mut dyn WriteTransaction,
        control: &ControlService,
        ctx: &InvocationContext,
        request: &AttemptRequest,
        host_process: Option<&crate::services::usage::accounting::HostProcessIdentity>,
    ) -> Result<Admission, StorageError> {
        let route = tx
            .router()
            .route_request(&request.request_id)?
            .ok_or_else(|| {
                StorageError::InvalidRecord("missing logical inference request".into())
            })?;
        // A retry may use another eligible route, but cannot change the billing lane of
        // a request originally recorded for the retired subscription.
        if is_retired_claude_subscription(&request.query.endpoint_profile)
            || retired_claude_route(tx.router(), &route.model_id, &route.connection_id)?
        {
            return Ok(Admission::SourceChanged(
                CLAUDE_SUBSCRIPTION_RETIRED_TARGET.into(),
            ));
        }
        if let Some(block) = historical_session_block(tx.router(), route.session_id.as_ref())? {
            return Ok(Admission::SourceChanged(block.target().into()));
        }
        if (route.purpose == "Embedding")
            != matches!(
                request.selection.route(),
                AttemptSelection::Embedding { .. }
            )
        {
            return Ok(Admission::SourceChanged(
                "embedding requires its qualified native route".into(),
            ));
        }
        if (route.purpose == "Decision")
            != matches!(request.selection.route(), AttemptSelection::Decision { .. })
        {
            return Ok(Admission::SourceChanged(
                "decision inference requires its current native decision route".into(),
            ));
        }
        if (route.purpose == "TierClassification")
            != matches!(
                request.selection.route(),
                AttemptSelection::TierClassifier { .. }
            )
        {
            return Ok(Admission::SourceChanged(
                "the conversational classifier must target Low directly".into(),
            ));
        }
        if request
            .query
            .provider_model_id
            .as_deref()
            .is_some_and(qualified_adapter::is_qualified_adapter_upstream)
            && request.quote.classification != crate::ports::usage::CostClassification::LocalFree
        {
            return Ok(Admission::SourceChanged(
                qualified_adapter::ADAPTER_REQUIRES_LOCAL_FREE_CONNECTION.into(),
            ));
        }
        crate::services::usage::accounting::admit_attempt(
            tx,
            control,
            self,
            ctx,
            request,
            host_process,
        )
    }
    pub fn mark_attempt_dispatched(
        &self,
        tx: &mut dyn WriteTransaction,
        control: &ControlService,
        id: &Id,
    ) -> Result<Admission, StorageError> {
        let attempt = tx
            .usage()
            .inference_attempt(id)?
            .ok_or_else(|| StorageError::InvalidRecord("unknown accounted attempt".into()))?;
        if attempt.state == crate::ports::storage::AttemptState::Admitted {
            let snapshot = crate::services::usage::accounting::snapshot(&attempt)?;
            if let Some(reason) = self.attempt_route_current(
                tx,
                attempt.session_id.as_ref(),
                &snapshot.selection,
                &snapshot.query,
            )? {
                return Ok(Admission::SourceChanged(reason));
            }
        }
        crate::services::usage::accounting::mark_dispatched(tx, control, id)
    }
}
