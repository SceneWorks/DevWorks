//! Native producer composition. Only trusted host configuration can qualify capabilities/spaces.
use super::{
    schemas::RegisteredSchemas,
    sink::{ProviderResult, ProviderSink, ResultChannel, SourceProvenance},
    source::NativeProviderSource,
};
use crate::usage::UsageRuntime;
use devworks_core::locks::LockExt;
use devworks_core::services::approvals::disclosure;
use devworks_core::{
    context::{InvocationContext, PrincipalKind},
    fingerprint::sha256_hex,
    ports::{
        provider_http::{StreamLimits, StreamingHttp},
        storage::*,
    },
    protocol::{AttemptId, Counter, Id, Revision, provider::*},
    providers::{
        PreparedRequest, RequestIdentity,
        capabilities::{Capabilities, Support},
        encode::{self, PreparationLimits},
        materialize::OwnedMaterials,
    },
    services::{
        artifacts::ArtifactService,
        router::{RequestAdmission, accounting::ReportCategory, connections::ConnectionService},
        usage::{
            accounting::{AttemptEnd, AttemptRequest},
            host::{
                CloseFailure, CloseReport, DriveOutcome, InferenceFrame, OwnedInferenceSink,
                OwnedInferenceSource, WriteFence,
            },
        },
    },
};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(feature = "test-support")]
type FixtureSource = Arc<dyn Fn(&PreparedRequest) -> Box<dyn OwnedInferenceSource> + Send + Sync>;

#[derive(Clone)]
pub struct ProviderComposition {
    pub http: Arc<dyn StreamingHttp>,
    local_runtime: Option<Arc<dyn devworks_core::providers::local::Runtime>>,
    local_worker: Option<Arc<super::local::Worker>>,
    pub(crate) schema_validator: Option<Arc<dyn devworks_core::ports::packages::SchemaValidator>>,
    /// Advanced controls require exact host-qualified model/profile metadata. Basic tool/image
    /// flags and efforts are intersected with the CURRENT registered catalog model facts.
    pub capabilities: Vec<Capabilities>,
    pub embedding_spaces: Vec<EmbeddingRegistration>,
    pub usage_semantics:
        std::collections::BTreeMap<String, devworks_core::services::usage::meter::InputSemantics>,
    pub(crate) instruction_guard: Option<Arc<crate::instruction_guard::InstructionGuard>>,
    #[cfg(feature = "test-support")]
    fixture_source: Option<FixtureSource>,
    /// Local runtime adapter isolation manager (required when dispatching qualified adapter routes).
    pub adapter_runtime: Option<Arc<super::qualified_adapter::AdapterRuntimeManager>>,
}
impl std::fmt::Debug for ProviderComposition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderComposition")
            .field("models", &self.capabilities.len())
            .field("embedding_spaces", &self.embedding_spaces.len())
            .field("has_adapter_runtime", &self.adapter_runtime.is_some())
            .finish_non_exhaustive()
    }
}
impl ProviderComposition {
    pub fn new(http: Arc<dyn StreamingHttp>) -> Self {
        Self {
            http,
            local_runtime: None,
            local_worker: None,
            schema_validator: None,
            capabilities: Vec::new(),
            embedding_spaces: Vec::new(),
            usage_semantics: Default::default(),
            instruction_guard: None,
            #[cfg(feature = "test-support")]
            fixture_source: None,
            adapter_runtime: None,
        }
    }
    /// Only trusted native composition can supply an embedded runtime.
    pub fn with_local_runtime(
        mut self,
        runtime: Arc<dyn devworks_core::providers::local::Runtime>,
    ) -> Self {
        self.local_worker = Some(Arc::new(super::local::Worker::new(runtime.clone())));
        self.local_runtime = Some(runtime);
        self
    }

    pub fn with_adapter_runtime(
        mut self,
        runtime: Arc<super::qualified_adapter::AdapterRuntimeManager>,
    ) -> Self {
        self.adapter_runtime = Some(runtime);
        self
    }
    pub fn with_systemone_validator(
        self,
        validator: Arc<dyn devworks_core::ports::packages::SchemaValidator>,
    ) -> Self {
        self.with_schema_validator(validator)
    }

