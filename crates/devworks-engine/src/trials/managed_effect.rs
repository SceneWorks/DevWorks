//! Parent-side custody of one billable effect of a registered private assignment.
#[path = "managed_effect/evidence.rs"]
mod evidence;
use evidence::{read_evidence, write_evidence};
#[path = "managed_effect/recovery.rs"]
mod recovery;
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
    Unusable {
        retry_at_ms: Option<i64>,
    },
    Uncertain,
    Disqualified,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedResult {
    pub profile: devworks_core::services::evals::managed_profile::ProfileKey,
    pub effect: ManagedEffectRef,
    pub input: Digest,
    pub source: Digest,
    pub routing: Digest,
    pub producer: Digest,
    pub endpoint_profile: String,
    pub upstream: Option<String>,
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
    fn authorize(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        if let Some(phase) = &self.task_phase {
            self.profile.authorize_task_context(tx, phase)?;
            self.profile.authorize_measurement(tx)?;
        } else {
            self.profile.authorize_effect(tx)?;
        }
        let k = self.profile.key();
        let previous = match self.stage {
            Stage::Classifier(0) | Stage::Conversation(1) => None,
            Stage::Classifier(i) => Some(Stage::Classifier(i - 1)),
            Stage::Conversation(i) => Some(Stage::Conversation(
                i.checked_sub(1).ok_or(StorageError::ScopeDenied)?,
            )),
        };
        if let Some(previous) = previous {
            let previous_id = Self::request(&self.profile, &previous);
            let row = read_evidence(
                tx.evals(),
                &k.project,
                &k.campaign,
                &format!("managed/effect/{}/result", previous_id.as_str()),
            )?
            .ok_or(StorageError::ScopeDenied)?;
            let result: ManagedResult =
                serde_json::from_value(row).map_err(|_| invalid("managed trial result"))?;
            match (&self.stage, result.response) {
                (Stage::Classifier(_), ManagedResponse::Unusable { .. })
                | (Stage::Conversation(_), ManagedResponse::Text { .. }) => {}
                _ => return Err(StorageError::ScopeDenied),
            }
        }
        Ok(())
    }
    fn claim_body(&self, a: &StoredInferenceAttempt) -> Result<Value, StorageError> {
        let s = accounting::snapshot(a)?;
        if a.request_id != self.native_request
            || s.admission_key != self.native_request
            || a.project_id.as_ref() != Some(&self.profile.key().project)
            || a.catalog_model_id != self.model
            || a.connection_id != self.connection
            || a.actor_id != *self.profile.parent_person().principal()
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(
            json!({"profile":self.profile.key(),"attempt":a.attempt_id,"request":a.request_id,"effect":self.effect,
            "child": self.profile.store().info().store_id,"source":self.profile.source_digest(),
            "input":self.input,"producer":self.profile.assignment_producer(),"routing":self.profile.routing_digest(),
            "model":a.catalog_model_id,"connection":a.connection_id,"snapshot":s}),
        )
    }
    /// Actual provider accounting has already settled independently of permission to qualify a pair.
    fn finish(
        &self,
        tx: &mut dyn WriteTransaction,
        response: ManagedResponse,
    ) -> Result<ManagedResult, StorageError> {
        if let Some(row) = self.row(tx.evals(), "result")? {
            return serde_json::from_value(row).map_err(|_| invalid("managed effect receipt"));
        }
        let claim = self
            .row(tx.evals(), &recovery::claim_part(self.reservation))?
            .ok_or(StorageError::ScopeDenied)?;
        let id: Id = serde_json::from_value(claim["attempt"].clone())
            .map_err(|_| invalid("managed effect claim"))?;
        let attempt = tx
            .usage()
            .inference_attempt(&id)?
            .ok_or(StorageError::ScopeDenied)?;
        if claim != self.claim_body(&attempt)?
            || self.row(tx.evals(), "dispatch")? != Some(json!(id))
        {
            return Err(StorageError::ScopeDenied);
        }
        let balance = tx
            .usage()
            .attempt_balance(&id)?
            .ok_or(StorageError::ViewUnavailable)?;
        let response = match attempt.state {
            AttemptState::UnknownTail => ManagedResponse::Uncertain,
            AttemptState::Dispatched
                if matches!(response, ManagedResponse::Uncertain)
                    && tx.store().boot_id.as_ref()
                        != Some(&accounting::snapshot(&attempt)?.admitted_boot_id) =>
            {
                ManagedResponse::Uncertain
            }
            AttemptState::Settled if balance.local_quiescent && !balance.unknown_tail => {
                match self.profile.authorize_effect(tx) {
                    Ok(()) => response,
                    Err(StorageError::ScopeDenied) => ManagedResponse::Disqualified,
                    Err(error) => return Err(error),
                }
            }
            _ => return Err(StorageError::Busy),
        };
        let account = self
            .profile
            .selection()
            .connection_generation(&self.connection)
            .ok_or(StorageError::ScopeDenied)?;
        let result = ManagedResult {
            profile: self.profile.key().clone(),
            effect: self.effect.clone(),
            input: self.input.clone(),
            producer: self.profile.assignment_producer().clone(),
            source: self.profile.source_digest().clone(),
            routing: self.profile.routing_digest().clone(),
            endpoint_profile: attempt.endpoint_profile.clone(),
            upstream: attempt.provider_model_id.clone(),
            account_revision: account.account,
            request: self.request.clone(),
            attempt: id,
            model: self.model.clone(),
            connection: self.connection.clone(),
            response,
            priced_micro_usd: balance.priced_micro_usd,
            reserved_micro_usd: balance.reserved_micro_usd,
            monetary_complete: balance.monetary_complete,
        };
        self.put(tx, "result", json!(result))?;
        Ok(result)
    }
}

