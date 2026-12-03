//! The native parent owns admission, the immutable paired source and the exact private store.
#[path = "managed_plan_review.rs"]
mod managed_plan_review;
#[path = "managed_plan_source.rs"]
mod managed_plan_source;
#[path = "managed_render.rs"]
mod managed_render;
#[path = "managed_restart.rs"]
mod managed_restart;
use super::*;
use crate::agent_supervisor::AgentLauncher;
use devworks_core::protocol::provider::ArtifactRef;
use devworks_core::providers::context::ProviderContext;
use devworks_core::{
    ports::{IdSource, storage::ConfigScope},
    protocol::{AssignmentId, StoreId, records::AgentRecord},
    services::{
        agents::AgentService,
        artifacts::version_ref,
        evals::{
            adoption,
            managed_profile::{
                Arm, OpenedProfile, ProfileKey, ProfileStores,
                assignment::{FrozenAssignment, IndependentReview, LocalWork, start_local},
            },
        },
        router::trial_profile::FrozenRouting,
        runs::ControlService,
    },
    settings::catalog::MANAGED_AUTO_KEY,
};
pub use managed_render::ManagedOutbound;
pub(crate) use managed_render::ManagedSandboxInput;
pub(crate) use managed_restart::ManagedRestartEffects;
pub use managed_restart::ManagedRestartLineage;

#[derive(Clone)]
pub struct ManagedAssignments {
    parent: Arc<dyn ApplicationStore>,
    artifacts: Arc<ArtifactService>,
    ids: Arc<dyn IdSource>,
    router: Arc<InferenceRouter>,
    profiles: Arc<dyn ProfileStores>,
}

impl NativeTrials {
    /// The native composition supplies its private profile directory and ordinary ID source.
    pub fn managed_assignments(
        &self,
        profiles: Arc<dyn ProfileStores>,
        ids: Arc<dyn IdSource>,
    ) -> ManagedAssignments {
        ManagedAssignments::new(
            self.store.clone(),
            self.artifacts.clone(),
            self.router.clone(),
            profiles,
            ids,
        )
    }
}
#[derive(Clone)]
struct Rendered {
    classifier: ProviderContext,
    classifier_rendered: ProviderContext,
    task: ProviderContext,
    base: ProviderContext,
}

struct Inputs {
    original: Rendered,
    case_material: Digest,
    reviewer_files: Vec<(ArtifactRef, Vec<u8>, Value)>,
    assignment: FrozenAssignment,
    routing: FrozenRouting,
    source: Digest,
    preparation: Digest,
    values: [bool; 2],
    attachments: Vec<Vec<(Vec<u8>, Value)>>,
}

#[derive(Clone)]
struct Request {
    person: InvocationContext,
    campaign: Id,
    proposal: Id,
    assignment: AssignmentId,
    case: FrozenTrial,
    check: Id,
}