    pub fn with_schema_validator(
        mut self,
        validator: Arc<dyn devworks_core::ports::packages::SchemaValidator>,
    ) -> Self {
        self.schema_validator = Some(validator);
        self
    }
    /// Host-composed repository source used by direct native provider owners. Boot installs
    /// its registered indexing source automatically.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_repository_source(
        mut self,
        store: Arc<dyn ApplicationStore>,
        source: Arc<dyn devworks_core::ports::indexing::SourceTree>,
    ) -> Self {
        self.instruction_guard = Some(Arc::new(crate::instruction_guard::InstructionGuard::new(
            store,
            Some(source),
        )));
        self
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_skill_source(
        self,
        store: Arc<dyn ApplicationStore>,
        skills: Arc<devworks_core::services::instructions::InstructionService>,
    ) -> Self {
        self.with_instruction_guard(Arc::new(
            crate::instruction_guard::InstructionGuard::new(store, None).with_skills(Some(skills)),
        ))
    }

    #[cfg(feature = "test-support")]
    pub fn with_fixture_source(
        mut self,
        source: impl Fn(&PreparedRequest) -> Box<dyn OwnedInferenceSource> + Send + Sync + 'static,
    ) -> Self {
        self.fixture_source = Some(Arc::new(source));
        self
    }

    pub(crate) fn with_instruction_guard(
        mut self,
        guard: Arc<crate::instruction_guard::InstructionGuard>,
    ) -> Self {
        self.instruction_guard = Some(guard);
        self
    }
}
#[derive(Clone, Debug)]
pub struct EmbeddingRegistration {
    pub space: devworks_core::protocol::data::EmbeddingSpace,
    pub connection_id: Id,
    pub upstream_model_id: String,
    pub capabilities: Capabilities,
}
impl EmbeddingRegistration {
    pub fn digest(&self) -> String {
        // Host-only immutable registration; all support facts (including fixed vs parameter
        // dimensions) participate. Nothing in the wire InferenceSpec can mint this registry.
        sha256_hex(format!("{:?}", self).as_bytes())
    }
}
pub struct NativeProviders {
    pub(crate) managed_decisions: std::sync::OnceLock<std::sync::Weak<super::systemone::SystemOne>>,
    store: Arc<dyn ApplicationStore>,
    artifacts: Arc<ArtifactService>,
    connections: Arc<ConnectionService>,
    usage: Arc<UsageRuntime>,
    schemas: Arc<RegisteredSchemas>,
    composition: ProviderComposition,
    pub(crate) live: Arc<super::live::LiveTurns>,
    pub(crate) package_codecs:
        std::sync::OnceLock<std::sync::Weak<crate::package_host::PackageHost>>,
}
/// Trusted native producer input. Cancellation is operational ownership, never wire authority.
pub type InstructionTargets = Vec<(Id, Vec<String>)>;
pub struct NativeInvocation {
    pub source_fences: Vec<devworks_core::ports::AuthorityFence>,
    /// Host-selected repository targets for this request. `Some` requires an exact stamped set;
    /// `None` is only for native callers that have no selected repository target yet.
    pub instruction_targets: Option<InstructionTargets>,
    pub context: InvocationContext,
    pub logical: RequestAdmission,
    pub category: ReportCategory,
    pub attempt: AttemptRequest,
    pub request: InferenceRequest,
    /// A text-only request made from inside one of this session's dispatching tool calls.
    pub nested: Option<NestedToolInference>,
}
/// The request's output is an artifact; it never enters the transcript or moves the context head.
#[derive(Clone)]
pub struct NestedToolInference {
    pub tool_operation: devworks_core::protocol::OperationId,
    /// The agent's dispatching tool call; `None` for a package invocation a person or an event
    /// handler started, which runs in that person's package inference session.
    pub call: Option<ToolCallKey>,
    pub analysis_request: Option<Id>,
}
pub struct ProviderInvocation {
    pub accounting: DriveOutcome,
    pub result: ProviderResult,
}
pub(crate) struct NativeProduction {
    pub custody: Option<std::sync::Arc<dyn devworks_core::services::usage::host::AttemptCustody>>,
    pub source_fences: Vec<devworks_core::ports::AuthorityFence>,
    pub context: InvocationContext,
    pub logical: RequestAdmission,
    pub category: ReportCategory,
    pub request: AttemptRequest,
    pub source: Box<dyn OwnedInferenceSource>,
    pub sink: Box<dyn OwnedInferenceSink>,
    pub preparation: NativePreparation,
    pub cancellation: Option<Cancellation>,
}
pub(crate) struct NativePreparation {
    disclosure: Option<(disclosure::Request, Arc<OnceLock<Option<Id>>>)>,
    owner: Arc<NativeProviders>,
    request: InferenceRequest,
}
pub(crate) struct QuoteRefresh {
    pub quote: devworks_core::ports::usage::PriceQuote,
    pub price_generation: i64,
    pub override_revision: i64,
    pub connection_revision: i64,
    pub native_effort: Option<devworks_core::providers::effort::NormalizedEffort>,
    pub recorded_selection: Option<devworks_core::services::router::accounting::AttemptSelection>,
}
impl NativePreparation {
    /// `None` means the current protected route was refused before admission.
    pub(crate) fn prepare(
        &self,
        ctx: &InvocationContext,
        logical: &RequestAdmission,
        request: &AttemptRequest,
        cancellation: Option<&Cancellation>,
    ) -> Result<Option<QuoteRefresh>, StorageError> {
        if ctx.principal() != &request.actor_id
            || logical.request_id != request.request_id
            || logical.connection_id != request.query.connection_id
            || logical.model_id != request.query.catalog_model_id
        {
            return Err(StorageError::ScopeDenied);
        }
        let store = self.owner.store.as_ref();
        let (replay, before) = read_snapshot(store, &ReadOptions::default(), |s| {
            let mut replay = None;
            if let Some(route) = s.router().route_request(&request.request_id)? {
                let op = s
                    .operations()
                    .operation(&route.operation_id)?
                    .ok_or(StorageError::ScopeDenied)?;
                if op.args_digest != logical.args_digest {
                    return Err(StorageError::ScopeDenied);
                }
                for journal in &op.attempts {
                    if let Some(row) = s.usage().inference_attempt(&journal.id.0)?
                        && devworks_core::services::usage::accounting::snapshot(&row)?.admission_key
                            == request.admission_key
                    {
                        let captured = devworks_core::services::usage::accounting::snapshot(&row)?;
                        use devworks_core::services::router::accounting::AttemptSelection;
                        let expected = match &captured.selection {
                            AttemptSelection::NativeGeneration { route, .. } => route.as_ref(),
                            selection => selection,
                        };
                        if serde_json::to_value(expected).ok()
                            != serde_json::to_value(&request.selection).ok()
                        {
                            return Err(StorageError::ScopeDenied);
                        }
                        replay = Some(captured);
                        break;
                    }
                }
            }
            Ok((
                replay,
                s.router()
                    .connection(&request.query.connection_id)?
                    .ok_or(StorageError::ScopeDenied)?,
            ))
        })?;
        if let Some(captured) = replay {
            return Ok(Some(QuoteRefresh {
                connection_revision: captured
                    .quote
                    .connection_revision
                    .ok_or(StorageError::ScopeDenied)?,
                quote: captured.quote,
                price_generation: captured.price_generation,
                override_revision: captured.override_revision,
                native_effort: None,
                recorded_selection: Some(captured.selection),
            }));
        }
        if let Some((scope, approval)) = &self.disclosure {
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_millis(u64::from(self.request.options.deadline_ms));
            let id = match disclosure::await_owner(store, ctx, scope, || {
                cancellation.is_some_and(Cancellation::is_cancelled)
                    || self.owner.usage.accounting_fence().is_closed()
                    || std::time::Instant::now() >= deadline
            }) {
                Ok(id) => id,
                Err(StorageError::ScopeDenied | StorageError::Cancelled) => {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            approval.set(id).map_err(|_| StorageError::ScopeDenied)?;
        }
        let parameters = match &self.request.input {
            InferenceInput::Generation { context, .. } => {
                let (bytes, _) = self
                    .owner
                    .artifacts
                    .read_exact(store, ctx, context, 8 * 1024 * 1024)
                    .map_err(crate::turn_error::artifact_read_fault)?;
                let material = serde_json::from_slice::<
                    devworks_core::providers::context::ProviderContext,
                >(&bytes)
                .map_err(|_| invalid("provider context"))?;
                material
                    .validate()
                    .map_err(|_| invalid("provider context"))?;
                Some(material.parameters)
            }
            _ => None,
        };
        if before.profile == "EmbeddedLocal" {
            if !before.local_free
                || before.endpoint != "embedded-local"
                || before.credential_ref.is_some()
                || self.owner.composition.local_runtime.is_none()
            {
                return Err(StorageError::unavailable(
                    Unavailable::UnsupportedRuntime,
                    "embedded local runtime unavailable",
                ));
            }
        } else {
            self.owner
                .connections
                .access(&before.id, None)
                .map_err(|_| {
                    StorageError::unavailable(
                        Unavailable::UnsupportedRuntime,
                        "current provider access unavailable",
                    )
                })?;
        }
        use devworks_core::ports::usage::PriceResolver;
        read_snapshot(store, &ReadOptions::default(), |s| {
            let current = s
                .router()
                .connection(&before.id)?
                .ok_or(StorageError::ScopeDenied)?;
            if current.account_revision != before.account_revision
                || current.endpoint != before.endpoint
                || current.profile != before.profile
                || current.profile != request.query.endpoint_profile
                || !current.enabled
            {
                return Err(StorageError::ScopeDenied);
            }
            let native_effort = if let Some(parameters) = &parameters {
                let context_epoch = match &self.request.input {
                    InferenceInput::Generation { context_epoch, .. } => context_epoch.clone(),
                    _ => Counter::new(0).expect("zero"),
                };
                let binding = NativeBinding {
                    connection_id: current.id.clone(),
                    account_revision: Revision::new(current.account_revision).map_err(invalid)?,
                    endpoint_profile: serde_json::from_value(serde_json::Value::String(
                        current.profile.clone(),
                    ))
                    .map_err(|_| invalid("endpoint profile"))?,
                    model_id: request.query.catalog_model_id.clone(),
                    context_epoch,
                };
                let model = s.router().route_model(&request.query.catalog_model_id)?;
                let upstream = super::wire_model::registered_upstream(
                    &current,
                    model.as_ref(),
                    &request.query,
                )?;
                let caps = self.owner.capabilities(
                    &self.request,
                    &binding,
                    &current,
                    model,
                    &upstream,
                    &request.selection,
                )?;
                Some(
                    devworks_core::providers::effort::normalize_effort(
                        parameters,
                        &self.request.options,
                        &caps,
                    )
                    .map_err(|error| {
                        invalid(format!("native effort is not qualified: {error:?}"))
                    })?,
                )
            } else {
                None
            };
            Ok(Some(QuoteRefresh {
                quote: devworks_core::services::prices::CatalogPriceResolver
                    .quote(s, &request.query)?,
                price_generation: s.usage().price_revision()?,
                override_revision: s
                    .usage()
                    .price_override_revision(&request.query.catalog_model_id)?,
                connection_revision: current.revision,
                native_effort,
                recorded_selection: None,
            }))
        })
    }
}
impl NativeProviders {
    pub(crate) fn adapter_build(
        &self,
    ) -> Result<
        &devworks_core::services::router::qualified_adapter::InstalledBuildIdentity,
        StorageError,
    > {
        self.composition
            .adapter_runtime
            .as_ref()
            .map(|manager| manager.installed_build())
            .ok_or_else(|| {
                StorageError::InvalidRecord("The qualified adapter runtime is unavailable".into())
            })
    }

    pub fn new(
        store: Arc<dyn ApplicationStore>,
        artifacts: Arc<ArtifactService>,
        connections: Arc<ConnectionService>,
        usage: Arc<UsageRuntime>,
        schemas: Arc<RegisteredSchemas>,
        composition: ProviderComposition,
    ) -> Arc<Self> {
        if let Some(runtime) = composition.local_runtime.clone() {
            connections.install_embedded_catalog(Arc::new(move |id| runtime.profile(id).is_ok()));
        }
        Arc::new(Self {
            store,
            artifacts,
            connections,
            usage,
            schemas,
            composition,
            live: Arc::new(super::live::LiveTurns::default()),
            package_codecs: Default::default(),
            managed_decisions: Default::default(),
        })
    }
    fn local_worker(&self) -> Result<&Arc<super::local::Worker>, StorageError> {
        self.composition.local_worker.as_ref().ok_or_else(|| {
            StorageError::unavailable(
                Unavailable::UnsupportedRuntime,
                "embedded local runtime unavailable",
            )
        })
    }

    #[cfg(feature = "test-support")]
    pub fn hold_fixture_local_slots(
        &self,
        count: usize,
    ) -> Result<impl Send + use<>, StorageError> {
        let worker = self.local_worker()?;
        (0..count)
            .map(|_| worker.reserve().map_err(|refusal| refusal.storage()))
            .collect::<Result<Vec<_>, _>>()
    }

    #[cfg(feature = "test-support")]
    pub fn fixture_local_waiters(&self) -> usize {
        self.composition
            .local_worker
            .as_ref()
            .map_or(0, |worker| worker.waiting())
    }

    pub(crate) fn stop_local_worker(&self) -> Option<tokio::sync::watch::Receiver<Option<bool>>> {
        self.composition
            .local_worker
            .as_ref()
            .map(|worker| worker.stop())
    }

    pub(crate) fn verify_instruction_material(
        &self,
        ctx: &InvocationContext,
        context: &devworks_core::protocol::provider::ArtifactRef,
        targets: Option<&[(Id, Vec<String>)]>,
    ) -> Result<
        Option<devworks_core::services::evals::skill_delivery::SkillEligibility>,
        crate::instruction_guard::InstructionMaterialError,
    > {
        self.verify_material(ctx, context, targets, false)
    }
    fn verify_material(
        &self,
        ctx: &InvocationContext,
        context: &devworks_core::protocol::provider::ArtifactRef,
        targets: Option<&[(Id, Vec<String>)]>,
        scoped_skills: bool,
    ) -> Result<
        Option<devworks_core::services::evals::skill_delivery::SkillEligibility>,
        crate::instruction_guard::InstructionMaterialError,
    > {
        let Some(guard) = &self.composition.instruction_guard else {
            return Ok(None);
        };
        let bytes = self
            .artifacts
            .read_exact(self.store.as_ref(), ctx, context, 8 * 1024 * 1024)
            .map_err(crate::turn_error::artifact_read_fault)?
            .0;
        let material: devworks_core::providers::context::ProviderContext =
            serde_json::from_slice(&bytes).map_err(|_| invalid("provider instruction context"))?;
        guard.verify_scoped(ctx, &material, targets, scoped_skills)
    }
    fn verify_instruction_context(
        &self,
        ctx: &InvocationContext,
        request: &InferenceRequest,
        attempt: &StoredInferenceAttempt,
        targets: Option<&[(Id, Vec<String>)]>,
        scoped_skills: bool,
    ) -> Result<
        Option<devworks_core::services::evals::skill_delivery::SkillEligibility>,
        StorageError,
    > {
        if matches!(request.purpose, InferencePurpose::Dreaming) {
            // The Dreaming owner freezes its two instruction revisions in the sweep.
            return Ok(None);
        }
        // Host-owned isolated trials receive only their frozen evaluation context.
        // Never append the operator's current skill catalog to a trial.
        if let InferenceInput::Generation {
            context,
            session_id,
            tools,
            ..
        } = &request.input
            && let Attribution::Service {
                operation_id,
                project_id: Some(project),
            } = &request.attribution
            && ctx.principal_kind() == PrincipalKind::Human
            && ctx.project_id() == Some(project)
            && ctx.invocation_id() == &operation_id.0
            && ctx.session_id() == Some(session_id)
            && session_id == &devworks_core::services::evals::runs::usage_session(&operation_id.0)
            && let Some(ordinary) = read_snapshot(
                self.store.as_ref(),
                &ReadOptions::default(),
                |read| {
                    let mut ordinary = false;
                    let owned = match read.evals().eval_evidence(
                        project,
                        &operation_id.0,
                        "optimization/plan-v1",
                    )? {
                        Some(row) => {
                            row["contract"]["owner"] == serde_json::json!(ctx.principal())
                                && row["run"] == serde_json::json!(operation_id.0)
                        }
                        None => {
                            if let Some(plan) = read.evals().eval_evidence(
                                project,
                                &operation_id.0,
                                "optimization/interaction-plan-v1",
                            )? {
                                plan["owner"] == serde_json::json!(ctx.principal())
                                    && plan["project"] == serde_json::json!(project)
                                    && plan["experiment"] == serde_json::json!(operation_id.0)
                                    && read.running_image().is_some_and(|producer| {
                                        plan["routes"]["producer"] == serde_json::json!(producer)
                                    })
                                    && matches!(&request.options.selection,
                                        ModelSelection::Model { model_id } if
                                            ["base", "adapter"].into_iter().any(|arm|
                                                plan["routes"][arm].as_str() == Some(model_id.as_str())
                                            )
                                    )
                            } else if crate::evals::runs::optimization::authorized_policy_comparison_attempt(
                                read, ctx, project, &operation_id.0, request, attempt,
                            )? {
                                true
                            } else {
                                ordinary = crate::evals::runs::owns_isolated_suite_trial(
                                    read,
                                    ctx,
                                    operation_id,
                                    &request.options.selection,
                                )?;
                                ordinary
                                    || crate::evals::rollout_capture::optimized::authorized_draw(
                                        read,
                                        ctx,
                                        project,
                                        &operation_id.0,
                                    )?
                            }
                        }
                    };
                    Ok((owned
                        && read.sessions().session(session_id)?.is_some_and(|s| {
                            crate::package_host::inference::is_evaluation_session(
                                &s,
                                ctx,
                                operation_id,
                            )
                        }))
                    .then_some(ordinary))
                },
            )?
        {
            let (bytes, source) = self
                .artifacts
                .read_exact(self.store.as_ref(), ctx, context, 8 * 1024 * 1024)
                .map_err(crate::turn_error::artifact_read_fault)?;
            let material: devworks_core::providers::context::ProviderContext =
                serde_json::from_slice(&bytes).map_err(|_| StorageError::ScopeDenied)?;
            let mut provenance = serde_json::json!({"kind":"EvaluationContext","sessionId":session_id,
                "suiteOperationId":operation_id,"requestId":request.request_id});
            if ordinary {
                let binding = &source["derived"]["suiteTrial"];
                if !read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
                    crate::trials::native::verify_ordinary_suite_trial(read, ctx, request, binding)
                })? {
                    return Err(StorageError::ScopeDenied);
                }
                provenance["suiteTrial"] = binding.clone();
            }
            if !tools.is_empty()
                || targets.is_none_or(|t| !t.is_empty())
                || ctx.root_id().is_some()
                || ctx.worktree().is_some()
                || material.validate().is_err()
                || !material.instruction_stamps.is_empty()
                || material.skill_stamp.is_some()
                || material.lesson_stamp.is_some()
                || source["principalKind"] != "Host"
                || source["producedBy"].as_str() != Some(self.store.info().host_actor.0.as_str())
                || source["derived"] != provenance
            {
                return Err(StorageError::ScopeDenied);
            }
            return Ok(None);
        }
        if let InferenceInput::Generation { context, .. } = &request.input {
            self.verify_material(ctx, context, targets, scoped_skills)
                .map_err(StorageError::from)
        } else {
            Ok(None)
        }
    }
    /// Explicit host-qualified declarations, including Unknown support. Every request still
    /// intersects these with the CURRENT registered model/profile/account and current policy.
    pub fn capability_registrations(&self) -> &[Capabilities] {
        &self.composition.capabilities
    }
    /// Host-only change notifications for the live preview.
    pub fn subscribe_text_previews(&self) -> tokio::sync::watch::Receiver<u64> {
        self.live.subscribe()
    }

    /// A fail-closed preview read for hosts that do not surface read errors.
    pub fn text_preview(&self, session: &Id) -> Option<super::live::LiveTurn> {
        self.try_text_preview(session).ok().flatten()
    }

    /// Trusted native UI read only. The host must authorize the session under its current
    /// user context before serving this preview; generic gateway/tools cannot publish it.
    /// A failed storage read leaves the candidate in memory so a later read can verify it.
    pub fn try_text_preview(
        &self,
        session: &Id,
    ) -> Result<Option<super::live::LiveTurn>, StorageError> {
        self.read_text_preview(session)?.outcome.into_result()
    }

