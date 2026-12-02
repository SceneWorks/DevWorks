//! Resolve the child-owned selected model, source artifact and context head before parent admission.
use super::*;

impl NativeTrials {
    pub(super) async fn resolve_managed(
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
                "managed/effect/{}/sandbox/{}",
                Effect::request(&profile, &stage).as_str(),
                digest(&reference).as_str()
            );
            let key = profile.key();
            let witness: SandboxWitness =
                snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
                    decoded(
                        read_evidence(s.evals(), &key.project, &key.campaign, &row_key)?
                            .ok_or(StorageError::ScopeDenied)?,
                    )
                })?;
            // Poll the private renderer on the executor independently of the complete signed
            // task/parent-transport call chain. Rendering revalidates the full source assignment.
            let child = profile.clone();
            let prompt = witness.public_prompt.clone();
            let ordinal = *turn;
            let (outbound, phase) = tokio::spawn(async move {
                let k = child.key();
                child
                    .outbound_sandbox_task(super::managed_assignment::ManagedSandboxInput {
                        campaign: &k.campaign,
                        case_identity: &k.case_identity,
                        snapshot: &k.snapshot,
                        repetition: k.repetition,
                        turn: u8::try_from(ordinal).map_err(|_| StorageError::ScopeDenied)?,
                        prompt: &prompt,
                    })
                    .await
            })
            .await
            .map_err(|_| StorageError::ViewUnavailable)??;
            if outbound.pin != *pin_id || outbound.response_headroom > i64::from(witness.max_tokens)
            {
                return Err(StorageError::ScopeDenied);
            }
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
            let (pin, route, requested) =
                snapshot(profile.store().as_ref(), &ReadOptions::default(), |s| {
                    let pin = s
                        .router()
                        .session_pin(session)?
                        .filter(|p| p.pin_id == *pin_id)
                        .ok_or(StorageError::ScopeDenied)?;
                    Ok((
                        pin,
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
            let account = profile
                .selection()
                .connection_generation(&pin.connection_id)
                .ok_or(StorageError::ScopeDenied)?;
            if outbound.parent_account_revision.get() != account.account
                || Some(outbound.parent_model_revision.get())
                    != profile.selection().model_revision(&pin.model_id)
                || outbound.pin_revision.get() != pin.revision
                || outbound.binding.model_id != pin.model_id
                || outbound.binding.connection_id != pin.connection_id
                || pin.upstream_model_id.as_ref() != Some(&outbound.upstream_model)
                || json!(outbound.intent) != json!(pinned)
            {
                return Err(StorageError::ScopeDenied);
            }
            let material = outbound.context;
            let before = snapshot(profile.store().as_ref(), &ReadOptions::default(), |s| {
                let h = s
                    .sessions()
                    .provider_context_head(session)?
                    .ok_or(StorageError::ScopeDenied)?;
                if h.artifact != json!(outbound.head) || h.binding != json!(outbound.binding) {
                    return Err(StorageError::ScopeDenied);
                }
                Ok(h.observed_sequence)
            })?;
            let mut effect = Effect::new(
                profile,
                stage,
                reference,
                pin.model_id.clone(),
                pin.connection_id.clone(),
                phase.clone(),
                Some(phase),
                #[cfg(feature = "test-support")]
                self.managed_interruptions.clone(),
            );
            effect.transcript = Some(ManagedTranscript {
                after_sequence: before,
                binding: outbound.binding.clone(),
            });
            let effect = Arc::new(effect);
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
                    capabilities: outbound.required_capabilities,
                    capacity: u32::try_from(outbound.response_headroom)
                        .map_err(|_| StorageError::ScopeDenied)?,
                    tools: outbound.tools,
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
        let material = profile.classifier_rendered_context().await?;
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
        let mut effect = Effect::new(
            profile,
            stage,
            reference,
            model,
            connection,
            digest(&material),
            None,
            #[cfg(feature = "test-support")]
            self.managed_interruptions.clone(),
        );
        if let Path::SystemOne { operation, .. } = &path {
            effect.decision_delivery = Some(effect.private_delivery(&operation.id, None)?);
        }
        let effect = Arc::new(effect);
        Ok(Resolved {
            effect,
            material,
            path,
        })
    }
}

impl ManagedProfile {
    /// Capture the normal immutable source before the private native owner allocates either
    /// classifier. The same renderer and storage transaction serve ordinary managed turns.
    pub async fn capture_classifier(&self, cancel: &Cancellation) -> Result<Source, StorageError> {
        self.revalidate().await?;
        let actor = self.actor().clone();
        let requested = store::read(self.store(), move |s| {
            crate::auto_routing::unpinned_selection(
                s,
                &actor,
                actor.session_id().ok_or(StorageError::ScopeDenied)?,
            )
        })
        .await?;
        if !matches!(requested.0, RouteIntent::DevWorksAuto {}) {
            return Err(StorageError::ScopeDenied);
        }
        let context = self.classifier_rendered_context().await?;
        let (storage, artifacts, actor, cancel) = (
            self.store().clone(),
            self.artifacts().clone(),
            self.actor().clone(),
            cancel.clone(),
        );
        store::blocking(move || {
            crate::auto_routing::capture_source(
                storage.as_ref(),
                &artifacts,
                &actor,
                "managed-assignment".into(),
                context,
                &cancel,
            )
        })
        .await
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
        let context = self.classifier_rendered_context().await?;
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
        let ctx = profile.classifier_rendered_context().await?;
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
