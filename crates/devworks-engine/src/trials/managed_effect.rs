//! Parent-side custody of one billable effect of a registered private assignment.
#[path = "managed_effect/continuation.rs"]
mod continuation;
#[path = "managed_effect/custody.rs"]
mod custody;
#[path = "managed_effect/material.rs"]
mod material;
#[path = "managed_effect/resolve.rs"]
mod resolve;
#[path = "managed_effect/sandbox.rs"]
mod sandbox;
pub use sandbox::ManagedSandboxTurn;
use sandbox::SandboxWitness;
#[path = "managed_effect/evidence.rs"]
mod evidence;
use evidence::{read_evidence, write_evidence};
#[path = "managed_effect/recovery.rs"]
mod recovery;
#[path = "managed_effect/settlement.rs"]
mod settlement;
#[path = "managed_effect/transcript.rs"]
mod transcript;
use super::{managed_assignment::ManagedProfile, *};
use devworks_core::{
    ports::storage::{AttemptState, ReadOptions, StoredInferenceAttempt, read_snapshot},
    protocol::provider::ArtifactRef,
    services::{evals::managed_profile::ManagedEffectRef, usage::host::AttemptCustody},
};
pub use recovery::ManagedRecovery;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Stage {
    Classifier(u16),
    Conversation(u16),
}

/// Only the native owner creates these from the child's stored candidate ordering or pin.
pub(super) struct Effect {
    suite_custody: Option<Arc<dyn AttemptCustody>>,
    profile: Arc<ManagedProfile>,
    stage: Stage,
    effect: ManagedEffectRef,
    request: Id,
    native_request: Id,
    reservation: u16,
    model: Id,
    connection: Id,
    input: Digest,
    task_phase: Option<Digest>,
    decision_delivery: Option<Digest>,
    transcript: Option<ManagedTranscript>,
    #[cfg(feature = "test-support")]
    interruption: Arc<scripted::Interruptions>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "camelCase", deny_unknown_fields)]
pub enum ManagedResponse {
    Tier {
        tier: devworks_core::protocol::records::TierName,
    },
    Text {
        text: String,
    },
    Turn {
        turn: crate::providers::managed_turn::ManagedTurn,
    },
    Unusable {
        retry_at_ms: Option<i64>,
    },
    Uncertain,
    Cancelled,
    Disqualified,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedTranscript {
    pub after_sequence: i64,
    pub binding: devworks_core::protocol::provider::NativeBinding,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedResult {
    pub transcript: Option<ManagedTranscript>,
    pub profile: devworks_core::services::evals::managed_profile::ProfileKey,
    pub effect: ManagedEffectRef,
    pub input: Digest,
    pub source: Digest,
    pub routing: Digest,
    pub producer: Digest,
    pub endpoint_profile: String,
    pub upstream: Option<String>,
    pub reported_upstream: Option<String>,
    pub child: devworks_core::protocol::StoreId,
    pub session: Id,
    pub assignment: devworks_core::protocol::AssignmentId,
    pub model_revision: i64,
    pub credential_revision: i64,
    pub account_revision: i64,
    pub request: Id,
    pub attempt: Id,
    pub model: Id,
    pub connection: Id,
    pub response: ManagedResponse,
    pub priced_micro_usd: Option<i64>,
    pub reserved_micro_usd: Option<i64>,
    pub monetary_complete: bool,
}

impl Effect {
    #[allow(
        clippy::too_many_arguments,
        reason = "The effect binds its physical candidate and immutable input separately"
    )]
    fn new(
        profile: Arc<ManagedProfile>,
        stage: Stage,
        effect: ManagedEffectRef,
        model: Id,
        connection: Id,
        input: Digest,
        task_phase: Option<Digest>,
        #[cfg(feature = "test-support")] interruption: Arc<scripted::Interruptions>,
    ) -> Self {
        let request = Self::request(&profile, &stage);
        Self {
            suite_custody: None,
            profile,
            stage,
            effect,
            native_request: request.clone(),
            reservation: 0,
            request,
            model,
            connection,
            input,
            task_phase,
            decision_delivery: None,
            transcript: None,
            #[cfg(feature = "test-support")]
            interruption,
        }
    }
    fn request(profile: &ManagedProfile, stage: &Stage) -> Id {
        opaque("managed-effect", &(profile.key(), stage))
    }
    fn key(&self, part: &str) -> String {
        format!("managed/effect/{}/{part}", self.request.as_str())
    }
    fn row(&self, read: &dyn EvalRead, part: &str) -> Result<Option<Value>, StorageError> {
        let key = self.profile.key();
        read_evidence(read, &key.project, &key.campaign, &self.key(part))
    }
    fn put(
        &self,
        tx: &mut dyn WriteTransaction,
        part: &str,
        body: Value,
    ) -> Result<(), StorageError> {
        let key = self.profile.key();
        match self.row(tx.evals(), part)? {
            Some(prior) if prior == body => Ok(()),
            Some(_) => Err(StorageError::ScopeDenied),
            None => write_evidence(tx, &key.project, &key.campaign, self.key(part), body),
        }
    }
}