    /// Captures the revision together with the candidate, including when checking it fails.
    pub fn read_text_preview(
        &self,
        session: &Id,
    ) -> Result<super::live::PreviewRead, StorageError> {
        use super::live::{PreviewHandover, PreviewOutcome, PreviewRead};
        if self.usage.accounting_fence().is_closed() {
            self.live.clear();
            return Ok(PreviewRead {
                revision: 0,
                outcome: PreviewOutcome::Denied,
            });
        }
        self.usage.accounting_fence().publication(|| {
            let (revision, candidate) = self.live.capture(session);
            let Some(preview) = candidate else {
                return Ok(PreviewRead {
                    revision,
                    outcome: PreviewOutcome::Current(None),
                });
            };
            let current = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
                let Some(current) = read.sessions().session(session)? else {
                    return Ok(false);
                };
                let Some(attempt) = read.usage().inference_attempt(&preview.attempt_id.0)? else {
                    return Ok(false);
                };
                Ok(!current.closed()
                    && current.context_epoch == preview.context_epoch
                    && attempt.session_id.as_ref() == Some(session)
                    && if preview.finalized_through.is_some() {
                        matches!(
                            attempt.state,
                            AttemptState::Dispatched | AttemptState::Settled
                        )
                    } else {
                        attempt.state == AttemptState::Dispatched
                    })
            });
            let outcome = match current {
                Ok(true) => PreviewOutcome::Current(Some(preview)),
                Ok(false) => {
                    self.live.discard_snapshot(&preview);
                    PreviewOutcome::Denied
                }
                Err(error) => {
                    let handover = match error {
                        StorageError::Busy | StorageError::ViewUnavailable => {
                            PreviewHandover::from_turn(&preview)
                        }
                        _ => None,
                    };
                    PreviewOutcome::Failed { error, handover }
                }
            };
            Ok(PreviewRead { revision, outcome })
        })
    }
    pub fn schemas(&self) -> &Arc<RegisteredSchemas> {
        &self.schemas
    }
    pub async fn produce(
        self: &Arc<Self>,
        context: InvocationContext,
        logical: RequestAdmission,
        category: ReportCategory,
        attempt: AttemptRequest,
        request: InferenceRequest,
    ) -> Result<ProviderInvocation, StorageError> {
        self.produce_cancellable(
            NativeInvocation {
                source_fences: Vec::new(),
                instruction_targets: None,
                context,
                logical,
                category,
                attempt,
                request,
                nested: None,
            },
            None,
        )
        .await
    }
    /// An actual originating query/job cancellation joins the same owned producer token.
    /// Dropping the caller's future still never drops source custody or resends a request.
    pub async fn produce_cancellable(
        self: &Arc<Self>,
        invocation: NativeInvocation,
        cancellation: Option<Cancellation>,
    ) -> Result<ProviderInvocation, StorageError> {
        self.produce_with_custody(invocation, cancellation, None)
            .await
    }

    pub(crate) async fn produce_tool_window(
        self: &Arc<Self>,
        invocation: NativeInvocation,
        cancellation: Option<Cancellation>,
        intermediate: bool,
    ) -> Result<ProviderInvocation, StorageError> {
        self.produce_with_private_dreaming(
            invocation,
            cancellation,
            None,
            None,
            Some(intermediate),
            None,
        )
        .await
    }

    pub(crate) async fn produce_with_custody(
        self: &Arc<Self>,
        invocation: NativeInvocation,
        cancellation: Option<Cancellation>,
        custody: Option<Arc<dyn devworks_core::services::usage::host::AttemptCustody>>,
    ) -> Result<ProviderInvocation, StorageError> {
        self.produce_evaluation_with_custody(invocation, cancellation, custody, None)
            .await
    }

    pub(crate) async fn produce_evaluation_with_custody(
        self: &Arc<Self>,
        invocation: NativeInvocation,
        cancellation: Option<Cancellation>,
        custody: Option<Arc<dyn devworks_core::services::usage::host::AttemptCustody>>,
        cache: Option<&crate::trials::native::FrozenTrialCache>,
    ) -> Result<ProviderInvocation, StorageError> {
        self.produce_with_private_dreaming(invocation, cancellation, None, custody, None, cache)
            .await
    }

    pub(crate) async fn produce_dreaming(
        self: &Arc<Self>,
        invocation: NativeInvocation,
        cancellation: Cancellation,
        lease: devworks_core::services::dreaming::SweepLease,
    ) -> Result<ProviderInvocation, StorageError> {
        self.produce_with_private_dreaming(
            invocation,
            Some(cancellation),
            Some(lease),
            None,
            None,
            None,
        )
        .await
    }

    async fn produce_with_private_dreaming(
        self: &Arc<Self>,
        invocation: NativeInvocation,
        cancellation: Option<Cancellation>,
        dream_lease: Option<devworks_core::services::dreaming::SweepLease>,
        custody: Option<Arc<dyn devworks_core::services::usage::host::AttemptCustody>>,
        agent_tool_window: Option<bool>,
        trial_cache: Option<&crate::trials::native::FrozenTrialCache>,
    ) -> Result<ProviderInvocation, StorageError> {
        let dreaming = dream_lease.is_some();
        let NativeInvocation {
            source_fences,
            instruction_targets,
            context,
            mut logical,
            category,
            mut attempt,
            mut request,
            nested,
        } = invocation;
        if cancellation
            .as_ref()
            .is_some_and(Cancellation::is_cancelled)
        {
            return Err(StorageError::Cancelled);
        }
        if dreaming != matches!(request.purpose, InferencePurpose::Dreaming)
            || (dreaming && logical.purpose != devworks_core::services::router::Purpose::Enrichment)
        {
            return Err(StorageError::ScopeDenied);
        }
        if let Some(lease) = &dream_lease {
            let InferenceInput::Generation {
                session_id, tools, ..
            } = &request.input
            else {
                return Err(StorageError::ScopeDenied);
            };
            if !matches!(&request.attribution, Attribution::Service { operation_id, project_id }
                    if operation_id == &lease.operation().id && project_id.as_ref() == context.project_id())
                || session_id != context.session_id().unwrap_or(&lease.operation().id.0)
                || logical.session_id.as_ref() != context.session_id()
                || request.options.output_schema.is_some()
                || tools.is_empty()
                || tools.iter().any(|tool| {
                    devworks_core::services::dreaming::DreamTools::frozen()
                        .resolve(tool)
                        .is_err()
                })
            {
                return Err(StorageError::ScopeDenied);
            }
        }
        request.validate().map_err(invalid)?;
        if let InferenceInput::Generation {
            response_headroom_tokens,
            ..
        } = &request.input
            && attempt.output_headroom < response_headroom_tokens.get()
        {
            // The router's reserve must cover the headroom actually sent to the endpoint.
            return Err(StorageError::ScopeDenied);
        }
        if let InferenceInput::Generation { tools, .. } = &mut request.input {
            tools.sort_by(|a, b| {
                a.capability_id
                    .as_str()
                    .cmp(b.capability_id.as_str())
                    .then_with(|| a.wire_name.cmp(&b.wire_name))
            });
            if !dreaming {
                let mut selected_aliases = Vec::new();
                let is_native_alias =
                    |id: &str| crate::native_aliases::Alias::from_capability(id).is_some();
                if tools
                    .iter()
                    .any(|tool| is_native_alias(tool.capability_id.as_str()))
                {
                    selected_aliases.extend(
                        self.schemas
                            .selected_builtins(&context)?
                            .into_iter()
                            .filter(|tool| is_native_alias(tool.capability_id.as_str())),
                    );
                }
                if tools
                    .iter()
                    .any(|tool| tool.capability_id.as_str().starts_with("mcp/"))
                {
                    selected_aliases.extend(self.schemas.selected_mcp_tools(&context)?);
                }
                if tools.iter().any(|tool| {
                    let id = tool.capability_id.as_str();
                    !id.starts_with("mcp/")
                        && !is_native_alias(id)
                        && super::schemas::builtin_operation(id).is_none()
                }) {
                    selected_aliases.extend(self.schemas.selected_package_tools(&context)?);
                }
                if tools.iter().any(|tool| {
                    self.schemas
                        .builtin_binding(&tool.capability_id, &tool.input_schema)
                        .is_none()
                        && !selected_aliases.iter().any(|selected| {
                            selected.capability_id == tool.capability_id
                                && selected.wire_name == tool.wire_name
                                && selected.input_schema.schema_id == tool.input_schema.schema_id
                                && selected.input_schema.revision == tool.input_schema.revision
                                && selected.input_schema.sha256 == tool.input_schema.sha256
                        })
                }) {
                    // An alias needs a durable dispatcher and its exact current selection, including
                    // the wire name and schema.
                    return Err(StorageError::unavailable(
                        Unavailable::UnsupportedRuntime,
                        "external tool dispatch is unavailable",
                    ));
                }
            }
        }
        use devworks_core::services::router::Purpose;
        let compaction = matches!(request.purpose, InferencePurpose::Compaction);
        let vision = matches!(request.purpose, InferencePurpose::Vision);
        let classification = matches!(
            logical.purpose,
            devworks_core::services::router::Purpose::TierClassification
        );
        let managed_tools = custody.is_some()
            && nested.is_some()
            && !classification
            && !compaction
            && matches!(&request.input,InferenceInput::Generation{tools,..} if !tools.is_empty());
        let detached = compaction || vision || classification || dreaming || nested.is_some();
        if compaction != (logical.purpose == Purpose::Compaction)
            || vision != (logical.purpose == Purpose::Vision)
            || (detached
                && !dreaming
                && !managed_tools
                && !matches!(&request.input, InferenceInput::Generation { tools, .. } if tools.is_empty()))
            || ((compaction || vision) && nested.is_some())
            || (classification
                && (!matches!(request.purpose, InferencePurpose::Semantic)
                    || (nested.is_some() && custody.is_none())
                    || logical.pin_id.is_some()))
        {
            return Err(StorageError::ScopeDenied);
        }
        if vision {
            let Attribution::Service {
                operation_id,
                project_id,
            } = &request.attribution
            else {
                return Err(StorageError::ScopeDenied);
            };
            let InferenceInput::Generation {
                session_id,
                requires_images: true,
                ..
            } = &request.input
            else {
                return Err(StorageError::ScopeDenied);
            };
            // The service operation addresses a detached request without a conversation.
            // Its actual session, when present, remains attached to accounting and authority.
            if project_id.as_ref() != context.project_id()
                || logical.session_id.as_ref() != context.session_id()
                || session_id != context.session_id().unwrap_or(&operation_id.0)
                || !source_fences.iter().any(|fence| {
                    matches!(
                        fence,
                        devworks_core::ports::AuthorityFence::DocumentIndex { .. }
                    )
                })
                || !source_fences.iter().any(|fence| {
                    matches!(
                        fence,
                        devworks_core::ports::AuthorityFence::DocumentVision { .. }
                    )
                })
            {
                return Err(StorageError::ScopeDenied);
            }
        }
        let mut reusable_head = None;
        let mut scoped_skills = false;
        if (context.assignment_id().is_some() || !source_fences.is_empty())
            && let (Some(project), InferenceInput::Generation { context: input, .. }) =
                (context.project_id(), &request.input)
        {
            let scoped = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |r| {
                crate::evals::scoped_role::lookup(
                    r.evals(),
                    project,
                    &request.request_id,
                    &source_fences,
                )
            })?;
            if let Some(row) = scoped {
                if row.material != *input || nested.is_some() || context.assignment_id().is_none() {
                    return Err(StorageError::ScopeDenied);
                }
                reusable_head = Some(row.head);
                scoped_skills = source_fences
                    .iter()
                    .any(|f| matches!(f, devworks_core::ports::AuthorityFence::ScopedSkill { .. }));
            } else if source_fences.iter().any(|f| {
                matches!(
                    f,
                    devworks_core::ports::AuthorityFence::ScopedRole { .. }
                        | devworks_core::ports::AuthorityFence::ScopedSkill { .. }
                        | devworks_core::ports::AuthorityFence::ScopedLesson { .. }
                ) || (!dreaming
                    && matches!(
                        f,
                        devworks_core::ports::AuthorityFence::GuardedMaterial { .. }
                    ))
            }) {
                return Err(StorageError::ScopeDenied);
            }
        }
        let mut turn_start_sequence = None;
        let mut context_head_fence = None;
        if let InferenceInput::Generation {
            session_id,
            context: source,
            ..
        } = &request.input
            && !vision
            && !dreaming
        {
            let owner = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
                read.sessions()
                    .session(session_id)?
                    .map(|session| session.agent_id)
                    .ok_or(StorageError::ScopeDenied)
            })?;
            if owner != *context.principal() || context.session_id() != Some(session_id) {
                // A host-origin request cannot borrow an agent session to bypass its role and
                // shared tool selection before the provider sees a tool schema.
                return Err(StorageError::ScopeDenied);
            }
            if let Some(nested) = &nested {
                self.require_dispatching_call(&context, session_id, nested)?;
            } else if !detached {
                let fence = crate::tool_turn::require_current_head_for_new_request(
                    self.store.as_ref(),
                    &context,
                    session_id,
                    &request.request_id,
                    reusable_head.as_ref().unwrap_or(source),
                )?;
                // Capture before dispatch. Even an empty completion must have a cursor, and a
                // concurrent redirect must be visible when continuation scans this turn.
                turn_start_sequence = Some(fence.input_sequence.unwrap_or(fence.sequence));
                context_head_fence = Some(fence);
            }
        }
        if let ModelSelection::Model { model_id } = &request.options.selection
            && model_id != &attempt.query.catalog_model_id
        {
            return Err(StorageError::ScopeDenied);
        }

        let mut logical_input =
            serde_json::to_value(&request).map_err(|_| invalid("provider request JSON"))?;
        if classification {
            // The classifier's logical input is the sealed material and chosen candidate.
            // Control and policy generations are current admission fences on each attempt.
            let fields = logical_input
                .as_object_mut()
                .ok_or_else(|| invalid("classifier request JSON"))?;
            for field in [
                "authorityRevision",
                "controlGeneration",
                "instructionRevision",
                "cancellationRevision",
            ] {
                fields.remove(field);
            }
        }
        if let Some(cache) = trial_cache {
            if context.principal_kind() != PrincipalKind::Human
                || context.project_id().is_none()
                || !nested
                    .as_ref()
                    .is_some_and(|n| n.call.is_none() && n.analysis_request.is_none())
                || !matches!(&request.input, InferenceInput::Generation {tools,..} if tools.is_empty())
            {
                return Err(StorageError::ScopeDenied);
            }
            logical_input["frozenTrialCache"] = serde_json::json!(cache.revision());
        }
        logical.args_digest = devworks_core::fingerprint::canonical_digest(&logical_input)
            .map_err(|_| invalid("provider request canonical JSON"))?;
        if request.request_id != logical.request_id || request.request_id != attempt.request_id {
            return Err(StorageError::ScopeDenied);
        }
        if let InferenceInput::Generation { session_id, .. } = &request.input
            && nested.is_none()
            && !vision
            && !dreaming
            && !crate::tool_turn::pending_calls(self.store.as_ref(), &context, session_id)?
                .is_empty()
        {
            // A fresh generation cannot skip an earlier unanswered tool call by supplying a
            // context that omits it. The original request remains replayable so its durable
            // calls can be dispatched and reconciled after a restart.
            let replay = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
                let Some(route) = read.router().route_request(&request.request_id)? else {
                    return Ok(false);
                };
                let operation = read
                    .operations()
                    .operation(&route.operation_id)?
                    .ok_or(StorageError::ScopeDenied)?;
                for journal in &operation.attempts {
                    if let Some(stored) = read.usage().inference_attempt(&journal.id.0)?
                        && stored.request_id == request.request_id
                        && stored.session_id.as_ref() == Some(session_id)
                        && devworks_core::services::usage::accounting::snapshot(&stored)?
                            .admission_key
                            == attempt.admission_key
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            })?;
            if !replay {
                return Err(StorageError::unavailable(
                    Unavailable::UnsupportedRuntime,
                    "new generation waits for earlier unanswered tool calls",
                ));
            }
        }
        if let InferenceInput::Generation {
            session_id,
            context: request_context,
            context_epoch,
            ..
        } = &request.input
            && context_epoch.get() > 0
            && !classification
            && nested.is_none()
            && !vision
            && !dreaming
        {
            // The epoch is host-published provenance, not a guess from a cache miss. Record
            // its reason on the attributed attempt without copying prompt or tool material.
            let epoch = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
                read.sessions()
                    .epoch(session_id, context_epoch.get())?
                    .ok_or(StorageError::ScopeDenied)
            })?;
            let published: devworks_core::protocol::provider::ArtifactRef =
                serde_json::from_value(epoch.context)
                    .map_err(|error| invalid(error.to_string()))?;
            let request_context = reusable_head.as_ref().unwrap_or(request_context);
            if published.artifact_id != request_context.artifact_id
                || published.version_id != request_context.version_id
                || published.sha256 != request_context.sha256
                || published.byte_length != request_context.byte_length
                || published.media_type != request_context.media_type
            {
                crate::context_epoch::verify_descendant(
                    self.store.as_ref(),
                    &self.artifacts,
                    &context,
                    session_id,
                    request_context,
                    &published,
                    context_epoch.get(),
                    &attempt.query.connection_id,
                    &attempt.query.catalog_model_id,
                    &attempt.query.endpoint_profile,
                    compaction,
                )?;
            }
            if attempt.cache_diagnostics.len() >= 128 {
                return Err(StorageError::ScopeDenied);
            }
            attempt.cache_diagnostics.push(
                devworks_core::protocol::records::UsageCacheDiagnostic {
                    kind: devworks_core::protocol::support::BoundedText(
                        "ContextEpochChanged".into(),
                    ),
                    inferred: false,
                    detail: Some(devworks_core::protocol::support::BoundedText(epoch.reason)),
                    source_revision: Some(Revision::new(context_epoch.get()).map_err(invalid)?),
                },
            );
        }
        if let InferenceInput::Generation { tools, .. } = &request.input {
            if attempt.cache_diagnostics.len() < 128 {
                attempt.cache_diagnostics.push(
                    devworks_core::protocol::records::UsageCacheDiagnostic {
                        kind: devworks_core::protocol::support::BoundedText(
                            "InstructionRevision".into(),
                        ),
                        inferred: false,
                        detail: None,
                        source_revision: Some(request.instruction_revision.clone()),
                    },
                );
            }
            // This is the requested alias/schema-reference set, not a claim that the provider
            // reused its materialized prefix or reported a cache hit.
            let aliases = devworks_core::jcs::canonicalize(
                &serde_json::to_value(tools).map_err(|_| invalid("tool alias set"))?,
            )
            .map_err(|_| invalid("canonical tool alias set"))?;
            if attempt.cache_diagnostics.len() < 128 {
                attempt.cache_diagnostics.push(
                    devworks_core::protocol::records::UsageCacheDiagnostic {
                        kind: devworks_core::protocol::support::BoundedText(
                            "RequestedToolAliasDigest".into(),
                        ),
                        inferred: false,
                        detail: Some(devworks_core::protocol::support::BoundedText(sha256_hex(
                            aliases.as_bytes(),
                        ))),
                        source_revision: None,
                    },
                );
            }
        }
        if attempt.query.provider_model_id.as_deref().is_some_and(
            devworks_core::services::router::qualified_adapter::is_qualified_adapter_upstream,
        ) {
            let record = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
                let model = read
                    .router()
                    .route_model(&attempt.query.catalog_model_id)?
                    .ok_or(StorageError::ScopeDenied)?;
                let conn = read.router().connection(&attempt.query.connection_id)?;
                match devworks_core::services::router::qualified_adapter::verify_catalog_adapter_eligibility(
                    &model,
                    conn.as_ref(),
                    read.history(),
                ) {
                    Ok(Some(rec)) => Ok(rec),
                    Ok(None) => Err(StorageError::ScopeDenied),
                    Err(code) => Err(StorageError::InvalidRecord(code.into())),
                }
            })?;
            for (kind, value) in [
                ("QualifiedAdapterRouteDigest", record.route_digest.as_str()),
                ("QualifiedAdapterDigest", record.adapter_digest.as_str()),
                ("QualifiedAdapterBuildTier", record.build_tier.as_str()),
                (
                    "QualifiedAdapterServingMatrixEntry",
                    record.serving_matrix_entry_id.as_str(),
                ),
                (
                    "QualifiedAdapterD5ReportDigest",
                    record.d5_report_digest.as_str(),
                ),
                (
                    "QualifiedAdapterInstalledBuildDigest",
                    record.installed_build_digest.as_str(),
                ),
                (
                    "QualifiedAdapterInstalledBuildQualificationDigest",
                    record.installed_build_qualification_digest.as_str(),
                ),
                (
                    "QualifiedAdapterCapabilityWitnessSetDigest",
                    record.capability_witness_set_digest.as_str(),
                ),
            ] {
                if attempt.cache_diagnostics.len() < 128 {
                    attempt.cache_diagnostics.push(
                        devworks_core::protocol::records::UsageCacheDiagnostic {
                            kind: devworks_core::protocol::support::BoundedText(kind.into()),
                            inferred: false,
                            detail: Some(devworks_core::protocol::support::BoundedText(
                                value.into(),
                            )),
                            source_revision: None,
                        },
                    );
                }
            }
        }
        use devworks_core::services::usage::meter::InputSemantics;
        attempt.pricing.input_semantics = self
            .composition
            .usage_semantics
            .get(attempt.query.catalog_model_id.as_str())
            .copied()
            .unwrap_or(match attempt.query.endpoint_profile.as_str() {
                "AnthropicMessages" | "ClaudeSubscriptionMessages" => InputSemantics::Disjoint,
                // The embedding codec's prompt_tokens is total input; this profile has no
                // cache sub-buckets to subtract. Actual usage remains provider-reported.
                "Embedding"
                | "OpenAiResponses"
                | "CodexSubscriptionResponses"
                | "OpenRouterChat"
                | "EmbeddedLocal" => InputSemantics::Inclusive,
                _ => InputSemantics::Unknown,
            });
        if attempt.query.endpoint_profile == "EmbeddedLocal" {
            attempt.pricing.cache_read_possible = true;
            attempt.pricing.cache_write_possible = false;
        }
        let shared = Arc::new(Mutex::new(None));
        let result = Arc::new(Mutex::new(ProviderResult::default()));
        let disclosure = context
            .session_id()
            .or(logical.session_id.as_ref())
            .map(|session| {
                (
                    disclosure::Request {
                        session: session.clone(),
                        destination: disclosure::Destination::Provider {
                            connection: logical.connection_id.clone(),
                            model: logical.model_id.clone(),
                        },
                        purpose: logical.purpose.as_str().into(),
                        conversation_intent: attempt.selection.conversation_intent().cloned(),
                        input_digest: devworks_core::fingerprint::canonical_digest_or_text(
                            &serde_json::json!([
                                request.input,
                                request.options,
                                request.attribution
                            ]),
                        ),
                        intent: {
                            let mut intent=serde_json::json!({"request":logical.request_id,"selection":attempt.selection});
                            if reusable_head.is_some() && let InferenceInput::Generation{context:input,..}=&request.input{
                                intent["scopedRevisions"]=serde_json::json!(source_fences);
                                intent["contextDigest"]=serde_json::json!(input.sha256);
                            }
                            intent
                        },
                    },
                    Arc::new(OnceLock::new()),
                )
            });
        let source = LazySource {
            trial_cache: trial_cache.is_some(),
            scoped_skills,
            disclosure: disclosure.clone(),
            custody: custody.clone(),
            owner: self.clone(),
            context: context.clone(),
            request: request.clone(),
            shared: shared.clone(),
            result: result.clone(),
            inner: None,
            adapter_lease: None,
            source_fences: source_fences.clone(),
            context_head_fence,
            instruction_targets: instruction_targets.clone(),
            agent_turn: agent_tool_window.is_some(),
            dream_reserve_input: dreaming.then_some(attempt.input_tokens),
            dream_lease,
        };
        let sink = LazySink {
            reusable_head,
            owner: self.clone(),
            context: context.clone(),
            request: request.clone(),
            document_index: source_fences.iter().find_map(|fence| match fence {
                devworks_core::ports::AuthorityFence::DocumentIndex { run, generation } => {
                    Some((run.clone(), *generation))
                }
                _ => None,
            }),
            document_vision_witness: source_fences.iter().find_map(|fence| match fence {
                devworks_core::ports::AuthorityFence::DocumentVision { settings_witness } => {
                    Some(settings_witness.clone())
                }
                _ => None,
            }),
            instruction_targets,
            shared,
            result: result.clone(),
            turn_start_sequence,
            managed_tools,
            private_route_health: custody.is_some(),
            intermediate: agent_tool_window.unwrap_or(false),
            detached,
            inner: None,
        };
        let request_id = logical.request_id.clone();
        let admission_key = attempt.admission_key.clone();
        let accounting = self
            .usage
            .produce_native(NativeProduction {
                custody,
                source_fences,
                cancellation,
                context,
                logical,
                category,
                request: attempt,
                source: Box::new(source),
                sink: Box::new(sink),
                preparation: NativePreparation {
                    disclosure,
                    owner: self.clone(),
                    request,
                },
            })
            .await?;
        let result = if matches!(accounting, DriveOutcome::AlreadyDispatched) {
            let result = self.recorded_result(&request_id, &admission_key)?;
            if let Some(error) = result.local_refusal() {
                return Err(error);
            }
            result
        } else {
            result.locked().clone()
        };
        Ok(ProviderInvocation { accounting, result })
    }
    /// The nested request's tool call must still be dispatching for this principal and session.
    /// A person's or event handler's package invocation has no tool call: its session must be
    /// that person's package inference session.
    fn require_dispatching_call(
        &self,
        context: &InvocationContext,
        session_id: &Id,
        nested: &NestedToolInference,
    ) -> Result<(), StorageError> {
        if let Some(request) = &nested.analysis_request {
            return if nested.call.is_none()
                && read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
                    devworks_core::services::graph::repository_analysis::authorize_model_request(
                        read,
                        context,
                        &nested.tool_operation,
                        request,
                    )
                })? {
                Ok(())
            } else {
                Err(StorageError::ScopeDenied)
            };
        }
        let Some(call) = &nested.call else {
            let session = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
                read.sessions().session(session_id)
            })?
            .ok_or(StorageError::ScopeDenied)?;
            return if context.principal_kind() == PrincipalKind::Human
                && (crate::package_host::inference::is_person_session(
                    &session,
                    context.principal(),
                ) || crate::package_host::inference::is_evaluation_session(
                    &session,
                    context,
                    &nested.tool_operation,
                )) {
                Ok(())
            } else {
                Err(StorageError::ScopeDenied)
            };
        };
        let operation = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
            read.operations().operation(&nested.tool_operation)
        })?
        .ok_or(StorageError::ScopeDenied)?;
        let payload = &operation.payload;
        // An MCP server's sampling or a package's brokered inference, during that tool call.
        if !matches!(operation.capability.as_str(), "mcp.tool" | "package.invoke")
            || operation.state != devworks_core::protocol::OperationState::Dispatching
            || payload.get("principal") != Some(&serde_json::json!(context.principal()))
            || payload.get("sessionId") != Some(&serde_json::json!(session_id))
            || payload.get("call") != Some(&serde_json::json!(call))
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }
    pub(crate) fn recorded_result(
        &self,
        request_id: &Id,
        admission_key: &Id,
    ) -> Result<ProviderResult, StorageError> {
        read_snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
            let route = s
                .router()
                .route_request(request_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let operation = s
                .operations()
                .operation(&route.operation_id)?
                .ok_or(StorageError::ScopeDenied)?;
            for journal in &operation.attempts {
                let Some(attempt) = s.usage().inference_attempt(&journal.id.0)? else {
                    continue;
                };
                if devworks_core::services::usage::accounting::snapshot(&attempt)?.admission_key
                    != *admission_key
                {
                    continue;
                }
                return Self::attempt_result(s.history(), &attempt);
            }
            Ok(ProviderResult::default())
        })
    }
    pub(crate) fn attempt_result(
        history: &dyn devworks_core::ports::storage::HistoryRead,
        attempt: &StoredInferenceAttempt,
    ) -> Result<ProviderResult, StorageError> {
        let page = history.page(
            &EventFilter::Aggregate {
                kind: "provider_result".into(),
                id: attempt.attempt_id.as_str().into(),
            },
            0,
            1,
        )?;
        if let Some(event) = page.events.first() {
            let body = &event.payload;
            let outcome = match body["outcome"].as_str() {
                Some("Completed") => Some(AttemptEnd::Completed),
                Some("ToolCallsReady") => Some(AttemptEnd::ToolCallsReady),
                Some("Incomplete") => Some(AttemptEnd::Incomplete),
                Some("Failed") => Some(AttemptEnd::Failed),
                Some("Cancelled") => Some(AttemptEnd::Cancelled),
                Some("UnknownTail") => Some(AttemptEnd::UnknownTail),
                _ => None,
            };
            return Ok(ProviderResult {
                attempt_id: serde_json::from_value(body["attemptId"].clone())
                    .map_err(|_| invalid("stored provider attempt identity"))?,
                binding: serde_json::from_value(body["binding"].clone())
                    .map_err(|_| invalid("stored provider binding"))?,
                guarded_plan: serde_json::from_value(body["guardedPlan"].clone())
                    .map_err(|_| invalid("stored guarded plan"))?,
                turn_start_sequence: body["turnStartSequence"].as_i64(),
                source_context: serde_json::from_value(body["sourceContext"].clone())
                    .map_err(|_| invalid("stored provider source context"))?,
                instruction_targets: serde_json::from_value(body["instructionTargets"].clone())
                    .map_err(|_| invalid("stored provider instruction targets"))?,
                vector_artifacts: serde_json::from_value(body["vectorArtifacts"].clone())
                    .map_err(|_| invalid("stored provider vectors"))?,
                result_artifact: serde_json::from_value(body["resultArtifact"].clone())
                    .map_err(|_| invalid("stored provider result"))?,
                outcome,
                faults: serde_json::from_value(body["faults"].clone())
                    .map_err(|_| invalid("stored provider fault"))?,
                retry_at_ms: body["retryAtMs"].as_i64(),
                effective_output_reservation_tokens: serde_json::from_value(
                    body["effectiveOutputReservationTokens"].clone(),
                )
                .map_err(|_| invalid("stored local output reservation"))?,
                sampler_observation: None,
                sampler_capture_error: None,
            });
        }

        Ok(ProviderResult::default())
    }
    /// Only closed core metadata can scope an ephemeral producer registration. The actual
    /// connection/access/current-route/accounting gates still run for every native attempt.
    pub(crate) fn for_qualified_embedding(
        &self,
        context: &InvocationContext,
        binding: &devworks_core::services::router::embedding_spaces::QualifiedEmbeddingBinding,
    ) -> Result<Arc<Self>, StorageError> {
        self.scoped_embedding(
            context,
            binding.connection(),
            binding.space(),
            binding.upstream_model_id(),
            binding.dimension_mode(),
        )
    }
    pub(crate) fn for_embedding_probe(
        &self,
        probe: &devworks_core::services::router::embedding_spaces::PreparedEmbeddingProbe,
    ) -> Result<Arc<Self>, StorageError> {
        self.scoped_embedding(
            probe.context(),
            probe.connection(),
            probe.space(),
            probe.upstream_model_id(),
            probe.dimension_mode(),
        )
    }
    fn scoped_embedding(
        &self,
        context: &InvocationContext,
        connection: &StoredConnection,
        space: &devworks_core::protocol::data::EmbeddingSpace,
        upstream: &str,
        dimensions: devworks_core::providers::capabilities::EmbeddingDimensions,
    ) -> Result<Arc<Self>, StorageError> {
        if connection.profile != "Embedding" {
            return Err(StorageError::ScopeDenied);
        }
        let epoch = match context.session_id() {
            Some(id) => read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
                Ok(read.sessions().session(id)?.map(|s| s.context_epoch))
            })?
            .ok_or(StorageError::ScopeDenied)?,
            None => 0,
        };
        let mut capabilities = Capabilities::unknown(NativeBinding {
            connection_id: connection.id.clone(),
            account_revision: Revision::new(connection.account_revision)
                .map_err(|_| invalid("embedding account revision"))?,
            endpoint_profile: EndpointProfile::Embedding,
            model_id: devworks_core::services::router::connections::discovered_model_id(
                "Embedding",
                &connection.id,
                upstream,
            ),
            context_epoch: Counter::new(epoch).map_err(|_| invalid("embedding context epoch"))?,
        });
        capabilities.embeddings = Support::Supported;
        capabilities.embedding_dimensions = dimensions;
        let mut composition = self.composition.clone();
        composition.embedding_spaces = vec![EmbeddingRegistration {
            space: space.clone(),
            connection_id: connection.id.clone(),
            upstream_model_id: upstream.into(),
            capabilities,
        }];
        Ok(Self::new(
            self.store.clone(),
            self.artifacts.clone(),
            self.connections.clone(),
            self.usage.clone(),
            self.schemas.clone(),
            composition,
        ))
    }
    /// Builds the internal admission selection from CURRENT discovery plus this host's explicit
    /// space registration. It cannot create a conversational model or mutate a session pin.
    pub fn embedding_selection(
        &self,
        space: &Id,
    ) -> Result<
        (
            devworks_core::services::router::accounting::AttemptSelection,
            devworks_core::ports::usage::PriceQuery,
        ),
        StorageError,
    > {
        let registration = self
            .composition
            .embedding_spaces
            .iter()
            .find(|r| &r.space.space_id == space)
            .ok_or(StorageError::ScopeDenied)?;
        let connection = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
            s.router().connection(&registration.connection_id)
        })?
        .ok_or(StorageError::ScopeDenied)?;
        if connection.lifecycle != "Connected"
            || registration.capabilities.binding.account_revision.get()
                != connection.account_revision
            || registration.capabilities.binding.connection_id != connection.id
            || registration.capabilities.binding.endpoint_profile != EndpointProfile::Embedding
            || !registration.capabilities.embeddings.supported()
        {
            return Err(StorageError::ScopeDenied);
        }
        if connection.profile != "Embedding"
            || !connection.enabled
            || !connection
                .discovered
                .as_ref()
                .is_some_and(|v| v.iter().any(|m| m.id == registration.upstream_model_id))
        {
            return Err(StorageError::ScopeDenied);
        }
        let model = devworks_core::services::router::connections::discovered_model_id(
            "Embedding",
            &connection.id,
            &registration.upstream_model_id,
        );
        if registration.capabilities.binding.model_id != model {
            return Err(StorageError::ScopeDenied);
        }
        Ok((
            devworks_core::services::router::accounting::AttemptSelection::Embedding {
                embedding_space_id: space.clone(),
                dimensions: registration.space.dimensions,
                upstream_model_id: registration.upstream_model_id.clone(),
                connection_revision: connection.revision,
                registration_digest: registration.digest(),
            },
            devworks_core::ports::usage::PriceQuery {
                catalog_model_id: model,
                provider_model_id: Some(registration.upstream_model_id.clone()),
                connection_id: connection.id,
                endpoint_profile: "Embedding".into(),
                service_tier: None,
                input_tokens: None,
                cache_write_ttl_ms: None,
                processing_region: None,
                required_modalities: vec!["Text".into()],
            },
        ))
    }
    pub(crate) fn registered_capabilities(&self, binding: &NativeBinding) -> Option<&Capabilities> {
        self.composition.capabilities.iter().find(|c| {
            c.binding.connection_id == binding.connection_id
                && c.binding.account_revision == binding.account_revision
                && c.binding.model_id == binding.model_id
                && c.binding.endpoint_profile == binding.endpoint_profile
        })
    }

    fn local_profile(
        &self,
        model_id: &Id,
    ) -> Result<devworks_core::providers::local::Profile, StorageError> {
        self.composition
            .local_runtime
            .as_ref()
            .ok_or_else(|| {
                StorageError::unavailable(
                    Unavailable::UnsupportedRuntime,
                    "embedded local runtime unavailable",
                )
            })?
            .profile(model_id)
    }

    /// Resolve the underlying local snapshot model ID for an `EmbeddedLocal` route.
    /// For a base snapshot route this is `model_id` itself; for an admitted qualified adapter
    /// route this is its verified `base_route_model_id` from durable admission history.
    fn resolve_embedded_snapshot_id(&self, model_id: &Id) -> Result<Id, StorageError> {
        read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
            let Some(model) = read.router().route_model(model_id)? else {
                return Ok(model_id.clone());
            };
            if !devworks_core::services::router::qualified_adapter::is_qualified_adapter_upstream(
                &model.upstream_model_id,
            ) {
                return Ok(model_id.clone());
            }
            let conn = model
                .connection_id
                .as_ref()
                .map(|id| read.router().connection(id))
                .transpose()?
                .flatten();
            match devworks_core::services::router::qualified_adapter::verify_catalog_adapter_eligibility(
                &model,
                conn.as_ref(),
                read.history(),
            ) {
                Ok(Some(record)) => Ok(record.base_route_model_id),
                _ => Err(StorageError::ScopeDenied),
            }
        })
    }

    /// Refuse before reserving an attempt if the current Home pin cannot honor the reply options.
    /// Provider preparation still qualifies the binding and capability before dispatch.
    pub(crate) fn require_chat_reply_options(
        &self,
        binding: &NativeBinding,
        structured: bool,
        thinking_off_model: Option<&Id>,
    ) -> Result<(), StorageError> {
        let local = (binding.endpoint_profile == EndpointProfile::EmbeddedLocal)
            .then(|| {
                let snapshot_id = self.resolve_embedded_snapshot_id(&binding.model_id)?;
                self.local_profile(&snapshot_id)
            })
            .transpose()?;
        if let Some(expected) = thinking_off_model
            && (expected != &binding.model_id
                || !local.as_ref().is_some_and(|profile| profile.thinking))
        {
            return Err(invalid(
                "Thinking off requires the selected embedded model to support it.",
            ));
        }
        if structured {
            let supported = match local {
                Some(profile) => profile.structured_output,
                None => self
                    .registered_capabilities(binding)
                    .is_some_and(|capabilities| capabilities.structured_output.supported()),
            };
            if !supported {
                return Err(invalid(
                    "The selected model does not support JSON schema replies.",
                ));
            }
        }
        Ok(())
    }

    fn capabilities(
        &self,
        request: &InferenceRequest,
        binding: &NativeBinding,
        connection: &StoredConnection,
        model: Option<StoredRouteModel>,
        upstream: &str,
        selection: &devworks_core::services::router::accounting::AttemptSelection,
    ) -> Result<Capabilities, StorageError> {
        let mut capabilities = self
            .registered_capabilities(binding)
            .cloned()
            .unwrap_or_else(|| Capabilities::unknown(binding.clone()));
        match &request.input {
            InferenceInput::Embedding {
                embedding_space_id,
                dimensions,
                ..
            } => {
                let registration = self
                    .composition
                    .embedding_spaces
                    .iter()
                    .find(|r| {
                        r.space.space_id == *embedding_space_id
                            && r.space.dimensions == *dimensions
                            && r.capabilities.binding.account_revision == binding.account_revision
                            && r.connection_id == binding.connection_id
                            && r.upstream_model_id == upstream
                    })
                    .ok_or(StorageError::ScopeDenied)?;
                let devworks_core::services::router::accounting::AttemptSelection::Embedding {
                    registration_digest,
                    ..
                } = selection
                else {
                    return Err(StorageError::ScopeDenied);
                };
                if registration_digest != &registration.digest() {
                    return Err(StorageError::ScopeDenied);
                }
                capabilities = registration.capabilities.clone();
            }
            InferenceInput::Generation { .. } => {
                let model = model.ok_or(StorageError::ScopeDenied)?;
                if !model.enabled
                    || model.endpoint_profile != connection.profile
                    || model.upstream_model_id != upstream
                {
                    return Err(StorageError::ScopeDenied);
                }
                capabilities.images = if model.image_input {
                    Support::Supported
                } else {
                    Support::Unsupported
                };
                capabilities.tools = if model.tools {
                    Support::Supported
                } else {
                    Support::Unsupported
                };
                if binding.endpoint_profile == EndpointProfile::EmbeddedLocal {
                    if !connection.local_free
                        || model.connection_id.as_ref() != Some(&connection.id)
                    {
                        return Err(StorageError::ScopeDenied);
                    }
                    let snapshot_id = self.resolve_embedded_snapshot_id(&binding.model_id)?;
                    let profile = self.local_profile(&snapshot_id)?;
                    if profile.snapshot != snapshot_id.as_str()
                        || model.context_tokens != Some(i64::from(profile.context_tokens))
                        || profile.efforts != model.efforts
                        || profile.images != model.image_input
                        || profile.tools != model.tools
                    {
                        return Err(StorageError::unavailable(
                            Unavailable::UnsupportedRuntime,
                            "LocalSnapshotMismatch",
                        ));
                    }
                    capabilities.parallel_tools = Support::Unsupported;
                    capabilities.images = if profile.images {
                        Support::Supported
                    } else {
                        Support::Unsupported
                    };
                    capabilities.tools = if profile.tools {
                        Support::Supported
                    } else {
                        Support::Unsupported
                    };
                    capabilities.thinking = if profile.thinking {
                        Support::Supported
                    } else {
                        Support::Unsupported
                    };
                    capabilities.structured_output = if profile.structured_output {
                        Support::Supported
                    } else {
                        Support::Unsupported
                    };
                    capabilities.sampling = Support::Supported;
                    capabilities.top_k = Support::Supported;
                    capabilities.stop = Support::Supported;
                    capabilities.efforts = model.efforts;
                    capabilities.binding = binding.clone();
                    return Ok(capabilities);
                }
                let declared = model
                    .efforts
                    .iter()
                    .map(|e| e.to_ascii_lowercase())
                    .collect::<Vec<_>>();
                if capabilities.efforts.is_empty() {
                    use devworks_core::providers::capabilities::EffortEncoding;
                    for value in &declared {
                        if value == "default" {
                            continue;
                        }
                        let encoding = match connection.profile.as_str() {
                            "OpenAiResponses" | "CodexSubscriptionResponses" => {
                                Some(EffortEncoding::ResponsesReasoning {
                                    value: value.clone(),
                                })
                            }
                            "AnthropicMessages" | "ClaudeSubscriptionMessages" => {
                                Some(EffortEncoding::MessagesOutputConfig {
                                    value: value.clone(),
                                })
                            }
                            "OpenRouterChat" => Some(EffortEncoding::ReasoningEffort {
                                value: value.clone(),
                            }),
                            _ => None,
                        };
                        if let Some(encoding) = encoding {
                            capabilities.efforts.push(value.clone());
                            capabilities
                                .effort_encodings
                                .insert(value.clone(), encoding);
                        }
                    }
                } else {
                    capabilities
                        .efforts
                        .retain(|e| declared.contains(&e.to_ascii_lowercase()) || e == "none");
                }
            }
        }
        capabilities.binding = binding.clone();
        Ok(capabilities)
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "Preparation records eval sources against the request's exact authority fences"
    )]
    fn prepare(
        &self,
        context: &InvocationContext,
        request: &InferenceRequest,
        attempt: &StoredInferenceAttempt,
        targets: Option<&[(Id, Vec<String>)]>,
        fences: &[devworks_core::ports::AuthorityFence],
        scoped_skill: Option<&devworks_core::services::instructions::scoped::SkillWitness>,
        trial_cache: bool,
    ) -> Result<PreparedNative, StorageError> {
        let bound = devworks_core::services::usage::accounting::snapshot(attempt)?;
        let (connection, model) =
            read_snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
                Ok((
                    s.router()
                        .connection(&attempt.connection_id)?
                        .ok_or(StorageError::ScopeDenied)?,
                    s.router().route_model(&attempt.catalog_model_id)?,
                ))
            })?;
        if bound.quote.connection_revision != Some(connection.revision)
            || connection.profile != attempt.endpoint_profile
        {
            return Err(StorageError::ScopeDenied);
        }
        let profile: EndpointProfile =
            serde_json::from_value(serde_json::Value::String(connection.profile.clone()))
                .map_err(|_| invalid("unqualified provider profile"))?;
        let context_epoch = match &request.input {
            InferenceInput::Generation {
                session_id,
                context_epoch,
                ..
            } => {
                let vision = matches!(
                    request.purpose,
                    InferencePurpose::Vision | InferencePurpose::Dreaming
                );
                let session_matches = attempt.session_id.as_ref() == Some(session_id)
                    || (vision
                        && attempt.session_id.is_none()
                        && matches!(&request.attribution, Attribution::Service { operation_id, .. }
                            if &operation_id.0 == session_id));
                let epoch_matches = if vision {
                    bound.context_epoch.unwrap_or(0) == context_epoch.get()
                } else {
                    bound.context_epoch == Some(context_epoch.get())
                };
                if !session_matches || !epoch_matches {
                    return Err(StorageError::ScopeDenied);
                }
                context_epoch.clone()
            }
            InferenceInput::Embedding { .. } => {
                Counter::new(bound.context_epoch.unwrap_or(0)).map_err(invalid)?
            }
        };
        let binding = NativeBinding {
            connection_id: connection.id.clone(),
            account_revision: Revision::new(connection.account_revision).map_err(invalid)?,
            endpoint_profile: profile,
            model_id: attempt.catalog_model_id.clone(),
            context_epoch,
        };
        if matches!(request.purpose, InferencePurpose::Conversation)
            && let Some(expected) = context
                .workspace_reply()
                .and_then(|reply| reply.thinking_off_model.as_ref())
            && (binding.endpoint_profile != EndpointProfile::EmbeddedLocal
                || &binding.model_id != expected
                || !request
                    .options
                    .effort
                    .as_ref()
                    .is_some_and(|effort| effort.required && effort.value.as_str() == "none"))
        {
            return Err(StorageError::ScopeDenied);
        }
        use devworks_core::services::evals::adoption::routing as eval_routing;
        let mut persistent_routes = vec![(
            connection.id.clone(),
            eval_routing::connection_revision(&connection)?,
        )];
        if let Some(model) = model.as_ref() {
            persistent_routes.push((model.id.clone(), eval_routing::model_revision(model)?));
        }
        let model_revision = model.as_ref().map(|model| model.revision);
        let upstream =
            super::wire_model::registered_upstream(&connection, model.as_ref(), &bound.query)?;
        let capabilities = self.capabilities(
            request,
            &binding,
            &connection,
            model,
            &upstream,
            &bound.selection,
        )?;
        let identity = RequestIdentity {
            request_id: attempt.request_id.clone(),
            attempt_id: AttemptId(attempt.attempt_id.clone()),
            binding,
            upstream_model: upstream,
        };
        let constraints = connection
            .open_router
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| invalid("current OpenRouter policy"))?;
        let skill_eligibility = self.verify_instruction_context(
            context,
            request,
            attempt,
            targets,
            scoped_skill.is_some(),
        )?;
        let private_schemas = DreamMaterialSchemas;
        let registered_schemas = self.schemas.for_request(context);
        let materials = OwnedMaterials {
            scoped_skill,
            store: self.store.as_ref(),
            artifacts: self.artifacts.as_ref(),
            context,
            schemas: if matches!(request.purpose, InferencePurpose::Dreaming) {
                &private_schemas
            } else {
                &registered_schemas
            },
        };
        let policy = if context.assignment_id().is_some()
            || matches!(request.purpose, InferencePurpose::Dreaming)
        {
            read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
                devworks_core::services::evals::policy::for_request(read, context, request, attempt)
            })?
        } else {
            Default::default()
        };
        let delivery_policy = if trial_cache {
            devworks_core::providers::context_policy::ContextPolicy {
                stable_cache_prefixes: true,
                ..Default::default()
            }
        } else {
            policy
                .as_ref()
                .map(|p| p.policy.context)
                .unwrap_or_default()
        };
        let mut prepared = encode::prepare_with_context_policy(
            identity,
            request,
            &capabilities,
            &materials,
            constraints.as_ref(),
            &PreparationLimits {
                context_bytes: 8 * 1024 * 1024,
                artifact_bytes: 32 * 1024 * 1024,
                request_bytes: 32 * 1024 * 1024,
            },
            &delivery_policy,
        )
        .map_err(|error| {
            if connection.profile == "EmbeddedLocal" {
                invalid(format!(
                    "embedded local request materialization refused: {error:?}"
                ))
            } else {
                invalid("provider request materialization refused")
            }
        })?;
        super::cache_pricing::verify(&prepared, &bound.pricing)?;
        if matches!(
            request.purpose,
            InferencePurpose::Vision | InferencePurpose::Dreaming
        ) {
            prepared.session_key = None;
        }
        if let Some(delivery) = &mut prepared.recorded_context {
            use devworks_core::services::evals::skill_delivery::{
                RecordedNativeRevisions, provider_role,
            };
            // Only the applied guarded policy authorizes the guarded instructions; the send
            // gate requires the same policy's material fence.
            let guarded = policy.as_ref().is_some_and(|p| p.policy.guarded);
            let role_revision =
                read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
                    use devworks_core::settings::catalog::AgentRole;
                    let role = if context.workspace_reply().is_some() {
                        Some(AgentRole::WorkspaceCoordinator)
                    } else {
                        provider_role(&attempt.role).and_then(|id| AgentRole::parse(id.as_str()))
                    };
                    let Some(role) = role else { return Ok(None) };
                    let effective = devworks_core::services::settings::role_instructions(
                        read.configuration(),
                        role,
                        attempt.project_id.as_ref(),
                    )
                    .ok();
                    if let Some(effective) =
                        effective.filter(|role| delivery.role_prefix_is(Some(&role.text), guarded))
                    {
                        let digest = sha256_hex(effective.text.as_bytes());
                        let scope = devworks_core::ports::storage::ConfigScope::from(
                            &effective.source.source_scope,
                        );
                        let role_item =
                            devworks_core::services::instructions::role_item_id(role, &scope);
                        if let Some(revision) = read
                            .instructions()
                            .instruction_item(&role_item)?
                            .and_then(|item| item.active_revision)
                            && let Some(source) = read
                                .instructions()
                                .instruction_revision(&role_item, revision)?
                            && source.content["sha256"].as_str() == Some(digest.as_str())
                        {
                            return Ok(Some(format!("{}:{}", role_item.as_str(), revision)));
                        }
                        return Ok(Some(format!(
                            "{}:{}",
                            scope.key(),
                            effective.source.revision.get()
                        )));
                    }
                    // The initial assignment may still be on the role saved at launch.
                    if let Some(assignment) = attempt.assignment_id.as_ref()
                        && let Some(source) = read.runs().agent_assignment_context(assignment)?
                        && delivery.role_prefix_is(Some(&source.role_instructions), guarded)
                    {
                        return Ok(Some(source.role_revisions.to_string()));
                    }
                    Ok(None)
                })
                .unwrap_or(None);
            let routing_revision =
                devworks_core::fingerprint::canonical_digest(&serde_json::json!({
                    "model": attempt.catalog_model_id, "modelRevision": model_revision,
                    "connection": connection.id, "connectionRevision": connection.revision,
                    "accountRevision": connection.account_revision, "selection": bound.selection,
                }))
                .map_err(|_| invalid("admitted routing revision"))?;
            let route = devworks_core::services::evals::production::route_digest(
                &attempt.catalog_model_id,
                &connection.id,
                connection.account_revision,
                &connection.profile,
                &prepared.identity.upstream_model,
            )?;
            let tools_digest = devworks_core::fingerprint::canonical_digest(&serde_json::json!(
                prepared
                    .tools
                    .iter()
                    .map(|tool| serde_json::json!([tool.capability_id, tool.input_schema]))
                    .collect::<Vec<_>>()
            ))
            .map_err(|_| invalid("selected tool schemas"))?;
            let role = if context.workspace_reply().is_some() {
                Some(devworks_core::settings::catalog::AgentRole::WorkspaceCoordinator)
            } else {
                provider_role(&attempt.role)
                    .and_then(|id| devworks_core::settings::catalog::AgentRole::parse(id.as_str()))
            };
            delivery.reviewer_rubric = role
                .and_then(crate::evals::scoped_role::reviewer_rubric)
                .is_some_and(|rubric| {
                    delivery.first_instruction_digest.as_ref()
                        == Some(&sha256_hex(rubric.as_bytes()))
                });
            prepared.evaluation_sources =
                read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
                    devworks_core::services::evals::production::prepared_sources(
                        read,
                        attempt,
                        role,
                        delivery,
                        policy.as_ref(),
                        fences,
                        skill_eligibility.as_ref(),
                        route.as_str(),
                        &tools_digest,
                        &persistent_routes,
                        &bound.selection,
                    )
                })?;
            let app_revision = option_env!("DEVWORKS_RELEASE_BUILD")
                .or(option_env!("GITHUB_SHA"))
                .unwrap_or(concat!("devworks/", env!("CARGO_PKG_VERSION")));
            prepared.recorded_revisions = Some(RecordedNativeRevisions {
                role_revision,
                routing_revision,
                app_revision: app_revision.into(),
            });
        }
        prepared.skill_eligibility = skill_eligibility;
        Ok((prepared, connection, model_revision, policy))
    }
}
struct DreamMaterialSchemas;
impl devworks_core::providers::materialize::SchemaDocuments for DreamMaterialSchemas {
    fn resolve(
        &self,
        _: &InvocationContext,
        _: &devworks_core::protocol::provider::SchemaRef,
    ) -> Result<serde_json::Value, devworks_core::providers::ProviderError> {
        Err(devworks_core::providers::ProviderError::MaterialUnavailable)
    }

