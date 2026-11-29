//! A restart holds the exact child until a current Human authorizes its displayed native hold.
use super::*;
use devworks_core::ports::storage::run_write;
use devworks_core::services::evals::managed_profile::{
    assignment::resume_local,
    restart::{AuthorizedRestart, RestartRequest},
};

/// Constructed only by the native parent journal. A fresh independent reviewer
/// can take over only when the prior launch had no externally emitted stages.
pub(crate) enum ManagedRestartEffects {
    Unsent(Digest),
    ContinuingSession(Digest),
}
impl ManagedRestartEffects {
    pub(crate) fn unsent(facts: &impl Serialize) -> Self {
        Self::Unsent(digest(&("unsent", facts)))
    }
    pub(crate) fn continuing_session(facts: &impl Serialize) -> Self {
        Self::ContinuingSession(digest(&("continuing", facts)))
    }
    pub(in crate::trials) fn digest(&self) -> &Digest {
        match self {
            Self::Unsent(value) | Self::ContinuingSession(value) => value,
        }
    }
}

impl ManagedProfile {
    pub async fn restart_request(self: &Arc<Self>) -> Result<RestartRequest, StorageError> {
        let p = self.clone();
        store::write(&self.owner.parent, WriteOptions::host_state(), move |tx| {
            p.authorize_parent(tx)
        })
        .await?;
        let p = self.clone();
        store::write(self.store(), WriteOptions::recovery(), move |tx| {
            let control = ControlService::new(p.opened.ids.clone());
            devworks_core::services::evals::managed_profile::restart::inspect(
                tx, &p.key, &p.local, &control,
            )
        })
        .await
    }

    /// Resume an unspent trial after a person explicitly authorizes this exact child hold.
    pub async fn continue_before_first_effect(
        self: &Arc<Self>,
        person: &InvocationContext,
        request: &RestartRequest,
    ) -> Result<ManagedProfile, StorageError> {
        self.continue_with_journal(person, request, no_prior_effect)
            .await
    }

    /// Only the trusted parent effect journal may permit prior reservations or receipt replay.
    pub(in crate::trials) async fn continue_with_journal(
        self: &Arc<Self>,
        person: &InvocationContext,
        request: &RestartRequest,
        check: fn(
            &ManagedProfile,
            &mut dyn WriteTransaction,
        ) -> Result<ManagedRestartEffects, StorageError>,
    ) -> Result<ManagedProfile, StorageError> {
        if person.principal() != self.request.person.principal()
            || person.store_id() != self.request.person.store_id()
            || person.project_id() != Some(&self.key.project)
            || person.principal_kind() != PrincipalKind::Human
        {
            return Err(StorageError::ScopeDenied);
        }
        let actual = self.restart_request().await?;
        if json!(actual) != json!(request) {
            return Err(StorageError::ScopeDenied);
        }
        let p = self.clone();
        let human = person.clone();
        let target = request.clone();
        let auth = store::write(&self.owner.parent, WriteOptions::host_state(), move |tx| {
            let effects = p.check_continuation(tx, check)?;
            AuthorizedRestart::record(tx, &human, &p.key, &target, effects.digest())
        })
        .await?;
        let owner = self.clone();
        let human = person.clone();
        let target = request.clone();
        let local = store::write(&self.owner.parent, WriteOptions::host_state(), move |tx| {
            let effects = owner.check_continuation(tx, check)?;
            // This authorization already committed in the parent. Hold its authority and
            // native attempt journal stable while the child spends the one-use grant.
            let verified =
                AuthorizedRestart::record(tx, &human, &owner.key, &target, effects.digest())?;
            if verified.digest() != auth.digest() {
                return Err(StorageError::ScopeDenied);
            }
            let profile = owner.clone();
            run_write(&**owner.store(), WriteOptions::host_state(), move |child| {
                profile.resume_child(child, &auth)
            })
        })
        .await?;
        let mut input = self.owner.inputs(&self.request).await?;
        if !input.assignment.current_for(&self.original_assignment)? {
            return Err(StorageError::ScopeDenied);
        }
        input.assignment = self.original_assignment.clone();
        input.source = self.source.clone();
        self.owner
            .bind_opened(
                self.request.clone(),
                self.key.clone(),
                input,
                self.opened.clone(),
                local,
                self.producer.clone(),
            )
            .await
    }
    fn check_continuation(
        &self,
        tx: &mut dyn WriteTransaction,
        check: fn(
            &ManagedProfile,
            &mut dyn WriteTransaction,
        ) -> Result<ManagedRestartEffects, StorageError>,
    ) -> Result<ManagedRestartEffects, StorageError> {
        self.authorize_parent(tx)?;
        let proof = check(self, tx)?;
        if matches!(
            self.original_assignment.independent_review,
            Some(IndependentReview::Plan { .. })
        ) && matches!(proof, ManagedRestartEffects::ContinuingSession(_))
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(proof)
    }