impl AttemptCustody for Effect {
    fn before_send(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.authorize(tx)?;
        if self.row(tx.evals(), "dispatch")? != Some(json!(attempt.attempt_id)) {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }

    fn claim(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.authorize(tx)?;
        if recovery::current_reservation(&self.profile, tx, &self.request, &self.effect)?
            != self.reservation
        {
            return Err(StorageError::ScopeDenied);
        }
        self.put(
            tx,
            &recovery::claim_part(self.reservation),
            self.claim_body(attempt)?,
        )?;
        let key = self.profile.key();
        let reverse = NativeTrials::managed_reference_key(&self.profile, &self.effect);
        match read_evidence(tx.evals(), &key.project, &key.campaign, &reverse)? {
            Some(id) if id == json!(self.request) => Ok(()),
            Some(_) => Err(StorageError::ScopeDenied),
            None => put(
                tx,
                &key.project,
                &key.campaign,
                reverse,
                json!(self.request),
            ),
        }
    }
    fn dispatch(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.authorize(tx)?;
        if self.row(tx.evals(), &recovery::claim_part(self.reservation))?
            != Some(self.claim_body(attempt)?)
            || self.row(tx.evals(), "dispatch")?.is_some()
        {
            return Err(StorageError::ScopeDenied);
        }
        #[cfg(feature = "test-support")]
        self.interruption
            .check(ManagedInterruption::BeforeDispatch)?;
        self.put(tx, "dispatch", json!(attempt.attempt_id))
    }
}

/// Public scenario and admitted tool history from the real sandbox, after the child selected
/// its local pin. The child receives no write access to this campaign evidence.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SandboxWitness {
    profile: Digest,
    input: Digest,
    pin: Id,
    session: Id,
    turn: u16,
    source: Digest,
    producer: Digest,
    public_prompt: String,
    max_tokens: u32,
}

/// Host-owned public turn and the immutable evidence key required at transport.
pub struct ManagedSandboxTurn {
    pub reference: ManagedEffectRef,
    pub context: ProviderContext,
}
fn with_scenario(mut material: ProviderContext, public_prompt: String) -> ProviderContext {
    material.messages.push(Message {
        role: MessageRole::User,
        content: vec![ContentBlock::Text {
            text: public_prompt,
            cache: None,
        }],
    });
    material
}