    fn tool(
        &self,
        _: &InvocationContext,
        alias: &ToolSchema,
    ) -> Result<devworks_core::providers::PreparedTool, devworks_core::providers::ProviderError>
    {
        devworks_core::services::dreaming::DreamTools::frozen().resolve(alias)
    }
}

type PreparedNative = (
    PreparedRequest,
    StoredConnection,
    Option<i64>,
    Option<devworks_core::services::evals::policy::Applied>,
);
type SharedPrepared = Arc<Mutex<Option<PreparedRequest>>>;
struct LazySource {
    trial_cache: bool,
    scoped_skills: bool,
    disclosure: Option<(disclosure::Request, Arc<OnceLock<Option<Id>>>)>,
    custody: Option<Arc<dyn devworks_core::services::usage::host::AttemptCustody>>,
    owner: Arc<NativeProviders>,
    context: InvocationContext,
    request: InferenceRequest,
    shared: SharedPrepared,
    result: ResultChannel,
    inner: Option<Box<dyn OwnedInferenceSource>>,
    adapter_lease: Option<super::qualified_adapter::ActiveDispatchLease>,
    source_fences: Vec<devworks_core::ports::AuthorityFence>,
    context_head_fence: Option<crate::tool_turn::ContextHeadFence>,
    instruction_targets: Option<InstructionTargets>,
    agent_turn: bool,
    dream_lease: Option<devworks_core::services::dreaming::SweepLease>,
    dream_reserve_input: Option<i64>,
}
impl OwnedInferenceSource for LazySource {
    fn start(&mut self, attempt: &StoredInferenceAttempt) -> Result<(), StorageError> {
        self.start_cancellable(attempt, &Cancellation::new())
    }
    fn start_cancellable(
        &mut self,
        attempt: &StoredInferenceAttempt,
        cancellation: &Cancellation,
    ) -> Result<(), StorageError> {
        // Admit only attempts that reached their actual source. Replays bypass this slot, and
        // new attempts hold it before any prompt/artifact materialization.
        let local_slot = if attempt.endpoint_profile == "EmbeddedLocal"
            && !cancellation.is_cancelled()
        {
            match self.owner.local_worker()?.reserve() {
                Ok(slot) => Some(slot),
                Err(_) if cancellation.is_cancelled() => None,
                Err(refusal) => return Err(self.result.locked().refuse_local(attempt, refusal)),
            }
        } else {
            None
        };
        if let Some((scope, approval)) = &self.disclosure {
            if approval.get().is_none() {
                let deadline = std::time::Instant::now()
                    + std::time::Duration::from_millis(u64::from(self.request.options.deadline_ms));
                let id = disclosure::await_owner(
                    self.owner.store.as_ref(),
                    &self.context,
                    scope,
                    || {
                        std::time::Instant::now() >= deadline
                            || cancellation.is_cancelled()
                            || self.owner.usage.accounting_fence().is_closed()
                    },
                )?;
                approval.set(id).map_err(|_| StorageError::ScopeDenied)?;
            }
            let scope = scope.clone();
            let expected = approval.get().cloned().ok_or(StorageError::ScopeDenied)?;
            self.owner
                .usage
                .accounting_fence()
                .write(self.owner.store.as_ref(), move |tx| {
                    disclosure::check_prepared(tx, &scope, expected.as_ref())
                })?;
        }
        let scoped_skills = self.scoped_skills;
        let (mut prepared, connection, model_revision, policy) = self.owner.prepare(
            &self.context,
            &self.request,
            attempt,
            self.instruction_targets.as_deref(),
            &self.source_fences,
            self.source_fences.iter().find_map(|fence| match fence {
                devworks_core::ports::AuthorityFence::ScopedSkill { witness } if scoped_skills => {
                    Some(witness.as_ref())
                }
                _ => None,
            }),
            self.trial_cache,
        )?;
        crate::guard_material::verify(
            &self.source_fences,
            policy.as_ref(),
            &attempt.catalog_model_id,
            &attempt.connection_id,
        )?;
        if self.agent_turn
            && let Some(local) = &prepared.local
        {
            crate::agent_turns::verify_native_window_material(&local.tools)?;
        }
        if self.agent_turn
            && self.request.options.deadline_ms == 120_000
            && let Some(local) = &mut prepared.local
        {
            // An installed model can spend several minutes loading and prefilling before
            // the first token. Keep the journaled request and disclosure digest stable.
            Arc::get_mut(local)
                .ok_or_else(|| invalid("prepared local request already shared"))?
                .deadline_ms = super::local::COLD_LOAD_DEADLINE_MS;
        }
        let adapted =
            devworks_core::services::router::qualified_adapter::is_qualified_adapter_upstream(
                &prepared.identity.upstream_model,
            );
        let adapter_lease = if let Some(runtime) = &self.owner.composition.adapter_runtime {
            let session_key = attempt
                .session_id
                .as_ref()
                .map_or_else(|| attempt.request_id.as_str(), |id| id.as_str());
            let context_epoch = prepared.identity.binding.context_epoch.get();
            if adapted {
                Some(runtime.prepare_adapted_dispatch(
                    self.owner.store.as_ref(),
                    &prepared.identity.attempt_id,
                    &attempt.catalog_model_id,
                    session_key,
                    context_epoch,
                )?)
            } else {
                runtime.prepare_base_dispatch(
                    &prepared.identity.attempt_id,
                    &attempt.catalog_model_id,
                    session_key,
                    context_epoch,
                )?
            }
        } else if adapted {
            return Err(StorageError::unavailable(
                Unavailable::UnsupportedRuntime,
                "qualified adapter runtime is not installed",
            ));
        } else {
            None
        };
        if prepared.profile != EndpointProfile::EmbeddedLocal
            && let Some(lease) = &adapter_lease
        {
            prepared.headers.extend(lease.wire_headers.clone());
        }
        let leased_adapter_pin =
            adapter_lease
                .as_ref()
                .and_then(|lease| match &lease.weight_binding {
                    super::qualified_adapter::WeightBinding::Adapted {
                        route_digest,
                        adapter_digest,
                        ..
                    } => Some((route_digest.clone(), adapter_digest.clone())),
                    super::qualified_adapter::WeightBinding::BaseOnly { .. } => None,
                });
        let (local_snapshot_id, local_adapter_target, local_adapter_slot_generation) =
            if prepared.profile == EndpointProfile::EmbeddedLocal && adapted {
                let lease = adapter_lease.as_ref().ok_or_else(|| {
                    StorageError::unavailable(
                        Unavailable::UnsupportedRuntime,
                        "qualified adapter lease missing for embedded local dispatch",
                    )
                })?;
                let (base_route_model_id, slot_generation) = match &lease.weight_binding {
                    super::qualified_adapter::WeightBinding::Adapted {
                        base_route_model_id,
                        slot_generation,
                        ..
                    } => (base_route_model_id.as_str().to_owned(), *slot_generation),
                    super::qualified_adapter::WeightBinding::BaseOnly { .. } => {
                        return Err(StorageError::ScopeDenied);
                    }
                };
                let target = lease.local_adapter_target.clone().ok_or_else(|| {
                    StorageError::unavailable(
                        Unavailable::UnsupportedRuntime,
                        "LocalAdapterTargetMissing: no local PEFT adapter path registered",
                    )
                })?;
                (base_route_model_id, Some(target), Some(slot_generation))
            } else {
                (attempt.catalog_model_id.as_str().to_owned(), None, None)
            };
        self.adapter_lease = adapter_lease;
        if self.dream_reserve_input.is_some_and(|reserved| {
            u64::try_from(reserved).is_err() || prepared.body.len() as u64 > reserved as u64
        }) {
            return Err(invalid("encoded Dreaming input exceeds its reserved frame"));
        }
        let owner = self.owner.clone();
        let context = self.context.clone();
        let captured = attempt.clone();
        let publication = prepared.clone();
        let expected_revision = connection.revision;
        let source_fences = self.source_fences.clone();
        let custody = self.custody.clone();
        let context_head_fence = self.context_head_fence.clone();
        let instruction_request = self.request.clone();
        let instruction_targets = self.instruction_targets.clone();
        let dream_lease = self.dream_lease.clone();
        let disclosure = self.disclosure.clone();
        let cancelled = cancellation.clone();
        let expected_snapshot_id = local_snapshot_id.clone();
        let gate = move |local_publication: Option<u64>| {
            use devworks_core::providers::materialize::SchemaDocuments;
            owner.verify_instruction_context(
                &context,
                &instruction_request,
                &captured,
                instruction_targets.as_deref(),
                scoped_skills,
            )?;
            let registered_schemas = owner.schemas.for_request(&context);
            for tool in &publication.tools {
                let alias = ToolSchema {
                    wire_name: tool.wire_name.clone(),
                    capability_id: tool.capability_id.clone(),
                    input_schema: tool.input_schema.clone(),
                };
                if dream_lease.is_some() {
                    DreamMaterialSchemas.tool(&context, &alias)
                } else {
                    registered_schemas.tool(&context, &alias)
                }
                .map_err(|_| StorageError::ScopeDenied)?;
            }
            let mcp_selection = registered_schemas.mcp_selection_fence();
            let dream_lease = dream_lease.clone();
            let disclosure = disclosure.clone();
            let cancelled = cancelled.clone();
            let context = context.clone();
            let captured = captured.clone();
            let publication = publication.clone();
            let source_fences = source_fences.clone();
            let custody = custody.clone();
            let purpose = instruction_request.purpose.clone();
            let context_head_fence = context_head_fence.clone();
            let leased_adapter_pin = leased_adapter_pin.clone();
            let expected_snapshot_id = expected_snapshot_id.clone();
            let policy = policy.clone();
            owner
                .usage
                .accounting_fence()
                .write(owner.store.as_ref(), move |tx| {
                    super::sink::validate(tx, &context, &captured)?;
                    if let Some(active)=policy { active.before_send(tx,&context,&captured)?; }
                    if let Some(custody) = &custody {
                        custody.before_send(tx, &captured)?;
                    }
                    if let Some(selection) = mcp_selection {
                        selection.check(tx.configuration())?;
                    }
                    if let Some(fence) = &context_head_fence {
                        fence.check(tx)?;
                    }
                    if !devworks_core::services::fences::inference_fences_hold(
                        tx,
                        &context,
                        &source_fences,
                    )? {
                        return Err(StorageError::ScopeDenied);
                    }
                    let connection = tx
                        .router()
                        .connection(&captured.connection_id)?
                        .ok_or(StorageError::ScopeDenied)?;
                    // The request's exact external aliases were requalified above. Check
                    // current connection and source fences in the final writer transaction.
                    let bound = devworks_core::services::usage::accounting::snapshot(&captured)?;
                    if captured.assignment_id.is_some()
                        && let Some(expected) = bound.selection.session_pin()
                    {
                        let session = captured
                            .session_id
                            .as_ref()
                            .ok_or(StorageError::ScopeDenied)?;
                        let pin = tx
                            .router()
                            .session_pin(session)?
                            .ok_or(StorageError::ScopeDenied)?;
                        if pin.pin_id != expected.id || pin.revision != expected.revision {
                            return Err(crate::turn_error::session_route_changed(
                                session,
                                expected.revision,
                                pin.revision,
                            ));
                        }
                    }
                    if let Some((model_revision, account_revision)) =
                        bound.selection.classifier_binding()
                        && (connection.account_revision != account_revision
                            || !tx
                                .router()
                                .route_model(&captured.catalog_model_id)?
                                .is_some_and(|model| model.revision == model_revision))
                    {
                        return Err(StorageError::ScopeDenied);
                    }
                    if publication.profile == EndpointProfile::EmbeddedLocal
                        && (!connection.local_free
                            || connection.credential_ref.is_some()
                            || connection.endpoint != "embedded-local"
                            || !tx
                                .router()
                                .route_model(&captured.catalog_model_id)?
                                .is_some_and(|model| {
                                    model.enabled
                                        && Some(model.revision) == model_revision
                                        && model.connection_id.as_ref() == Some(&connection.id)
                                        && model.endpoint_profile == connection.profile
                                        && model.upstream_model_id
                                            == publication.identity.upstream_model
                                }))
                    {
                        return Err(StorageError::ScopeDenied);
                    }
                    if connection.revision != expected_revision
                        || connection.account_revision
                            != publication.identity.binding.account_revision.get()
                        || !connection.enabled
                    {
                        return Err(StorageError::ScopeDenied);
                    }
                    if devworks_core::services::router::qualified_adapter::is_qualified_adapter_upstream(
                        &publication.identity.upstream_model,
                    ) {
                        let Some((leased_route_digest, leased_adapter_digest)) =
                            leased_adapter_pin.as_ref()
                        else {
                            return Err(StorageError::ScopeDenied);
                        };
                        let model = tx
                            .router()
                            .route_model(&captured.catalog_model_id)?
                            .ok_or(StorageError::ScopeDenied)?;
                        if !model.enabled {
                            return Err(StorageError::ScopeDenied);
                        }
                        let rec = match devworks_core::services::router::qualified_adapter::verify_catalog_adapter_eligibility(
                            &model,
                            Some(&connection),
                            tx.history(),
                        ) {
                            Ok(Some(rec)) => rec,
                            _ => return Err(StorageError::ScopeDenied),
                        };
                        if rec.upstream_model_id != publication.identity.upstream_model
                            || &rec.route_digest != leased_route_digest
                            || &rec.adapter_digest != leased_adapter_digest
                            || tx.router().route_model(&rec.base_route_model_id)?.is_none()
                            || (publication.profile == EndpointProfile::EmbeddedLocal
                                && expected_snapshot_id != rec.base_route_model_id.as_str())
                        {
                            return Err(StorageError::ScopeDenied);
                        }
                    }
                    if !devworks_core::services::dreaming::windows::graph_views_current(tx,&publication.dream_graph_views)? {
                        return Err(StorageError::ScopeDenied);
                    }
                    for reference in &publication.artifact_refs {
                        if !devworks_core::services::sessions::transcript::reference_resolves(
                            tx,
                            &context,
                            captured.project_id.as_ref(),
                            reference,
                        )? {
                            return Err(StorageError::ScopeDenied);
                        }
                    }
                    if let Some(expected) = local_publication
                        && !tx.router().local_snapshots()?.into_iter().any(|row| {
                            row.identity == expected_snapshot_id
                                && row.enabled
                                && row.state == LocalSnapshotState::Ready
                                && row.publication == expected
                        })
                    {
                        return Err(StorageError::unavailable(
                            Unavailable::UnsupportedRuntime,
                            "LocalSnapshotChanged: the snapshot publication changed during dispatch",
                        ));
                    }
                    if let Some(lease) = dream_lease {
                        lease.before_send(
                            tx,
                            &captured.request_id,
                            &AttemptId(captured.attempt_id.clone()),
                        )?;
                    }
                    if let Some(fence) = &context_head_fence
                        && let Some(input_sequence) = fence.input_sequence
                    {
                        let turn = if let Some((execution, epoch)) = context.activation() {
                            tx.runs()
                                .session_turn(&fence.session_id)?
                                .filter(|turn| {
                                    &turn.execution_id == execution
                                        && turn.owner_epoch == epoch
                                        && context.assignment_id() == Some(&turn.assignment_id)
                                })
                                .map(|turn| turn.turn_id)
                        } else if context.workspace_reply().is_some() {
                            crate::workspace_reply::watcher_turn(tx, &context, &fence.session_id)?
                        } else {
                            None
                        };
                        if let Some(turn) = turn {
                            // The sealed context has passed the final send fence. A notice appended
                            // after this request belongs to a later provider input.
                            tx.watchers().carry_watch_events(
                                &fence.session_id,
                                &turn,
                                input_sequence,
                            )?;
                        }
                    }
                    devworks_core::services::evals::production_scope::record(
                        tx, &context, &captured, &purpose, publication.recorded_context.as_ref(), &source_fences, &publication.tools,
                    )?;
                    if cancelled.is_cancelled() { return Err(StorageError::Cancelled); }
                    if let Some((request, approval)) = &disclosure {
                        let expected = approval.get().ok_or(StorageError::ScopeDenied)?;
                        disclosure::dispatch(tx, request, expected.as_ref())?;
                        if let Some(stamp) =
                            disclosure::publication_stamp(tx.router(), &request.session)?
                        {
                            tx.router()
                                .record_protected_attempt(&captured.attempt_id, &stamp)?;
                        }
                    }
                    Ok(())
                })
        };
        #[cfg(feature = "test-support")]
        if let Some(fixture) = &self.owner.composition.fixture_source {
            gate(None)?;
            let mut source = fixture(&prepared);
            *self.shared.locked() = Some(prepared);
            let result = source.start_cancellable(attempt, cancellation);
            self.inner = Some(source);
            return result;
        }
        let mut source: Box<dyn OwnedInferenceSource> =
            if prepared.profile == EndpointProfile::EmbeddedLocal {
                Box::new(super::local::Source {
                    snapshot: local_snapshot_id,
                    adapter: local_adapter_target,
                    adapter_slot_generation: local_adapter_slot_generation,
                    prepared: prepared.clone(),
                    worker: self.owner.local_worker()?.clone(),
                    slot: local_slot,
                    result: self.result.clone(),
                    gate: Some(Box::new(move |publication| gate(Some(publication)))),
                    state: None,
                })
            } else {
                let limits = StreamLimits {
                    max_request_bytes: 32 * 1024 * 1024,
                    deadline_ms: u64::from(self.request.options.deadline_ms),
                    idle_timeout_ms: u64::from(self.request.options.deadline_ms).min(60_000),
                    max_response_bytes: 32 * 1024 * 1024,
                    max_header_bytes: 65536,
                    max_headers: 128,
                };
                let codec = match self
                    .owner
                    .package_codecs
                    .get()
                    .and_then(std::sync::Weak::upgrade)
                {
                    Some(host) => host.select_codec(&self.context, &prepared)?,
                    None => None,
                };
                if let Some(codec) = &codec {
                    prepared.body = codec.encode(&prepared, cancellation)?;
                }
                let source = NativeProviderSource::new(
                    prepared.clone(),
                    self.owner.connections.clone(),
                    self.owner.composition.http.clone(),
                    limits,
                    connection.endpoint,
                    connection.credential_revision,
                )
                .with_package_codec(codec);

                Box::new(source.with_send_gate(Box::new(move || gate(None))))
            };
        *self.shared.locked() = Some(prepared);
        let result = source.start_cancellable(attempt, cancellation);
        self.inner = Some(source);
        result
    }
    fn start_failure_outcome(&self) -> AttemptEnd {
        self.inner
            .as_ref()
            .map_or(AttemptEnd::Failed, |s| s.start_failure_outcome())
    }
    fn next(&mut self, c: &Cancellation) -> Result<Option<InferenceFrame>, StorageError> {
        self.inner
            .as_mut()
            .ok_or(StorageError::ScopeDenied)?
            .next(c)
    }
    fn close(&mut self) -> Result<(), StorageError> {
        let res = match self.inner.as_mut() {
            Some(s) => s.close(),
            None => Ok(()),
        };
        self.adapter_lease.take();
        res
    }
    fn close_with_report(&mut self) -> Result<Option<CloseReport>, CloseFailure> {
        let report = match self.inner.as_mut() {
            Some(source) => source.close_with_report(),
            None => Ok(None),
        };
        self.adapter_lease.take();
        report
    }
}
struct LazySink {
    reusable_head: Option<devworks_core::protocol::provider::ArtifactRef>,
    owner: Arc<NativeProviders>,
    context: InvocationContext,
    request: InferenceRequest,
    document_index: Option<(devworks_core::protocol::Id, i64)>,
    document_vision_witness: Option<String>,
    instruction_targets: Option<InstructionTargets>,
    shared: SharedPrepared,
    result: ResultChannel,
    turn_start_sequence: Option<i64>,
    detached: bool,
    managed_tools: bool,
    private_route_health: bool,
    intermediate: bool,
    inner: Option<ProviderSink>,
}
impl LazySink {
    fn get(&mut self) -> Result<Option<&mut ProviderSink>, StorageError> {
        if self.inner.is_none()
            && let Some(prepared) = self.shared.locked().clone()
        {
            let embedding = match &self.request.input {
                InferenceInput::Embedding {
                    embedding_space_id,
                    inputs,
                    ..
                } => {
                    let registration = self
                        .owner
                        .composition
                        .embedding_spaces
                        .iter()
                        .find(|r| r.space.space_id == *embedding_space_id)
                        .ok_or(StorageError::ScopeDenied)?;
                    Some((registration.space.clone(), inputs.clone()))
                }
                _ => None,
            };
            let sink = ProviderSink::new(
                self.owner.store.clone(),
                self.owner.artifacts.clone(),
                self.context.clone(),
                prepared,
                SourceProvenance {
                    context: match &self.request.input {
                        InferenceInput::Generation { context, .. } => {
                            Some(self.reusable_head.as_ref().unwrap_or(context).clone())
                        }
                        InferenceInput::Embedding { .. } => None,
                    },
                    document_index: self.document_index.clone(),
                    document_vision_witness: self.document_vision_witness.clone(),
                    instruction_targets: self.instruction_targets.clone(),
                },
                embedding,
                self.result.clone(),
            )
            .with_private_route_health(self.private_route_health)
            .with_turn_start_sequence(self.turn_start_sequence);
            self.inner = Some(
                if matches!(self.request.purpose, InferencePurpose::Compaction) {
                    sink.with_compaction()
                } else if self.managed_tools {
                    sink.with_managed_turn()
                } else if matches!(self.request.purpose, InferencePurpose::Vision) {
                    sink.with_document_vision()
                } else if matches!(self.request.purpose, InferencePurpose::Dreaming) {
                    sink.with_dreaming()
                } else if self.detached {
                    sink.with_sampled_text()
                } else if self.intermediate {
                    sink.with_intermediate_tool_window()
                } else {
                    sink.with_live(self.owner.live.clone())
                },
            );
        }
        Ok(self.inner.as_mut())
    }