    fn resume_child(
        &self,
        tx: &mut dyn WriteTransaction,
        authorization: &AuthorizedRestart,
    ) -> Result<LocalWork, StorageError> {
        let control = Arc::new(ControlService::new(self.opened.ids.clone()));
        let agents = AgentService::new(self.opened.ids.clone(), control.clone());
        let host = AgentLauncher::host_context(&*self.opened.store, &*self.opened.ids);
        let activation =
            authorization.continue_root(tx, &host, &self.key, &self.local, &control)?;
        let local = resume_local(
            tx,
            &host,
            &self.local,
            &self.original_assignment,
            &activation,
            &agents,
            |session, agent, act| {
                AgentLauncher::turn_context(
                    &*self.opened.store,
                    &*self.opened.ids,
                    session,
                    agent.assignment_id.clone(),
                    act.id.clone(),
                    act.owner_epoch,
                )
            },
        )?;
        let row = tx
            .configuration()
            .current(&ConfigScope::Workspace, "eval.managed.profile")?
            .ok_or(StorageError::ScopeDenied)?;
        let mut body = row.body;
        body["restart"] = json!({"authorization":authorization.digest(),"previousActivation":self.local.activation,"currentActivation":local.activation});
        body["local"] = json!(local);
        tx.configuration().append_revision(
            &ConfigScope::Workspace,
            "eval.managed.profile",
            row.revision,
            1,
            body,
        )?;
        Ok(local)
    }
}

fn no_prior_effect(
    profile: &ManagedProfile,
    tx: &mut dyn WriteTransaction,
) -> Result<ManagedRestartEffects, StorageError> {
    let key = profile.key();
    let marker = format!("managed/attempts/{}", key.digest()?.as_str());
    if tx
        .evals()
        .eval_evidence(&key.project, &key.campaign, &marker)?
        .is_some()
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(ManagedRestartEffects::unsent(&"no-attempts"))
}

pub(super) fn rebound_receipt(
    tx: &mut dyn WriteTransaction,
    key: &ProfileKey,
    restart: &Value,
    binding: &InputReceipt,
    base: &str,
) -> Result<String, StorageError> {
    let id = restart["authorization"]
        .as_str()
        .ok_or(StorageError::ScopeDenied)?;
    let auth = tx
        .evals()
        .eval_evidence(
            &key.project,
            &key.campaign,
            &format!("managed/restart/{id}"),
        )?
        .ok_or(StorageError::ScopeDenied)?;
    let target = &auth["authorization"]["request"];
    if auth["authorization"]["profile"] != json!(key)
        || target["profile"] != json!(key.digest()?)
        || target["child"] != json!(binding.child)
        || target["root"] != json!(binding.root)
        || target["previousActivation"] != restart["previousActivation"]
        || restart["currentActivation"] != json!(binding.activation)
    {
        return Err(StorageError::ScopeDenied);
    }
    let prior = restart["previousActivation"]
        .as_str()
        .ok_or(StorageError::ScopeDenied)?;
    let initial = tx
        .evals()
        .eval_evidence(&key.project, &key.campaign, base)?
        .ok_or(StorageError::ScopeDenied)?;
    if InputReceipt::decode(initial)?.activation.as_str() != prior {
        let previous = tx
            .evals()
            .eval_evidence(&key.project, &key.campaign, &format!("{base}/{prior}"))?
            .ok_or(StorageError::ScopeDenied)?;
        if InputReceipt::decode(previous)?.activation.as_str() != prior {
            return Err(StorageError::ScopeDenied);
        }
    }
    Ok(format!("{base}/{}", binding.activation.as_str()))
}