impl TrialTurn {
    pub async fn attest_managed(
        &self,
        profile: Arc<ManagedProfile>,
    ) -> Result<ManagedSandboxTurn, StorageError> {
        let key = profile.key();
        if self.campaign != key.campaign
            || self.case_identity != key.case_identity
            || self.snapshot != key.snapshot
            || self.repetition != key.repetition
            || !(1..=MAX_TURNS).contains(&self.turn)
            || self.prompt.len() > 512 * 1024
        {
            return Err(StorageError::ScopeDenied);
        }
        profile.revalidate().await?;
        let local_session = profile
            .actor()
            .session_id()
            .ok_or(StorageError::ScopeDenied)?
            .clone();
        let pin = read_snapshot(profile.store().as_ref(), &ReadOptions::default(), |read| {
            read.router()
                .session_pin(&local_session)?
                .ok_or(StorageError::ScopeDenied)
        })?;
        let turn = u16::from(self.turn);
        let stage = Stage::Conversation(turn);
        let row_key = format!(
            "managed/effect/{}/sandbox",
            Effect::request(&profile, &stage).as_str()
        );
        let result = ManagedEffectRef::Conversation {
            local_session: local_session.clone(),
            pin_id: pin.pin_id.clone(),
            turn,
        };
        let (actor, phase) = profile.current_task_context().await?;
        let context = with_scenario(actor, self.prompt.clone());
        let prompt = self.prompt.clone();
        let parent = profile.parent_store().clone();
        store::write(&parent, WriteOptions::host_state(), move |tx| {
            profile.authorize_task_context(tx, &phase)?;
            profile.authorize_measurement(tx)?;
            let key = profile.key();
            let manifest = saved_manifest(tx.evals(), &key.project, &key.campaign)?
                .ok_or(StorageError::ScopeDenied)?;
            if manifest.owner != *profile.parent_person().principal()
                || manifest.snapshot != key.snapshot
                || manifest.project != key.project
                || key.repetition > manifest.repetitions
                || !(1..=4096).contains(&manifest.arm.max_tokens)
            {
                return Err(StorageError::ScopeDenied);
            }
            let body = json!(SandboxWitness {
                profile: key.digest()?,
                input: phase,
                pin: pin.pin_id,
                session: local_session,
                turn,
                source: profile.source_digest().clone(),
                producer: profile.assignment_producer().clone(),
                public_prompt: prompt,
                max_tokens: manifest.arm.max_tokens
            });
            match read_evidence(tx.evals(), &key.project, &key.campaign, &row_key)? {
                Some(prior) if prior == body => Ok(()),
                Some(_) => Err(StorageError::ScopeDenied),
                None => write_evidence(tx, &key.project, &key.campaign, row_key, body),
            }
        })
        .await?;
        Ok(ManagedSandboxTurn {
            reference: result,
            context,
        })
    }
}

use crate::auto_routing::{auto_decision_input, classifier_material, material_for_decision};
use devworks_core::ports::storage::{OperationRecord, read_snapshot as snapshot};
use devworks_core::protocol::records::{RouteIntent, TierName};
use devworks_core::providers::context::{ContentBlock, Message, MessageRole, ProviderContext};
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
        decision: Option<Assignment>,
    },
}
fn decoded<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, StorageError> {
    serde_json::from_value(v).map_err(|_| invalid("invalid managed native source record"))
}