    fn finish_unprepared(
        &self,
        attempt: &StoredInferenceAttempt,
        fence: &WriteFence,
    ) -> Result<(), StorageError> {
        let result = self.result.locked().clone();
        if result.local_refusal().is_none() {
            return Ok(());
        }
        let context = self.context.clone();
        let attempt = attempt.clone();
        fence.write(self.owner.store.as_ref(), move |tx| {
            super::sink::validate(tx, &context, &attempt)?;
            let payload = result.receipt_payload(&attempt);
            super::sink::append_provider_receipt(tx, &attempt, payload)?;
            Ok(())
        })
    }
}
impl OwnedInferenceSink for LazySink {
    fn response_head(
        &mut self,
        a: &StoredInferenceAttempt,
        h: devworks_core::providers::ProviderResponseHead,
        w: &WriteFence,
    ) -> Result<(), StorageError> {
        self.get()?
            .ok_or(StorageError::ScopeDenied)?
            .response_head(a, h, w)
    }

    fn sampler_observation(
        &mut self,
        a: &StoredInferenceAttempt,
        o: devworks_core::providers::sampler::SamplerTurnCapture,
        w: &WriteFence,
    ) -> Result<(), StorageError> {
        self.get()?
            .ok_or(StorageError::ScopeDenied)?
            .sampler_observation(a, o, w)
    }