use crate::auto_routing::{auto_decision_input, material_for_decision};
use devworks_core::ports::storage::{OperationRecord, read_snapshot as snapshot};
use devworks_core::protocol::records::{RouteIntent, TierName};
use devworks_core::providers::context::{ContentBlock, ProviderContext};
use devworks_core::services::router::{
    AuxiliaryRoute,
    auto_routing::{Assignment, LowCandidate, Source},
    decisions::{Candidate, DecisionIntent},
};

struct Resolved {
    effect: Arc<Effect>,
    material: ProviderContext,
    path: Path,
}
enum Path {
    SystemOne {
        operation: OperationRecord,
        candidate: Candidate,
    },
    Low {
        candidate: LowCandidate,
    },
    Conversation {
        route: AuxiliaryRoute,
        intent: RouteIntent,
        capabilities: Vec<String>,
        capacity: u32,
        tools: Vec<devworks_core::protocol::provider::ToolSchema>,
        decision: Option<Assignment>,
    },
}
fn decoded<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, StorageError> {
    serde_json::from_value(v).map_err(|_| invalid("invalid managed native source record"))
}

impl NativeTrials {
    fn managed_reference_key(profile: &ManagedProfile, reference: &ManagedEffectRef) -> String {
        format!(
            "managed/ref/{}",
            digest(&(profile.key(), reference)).as_str()
        )
    }