impl NativeTrials {
    async fn resolve_managed(
        &self,
        profile: Arc<ManagedProfile>,
        reference: ManagedEffectRef,
    ) -> Result<Resolved, StorageError> {
        if self.store.info().store_id != profile.key().parent_store {
            return Err(StorageError::ScopeDenied);
        }
        let session = profile
            .actor()
            .session_id()
            .ok_or(StorageError::ScopeDenied)?;
        if let ManagedEffectRef::Conversation {
            local_session,
            pin_id,
            turn,
        } = &reference
        {
            if local_session != session || !(1..=u16::from(MAX_TURNS)).contains(turn) {
                return Err(StorageError::ScopeDenied);
            }
            let stage = Stage::Conversation(*turn);
            let row_key = format!(
                "managed/effect/{}/sandbox",
                Effect::request(&profile, &stage).as_str()
            );
            let key = profile.key();
            let witness: SandboxWitness =
                snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
                    decoded(
                        read_evidence(s.evals(), &key.project, &key.campaign, &row_key)?
                            .ok_or(StorageError::ScopeDenied)?,
                    )
                })?;
            let (material, phase) = profile.current_task_context().await?;
            if witness.pin != *pin_id
                || witness.session != *session
                || witness.turn != *turn
                || witness.profile != key.digest()?
                || witness.input != phase
                || witness.source != *profile.source_digest()
                || witness.producer != *profile.assignment_producer()
            {
                return Err(StorageError::ScopeDenied);
            }
            let (pin, head, route, requested) =
                snapshot(profile.store().as_ref(), &ReadOptions::default(), |s| {
                    let pin = s
                        .router()
                        .session_pin(session)?
                        .filter(|p| p.pin_id == *pin_id)
                        .ok_or(StorageError::ScopeDenied)?;
                    let session_row = s
                        .sessions()
                        .session(session)?
                        .ok_or(StorageError::ScopeDenied)?;
                    let head = s
                        .sessions()
                        .provider_context_head(session)?
                        .filter(|h| {
                            h.context_epoch == session_row.context_epoch
                                && h.observed_sequence == session_row.last_durable_sequence()
                        })
                        .ok_or(StorageError::ScopeDenied)?;
                    Ok((
                        pin,
                        head,
                        s.router().auto_route(session)?,
                        crate::auto_routing::unpinned_selection(s, profile.actor(), session)?.0,
                    ))
                })?;
            let decision = match (requested, route) {
                (RouteIntent::DevWorksAuto {}, Some(record)) => {
                    let assignment: Assignment =
                        decoded(record.decision.ok_or(StorageError::ScopeDenied)?)?;
                    let source: Source = decoded(record.source)?;
                    if assignment.input_digest != source.material.sha256.as_str()
                        || assignment.rubric_version
                            != devworks_core::services::router::auto_routing::RUBRIC_VERSION
                        || source.rubric_version != assignment.rubric_version
                    {
                        return Err(StorageError::ScopeDenied);
                    }
                    Some(assignment)
                }
                (
                    RouteIntent::Tier {
                        tier: TierName::High,
                    },
                    None,
                ) => None,
                _ => return Err(StorageError::ScopeDenied),
            };
            let tier = decision.as_ref().map_or(TierName::High, |a| a.tier.clone());
            let pinned: RouteIntent =
                serde_json::from_str(&pin.intent).map_err(|_| invalid("managed native pin"))?;
            match (&pinned, &decision) {
                (RouteIntent::DevWorksAuto {}, Some(_)) => {}
                (RouteIntent::Tier { tier: t }, _) if json!(t) == json!(tier) => {}
                _ => return Err(StorageError::ScopeDenied),
            }
            let binding: devworks_core::protocol::provider::NativeBinding = decoded(head.binding)?;
            let account = profile
                .selection()
                .connection_generation(&pin.connection_id)
                .ok_or(StorageError::ScopeDenied)?;
            if binding.connection_id != pin.connection_id
                || binding.model_id != pin.model_id
                || binding.account_revision.get() != account.account
                || json!(binding.endpoint_profile) != json!(account.profile)
                || binding.context_epoch.get() != head.context_epoch
                || pin.endpoint_profile.as_ref() != Some(&account.profile)
            {
                return Err(StorageError::ScopeDenied);
            }
            let material = with_scenario(material, witness.public_prompt);
            let artifact: ArtifactRef = decoded(head.artifact)?;
            let (recorded, _) = profile
                .artifacts()
                .read_exact(
                    profile.store().as_ref(),
                    profile.actor(),
                    &artifact,
                    8 * 1024 * 1024,
                )
                .map_err(|_| StorageError::ScopeDenied)?;
            let from_head: ProviderContext =
                serde_json::from_slice(&recorded).map_err(|_| invalid("managed context head"))?;
            if digest(&material) != digest(&from_head) {
                return Err(StorageError::ScopeDenied);
            }
            let effect = Arc::new(Effect::new(
                profile,
                stage,
                reference,
                pin.model_id.clone(),
                pin.connection_id.clone(),
                digest(&material),
                Some(phase),
                #[cfg(feature = "test-support")]
                self.managed_interruptions.clone(),
            ));
            let route = AuxiliaryRoute {
                model_id: pin.model_id,
                connection_id: pin.connection_id,
                upstream_model_id: pin.upstream_model_id.ok_or(StorageError::ScopeDenied)?,
                endpoint_profile: pin.endpoint_profile.ok_or(StorageError::ScopeDenied)?,
                requested_effort: pin.requested_effort,
                effective_effort: pin.effective_effort,
                pin_id: None,
            };
            return Ok(Resolved {
                effect,
                material,
                path: Path::Conversation {
                    route,
                    intent: RouteIntent::Tier { tier },
                    capabilities: pin.required_capabilities,
                    capacity: witness.max_tokens,
                    decision,
                },
            });
        }
        let (record, operation) =
            snapshot(profile.store().as_ref(), &ReadOptions::default(), |s| {
                let record = s
                    .router()
                    .auto_route(session)?
                    .ok_or(StorageError::ScopeDenied)?;
                let operation = record
                    .systemone_operation
                    .as_ref()
                    .map(|id| {
                        s.operations()
                            .operation(id)?
                            .ok_or(StorageError::ScopeDenied)
                    })
                    .transpose()?;
                Ok((record, operation))
            })?;
        let source: Source = decoded(record.source)?;
        let material = classifier_material(
            profile.store().as_ref(),
            profile.actor(),
            profile.classifier_context().await?,
        )?;
        let (bytes, _) = profile
            .artifacts()
            .read_exact(
                profile.store().as_ref(),
                profile.actor(),
                &source.material,
                8 * 1024 * 1024,
            )
            .map_err(|_| StorageError::ScopeDenied)?;
        let recorded: ProviderContext =
            serde_json::from_slice(&bytes).map_err(|_| invalid("managed classifier source"))?;
        use devworks_core::services::router::auto_routing::{
            CLASSIFIER_INSTRUCTIONS, RUBRIC, RUBRIC_VERSION,
        };
        if digest(&recorded) != digest(&material)
            || source.rubric_version != RUBRIC_VERSION
            || source.classifier_instructions != CLASSIFIER_INSTRUCTIONS
            || source.criteria
                != RUBRIC
                    .iter()
                    .map(|(n, d)| (n.to_string(), d.to_string()))
                    .collect::<Vec<_>>()
        {
            return Err(StorageError::ScopeDenied);
        }
        let allocation = operation
            .as_ref()
            .map(devworks_core::services::router::decisions::allocated_candidates)
            .transpose()?
            .unwrap_or_default();
        let (index, model, connection, path) = match &reference {
            ManagedEffectRef::SystemOne {
                local_operation,
                candidate_id,
                candidate_revision,
            } => {
                let operation = operation
                    .filter(|op| {
                        op.id == *local_operation
                            && op.state == devworks_core::protocol::OperationState::Dispatching
                            && op.capability
                                == devworks_core::services::router::decisions::OPERATION
                    })
                    .ok_or(StorageError::ScopeDenied)?;
                let intent: DecisionIntent = decoded(operation.payload.clone())?;
                let (text, media) = material_for_decision(&material)?;
                let expected = auto_decision_input(&source, &text, &media);
                if json!(intent.requirements)
                    != json!(
                        devworks_core::providers::systemone::requirements(&expected)
                            .map_err(|_| StorageError::ScopeDenied)?
                    )
                    || !intent.automatic_tier
                    || intent.actor != *profile.actor().principal()
                    || json!(intent.input) != json!(expected)
                    || intent.source_context(&profile.store().info())?.session_id() != Some(session)
                {
                    return Err(StorageError::ScopeDenied);
                }
                let (index, candidate) = allocation
                    .iter()
                    .enumerate()
                    .find(|(_, c)| {
                        c.model_id == *candidate_id && c.revision == candidate_revision.get()
                    })
                    .ok_or(StorageError::ScopeDenied)?;
                let connection =
                    snapshot(profile.store().as_ref(), &ReadOptions::default(), |s| {
                        s.router()
                            .decision_model(candidate_id)?
                            .filter(|m| m.revision == candidate.revision)
                            .map(|m| m.connection_id)
                            .ok_or(StorageError::ScopeDenied)
                    })?;
                (
                    index,
                    candidate_id.clone(),
                    connection,
                    Path::SystemOne {
                        operation,
                        candidate: candidate.clone(),
                    },
                )
            }
            ManagedEffectRef::Low {
                local_session,
                candidate_id,
                candidate_revision,
                ordinal,
            } => {
                if local_session != session {
                    return Err(StorageError::ScopeDenied);
                }
                let candidates: Vec<LowCandidate> =
                    decoded(record.low_plan.ok_or(StorageError::ScopeDenied)?)?;
                let (i, candidate) = candidates
                    .into_iter()
                    .enumerate()
                    .find(|(_, c)| {
                        c.model_id == *candidate_id
                            && c.model_revision == candidate_revision.get()
                            && c.ordinal == *ordinal
                    })
                    .ok_or(StorageError::ScopeDenied)?;
                (
                    allocation.len() + i,
                    candidate_id.clone(),
                    candidate.connection_id.clone(),
                    Path::Low { candidate },
                )
            }
            _ => unreachable!(),
        };
        let stage = Stage::Classifier(index.try_into().map_err(|_| StorageError::ScopeDenied)?);
        let effect = Arc::new(Effect::new(
            profile,
            stage,
            reference,
            model,
            connection,
            digest(&material),
            None,
            #[cfg(feature = "test-support")]
            self.managed_interruptions.clone(),
        ));
        Ok(Resolved {
            effect,
            material,
            path,
        })
    }
}