    fn accept(
        &mut self,
        a: &StoredInferenceAttempt,
        f: devworks_core::providers::decode::DecodedFrame,
        w: &WriteFence,
        cancellation: &Cancellation,
    ) -> Result<(), StorageError> {
        self.get()?
            .ok_or(StorageError::ScopeDenied)?
            .accept(a, f, w, cancellation)
    }

    fn finish(
        &mut self,
        a: &StoredInferenceAttempt,
        o: AttemptEnd,
        w: &WriteFence,
    ) -> Result<(), StorageError> {
        match self.get()? {
            Some(s) => s.finish(a, o, w),
            None => self.finish_unprepared(a, w),
        }
    }
    fn record_unclosed(
        &mut self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        let result = self.result.locked();
        if result.outcome == Some(AttemptEnd::UnknownTail)
            && result
                .attempt_id
                .as_ref()
                .is_some_and(|id| id.0 == attempt.attempt_id)
            && result.local_refusal().is_some()
        {
            super::sink::append_provider_receipt(tx, attempt, result.receipt_payload(attempt))?;
        }
        Ok(())
    }

    fn finish_accepted(
        &mut self,
        attempt: &StoredInferenceAttempt,
        outcome: AttemptEnd,
        fence: &WriteFence,
        cancellation: &Cancellation,
    ) -> Result<AttemptEnd, StorageError> {
        match self.get()? {
            Some(sink) => sink.finish_accepted(attempt, outcome, fence, cancellation),
            None => {
                self.finish_unprepared(attempt, fence)?;
                Ok(outcome)
            }
        }
    }
}
fn invalid(message: impl Into<String>) -> StorageError {
    StorageError::InvalidRecord(message.into())
}