impl ManagedAssignments {
    pub fn new(
        parent: Arc<dyn ApplicationStore>,
        artifacts: Arc<ArtifactService>,
        router: Arc<InferenceRouter>,
        profiles: Arc<dyn ProfileStores>,
        ids: Arc<dyn IdSource>,
    ) -> Self {
        Self {
            parent,
            artifacts,
            router,
            profiles,
            ids,
        }
    }
    async fn inputs(&self, r: &Request) -> Result<Inputs, StorageError> {
        let (router, person, proposal, assignment) = (
            self.router.clone(),
            r.person.clone(),
            r.proposal.clone(),
            r.assignment.clone(),
        );
        let (assignment, agent, routing, preparation, values) =
            *store::read(&self.parent, move |s| {
                let (scope, change, base) = adoption::settings::trial_value(
                    s,
                    &person,
                    &proposal,
                    MANAGED_AUTO_KEY,
                    false,
                )?;
                let (_, _, next) =
                    adoption::settings::trial_value(s, &person, &proposal, MANAGED_AUTO_KEY, true)?;
                let values = [
                    base.as_bool().ok_or(StorageError::ScopeDenied)?,
                    next.as_bool().ok_or(StorageError::ScopeDenied)?,
                ];
                if values[0] == values[1] || scope != ConfigScope::Workspace {
                    return Err(StorageError::ScopeDenied);
                }
                let preparation = Digest::try_from(adoption::preparation(s, &scope, &change)?)
                    .map_err(|_| invalid("managed preparation"))?;
                let source = FrozenAssignment::capture(s, &person, &assignment)?;
                if person.project_id() != Some(&source.project) {
                    return Err(StorageError::ScopeDenied);
                }
                let agent = source.agent(s)?;
                Ok(Box::new((
                    source,
                    agent,
                    router.freeze_managed_routing(s)?,
                    preparation,
                    values,
                )))
            })
            .await?;
        // The child's scenario cannot substitute a public task unrelated to the real source.
        if r.case.private_snapshot().task != assignment.brief {
            return Err(StorageError::ScopeDenied);
        }
        let ctx = AgentLauncher::turn_context(
            &*self.parent,
            &*self.ids,
            agent.1,
            agent.0.assignment_id.clone(),
            agent.2,
            agent.3,
        );
        let original = render_native(
            self.parent.clone(),
            self.artifacts.clone(),
            ctx.clone(),
            agent.0.clone(),
        )
        .await?;
        let tasks: Vec<_> = assignment.tasks.iter().map(|t| t.source.clone()).collect();
        let render = |redirects| {
            crate::agent_turns::render_assignment_context(
                assignment.role_instructions.clone(),
                assignment.brief.clone(),
                &tasks,
                &assignment.assignment.0,
                redirects,
            )
        };
        let redirects = assignment
            .redirects
            .iter()
            .map(|r| (r.message.clone(), r.attachments.clone()))
            .collect();
        if digest(&render(vec![])?) != digest(&original.classifier)
            || digest(&render(redirects)?) != digest(&original.base)
        {
            return Err(StorageError::ScopeDenied);
        }
        let mut reviewer_files = match &assignment.independent_review {
            Some(IndependentReview::Plan { draft, .. }) => {
                let reference = draft.content.clone();
                if [&reference.artifact_id, &reference.version_id]
                    .iter()
                    .any(|id| {
                        r.case
                            .private_snapshot()
                            .grade
                            .private_resources
                            .contains(&Resource::Artifact(id.as_str().to_owned()))
                    })
                {
                    return Err(StorageError::ScopeDenied);
                }
                let (store, files, viewer) =
                    (self.parent.clone(), self.artifacts.clone(), ctx.clone());
                tokio::task::spawn_blocking(move || {
                    let (b, p) = files
                        .read_exact(
                            &*store,
                            &viewer,
                            &reference,
                            devworks_core::services::work::MAX_PLAN_DOCUMENT as u64,
                        )
                        .map_err(|_| StorageError::ScopeDenied)?;
                    Ok::<_, StorageError>(vec![(reference, b, p)])
                })
                .await
                .map_err(|_| StorageError::ViewUnavailable)??
            }
            Some(IndependentReview::Code(review)) => {
                let forbidden = &r.case.private_snapshot().grade.private_resources;
                for entry in &review.input.source_artifacts {
                    if [&entry.reference.artifact_id, &entry.reference.version_id]
                        .iter()
                        .any(|id| forbidden.contains(&Resource::Artifact(id.as_str().to_owned())))
                    {
                        return Err(StorageError::ScopeDenied);
                    }
                }
                let (store, files, viewer, review) = (
                    self.parent.clone(),
                    self.artifacts.clone(),
                    ctx.clone(),
                    review.clone(),
                );
                tokio::task::spawn_blocking(move || {
                    super::managed_code_review::capture(&*store, &files, &viewer, &review)
                })
                .await
                .map_err(|_| StorageError::ViewUnavailable)??
                .into_iter()
                .map(|(reference, bytes, derived)| (reference, bytes, json!({"derived":derived})))
                .collect()
            }
            None => vec![],
        };
        for checkpoint in assignment
            .ancestors
            .iter()
            .filter_map(|p| p.checkpoint.as_ref())
        {
            let reference = checkpoint.record.content.clone();
            if [&reference.artifact_id, &reference.version_id]
                .iter()
                .any(|id| {
                    r.case
                        .private_snapshot()
                        .grade
                        .private_resources
                        .contains(&Resource::Artifact(id.as_str().to_owned()))
                })
            {
                return Err(StorageError::ScopeDenied);
            }
            let (store, files, viewer, person) = (
                self.parent.clone(),
                self.artifacts.clone(),
                ctx.clone(),
                r.person.clone(),
            );
            let (reference, bytes, provenance) = tokio::task::spawn_blocking(move || {
                let (bytes, provenance) = files
                    .read_exact(&*store, &viewer, &reference, 4 * 1024 * 1024)
                    .map_err(|_| StorageError::ScopeDenied)?;
                let other = files
                    .read_exact(&*store, &person, &reference, 4 * 1024 * 1024)
                    .map_err(|_| StorageError::ScopeDenied)?;
                if other.0 != bytes || other.1 != provenance {
                    return Err(StorageError::ScopeDenied);
                }
                Ok::<_, StorageError>((reference, bytes, provenance))
            })
            .await
            .map_err(|_| StorageError::ViewUnavailable)??;
            if !reviewer_files.iter().any(|(r, _, _)| r == &reference) {
                reviewer_files.push((reference, bytes, provenance));
            }
        }
        let (store, files, person, case, redirects) = (
            self.parent.clone(),
            self.artifacts.clone(),
            r.person.clone(),
            r.case.clone(),
            assignment.redirects.clone(),
        );
        let attachments = tokio::task::spawn_blocking(move || {
            let mut remaining = 4 * 1024 * 1024;
            redirects
                .iter()
                .map(|redirect| {
                    redirect
                        .attachments
                        .iter()
                        .map(|reference| {
                            for id in [&reference.artifact_id, &reference.version_id] {
                                if case
                                    .private_snapshot()
                                    .grade
                                    .private_resources
                                    .contains(&Resource::Artifact(id.as_str().to_owned()))
                                {
                                    return Err(StorageError::ScopeDenied);
                                }
                            }
                            let read = |who: &InvocationContext| {
                                files
                                    .read_exact(&*store, who, reference, remaining)
                                    .map_err(|_| StorageError::ScopeDenied)
                            };
                            let (bytes, provenance) = read(&ctx)?;
                            // A private agent attachment may not leak back across the experimental boundary.
                            let other = read(&person)?;
                            if other.1 != provenance || other.0 != bytes {
                                return Err(StorageError::ScopeDenied);
                            }
                            remaining -= bytes.len() as u64;
                            Ok((bytes, provenance))
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .await
        .map_err(|_| StorageError::ViewUnavailable)??;
        let provenance = attachments
            .iter()
            .flatten()
            .map(|(_, p)| p)
            .collect::<Vec<_>>();
        let case_material = digest(&(
            provenance,
            r.case.case_identity(),
            r.case.identity(),
            r.case.measurement_digest(&r.check),
        ));
        let source = digest(&(assignment.digest()?, &case_material));
        Ok(Inputs {
            case_material,
            original,
            reviewer_files,
            assignment,
            routing,
            source,
            preparation,
            values,
            attachments,
        })
    }

    pub(super) async fn prepare_pair(
        &self,
        person: &InvocationContext,
        campaign: &Id,
        proposal: &Id,
        assignment: &AssignmentId,
        case: &FrozenTrial,
        check: &Id,
    ) -> Result<(Digest, Digest, Digest), StorageError> {
        let input = self
            .inputs(&Request {
                person: person.clone(),
                campaign: campaign.clone(),
                proposal: proposal.clone(),
                assignment: assignment.clone(),
                case: case.clone(),
                check: check.clone(),
            })
            .await?;
        Ok((input.source, input.routing.digest, input.preparation))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Opening a private assignment requires the exact parent, case and arm"
    )]
    pub async fn open(
        &self,
        person: &InvocationContext,
        campaign: Id,
        proposal: Id,
        assignment: AssignmentId,
        case: &FrozenTrial,
        check: Id,
        arm: Arm,
        repetition: u16,
    ) -> Result<ManagedProfile, StorageError> {
        let r = Request {
            person: person.clone(),
            campaign,
            proposal,
            assignment,
            case: case.clone(),
            check,
        };
        let project = super::project(person, &*self.parent)?;
        let mut input = self.inputs(&r).await?;
        let key = ProfileKey {
            parent_store: person.store_id().clone(),
            restore_epoch: person.restore_epoch().clone(),
            project: project.clone(),
            campaign: r.campaign.clone(),
            proposal: r.proposal.clone(),
            preparation: input.preparation.clone(),
            case_identity: case.case_identity(),
            snapshot: Digest::try_from(case.identity().to_owned())
                .map_err(|_| invalid("managed snapshot"))?,
            arm,
            repetition,
        };
        let identity = key.digest()?;
        let registry = format!("managed/profile/{}", identity.as_str());
        let source_key = format!("managed/case/{}", case.case_identity().as_str());
        // A stopped repetition can resume after its original independent reviewer requested
        // source. Only that authenticated transition may be reconstructed from the first seal.
        let initial = store::read(&self.parent, {
            let (p, c, k) = (project.clone(), r.campaign.clone(), source_key.clone());
            move |s| {
                Ok(s.evals()
                    .eval_evidence(&p, &c, &k)?
                    .and_then(|v| v.get("initial").cloned()))
            }
        })
        .await?;
        if let Some(stamp) = initial {
            let expected: Digest = serde_json::from_value(stamp["digest"].clone())
                .map_err(|_| StorageError::ScopeDenied)?;
            if input.assignment.digest()? != expected {
                let current = &input.assignment;
                let mut original = current.clone();
                let Some(IndependentReview::Plan { attempt, .. }) =
                    &mut original.independent_review
                else {
                    return Err(StorageError::ScopeDenied);
                };
                if stamp["sourceEnabled"] != false || !attempt.source_phase {
                    return Err(StorageError::ScopeDenied);
                }
                attempt.source_phase = false;
                original.source_redirect = None;
                original.session_revision = stamp["sessionRevision"]
                    .as_i64()
                    .ok_or(StorageError::ScopeDenied)?;
                if original.digest()? != expected || !current.current_for(&original)? {
                    return Err(StorageError::ScopeDenied);
                }
                input.assignment = original;
                input.source = digest(&(expected, &input.case_material));
            }
        }
        let initial = json!({"digest":input.assignment.digest()?,"sessionRevision":input.assignment.session_revision,
            "sourceEnabled":matches!(&input.assignment.independent_review,Some(IndependentReview::Plan{attempt,..}) if attempt.source_phase)});
        let source = input.source.clone();
        let route = input.routing.digest.clone();
        let (bound_key, bound_source, bound_route) = (key.clone(), source.clone(), route.clone());
        let frozen_at = input.routing.captured_at;
        let (person, campaign, project) = (person.clone(), r.campaign.clone(), project.clone());
        let expected_input = json!([
            person.principal(),
            key.parent_store,
            key.restore_epoch,
            key.project,
            key.campaign,
            key.proposal,
            key.preparation,
            key.case_identity,
            key.snapshot,
            source,
            route,
            input.values
        ]);
        let (registry_query, seed, scope) = (registry.clone(), r.campaign.clone(), project.clone());
        let (producer, frozen_at, expected) =
            store::write(&self.parent, WriteOptions::host_state(), move |tx| {
                authorize(tx, &person, &project)?;
                let producer = tx.running_image().ok_or(StorageError::ViewUnavailable)?;
                if let Some(bound) = super::saved_managed_manifest(tx.evals(), &bound_key)?
                    .and_then(|manifest| manifest.managed_trial)
                    && (bound.source != bound_source
                        || bound.routing != bound_route
                        || bound.evaluator != producer)
                {
                    return Err(StorageError::ViewUnavailable);
                }
                let binding = json!([expected_input, producer]);
                let at = if let Some(row) =
                    tx.evals().eval_evidence(&project, &campaign, &source_key)?
                {
                    if row["binding"] != binding {
                        return Err(StorageError::ScopeDenied);
                    }
                    row["capturedAt"]
                        .as_i64()
                        .ok_or(StorageError::ViewUnavailable)?
                } else {
                    put(
                        tx,
                        &project,
                        &campaign,
                        source_key,
                        json!({"binding":binding,"capturedAt":frozen_at,"initial":initial}),
                    )?;
                    frozen_at
                };
                let expected = tx
                    .evals()
                    .eval_evidence(&project, &campaign, &registry_query)?
                    .map(serde_json::from_value::<StoreId>)
                    .transpose()
                    .map_err(|_| invalid("managed child registry"))?;
                Ok((producer, at, expected))
            })
            .await?;
        let factory = self.profiles.clone();
        let child_key = key.clone();
        let opened =
            tokio::task::spawn_blocking(move || factory.open(&child_key, expected.as_ref()))
                .await
                .map_err(|_| StorageError::ViewUnavailable)??;
        let local = provision(&opened, &key, &input, &producer, frozen_at).await?;
        let child = opened.store.info().store_id;
        let (p, c) = (scope, seed);
        let expected_producer = producer.clone();
        store::write(&self.parent, WriteOptions::host_state(), move |tx| {
            if tx.running_image().as_ref() != Some(&expected_producer) {
                return Err(StorageError::ScopeDenied);
            }
            match tx.evals().eval_evidence(&p, &c, &registry)? {
                Some(row) if row != json!(child) => Err(StorageError::ScopeDenied),
                Some(_) => Ok(()),
                None => put(tx, &p, &c, registry, json!(child)),
            }
        })
        .await?;
        self.bind_opened(r, key, input, opened, local, producer)
            .await
    }

    async fn bind_opened(
        &self,
        r: Request,
        key: ProfileKey,
        input: Inputs,
        opened: OpenedProfile,
        local: LocalWork,
        producer: Digest,
    ) -> Result<ManagedProfile, StorageError> {
        let source = input.source.clone();
        let (local_agent, session, activation, epoch, live) =
            local_authority(&opened, &local).await?;
        let actor = AgentLauncher::turn_context(
            &*opened.store,
            &*opened.ids,
            session,
            local_agent.assignment_id.clone(),
            activation,
            epoch,
        );
        if !live {
            // Recovery holds a separate profile across its storage writes.
            // Keep that future off the native caller's stack.
            return Box::pin(self.bind_interrupted(r, key, input, opened, local, producer, actor))
                .await;
        }
        let rendered = render_native(
            opened.store.clone(),
            opened.artifacts.clone(),
            actor.clone(),
            local.agent.clone(),
        )
        .await?;
        if input.assignment.independent_review.is_some()
            && digest(&rendered.task) != digest(&input.original.task)
        {
            return Err(StorageError::ScopeDenied);
        }
        let display = display_mapping(&opened, &local, &input.assignment, &rendered).await?;
        let (classifier_material, actor_material) =
            (digest(&rendered.classifier), digest(&rendered.task));
        let classifier_rendered = digest(&rendered.classifier_rendered);
        let originals = input.original.clone();
        let receipt_key = format!("managed/inputs/{}", key.digest()?.as_str());
        let restart = store::read(&opened.store, |s| {
            let row = s
                .configuration()
                .current(&ConfigScope::Workspace, "eval.managed.profile")?
                .ok_or(StorageError::ScopeDenied)?;
            Ok(row.body.get("restart").cloned())
        })
        .await?;
        let child_key = key.clone();
        let campaign = r.campaign.clone();
        let p = key.project.clone();
        let binding = InputReceipt {
            child: opened.store.info().store_id,
            root: local.root.clone(),
            assignment: local.agent.assignment_id.clone(),
            principal: actor.principal().clone(),
            session: actor
                .session_id()
                .cloned()
                .ok_or(StorageError::ScopeDenied)?,
            activation: local.activation.clone(),
            epoch: local.epoch,
            source: source.clone(),
            routing: input.routing.digest.clone(),
            preparation: key.preparation.clone(),
            producer: producer.clone(),
            classifier: classifier_material.clone(),
            classifier_rendered: classifier_rendered.clone(),
            task: actor_material.clone(),
            measurement: r.case.measurement_digest(&r.check),
            original_classifier: digest(&originals.classifier),
            original_classifier_rendered: digest(&originals.classifier_rendered),
            original_task: digest(&originals.task),
            display,
        };
        store::write(&self.parent, WriteOptions::host_state(), move |tx| {
            for context in [
                originals.classifier,
                originals.classifier_rendered,
                originals.task,
                rendered.classifier,
                rendered.classifier_rendered,
                rendered.task,
            ] {
                seal_render(tx, &p, &campaign, &context)?;
            }
            let receipt_key = match restart {
                Some(restart) => managed_restart::rebound_receipt(
                    tx,
                    &child_key,
                    &restart,
                    &binding,
                    &receipt_key,
                )?,
                None => receipt_key,
            };
            match tx.evals().eval_evidence(&p, &campaign, &receipt_key)? {
                Some(previous) => {
                    if InputReceipt::decode(previous)? != binding {
                        return Err(StorageError::ScopeDenied);
                    }
                    Ok(())
                }
                None => put(tx, &p, &campaign, receipt_key, json!(binding)),
            }
        })
        .await?;
        let profile = ManagedProfile {
            original_assignment: input.assignment,
            case_material: input.case_material,
            classifier_material,
            classifier_rendered,
            actor_material,
            owner: self.clone(),
            request: r,
            key,
            source,
            routing: input.routing,
            producer,
            opened,
            local,
            actor,
        };
        profile.validate_binding().await?;
        Ok(profile)
    }
}

// Serde also reads the original positional receipt in this field order.
#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InputReceipt {
    child: StoreId,
    root: devworks_core::protocol::RootId,
    assignment: AssignmentId,
    principal: ActorId,
    session: Id,
    activation: Id,
    epoch: i64,
    source: Digest,
    routing: Digest,
    preparation: Digest,
    producer: Digest,
    classifier: Digest,
    classifier_rendered: Digest,
    task: Digest,
    measurement: Digest,
    original_classifier: Digest,
    original_classifier_rendered: Digest,
    original_task: Digest,
    display: Value,
}
impl InputReceipt {
    fn decode(body: Value) -> Result<Self, StorageError> {
        serde_json::from_value(body).map_err(|_| StorageError::ScopeDenied)
    }
}
pub struct ManagedProfile {
    original_assignment: FrozenAssignment,
    case_material: Digest,
    classifier_material: Digest,
    classifier_rendered: Digest,
    actor_material: Digest,
    owner: ManagedAssignments,
    request: Request,
    key: ProfileKey,
    source: Digest,
    routing: FrozenRouting,
    producer: Digest,
    opened: OpenedProfile,
    local: LocalWork,
    actor: InvocationContext,
}
impl ManagedProfile {
    /// Use in the very same native parent transaction that claims a bounded billable effect.
    pub fn authorize_parent(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        let key = &self.key;
        authorize(tx, &self.request.person, &key.project)?;
        if tx.running_image().as_ref() != Some(&self.producer)
            || tx.evals().eval_evidence(
                &key.project,
                &key.campaign,
                &format!("managed/profile/{}", key.digest()?.as_str()),
            )? != Some(json!(self.opened.store.info().store_id))
        {
            return Err(StorageError::ScopeDenied);
        }
        adoption::settings::validate_managed_preparation(
            tx,
            &self.request.person,
            &key.proposal,
            &key.preparation,
        )?;
        self.owner
            .router
            .validate_managed_selection(tx, &self.routing.digest)?;
        let source =
            FrozenAssignment::capture_in(tx, &self.request.person, &self.request.assignment)?;
        if !source.current_for(&self.original_assignment)? {
            return Err(StorageError::ScopeDenied);
        }
        let session = tx
            .sessions()
            .session(&source.session)?
            .ok_or(StorageError::ScopeDenied)?;
        let reviewer = AgentLauncher::turn_context(
            &*self.owner.parent,
            &*self.owner.ids,
            session,
            source.assignment.clone(),
            source.activation.clone(),
            source.activation_epoch,
        );
        use devworks_core::services::artifacts::exact_reference_readable_in;
        for reference in source.redirects.iter().flat_map(|r| &r.attachments).chain(
            source
                .ancestors
                .iter()
                .filter_map(|a| a.checkpoint.as_ref().map(|c| &c.record.content)),
        ) {
            if !exact_reference_readable_in(tx, &reviewer, reference)?
                || !exact_reference_readable_in(tx, &self.request.person, reference)?
            {
                return Err(StorageError::ScopeDenied);
            }
        }
        if let Some(IndependentReview::Plan { draft, .. }) = &source.independent_review
            && !exact_reference_readable_in(tx, &reviewer, &draft.content)?
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }

    pub async fn classifier_context(&self) -> Result<ProviderContext, StorageError> {
        let actual = render_native(
            self.opened.store.clone(),
            self.opened.artifacts.clone(),
            self.actor.clone(),
            self.local.agent.clone(),
        )
        .await?;
        if digest(&actual.classifier) != self.classifier_material {
            return Err(StorageError::ScopeDenied);
        }
        Ok(actual.classifier)
    }
    /// Exact native outward classifier material. The assignment precursor is sealed independently.
    pub async fn classifier_rendered_context(&self) -> Result<ProviderContext, StorageError> {
        let precursor = self.classifier_context().await?;
        let (storage, actor) = (self.store().clone(), self.actor().clone());
        let rendered = crate::store::blocking(move || {
            crate::auto_routing::classifier_material(storage.as_ref(), &actor, precursor)
        })
        .await?;
        if digest(&rendered) != self.classifier_rendered {
            return Err(StorageError::ScopeDenied);
        }
        Ok(rendered)
    }

    pub fn classifier_rendered_input(&self) -> &Digest {
        &self.classifier_rendered
    }

    pub async fn agent_context(&self) -> Result<ProviderContext, StorageError> {
        let actual = render_native(
            self.opened.store.clone(),
            self.opened.artifacts.clone(),
            self.actor.clone(),
            self.local.agent.clone(),
        )
        .await?;
        if digest(&actual.task) != self.actor_material {
            return Err(StorageError::ScopeDenied);
        }
        Ok(actual.task)
    }
    pub fn classifier_input(&self) -> &Digest {
        &self.classifier_material
    }
    pub fn agent_input(&self) -> &Digest {
        &self.actor_material
    }
    pub fn key(&self) -> &ProfileKey {
        &self.key
    }
    pub fn source_digest(&self) -> &Digest {
        &self.source
    }
    pub fn routing_digest(&self) -> &Digest {
        &self.routing.digest
    }
    pub fn selection(&self) -> &FrozenRouting {
        &self.routing
    }
    pub fn assignment_producer(&self) -> &Digest {
        &self.producer
    }
    pub fn actor(&self) -> &InvocationContext {
        &self.actor
    }
    pub fn agent(&self) -> &AgentRecord {
        &self.local.agent
    }
    pub fn store(&self) -> &Arc<dyn ApplicationStore> {
        &self.opened.store
    }
    pub fn artifacts(&self) -> &Arc<ArtifactService> {
        &self.opened.artifacts
    }

    /// A new provider side effect requires the active local supervisor in this boot.
    /// Recovery can inspect a prior boot's retained bytes and journals without dispatching.
    pub async fn revalidate(&self) -> Result<(), StorageError> {
        self.validate_binding().await?;
        let local = self.local.clone();
        let actor = self.actor.clone();
        let owner = self.opened.ids.clone();
        store::read(&self.opened.store, move |s| {
            check_child_dispatch(s, &local, &actor, &ControlService::new(owner))
        })
        .await
    }

    /// The parent calls this in the native transaction immediately before a fresh
    /// dispatch. Receipt replay and final attachment have separate local lifecycle rules.
    pub fn authorize_dispatch(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        self.authorize_parent(tx)?;
        devworks_core::ports::storage::read_snapshot(
            &*self.opened.store,
            &Default::default(),
            |s| {
                check_child_dispatch(
                    s,
                    &self.local,
                    &self.actor,
                    &ControlService::new(self.opened.ids.clone()),
                )
            },
        )
    }

    async fn validate_binding(&self) -> Result<(), StorageError> {
        let current = self.owner.inputs(&self.request).await?;
        if current.case_material != self.case_material
            || !current.assignment.current_for(&self.original_assignment)?
            || current.routing.digest != self.routing.digest
            || current.preparation != self.key.preparation
        {
            return Err(StorageError::ScopeDenied);
        }
        let (producer, person, key, child) = (
            self.producer.clone(),
            self.request.person.clone(),
            self.key.clone(),
            self.opened.store.info().store_id,
        );
        store::write(&self.owner.parent, WriteOptions::host_state(), move |tx| {
            authorize(tx, &person, &key.project)?;
            if tx.running_image() != Some(producer)
                || tx.evals().eval_evidence(
                    &key.project,
                    &key.campaign,
                    &format!("managed/profile/{}", key.digest()?.as_str()),
                )? != Some(json!(child))
            {
                return Err(StorageError::ScopeDenied);
            }
            Ok(())
        })
        .await?;
        local_authority(&self.opened, &self.local).await?;
        let (classifier, classifier_rendered, agent) =
            material(&self.opened, &self.actor, &self.local.agent).await?;
        if classifier != self.classifier_material
            || classifier_rendered != self.classifier_rendered
            || agent != self.actor_material
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }
}

fn seal_render(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    campaign: &Id,
    context: &ProviderContext,
) -> Result<(), StorageError> {
    let payload = serde_json::to_string(context).map_err(|_| invalid("managed rendered input"))?;
    let key = format!("managed/render/{}", digest(context).as_str());
    let pieces = super::evidence_chunks(&payload);
    if let Some(count) = tx.evals().eval_evidence(project, campaign, &key)? {
        if count != json!(pieces.len()) {
            return Err(StorageError::ScopeDenied);
        }
        return Ok(());
    }
    put(tx, project, campaign, key.clone(), json!(pieces.len()))?;
    for (i, part) in pieces.into_iter().enumerate() {
        put(
            tx,
            project,
            campaign,
            format!("{key}/{i}"),
            Value::String(part),
        )?;
    }
    Ok(())
}

async fn render_native(
    store: Arc<dyn ApplicationStore>,
    artifacts: Arc<ArtifactService>,
    actor: InvocationContext,
    agent: AgentRecord,
) -> Result<Rendered, StorageError> {
    tokio::task::spawn_blocking(move || {
        let base = crate::agent_turns::initial_context(&*store, &actor, &agent)?;
        let task = if agent.role_id.as_str()
            == devworks_core::settings::catalog::AgentRole::PlanReviewer.as_str()
        {
            crate::plan_review::bind_from_store(&*store, &artifacts, &actor, base.clone())?
        } else if agent.role_id.as_str()
            == devworks_core::settings::catalog::AgentRole::CodeReviewer.as_str()
        {
            crate::code_review::bind_from_store(&*store, &artifacts, &actor, base.clone())?
                .unwrap_or_else(|| base.clone())
        } else {
            base.clone()
        };
        let classifier =
            crate::agent_turns::classifier_assignment_context(&*store, &actor, &agent)?;
        let classifier_rendered =
            crate::auto_routing::classifier_material(&*store, &actor, classifier.clone())?;
        Ok(Rendered {
            classifier,
            classifier_rendered,
            base,
            task,
        })
    })
    .await
    .map_err(|_| StorageError::ViewUnavailable)?
}

async fn material(
    opened: &OpenedProfile,
    actor: &InvocationContext,
    agent: &AgentRecord,
) -> Result<(Digest, Digest, Digest), StorageError> {
    let rendered = render_native(
        opened.store.clone(),
        opened.artifacts.clone(),
        actor.clone(),
        agent.clone(),
    )
    .await?;
    Ok((
        digest(&rendered.classifier),
        digest(&rendered.classifier_rendered),
        digest(&rendered.task),
    ))
}

/// All rewrites apply only to IDs delivered to the native renderer by the assignment and
/// artifact owners. User-authored content never passes through text substitution.
async fn display_mapping(
    opened: &OpenedProfile,
    local: &LocalWork,
    source: &FrozenAssignment,
    actual: &Rendered,
) -> Result<Value, StorageError> {
    let source = source.clone();
    let local = local.clone();
    let expected = actual.clone();
    store::read(&opened.store, move |s| {
        let mut fields = vec![json!([
            "assignment",
            source.assignment,
            local.agent.assignment_id
        ])];
        if source.tasks.len() != local.task_ids.len() {
            return Err(StorageError::ScopeDenied);
        }
        for (from, to) in source.tasks.iter().zip(&local.task_ids) {
            let work = s.work().work(to)?.ok_or(StorageError::ScopeDenied)?;
            if work.project_id != local.project
                || work.title != from.title
                || devworks_core::services::work::model::WorkBrief::of(&work)?.description
                    != from.description
            {
                return Err(StorageError::ScopeDenied);
            }
            fields.push(json!(["task", from.source, to]));
        }
        let mut rows = s.runs().instructions(&local.root, 0, 500)?;
        if rows.len() == 500 {
            let after = rows.last().ok_or(StorageError::ScopeDenied)?.seq;
            rows.extend(s.runs().instructions(&local.root, after, 13)?);
        }
        if rows.len() != source.redirects.len() {
            return Err(StorageError::ScopeDenied);
        }
        let mut redirects = Vec::new();
        let mut ids = std::collections::HashMap::new();
        for (from, row) in source.redirects.iter().zip(rows) {
            let refs: Vec<ArtifactRef> = serde_json::from_value(row.attachments)
                .map_err(|_| invalid("local redirect references"))?;
            if refs.len() != from.attachments.len() || row.message != from.message {
                return Err(StorageError::ScopeDenied);
            }
            for (original, to) in from.attachments.iter().zip(&refs) {
                let copy = s
                    .artifacts()
                    .artifact(&to.artifact_id)?
                    .ok_or(StorageError::ScopeDenied)?;
                if copy.provenance["derived"]["original"] != json!(original)
                    || copy.scope.project() != Some(&local.project)
                    || to.sha256 != original.sha256
                    || to.media_type != original.media_type
                    || to.byte_length != original.byte_length
                {
                    return Err(StorageError::ScopeDenied);
                }
                for (family, before, after) in [
                    ("artifact", &original.artifact_id, &to.artifact_id),
                    ("version", &original.version_id, &to.version_id),
                ] {
                    if ids.iter().any(|((kind, prior), target)| {
                        *kind == family && prior != before && target == after
                    }) || ids
                        .insert((family, before.clone()), after.clone())
                        .is_some_and(|prior| &prior != after)
                    {
                        return Err(StorageError::ScopeDenied);
                    }
                    fields.push(json!([family, before, after]));
                }
            }
            redirects.push((from.message.clone(), refs));
        }
        let render = |redirects| {
            crate::agent_turns::render_assignment_context(
                source.role_instructions.clone(),
                source.brief.clone(),
                &local.task_ids,
                &local.agent.assignment_id.0,
                redirects,
            )
        };
        let classifier = render(vec![])?;
        let rendered_classifier = crate::auto_routing::render_classifier_prompt(
            format!(
                "Assigned role: {:?}\nProject: {}\nWork: {}",
                source.role, source.project_name, source.root.title,
            ),
            classifier.clone(),
        )?;
        if digest(&classifier) != digest(&expected.classifier)
            || digest(&rendered_classifier) != digest(&expected.classifier_rendered)
            || digest(&render(redirects)?) != digest(&expected.base)
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(json!(fields))
    })
    .await
}

fn check_child_dispatch(
    s: &dyn devworks_core::ports::storage::ReadSnapshot,
    local: &LocalWork,
    actor: &InvocationContext,
    runs: &ControlService,
) -> Result<(), StorageError> {
    use devworks_core::ports::storage::{ActivationPhase, AssignmentState};
    let act = s
        .runs()
        .activation(&local.activation)?
        .ok_or(StorageError::ScopeDenied)?;
    let row = s
        .runs()
        .assignment(&local.agent.assignment_id)?
        .ok_or(StorageError::ScopeDenied)?;
    let root = s
        .sessions()
        .work_root(&local.root)?
        .ok_or(StorageError::ScopeDenied)?;
    let session = s
        .sessions()
        .session(&row.session_id)?
        .ok_or(StorageError::ScopeDenied)?;
    let authority = s
        .authority()
        .principal(&session.agent_id)?
        .ok_or(StorageError::ScopeDenied)?;
    let control = devworks_core::services::runs::control_of(s.runs(), &local.root)?;
    if act.phase != ActivationPhase::Running
        || Some(&act.boot_id) != s.stamp().boot_id.as_ref()
        || act.owner_epoch != local.epoch
        || act.generation != control.generation
        || act.lease_until_ms.is_none_or(|v| v <= s.stamp().now_ms)
        || row.state != AssignmentState::Active
        || row.execution_id.as_ref() != Some(&act.id)
        || row.root_id != local.root
        || session.closed()
        || session.agent_id != *actor.principal()
        || Some(&session.id) != actor.session_id()
        || !authority.active
        || authority.kind != PrincipalKind::Agent
        || authority.project_id.as_ref() != Some(&local.project)
        || !runs.turn_eligibility(s.runs(), &root, &row.id)?.eligible
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}

async fn local_authority(
    opened: &OpenedProfile,
    local: &LocalWork,
) -> Result<
    (
        AgentRecord,
        devworks_core::ports::storage::StoredSession,
        Id,
        i64,
        bool,
    ),
    StorageError,
> {
    use devworks_core::ports::storage::{ActivationPhase, AssignmentState};
    let local = local.clone();
    store::read(&opened.store, move |s| {
        let a = s
            .runs()
            .assignment(&local.agent.assignment_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let session = s
            .sessions()
            .session(&a.session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let act = s
            .runs()
            .activation(&local.activation)?
            .ok_or(StorageError::ScopeDenied)?;
        let principal = s
            .authority()
            .principal(&session.agent_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let same_boot = s.stamp().boot_id.as_ref() == Some(&act.boot_id);
        let running = a.state == AssignmentState::Active && act.phase == ActivationPhase::Running;
        let live = same_boot && running;
        // Opening does not itself recover a previous boot. Use its sealed receipt until
        // the restart owner fences and reconciles the old activation.
        let interrupted = !same_boot
            && (running
                || (a.state == AssignmentState::Waiting
                    && act.phase == ActivationPhase::Stopped
                    && act.outcome
                        == Some(devworks_core::ports::storage::ActivationOutcome::Interrupted)));
        if !(live || interrupted)
            || !principal.active
            || principal.kind != PrincipalKind::Agent
            || principal.role.map(|r| r.as_str()) != Some(local.agent.role_id.as_str())
            || principal.project_id.as_ref() != Some(&local.project)
            || session.closed()
            || a.execution_id.as_ref() != Some(&local.activation)
            || a.root_id != local.root
            || act.root_id != local.root
            || act.owner_epoch != local.epoch
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok((local.agent, session, act.id, act.owner_epoch, live))
    })
    .await
}

async fn provision(
    opened: &OpenedProfile,
    key: &ProfileKey,
    input: &Inputs,
    producer: &Digest,
    frozen_at: i64,
) -> Result<LocalWork, StorageError> {
    const NS: &str = "eval.managed.profile";
    let identity = json!([key, input.source, input.routing.digest, producer, frozen_at]);
    fn existing(row: Value, identity: &Value) -> Result<LocalWork, StorageError> {
        if &row["identity"] != identity {
            return Err(StorageError::ScopeDenied);
        }
        serde_json::from_value(row["local"].clone()).map_err(|_| invalid("private managed profile"))
    }
    if let Some(row) = store::read(&opened.store, |s| {
        s.configuration().current(&ConfigScope::Workspace, NS)
    })
    .await?
    {
        return existing(row.body, &identity);
    }
    let mut staged = Vec::new();
    // Stage with the child's own filesystem/journal only after all parent entitlements resolve.
    for (r, files) in input.assignment.redirects.iter().zip(&input.attachments) {
        let mut references = Vec::new();
        for (reference, (bytes, provenance)) in r.attachments.iter().zip(files) {
            let (store, artifacts, b) = (
                opened.store.clone(),
                opened.artifacts.clone(),
                bytes.clone(),
            );
            let stage = tokio::task::spawn_blocking(move || {
                artifacts.stage_host_bytes(&*store, &b, json!({"kind":"ManagedTrialInput"}))
            })
            .await
            .map_err(|_| StorageError::ViewUnavailable)?
            .and_then(|x| x.map_err(|_| StorageError::ViewUnavailable));
            match stage {
                Ok(file) => references.push((file, reference.clone(), digest(provenance))),
                Err(e) => {
                    staged.push(references);
                    for (stage, _, _) in staged.into_iter().flatten() {
                        opened
                            .artifacts
                            .settle_host_bytes(&*opened.store, &stage, false);
                    }
                    return Err(e);
                }
            }
        }
        staged.push(references)
    }
    let mut review_stages = Vec::new();
    for (reference, bytes, provenance) in &input.reviewer_files {
        let (store, files, bytes) = (
            opened.store.clone(),
            opened.artifacts.clone(),
            bytes.clone(),
        );
        let stage = tokio::task::spawn_blocking(move || {
            files.stage_host_bytes(&*store, &bytes, json!({"kind":"ManagedReviewInput"}))
        })
        .await
        .map_err(|_| StorageError::ViewUnavailable)
        .and_then(|r| r)
        .and_then(|r| r.map_err(|_| StorageError::ViewUnavailable));
        let stage = match stage {
            Ok(stage) => stage,
            Err(error) => {
                for (stage, _, _) in &review_stages {
                    opened
                        .artifacts
                        .settle_host_bytes(&*opened.store, stage, false);
                }
                for (stage, _, _) in staged.iter().flatten() {
                    opened
                        .artifacts
                        .settle_host_bytes(&*opened.store, stage, false);
                }
                return Err(error);
            }
        };
        review_stages.push((stage, reference.clone(), provenance.clone()));
    }
    let review_stages = Arc::new(review_stages);
    let review_records = review_stages.clone();
    let stages = Arc::new(staged);
    let (store_handle, ids, artifacts, records) = (
        opened.store.clone(),
        opened.ids.clone(),
        opened.artifacts.clone(),
        stages.clone(),
    );
    let routing = input.routing.clone();
    let enabled = input.values[usize::from(key.arm == Arm::Candidate)];
    let key = key.clone();
    let source = input.assignment.clone();
    let result=store::write(&opened.store,WriteOptions::host_state(),move |tx| {
        if tx.configuration().current(&ConfigScope::Workspace, NS)?.is_some() {
            return Err(StorageError::Busy);
        }
        ids.provision(&key.case_identity, || {
            routing.initialize(tx, &key.parent_store, enabled, frozen_at)?;
            let host = AgentLauncher::host_context(&*store_handle, &*ids);
            let runs = Arc::new(ControlService::new(ids.clone()));
            let agents = AgentService::new(ids.clone(), runs.clone());
            let publish = |tx: &mut dyn WriteTransaction, project: &ProjectId| {
                for (stage,reference,provenance) in review_records.iter(){
                    let owner=matches!(&source.independent_review,Some(IndependentReview::Code(code)) if code.input.source_artifacts.iter().any(|a|a.reference==*reference)).then(||host.principal().clone());
                    artifacts.commit_frozen_review_input(tx,stage,&key,project,reference,owner,provenance["derived"].clone())?;
                }
                let mut groups = Vec::with_capacity(records.len());
                for group in records.iter() {
                    let mut references = Vec::with_capacity(group.len());
                    for (stage, original, provenance) in group {
                        let derived = json!({"kind":"ManagedTrialInput","original":original,"provenance":provenance});
                        let v = artifacts.commit_project_attachment(tx, stage, project.clone(),
                            "Managed trial input", &original.media_type, derived)?;
                        references.push(version_ref(&v));
                    }
                    groups.push(references);
                }
                Ok(groups)
            };
            let local = start_local(tx, &host, &key.parent_store, &source, ids.clone(), runs, &agents,
                |session, coordinator, act| AgentLauncher::turn_context(&*store_handle, &*ids, session,
                    coordinator.assignment_id.clone(), act.id.clone(), act.owner_epoch),
                publish,
            )?;
            let record=json!({"identity":identity,"local":local});
            tx.configuration().append_revision(&ConfigScope::Workspace, NS, 1, 1, record)?;
            Ok(local)
        })
    }).await;
    if !matches!(&result, Err(StorageError::CommitUnknown)) {
        let files = stages.clone();
        let (store, owner, committed) = (
            opened.store.clone(),
            opened.artifacts.clone(),
            result.is_ok(),
        );
        tokio::task::spawn_blocking(move || {
            for (stage, _, _) in review_stages.iter() {
                owner.settle_host_bytes(&*store, stage, committed);
            }
            for (stage, _, _) in files.iter().flatten() {
                owner.settle_host_bytes(&*store, stage, committed);
            }
        })
        .await
        .map_err(|_| StorageError::ViewUnavailable)?;
    }
    result
}

impl ManagedProfile {
    pub(super) fn local_ids(&self) -> Arc<dyn IdSource> {
        self.opened.ids.clone()
    }
    pub(super) async fn begin_execution_turn(&self) -> Result<(), StorageError> {
        self.revalidate().await?;
        let control = ControlService::new(self.opened.ids.clone());
        let actor = self.actor.clone();
        let owner = self.key.digest()?;
        store::write(self.store(), WriteOptions::host_state(), move |tx| {
            let session = actor.session_id().ok_or(StorageError::ScopeDenied)?;
            let assignment = actor.assignment_id().ok_or(StorageError::ScopeDenied)?;
            let (activation, epoch) = actor.activation().ok_or(StorageError::ScopeDenied)?;
            let tag = format!(
                "eval.managed.turn.{}.{}.{}",
                owner.as_str(),
                activation.as_str(),
                epoch
            );
            let scope = ConfigScope::Workspace;
            if let Some(prior) = tx.configuration().current(&scope, &tag)? {
                return if tx.runs().session_turn(session)?.is_some_and(|t| {
                    &t.assignment_id == assignment
                        && &t.execution_id == activation
                        && t.owner_epoch == epoch
                        && Some(&t.boot_id) == tx.store().boot_id.as_ref()
                        && prior.body == json!({"turn":t.turn_id})
                }) {
                    Ok(())
                } else {
                    Err(StorageError::ScopeDenied)
                };
            }
            let t = control
                .begin_turn(tx, session, assignment, activation, epoch)?
                .map_err(|_| StorageError::ScopeDenied)?;
            tx.configuration()
                .append_revision(&scope, &tag, 1, 1, json!({"turn":t.turn_id}))?;
            Ok(())
        })
        .await
    }

    pub(super) async fn end_execution_turn(&self) -> Result<(), StorageError> {
        let p = self.actor.clone();
        let key = self.key.digest()?;
        let control = ControlService::new(self.opened.ids.clone());
        store::write(self.store(), WriteOptions::host_state(), move |tx| {
            let session = p.session_id().ok_or(StorageError::ScopeDenied)?;
            let Some(turn) = tx.runs().session_turn(session)? else {
                return Ok(());
            };
            let tag = format!(
                "eval.managed.turn.{}.{}.{}",
                key.as_str(),
                turn.execution_id.as_str(),
                turn.owner_epoch
            );
            let owner = tx
                .configuration()
                .current(&ConfigScope::Workspace, &tag)?
                .ok_or(StorageError::ScopeDenied)?;
            if owner.body != json!({"turn":turn.turn_id})
                || p.assignment_id() != Some(&turn.assignment_id)
            {
                return Err(StorageError::ScopeDenied);
            }
            control
                .end_turn(tx, session, &turn.turn_id, true)?
                .map_err(|_| StorageError::ScopeDenied)
        })
        .await
    }

    pub fn local_router(&self) -> InferenceRouter {
        self.owner
            .router
            .for_managed_assignment(self.opened.ids.clone(), self.routing.clone())
    }

    pub(super) fn parent_artifacts(&self) -> &ArtifactService {
        &self.owner.artifacts
    }
    pub(super) fn parent_store(&self) -> &Arc<dyn ApplicationStore> {
        &self.owner.parent
    }
    pub(super) fn parent_person(&self) -> &InvocationContext {
        &self.request.person
    }
}

impl ManagedProfile {
    pub(super) fn authorize_effect(
        &self,
        tx: &mut dyn WriteTransaction,
    ) -> Result<(), StorageError> {
        self.authorize_parent(tx)?;
        self.authorize_measurement(tx)
    }
    pub(super) fn authorize_measurement(
        &self,
        tx: &mut dyn WriteTransaction,
    ) -> Result<(), StorageError> {
        let k = self.key();
        let manifest =
            super::saved_managed_manifest(tx.evals(), k)?.ok_or(StorageError::ScopeDenied)?;
        let scorer = self.request.case.measurement_digest(&self.request.check);
        let paired = match &manifest.managed_trial {
            Some(binding)
                if binding.assignment == self.request.assignment
                    && binding.evaluator == self.producer
                    && binding.source == self.source
                    && binding.routing == self.routing.digest =>
            {
                let proposal =
                    adoption::settings::managed_proposal_binding(tx.configuration(), &k.proposal)?;
                if proposal.as_ref() != Some(&binding.proposal_binding) {
                    return Err(StorageError::ScopeDenied);
                }
                Some((&scorer, &binding.task))
            }
            None if manifest.managed == Some(k.arm) => None,
            _ => return Err(StorageError::ScopeDenied),
        };
        if manifest.owner != *self.parent_person().principal()
            || manifest.snapshot != k.snapshot
            || manifest.project != k.project
            || k.repetition > manifest.repetitions
            || manifest.arm.subject != k.proposal
            || manifest.arm.check_id != self.request.check
            || !(1..=crate::agent_turns::output_headroom(None) as u32)
                .contains(&manifest.arm.max_tokens)
        {
            return Err(StorageError::ScopeDenied);
        }
        adoption::settings::validate_managed_measurement(
            tx,
            manifest
                .arm
                .measurement_binding
                .as_ref()
                .ok_or(StorageError::ScopeDenied)?,
            &self.request.check,
            k,
            &self.request.case.fixture_digest(),
            paired,
        )
    }
}