impl ManagedAssignments {
    // The ordinary native renderer requires an active assignment. A held assignment may
    // inspect its already sealed input receipt; only a new native launch can render or send.
    #[allow(
        clippy::too_many_arguments,
        reason = "Recover the exact previous private assignment and its replacement"
    )]
    pub(super) async fn bind_interrupted(
        &self,
        request: Request,
        key: ProfileKey,
        input: Inputs,
        opened: OpenedProfile,
        local: LocalWork,
        producer: Digest,
        actor: InvocationContext,
    ) -> Result<ManagedProfile, StorageError> {
        let p = key.clone();
        let l = local.clone();
        let person = request.person.clone();
        let child = opened.store.info().store_id;
        let original = input.original.clone();
        let source = input.source.clone();
        let routing = input.routing.digest.clone();
        let image = producer.clone();
        let who = actor.principal().clone();
        let session = actor.session_id().cloned();
        let rubric = request.case.measurement_digest(&request.check);
        let (classifier_material, classifier_rendered, actor_material) =
            store::write(&self.parent, WriteOptions::host_state(), move |tx| {
                authorize(tx, &person, &p.project)?;
                let base = format!("managed/inputs/{}", p.digest()?.as_str());
                let initial = tx
                    .evals()
                    .eval_evidence(&p.project, &p.campaign, &base)?
                    .ok_or(StorageError::ScopeDenied)?;
                let initial = InputReceipt::decode(initial)?;
                let row = if initial.activation == l.activation {
                    initial
                } else {
                    InputReceipt::decode(
                        tx.evals()
                            .eval_evidence(
                                &p.project,
                                &p.campaign,
                                &format!("{base}/{}", l.activation.as_str()),
                            )?
                            .ok_or(StorageError::ScopeDenied)?,
                    )?
                };
                if row.child != child
                    || row.root != l.root
                    || row.assignment != l.agent.assignment_id
                    || row.principal != who
                    || Some(&row.session) != session.as_ref()
                    || row.activation != l.activation
                    || row.epoch != l.epoch
                    || row.source != source
                    || row.routing != routing
                    || row.preparation != p.preparation
                    || row.producer != image
                    || row.measurement != rubric
                    || row.original_classifier != digest(&original.classifier)
                    || row.original_classifier_rendered != digest(&original.classifier_rendered)
                    || row.original_task != digest(&original.task)
                    || tx.running_image() != Some(image)
                {
                    return Err(StorageError::ScopeDenied);
                }
                Ok((row.classifier, row.classifier_rendered, row.task))
            })
            .await?;
        let restored = ManagedProfile {
            original_assignment: input.assignment,
            case_material: input.case_material,
            classifier_material,
            classifier_rendered,
            actor_material,
            owner: self.clone(),
            request,
            key,
            source: input.source,
            routing: input.routing,
            producer,
            opened,
            local,
            actor,
        };
        let verify = Arc::new(restored);
        let v = verify.clone();
        store::write(&self.parent, WriteOptions::host_state(), move |tx| {
            v.authorize_parent(tx)
        })
        .await?;
        Arc::try_unwrap(verify).map_err(|_| StorageError::Busy)
    }
}