impl NativeTrials {
    fn managed_reference_key(profile: &ManagedProfile, reference: &ManagedEffectRef) -> String {
        format!(
            "managed/ref/{}",
            digest(&(profile.key(), reference)).as_str()
        )
    }

    async fn managed_receipt(
        &self,
        profile: Arc<ManagedProfile>,
        reverse: String,
    ) -> Result<Option<ManagedResult>, StorageError> {
        store::write(&self.store, WriteOptions::host_state(), move |tx| {
            let k = profile.key();
            let Some(request) = read_evidence(tx.evals(), &k.project, &k.campaign, &reverse)?
            else {
                return Ok(None);
            };
            let request: Id = decoded(request)?;
            let Some(row) = read_evidence(
                tx.evals(),
                &k.project,
                &k.campaign,
                &format!("managed/effect/{}/result", request.as_str()),
            )?
            else {
                return Ok(None);
            };
            let mut result: ManagedResult = decoded(row)?;
            if result.request != request {
                return Err(StorageError::ScopeDenied);
            }
            match profile.authorize_effect(tx) {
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
        if cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        let reverse_key = Self::managed_reference_key(&profile, &reference);
        if let Some(result) = self.managed_receipt(profile.clone(), reverse_key).await? {
            return Ok(result);
        }
        let resolved = self.resolve_managed(profile.clone(), reference).await?;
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
            .managed_receipt(
                profile.clone(),
                Self::managed_reference_key(&profile, &effect.effect),
            )
            .await?
        {
            // Receipt recovery is independent of the current boot's local execution lease.
            return Ok(prior);
        }
        let selected = profile.clone();
        let request = effect.request.clone();
        let reference = effect.effect.clone();
        let number = store::write(&self.store, WriteOptions::host_state(), move |tx| {
            recovery::current_reservation(&selected, tx, &request, &reference)
        })
        .await?;
        let unique = Arc::get_mut(&mut effect).ok_or(StorageError::Busy)?;
        unique.reservation = number;
        unique.native_request = recovery::physical(&unique.request, number);
        let grant = person_grant(
            self.store.as_ref(),
            profile.parent_person(),
            &OperationId(profile.parent_person().invocation_id().clone()),
        )
        .map_err(|_| StorageError::ScopeDenied)?;
        // A definitive native generation may have survived a crash before receipt publication.
        let dispatched = snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
            effect.row(s.evals(), "dispatch")
        })?
        .is_some();
        if !dispatched {
            profile.revalidate().await?;
        }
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
                let result = if dispatched {
                    self.providers
                        .recorded_result(&effect.native_request, &effect.native_request)?
                } else {
                    let mut material = resolved.material;
                    let mut images = false;
                    for block in material.messages.iter_mut().flat_map(|m| &mut m.content) {
                        if let ContentBlock::Image { artifact, .. } = block {
                            let (bytes, _) = profile
                                .artifacts()
                                .read_exact(
                                    profile.store().as_ref(),
                                    profile.actor(),
                                    artifact,
                                    8 * 1024 * 1024,
                                )
                                .map_err(|_| StorageError::ScopeDenied)?;
                            *artifact =
                                self.managed_bytes(effect.clone(), &bytes, &artifact.media_type)?;
                            images = true;
                        }
                    }
                    let material = serde_json::to_vec(&material)
                        .map_err(|_| invalid("managed generation context"))?;
                    let input = self.managed_bytes(
                        effect.clone(),
                        &material,
                        "application/vnd.devworks.provider-context+json",
                    )?;
                    let (route, selection, capacity) = match path {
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
                            )
                        }
                        Path::Conversation {
                            route,
                            intent,
                            capabilities,
                            capacity,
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
                            )
                        }
                        _ => unreachable!(),
                    };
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
                    let invocation = self
                        .providers
                        .produce_with_custody(invocation, Some(cancel), Some(effect.clone()))
                        .await?;
                    if matches!(
                        invocation.accounting,
                        devworks_core::services::usage::host::DriveOutcome::Refused(_)
                    ) {
                        return Err(StorageError::ScopeDenied);
                    }
                    invocation.result
                };
                use devworks_core::services::usage::accounting::AttemptEnd;
                match (result.outcome, result.result_artifact) {
                    (Some(AttemptEnd::Completed), Some(output)) => {
                        let binding = result.binding.ok_or(StorageError::ScopeDenied)?;
                        if binding.model_id != effect.model
                            || binding.connection_id != effect.connection
                        {
                            return Err(StorageError::ScopeDenied);
                        }
                        let limit = if classifier { 1024 } else { 1024 * 1024 };
                        match self.artifacts.read_exact(self.store.as_ref(),&grant.context,&output,limit){
                            Ok((bytes,_))=>match String::from_utf8(bytes) {
                                Ok(text) if classifier=>devworks_core::services::router::auto_routing::parse_tier(text.trim()).map_or(
                                    ManagedResponse::Unusable{retry_at_ms:None}, |tier|ManagedResponse::Tier{tier}),
                                Ok(text)=>ManagedResponse::Text{text},
                                Err(_)=>ManagedResponse::Unusable{retry_at_ms:None}
                            },
                            Err(devworks_core::services::artifacts::lifecycle::ExactReadRefusal::TooLarge{..})=>ManagedResponse::Unusable{retry_at_ms:None},
                            Err(_)=>return Err(StorageError::ViewUnavailable),
                        }
                    }
                    (None | Some(AttemptEnd::UnknownTail), _) => ManagedResponse::Uncertain,
                    _ => ManagedResponse::Unusable {
                        retry_at_ms: result.retry_at_ms,
                    },
                }
            }
        };
        #[cfg(feature = "test-support")]
        self.managed_interruptions
            .check(ManagedInterruption::BeforeResult)?;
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
        use devworks_core::{
            ports::storage::{ArtifactScope, run_write},
            services::artifacts::{host::HostArtifactPublication, version_ref},
        };
        let key = format!(
            "input/{}/{}",
            sha256_hex(media.as_bytes()),
            sha256_hex(bytes)
        );
        if let Some(v) = snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
            effect.row(s.evals(), &key)
        })? {
            return decoded(v);
        }
        let provenance = json!({"kind":"ManagedTrialInput","request":effect.request,"source":effect.profile.source_digest()});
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