    pub(crate) async fn settled_managed_turn(
        &self,
        profile: Arc<ManagedProfile>,
        result: &ManagedResult,
    ) -> Result<ManagedResult, StorageError> {
        let saved = self
            .managed_receipt(profile.clone(), result.effect.clone())
            .await?
            .ok_or(StorageError::ScopeDenied)?;
        if saved.child != profile.store().info().store_id
            || profile.actor().session_id() != Some(&saved.session)
            || digest(&saved) != digest(result)
            || !matches!(saved.effect, ManagedEffectRef::Conversation { .. })
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(saved)
    }
    async fn managed_receipt(
        &self,
        profile: Arc<ManagedProfile>,
        reference: ManagedEffectRef,
    ) -> Result<Option<ManagedResult>, StorageError> {
        let reverse = Self::managed_reference_key(&profile, &reference);
        store::write(&self.store, WriteOptions::host_state(), move |tx| {
            let k = profile.key();
            let Some(request) = read_evidence(tx.evals(), &k.project, &k.campaign, &reverse)?
            else {
                return Ok(None);
            };
            let request: Id = decoded(request)?;
            let mut result: ManagedResult = match read_evidence(
                tx.evals(),
                &k.project,
                &k.campaign,
                &format!("managed/effect/{}/result", request.as_str()),
            )? {
                Some(row) => decoded(row)?,
                None => match recovery::published(&profile, tx, &request, &reference)? {
                    Some(value) => value,
                    None => return Ok(None),
                },
            };
            if result.effect != reference
                || result.request != request
                || result.profile != *k
                || result.child != profile.store().info().store_id
                || Some(&result.session) != profile.actor().session_id()
                || Some(&result.assignment) != profile.actor().assignment_id()
            {
                return Err(StorageError::ScopeDenied);
            }
            let authority = profile.authorize_effect(tx).and_then(|()| {
                let attempt = tx
                    .usage()
                    .inference_attempt(&result.attempt)?
                    .ok_or(StorageError::ScopeDenied)?;
                devworks_core::services::approvals::disclosure::validate_publication(
                    tx.router(),
                    attempt.session_id.as_ref(),
                    &attempt.attempt_id,
                )
            });
            match authority {
                Ok(()) => {}
                Err(StorageError::ScopeDenied) => result.response = ManagedResponse::Disqualified,
                Err(error) => return Err(error),
            }
            Ok(Some(result))
        })
        .await
    }
    /// Executes only a host-reconstructed stage. The returned data can be delivered to the
    /// private run after the originating native charge and immutable parent receipt commit.
    pub async fn managed_effect(
        &self,
        profile: Arc<ManagedProfile>,
        reference: ManagedEffectRef,
        cancel: Cancellation,
    ) -> Result<ManagedResult, StorageError> {
        Box::pin(self.execute_managed_effect(profile, reference, cancel)).await
    }
    async fn execute_managed_effect(
        &self,
        profile: Arc<ManagedProfile>,
        reference: ManagedEffectRef,
        cancel: Cancellation,
    ) -> Result<ManagedResult, StorageError> {
        if cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        if let Some(result) = self
            .managed_receipt(profile.clone(), reference.clone())
            .await?
        {
            return Ok(result);
        }
        let resolved = Box::pin(self.resolve_managed(profile.clone(), reference)).await?;
        let mut effect = resolved.effect;
        static OWNERS: std::sync::OnceLock<Repetitions> = std::sync::OnceLock::new();
        let slot = OWNERS
            .get_or_init(Repetitions::default)
            .slot(&profile.key().parent_store, &effect.request);
        let wake = devworks_core::ports::storage::Wake::new();
        let generation = wake.generation();
        cancel.wake_on_cancel(&wake);
        let _owner = tokio::select! {biased; _=wake.changed_after(generation)=>return Err(StorageError::Cancelled), lock=slot.lock()=>lock};
        if cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        if let Some(prior) = self
            .managed_receipt(profile.clone(), effect.effect.clone())
            .await?
        {
            // Receipt recovery is independent of the current boot's local execution lease.
            return Ok(prior);
        }
        let selected = effect.clone();
        let number = store::write(&self.store, WriteOptions::host_state(), move |tx| {
            recovery::current_reservation(&selected, tx, false)
        })
        .await?;
        let unique = Arc::get_mut(&mut effect).ok_or(StorageError::Busy)?;
        unique.reservation = number;
        unique.suite_custody = self.suite_custody.clone();
        unique.native_request = recovery::physical(&unique.request, number);
        let person = profile.parent_person();
        let op = OperationId(person.invocation_id().clone());
        let grant = if self.suite_custody.is_some() {
            crate::package_host::inference::evaluation_grant(self.store.as_ref(), person, &op)
        } else {
            person_grant(self.store.as_ref(), person, &op)
        }
        .map_err(|_| StorageError::ScopeDenied)?;
        // A definitive native generation may have survived a crash before receipt publication.
        let dispatched = snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
            effect.row(s.evals(), "dispatch")
        })?
        .is_some();
        if !dispatched {
            profile.revalidate().await?;
        }
        let caller_cancel = cancel.clone();
        let response = match resolved.path {
            Path::SystemOne {
                operation,
                candidate,
            } => {
                if dispatched {
                    // This transport's authoritative typed result is published by its own
                    // validator. A raw accepted request without a published result is uncertain.
                    ManagedResponse::Uncertain
                } else {
                    let owner = self
                        .providers
                        .managed_decisions
                        .get()
                        .and_then(std::sync::Weak::upgrade)
                        .ok_or(StorageError::ViewUnavailable)?;
                    let delivery = crate::providers::systemone::ManagedDelivery {
                        profile: profile.clone(),
                        grant,
                        candidate,
                        request: effect.native_request.clone(),
                        custody: effect.clone(),
                    };
                    let result = tokio::task::spawn_blocking(move || {
                        owner.execute_selected(&operation, &cancel, Some(&delivery))
                    })
                    .await
                    .map_err(|_| StorageError::CommitUnknown)??;
                    use devworks_core::services::effect::EffectOutcome;
                    match result {
                        EffectOutcome::Completed(value) => crate::auto_routing::tier_at(&value)
                            .map_or(ManagedResponse::Unusable { retry_at_ms: None }, |tier| {
                                ManagedResponse::Tier { tier }
                            }),
                        EffectOutcome::Failed(_) => ManagedResponse::Unusable { retry_at_ms: None },
                        _ => ManagedResponse::Uncertain,
                    }
                }
            }
            path => {
                let classifier = matches!(path, Path::Low { .. });
                let cancelled_result = if dispatched {
                    false
                } else {
                    let mut material = resolved.material;
                    let images = self.transfer_context(&effect, &grant.context, &mut material)?;
                    let material = serde_json::to_vec(&material)
                        .map_err(|_| invalid("managed generation context"))?;
                    let input = self.managed_bytes(
                        effect.clone(),
                        &material,
                        "application/vnd.devworks.provider-context+json",
                    )?;
                    let (route, selection, capacity, tools) = match path {
                        Path::Low { candidate } => {
                            let mut required_capabilities =
                                vec![format!("context:{}", material.len() + 16)];
                            if images {
                                required_capabilities.push("vision".into());
                            }
                            (
                                AuxiliaryRoute {
                                    model_id: candidate.model_id,
                                    connection_id: candidate.connection_id,
                                    upstream_model_id: candidate.upstream,
                                    endpoint_profile: candidate.endpoint,
                                    requested_effort: "Default".into(),
                                    effective_effort: "Default".into(),
                                    pin_id: None,
                                },
                                AttemptSelection::TierClassifier {
                                    model_revision: candidate.model_revision,
                                    account_revision: candidate.account_revision,
                                    required_capabilities,
                                },
                                16,
                                Vec::new(),
                            )
                        }
                        Path::Conversation {
                            route,
                            intent,
                            capabilities,
                            capacity,
                            tools,
                            decision,
                        } => {
                            if let Some(a) = decision {
                                let key = profile.key();
                                let prior: ManagedResult =
                                    snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
                                        decoded(
                                            read_evidence(
                                                s.evals(),
                                                &key.project,
                                                &key.campaign,
                                                &format!(
                                                    "managed/effect/{}/result",
                                                    a.request_id.as_str()
                                                ),
                                            )?
                                            .ok_or(StorageError::ScopeDenied)?,
                                        )
                                    })?;
                                use devworks_core::services::router::auto_routing::ClassifierKind;
                                if prior.profile != *profile.key()
                                    || prior.source != *profile.source_digest()
                                    || prior.routing != *profile.routing_digest()
                                    || prior.producer != *profile.assignment_producer()
                                    || !matches!(
                                        (&a.classifier, &prior.effect),
                                        (
                                            ClassifierKind::SystemOne,
                                            ManagedEffectRef::SystemOne { .. }
                                        ) | (ClassifierKind::Low, ManagedEffectRef::Low { .. })
                                    )
                                    || prior.request != a.request_id
                                    || prior.model != a.model_id
                                    || !matches!(prior.response,ManagedResponse::Tier {tier} if json!(tier)==json!(a.tier))
                                {
                                    return Err(StorageError::ScopeDenied);
                                }
                            }
                            let effort = decoded(json!(route.requested_effort))?;
                            (
                                route,
                                AttemptSelection::Conversation {
                                    intent,
                                    effort,
                                    required_capabilities: capabilities,
                                    pin: None,
                                },
                                capacity,
                                tools,
                            )
                        }
                        _ => unreachable!(),
                    };
                    let effort = route.effective_effort.clone();
                    let sampler = McpSampling::for_evaluation(
                        self.store.clone(),
                        self.artifacts.clone(),
                        self.providers.clone(),
                        self.router.clone(),
                        effect.native_request.clone(),
                        effect.model.clone(),
                    )
                    .with_evaluation_route(Some(route));
                    let mut invocation = sampler
                        .managed_invocation(&grant, capacity, input, classifier)
                        .map_err(|_| StorageError::ScopeDenied)?;
                    if !classifier {
                        if let devworks_core::protocol::provider::InferenceInput::Generation {
                            tools: selected,
                            ..
                        } = &mut invocation.request.input
                        {
                            *selected = tools;
                        }
                        if effort != "Default" {
                            invocation.request.options.effort =
                                Some(devworks_core::protocol::provider::EffortOption {
                                    value: Id::new(effort)
                                        .map_err(|_| StorageError::ScopeDenied)?,
                                    required: true,
                                });
                        }
                        invocation.request.options.deadline_ms = 120000;
                    }
                    invocation.attempt.selection = selection;
                    if images {
                        invocation.attempt.query.required_modalities =
                            vec!["Text".into(), "Image".into()];
                        if let devworks_core::protocol::provider::InferenceInput::Generation {
                            requires_images,
                            ..
                        } = &mut invocation.request.input
                        {
                            *requires_images = true;
                        }
                    }
                    if classifier {
                        invocation.logical.purpose =
                            devworks_core::services::router::Purpose::TierClassification;
                        invocation.request.purpose =
                            devworks_core::protocol::provider::InferencePurpose::Semantic;
                    }
                    // Leave stack room for nested tool schema generation in a managed turn.
                    let invocation = Box::pin(self.providers.produce_with_custody(
                        invocation,
                        Some(cancel),
                        Some(effect.clone()),
                    ))
                    .await?;
                    if matches!(
                        invocation.accounting,
                        devworks_core::services::usage::host::DriveOutcome::Refused(_)
                    ) {
                        return Err(StorageError::ScopeDenied);
                    }
                    caller_cancel.is_cancelled()
                        && !matches!(
                            invocation.result.outcome,
                            None | Some(
                                devworks_core::services::usage::accounting::AttemptEnd::UnknownTail
                            )
                        )
                };
                // Publication consumes the definitive native record from the settled parent ledger.
                if cancelled_result {
                    ManagedResponse::Cancelled
                } else {
                    ManagedResponse::Uncertain
                }
            }
        };
        #[cfg(feature = "test-support")]
        if dispatched {
            self.observe_dispatched_replay(&effect).await?;
        }
        #[cfg(feature = "test-support")]
        self.managed_interruptions
            .check(ManagedInterruption::BeforeResult)?;
        let response =
            if caller_cancel.is_cancelled() && !matches!(response, ManagedResponse::Uncertain) {
                ManagedResponse::Cancelled
            } else {
                response
            };
        let result = store::write(&self.store, WriteOptions::host_state(), move |tx| {
            effect.finish(tx, response)
        })
        .await?;
        #[cfg(feature = "test-support")]
        self.managed_interruptions
            .check(ManagedInterruption::BeforeAcknowledgement)?;
        Ok(result)
    }

    fn managed_bytes(
        &self,
        effect: Arc<Effect>,
        bytes: &[u8],
        media: &str,
    ) -> Result<ArtifactRef, StorageError> {
        self.publish_managed_bytes(effect, bytes, media, None)
    }

    fn publish_managed_bytes(
        &self,
        effect: Arc<Effect>,
        bytes: &[u8],
        media: &str,
        binding: Option<&devworks_core::protocol::provider::NativeBinding>,
    ) -> Result<ArtifactRef, StorageError> {
        use devworks_core::{
            ports::storage::{ArtifactScope, run_write},
            services::artifacts::{host::HostArtifactPublication, version_ref},
        };
        let key = format!(
            "input/{}/{}",
            digest(&(media, binding)).as_str(),
            sha256_hex(bytes)
        );
        if let Some(v) = snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
            effect.row(s.evals(), &key)
        })? {
            return decoded(v);
        }
        let provenance = if let Some(binding) = binding {
            json!({"kind":devworks_core::kernel::derivation::DerivedKind::ProviderNativeContinuation.as_str(),"nativeBinding":binding,"managedRequest":effect.request,"source":effect.profile.source_digest()})
        } else {
            json!({"kind":"ManagedTrialInput","request":effect.request,"source":effect.profile.source_digest()})
        };
        let stage = self
            .artifacts
            .stage_host_bytes(self.store.as_ref(), bytes, provenance.clone())?
            .map_err(|_| StorageError::ViewUnavailable)?;
        let pending = stage.clone();
        let service = self.artifacts.clone();
        let media = media.to_owned();
        let result = run_write(self.store.as_ref(), WriteOptions::host_state(), move |tx| {
            effect.profile.authorize_effect(tx)?;
            if let Some(v) = effect.row(tx.evals(), &key)? {
                return decoded(v);
            }
            let version = service.commit_host_bytes_in_scope(
                tx,
                &pending,
                HostArtifactPublication {
                    title: "Managed trial provider input",
                    media_type: &media,
                    provenance,
                    scope: ArtifactScope::Project(effect.profile.key().project.clone()),
                    owner: effect.profile.parent_person().principal().clone(),
                },
            )?;
            let reference = version_ref(&version);
            effect.put(tx, &key, json!(reference))?;
            Ok(reference)
        });
        self.artifacts
            .settle_host_bytes(self.store.as_ref(), &stage, result.is_ok());
        result
    }
}

#[cfg(feature = "test-support")]
#[path = "managed_effect/scripted.rs"]
pub(super) mod scripted;

#[cfg(feature = "test-support")]
pub use scripted::ManagedInterruption;