/// Native identities on either side of one authenticated private restart. The effect
/// owner uses the recorded authorization and journal digest to verify a pre-send alias.
#[derive(Debug, Clone)]
pub struct ManagedRestartLineage {
    pub authorization: Digest,
    pub journal: Digest,
    pub previous_activation: Id,
    pub previous_session: Id,
    pub previous_assignment: AssignmentId,
    pub activation: Id,
    pub session: Id,
    pub assignment: AssignmentId,
}
impl ManagedProfile {
    pub fn restart_lineage(
        &self,
        tx: &mut dyn WriteTransaction,
    ) -> Result<Option<ManagedRestartLineage>, StorageError> {
        use devworks_core::ports::storage::{BlockerState, read_snapshot};
        self.authorize_parent(tx)?;
        let local = read_snapshot(&*self.opened.store, &Default::default(), |s| {
            let row = s
                .configuration()
                .current(&ConfigScope::Workspace, "eval.managed.profile")?
                .ok_or(StorageError::ScopeDenied)?;
            if row.body["local"] != json!(self.local) {
                return Err(StorageError::ScopeDenied);
            }
            Ok(row.body.get("restart").cloned())
        })?;
        let Some(link) = local else {
            return Ok(None);
        };
        let key = self.key();
        let base = format!("managed/inputs/{}", key.digest()?.as_str());
        let read = |tx: &mut dyn WriteTransaction, tag: &str| -> Result<Value, StorageError> {
            tx.evals()
                .eval_evidence(&key.project, &key.campaign, tag)?
                .ok_or(StorageError::ScopeDenied)
        };
        let current = InputReceipt::decode(read(
            tx,
            &format!("{base}/{}", self.local.activation.as_str()),
        )?)?;
        rebound_receipt(tx, key, &link, &current, &base)?;
        let authorization: Digest = serde_json::from_value(link["authorization"].clone())
            .map_err(|_| StorageError::ScopeDenied)?;
        let signed = read(tx, &format!("managed/restart/{}", authorization.as_str()))?;
        let target: RestartRequest =
            serde_json::from_value(signed["authorization"]["request"].clone())
                .map_err(|_| StorageError::ScopeDenied)?;
        let journal = serde_json::from_value(signed["authorization"]["journal"].clone())
            .map_err(|_| StorageError::ScopeDenied)?;
        let first = InputReceipt::decode(read(tx, &base)?)?;
        let previous = if first.activation == target.previous_activation {
            first
        } else {
            InputReceipt::decode(read(
                tx,
                &format!("{base}/{}", target.previous_activation.as_str()),
            )?)?
        };
        let host = self.opened.store.info().host_actor;
        read_snapshot(&*self.opened.store, &Default::default(), |s| {
            let hold = s
                .runs()
                .blocker(&target.hold.hold_id.0)?
                .ok_or(StorageError::ScopeDenied)?;
            let grant_id =
                serde_json::from_value(hold.clearance["clearedWith"]["resumeGrant"].clone())
                    .map_err(|_| StorageError::ScopeDenied)?;
            let grant = s
                .grants()
                .grant(&grant_id)?
                .ok_or(StorageError::ScopeDenied)?;
            if hold.state != BlockerState::Cleared
                || hold.cleared_by.as_ref() != Some(&host)
                || grant.actor != host
                || grant.root_id != target.root
                || grant.active
                || grant.uses_remaining != Some(0)
                || grant.authority_source != format!("managed-restart:{}", authorization.as_str())
            {
                return Err(StorageError::ScopeDenied);
            }
            Ok(())
        })?;
        Ok(Some(ManagedRestartLineage {
            authorization,
            journal,
            previous_activation: previous.activation,
            previous_session: previous.session,
            previous_assignment: previous.assignment,
            activation: current.activation,
            session: current.session,
            assignment: current.assignment,
        }))
    }
}