impl ManagedProfile {
    /// Capture the normal immutable source before the private native owner allocates either
    /// classifier. The same renderer and storage transaction serve ordinary managed turns.
    pub async fn capture_classifier(&self, cancel: &Cancellation) -> Result<Source, StorageError> {
        self.revalidate().await?;
        let requested = snapshot(self.store().as_ref(), &ReadOptions::default(), |s| {
            crate::auto_routing::unpinned_selection(
                s,
                self.actor(),
                self.actor().session_id().ok_or(StorageError::ScopeDenied)?,
            )
        })?;
        if !matches!(requested.0, RouteIntent::DevWorksAuto {}) {
            return Err(StorageError::ScopeDenied);
        }
        let context = classifier_material(
            self.store().as_ref(),
            self.actor(),
            self.classifier_context().await?,
        )?;
        crate::auto_routing::capture_source(
            self.store().as_ref(),
            self.artifacts(),
            self.actor(),
            "managed-assignment".into(),
            context,
            cancel,
        )
    }
}

impl ManagedProfile {
    /// The native child decision owner enqueues the exact bounded choice and owns its
    /// physical pool cursor. It cannot open the parent's provider or acquire a credential.
    pub async fn enqueue_classifier(
        &self,
        cancel: &Cancellation,
    ) -> Result<Option<OperationId>, StorageError> {
        let source = self.capture_classifier(cancel).await?;
        let context = classifier_material(
            self.store().as_ref(),
            self.actor(),
            self.classifier_context().await?,
        )?;
        let (text, media) = material_for_decision(&context)?;
        let request = auto_decision_input(&source, &text, &media);
        let service = devworks_core::services::router::decisions::DecisionService::new(Arc::new(
            self.local_router(),
        ));
        let actor = self.actor().clone();
        store::write(self.store(), WriteOptions::observed(), move |tx| {
            service.enqueue_auto(tx, &actor, &request)
        })
        .await
    }
}
impl NativeTrials {
    /// Called by the private operation dispatcher after it owns the actual child operation.
    pub async fn allocate_managed_classifier(
        &self,
        profile: Arc<ManagedProfile>,
        operation: OperationId,
    ) -> Result<Vec<ManagedEffectRef>, StorageError> {
        profile.revalidate().await?;
        let session = profile
            .actor()
            .session_id()
            .ok_or(StorageError::ScopeDenied)?;
        let (source, op) = snapshot(profile.store().as_ref(), &ReadOptions::default(), |s| {
            let row = s
                .router()
                .auto_route(session)?
                .ok_or(StorageError::ScopeDenied)?;
            if row.systemone_operation.as_ref() != Some(&operation) {
                return Err(StorageError::ScopeDenied);
            }
            Ok((
                decoded::<Source>(row.source)?,
                s.operations()
                    .operation(&operation)?
                    .ok_or(StorageError::ScopeDenied)?,
            ))
        })?;
        let intent: DecisionIntent = decoded(op.payload.clone())?;
        let ctx = classifier_material(
            profile.store().as_ref(),
            profile.actor(),
            profile.classifier_context().await?,
        )?;
        let (text, media) = material_for_decision(&ctx)?;
        let expected = auto_decision_input(&source, &text, &media);
        if json!(expected) != json!(intent.input)
            || !intent.automatic_tier
            || intent.actor != *profile.actor().principal()
            || json!(
                devworks_core::providers::systemone::requirements(&expected)
                    .map_err(|_| StorageError::ScopeDenied)?
            ) != json!(intent.requirements)
            || op.state != devworks_core::protocol::OperationState::Dispatching
        {
            return Err(StorageError::ScopeDenied);
        }
        let owner = self
            .providers
            .managed_decisions
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or(StorageError::ViewUnavailable)?;
        let parent = profile.parent_person().clone();
        let verify = profile.clone();
        store::write(&self.store, WriteOptions::host_state(), move |tx| {
            verify.authorize_effect(tx)
        })
        .await?;
        let candidates =
            tokio::task::spawn_blocking(move || owner.allocate_managed(&profile, op, &parent))
                .await
                .map_err(|_| StorageError::ViewUnavailable)??;
        candidates
            .into_iter()
            .map(|c| {
                Ok(ManagedEffectRef::SystemOne {
                    local_operation: operation.clone(),
                    candidate_id: c.model_id,
                    candidate_revision: Revision::new(c.revision)
                        .map_err(|_| invalid("decision revision"))?,
                })
            })
            .collect()
    }
}

#[cfg(feature = "test-support")]
#[path = "managed_effect/scripted.rs"]
pub(super) mod scripted;

#[cfg(feature = "test-support")]
pub use scripted::ManagedInterruption;
