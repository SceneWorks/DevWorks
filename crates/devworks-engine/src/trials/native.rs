//! The explicitly invoked, accounted live trial owner. Sealed snapshots and transcripts
//! use private immutable evaluation evidence; agent tools have no read/write path to it.
mod dreaming;
#[path = "native/managed.rs"]
pub(super) mod managed;
#[path = "managed_assignment.rs"]
pub mod managed_assignment;
#[path = "managed_code_review.rs"]
pub(crate) mod managed_code_review;
#[path = "managed_effect.rs"]
pub mod managed_effect;
#[path = "native/managed_pair.rs"]
mod managed_pair;
pub(crate) mod optimization;
use super::*;
use crate::{
    mcp_sampling::McpSampling, package_host::inference::person_grant,
    providers::driver::NativeProviders, store,
};
use devworks_core::{
    context::{InvocationContext, PrincipalKind},
    ports::{
        mcp::{SamplingCall, SamplingMessage, SamplingRefusal},
        storage::{
            ACTIVE, ApplicationStore, EvalEvidence, EvalRead, ReadSnapshot, StorageError,
            WriteOptions, WriteTransaction,
        },
    },
    protocol::{ActorId, OperationId, ProjectId, Revision, provider::Digest},
    services::{
        artifacts::ArtifactService,
        evals::trial::*,
        mcp::SamplingGrant,
        router::{InferenceRouter, accounting::AttemptSelection},
        usage::accounting,
    },
};
pub use dreaming::DreamingComparison;

pub use devworks_core::services::evals::trial::TrialSubjectField as SubjectField;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrialArm {
    pub id: Id,
    pub subject: Id,
    pub revision: Revision,
    pub subject_field: SubjectField,
    pub instructions: String,
    pub model: Id,
    pub max_tokens: u32,
    pub temperature: Option<f64>,
    pub check_id: Id,
    /// Full suite measurement resolved by the owner before sealing this arm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement_binding: Option<Digest>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Manifest {
    owner: ActorId,
    project: ProjectId,
    arm: TrialArm,
    snapshot: Digest,
    repetitions: u16,
    chunks: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instruction: Option<InstructionBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    optimization: Option<optimization::FrozenDraft>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    build: Option<BuildEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    build_preparation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tier: Option<TierBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed: Option<devworks_core::services::evals::managed_profile::Arm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed_trial: Option<ManagedBinding>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ManagedBinding {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    guarded: bool,
    campaign: Id,
    assignment: devworks_core::protocol::AssignmentId,
    policy: devworks_core::services::evals::managed_profile::Arm,
    enabled: bool,
    subject: Id,
    setting: SubjectRevision,
    preparation: Digest,
    proposal_binding: Digest,
    source: Digest,
    routing: Digest,
    evaluator: Digest,
    task: BuildEvidence,
}
#[derive(Clone, Serialize, Deserialize)]
struct TierBinding {
    proposal: Id,
    key: String,
    candidate: bool,
    content: Digest,
    preparation: String,
}
enum OwnerInput {
    Managed(devworks_core::services::evals::managed_profile::Arm),
    Instruction(Box<InstructionBinding>),
    Optimization(Box<(InstructionBinding, optimization::FrozenDraft)>),
    Tier(TierBinding),
}
#[derive(Clone, Serialize, Deserialize)]
struct InstructionBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dreaming: Option<dreaming::Witness>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settings: Option<SettingsRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preparation: Option<String>,
    item: Id,
    content: Digest,
    subject: devworks_core::protocol::records::EvalSubjectRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proposal: Option<InstructionProposal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skill: Option<devworks_core::services::instructions::adoption::TrialSkillSubject>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skill_controls: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct InstructionProposal {
    scope: devworks_core::protocol::data::DataScope,
    change: devworks_core::services::evals::adoption::Change,
    candidate: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct SettingsRole {
    proposal: Id,
    role: String,
    candidate: bool,
}
/// The exact pending subject and arm the host is about to evaluate. Admission resolves the
/// actual immutable input and captures the active measurement independently of this request.
#[derive(Clone)]
pub struct ProposalTrial {
    pub scope: devworks_core::ports::storage::ConfigScope,
    pub change: devworks_core::services::evals::adoption::Change,
    pub candidate: bool,
}

/// A store has one writable boot. All executor handles for it share this process-local
/// ownership until the writer commits its receipt. On restart the provider journal
/// identifies attempts already settled or still awaiting recovery.
#[derive(Default)]
struct Repetitions(std::sync::Mutex<BTreeMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>);
impl Repetitions {
    fn slot(
        &self,
        store: &devworks_core::protocol::StoreId,
        id: &Id,
    ) -> Arc<tokio::sync::Mutex<()>> {
        use devworks_core::locks::LockExt;
        let mut slots = self.0.locked();
        let key = format!("{}/{}", store.0.as_str(), id.as_str());
        slots.retain(|_, slot| slot.strong_count() > 0);
        if let Some(slot) = slots.get(&key).and_then(std::sync::Weak::upgrade) {
            return slot;
        }
        let slot = Arc::new(tokio::sync::Mutex::new(()));
        slots.insert(key, Arc::downgrade(&slot));
        slot
    }
}

#[derive(Clone)]
pub struct NativeTrials {
    training_capture: Option<Arc<crate::evals::rollout_capture::optimized::LiveCapture>>,
    guarded: bool,
    suite_custody: Option<Arc<dyn devworks_core::services::usage::host::AttemptCustody>>,
    ordinary_suite: bool,
    instructions: Option<Arc<devworks_core::services::instructions::InstructionService>>,
    builds: Option<build::BuildTrials>,
    managed_assignments: Option<managed_assignment::ManagedAssignments>,
    parent_runtime: Option<std::sync::Weak<crate::Runtime>>,
    #[cfg(feature = "test-support")]
    managed_interruptions: Arc<managed_effect::scripted::Interruptions>,
    store: Arc<dyn ApplicationStore>,
    artifacts: Arc<ArtifactService>,
    providers: Arc<NativeProviders>,
    router: Arc<InferenceRouter>,
    workspace: Workspace,
}
fn invalid(s: &str) -> StorageError {
    StorageError::InvalidRecord(s.into())
}
fn opaque(prefix: &str, parts: &impl Serialize) -> Id {
    Id::new(format!("{prefix}-{}", digest(parts).as_str())).expect("bounded SHA-256 ID")
}
fn authorize_case(
    read: &dyn devworks_core::ports::storage::ReadSnapshot,
    scope: &devworks_core::ports::storage::ConfigScope,
    subject: &devworks_core::protocol::records::EvalSubjectRef,
    arm: &TrialArm,
    case: &FrozenTrial,
) -> Result<(), StorageError> {
    authorize_case_measurement(
        read,
        scope,
        subject,
        arm.measurement_binding.as_ref(),
        &arm.check_id,
        case,
    )
}

fn authorize_case_measurement(
    read: &dyn devworks_core::ports::storage::ReadSnapshot,
    scope: &devworks_core::ports::storage::ConfigScope,
    subject: &devworks_core::protocol::records::EvalSubjectRef,
    measurement: Option<&Digest>,
    check: &Id,
    case: &FrozenTrial,
) -> Result<(), StorageError> {
    let snapshot = Digest::try_from(case.identity().to_owned()).map_err(invalid)?;
    devworks_core::services::evals::adoption::authorize_trial_case(
        read,
        scope,
        subject,
        measurement,
        &case.case_identity(),
        &snapshot,
        &case.fixture_digest(),
        check,
        &case.measurement_digest(check),
    )
}

pub fn campaign(ctx: &InvocationContext, arm: &Id) -> Id {
    opaque(
        "trial-arm",
        &(ctx.project_id(), ctx.principal(), ctx.invocation_id(), arm),
    )
}
pub(crate) fn receipt_id(ctx: &InvocationContext, arm: &Id, repetition: u16) -> Id {
    opaque("trial-run", &(campaign(ctx, arm), repetition))
}

pub(crate) fn build_arm_ids(controls: &Id) -> [Id; 2] {
    [BuildArm::Baseline, BuildArm::Candidate].map(|role| opaque("build-arm", &(controls, role)))
}
fn project(
    ctx: &InvocationContext,
    store: &dyn ApplicationStore,
) -> Result<ProjectId, StorageError> {
    let info = store.info();
    if ctx.principal_kind() != PrincipalKind::Human
        || ctx.store_id() != &info.store_id
        || ctx.restore_epoch().get() != info.restore_epoch
    {
        return Err(StorageError::ScopeDenied);
    }
    ctx.project_id().cloned().ok_or(StorageError::ScopeDenied)
}
fn authorize(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    project: &ProjectId,
) -> Result<(), StorageError> {
    if tx.store().store_id != *ctx.store_id()
        || tx.store().restore_epoch != ctx.restore_epoch().get()
        || tx.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
        || !tx
            .projects()
            .project(project)?
            .is_some_and(|p| p.lifecycle == ACTIVE)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}
fn evidence_chunks(source: &str) -> Vec<String> {
    // Row limits apply to encoded JSON. UTF-8-safe pieces fit even after JSON escaping.
    let mut chunks = Vec::new();
    let mut offset = 0;
    while offset < source.len() {
        let mut end = (offset + 64 * 1024).min(source.len());
        while !source.is_char_boundary(end) {
            end -= 1;
        }
        chunks.push(source[offset..end].to_string());
        offset = end;
    }
    chunks
}
fn put(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    id: &Id,
    key: String,
    body: Value,
) -> Result<(), StorageError> {
    tx.evals().insert_eval_evidence(&EvalEvidence {
        project_id: project.clone(),
        run_id: id.clone(),
        key,
        body,
        calibration: None,
    })
}
fn saved_manifest(
    read: &dyn EvalRead,
    project: &ProjectId,
    id: &Id,
) -> Result<Option<Manifest>, StorageError> {
    read.eval_evidence(project, id, "trial/manifest")?
        .map(|v| serde_json::from_value(v).map_err(|_| invalid("invalid trial manifest")))
        .transpose()
}

fn managed_manifest_key(
    policy: devworks_core::services::evals::managed_profile::Arm,
) -> &'static str {
    use devworks_core::services::evals::managed_profile::Arm;
    match policy {
        Arm::Baseline => "managed/trial/baseline",
        Arm::Candidate => "managed/trial/candidate",
    }
}

fn saved_managed_manifest(
    read: &dyn EvalRead,
    key: &devworks_core::services::evals::managed_profile::ProfileKey,
) -> Result<Option<Manifest>, StorageError> {
    let Some(link) =
        read.eval_evidence(&key.project, &key.campaign, managed_manifest_key(key.arm))?
    else {
        return saved_manifest(read, &key.project, &key.campaign);
    };
    let arm: Id = serde_json::from_value(link).map_err(|_| StorageError::ScopeDenied)?;
    let manifest = saved_manifest(read, &key.project, &arm)?;
    if !manifest.as_ref().is_some_and(|m| {
        m.arm.subject == key.proposal
            && m.managed_trial.as_ref().is_some_and(|binding| {
                binding.campaign == key.campaign
                    && binding.policy == key.arm
                    && binding.preparation == key.preparation
            })
    }) {
        return Err(StorageError::ScopeDenied);
    }
    Ok(manifest)
}
impl Manifest {
    fn guarded(&self) -> bool {
        self.managed_trial.as_ref().is_some_and(|b| b.guarded)
            || self.optimization.as_ref().is_some_and(|o| o.policy.guarded)
    }
}
impl NativeTrials {
    pub fn new(
        store: Arc<dyn ApplicationStore>,
        artifacts: Arc<ArtifactService>,
        providers: Arc<NativeProviders>,
        router: Arc<InferenceRouter>,
        git: PathBuf,
        storage: Arc<dyn GitTransportFiles>,
        processes: Arc<dyn devworks_core::ports::process::ProcessHost>,
    ) -> Self {
        Self {
            training_capture: None,
            suite_custody: None,
            ordinary_suite: false,
            guarded: false,
            instructions: None,
            builds: None,
            managed_assignments: None,
            parent_runtime: None,
            #[cfg(feature = "test-support")]
            managed_interruptions: Default::default(),
            store,
            artifacts,
            providers,
            router,
            workspace: Workspace {
                instruction_resources: Default::default(),
                skills: None,
                git,
                storage,
                processes,
            },
        }
    }
    pub(crate) fn with_training_capture(
        mut self,
        capture: Arc<crate::evals::rollout_capture::optimized::LiveCapture>,
    ) -> Self {
        self.training_capture = Some(capture);
        self
    }
    pub(crate) fn with_ordinary_suite(mut self) -> Self {
        self.ordinary_suite = true;
        self
    }

    pub(crate) fn with_suite_custody(
        mut self,
        custody: Arc<dyn devworks_core::services::usage::host::AttemptCustody>,
    ) -> Self {
        self.suite_custody = Some(custody);
        self
    }

    pub(crate) fn with_managed_runtime(mut self, runtime: &Arc<crate::Runtime>) -> Option<Self> {
        self.managed_assignments = Some(runtime.managed_assignments()?.clone());
        self.parent_runtime = Some(Arc::downgrade(runtime));
        Some(self)
    }

    pub fn with_instructions(
        mut self,
        instructions: Arc<devworks_core::services::instructions::InstructionService>,
    ) -> Self {
        self.instructions = Some(instructions);
        self
    }
    /// Commit the exact case, subject, model settings, and configured repetition count before spending.
    pub async fn begin(
        &self,
        ctx: &InvocationContext,
        arm: TrialArm,
        case: &FrozenTrial,
        repetitions: u16,
    ) -> Result<(), StorageError> {
        if arm.subject_field == SubjectField::Build {
            return Err(invalid("build arms require an authorized release pair"));
        }
        self.begin_bound(ctx, arm, case, repetitions, None).await
    }

    /// Freeze the approved arm and its aggregate native output reservation for this policy.
    pub async fn begin_managed(
        &self,
        ctx: &InvocationContext,
        arm: TrialArm,
        case: &FrozenTrial,
        repetitions: u16,
        policy: devworks_core::services::evals::managed_profile::Arm,
    ) -> Result<(), StorageError> {
        if arm.measurement_binding.is_none() {
            return Err(StorageError::ScopeDenied);
        }
        self.begin_bound(
            ctx,
            arm,
            case,
            repetitions,
            Some(OwnerInput::Managed(policy)),
        )
        .await
    }

    /// Freeze both policies against one live assignment, exact setting proposal and
    /// measurement, and one authorized task executable.
    pub async fn begin_managed_pair(
        &self,
        ctx: &InvocationContext,
        controls: TrialArm,
        assignment: devworks_core::protocol::AssignmentId,
        task: (BuildArm, devworks_core::protocol::provider::ArtifactRef),
        case: &FrozenTrial,
        repetitions: u16,
    ) -> Result<[Id; 2], StorageError> {
        use devworks_core::ports::storage::ConfigScope;
        use devworks_core::services::evals::{adoption, managed_profile::Arm};
        use devworks_core::settings::catalog::MANAGED_AUTO_KEY;
        if controls.subject_field != SubjectField::Model
            || controls.measurement_binding.is_none()
            || self.managed_assignments.is_none()
            || self
                .parent_runtime
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
                .is_none()
        {
            return Err(StorageError::ViewUnavailable);
        }
        let host = self
            .builds
            .as_ref()
            .filter(|host| host.native)
            .ok_or(StorageError::ViewUnavailable)?;
        let project = project(ctx, self.store.as_ref())?;
        let task = host.authority.bind(
            &project,
            &Id::new("devworks-app").expect("fixed build subject"),
            task.0,
            task.1,
        )?;
        let (subject, values, settings, preparation, proposal_binding, evaluator) =
            store::read(&self.store, {
                let (ctx, controls, case) = (ctx.clone(), controls.clone(), case.clone());
                move |read| {
                    let evaluator = read.running_image().ok_or(StorageError::ViewUnavailable)?;
                    let (scope, change, baseline) = adoption::settings::trial_value(
                        read,
                        &ctx,
                        &controls.subject,
                        MANAGED_AUTO_KEY,
                        false,
                    )?;
                    let (candidate_scope, _, candidate) = adoption::settings::trial_value(
                        read,
                        &ctx,
                        &controls.subject,
                        MANAGED_AUTO_KEY,
                        true,
                    )?;
                    if scope != ConfigScope::Workspace
                        || candidate_scope != scope
                        || baseline == candidate
                    {
                        return Err(StorageError::ScopeDenied);
                    }
                    authorize_case(read, &scope, &change.subject, &controls, &case)?;
                    let preparation =
                        Digest::try_from(adoption::preparation(read, &scope, &change)?)
                            .map_err(invalid)?;
                    let proposal_binding = adoption::settings::managed_proposal_binding(
                        read.configuration(),
                        &controls.subject,
                    )?
                    .ok_or(StorageError::ScopeDenied)?;
                    let values = [
                        baseline.as_bool().ok_or(StorageError::ScopeDenied)?,
                        candidate.as_bool().ok_or(StorageError::ScopeDenied)?,
                    ];
                    let settings = [
                        change.baseline.ok_or(StorageError::ViewUnavailable)?,
                        change.candidate,
                    ];
                    Ok((
                        change.source_id,
                        values,
                        settings,
                        preparation,
                        proposal_binding,
                        evaluator,
                    ))
                }
            })
            .await?;
        if !host
            .authority
            .permits_managed_case(&evaluator, &case.case_identity())
        {
            return Err(StorageError::ViewUnavailable);
        }
        let campaign = campaign(ctx, &controls.id);
        let (source, routing, current_preparation) = self
            .managed_assignments
            .as_ref()
            .ok_or(StorageError::ViewUnavailable)?
            .prepare_pair(
                ctx,
                &campaign,
                &controls.subject,
                &assignment,
                case,
                &controls.check_id,
            )
            .await?;
        if current_preparation != preparation {
            return Err(StorageError::ViewUnavailable);
        }
        let policies = [Arm::Baseline, Arm::Candidate];
        let ids = policies.map(|policy| opaque("managed-arm", &(&controls.id, policy)));
        let arms = policies
            .into_iter()
            .zip(&ids)
            .zip(values.into_iter().zip(settings))
            .map(|((policy, id), (enabled, setting))| {
                let mut arm = controls.clone();
                arm.id = id.clone();
                arm.revision = setting.revision.clone();
                let binding = ManagedBinding {
                    guarded: self.guarded,
                    campaign: campaign.clone(),
                    assignment: assignment.clone(),
                    policy,
                    enabled,
                    subject: subject.clone(),
                    setting,
                    preparation: preparation.clone(),
                    proposal_binding: proposal_binding.clone(),
                    source: source.clone(),
                    routing: routing.clone(),
                    evaluator: evaluator.clone(),
                    task: task.clone(),
                };
                (arm, None, Some(binding))
            })
            .collect();
        self.begin_arms(ctx, arms, case, repetitions, None).await?;
        Ok(ids)
    }
    /// Freeze the instruction owner's bytes, including each resource and execute flag.
    /// The trial receives the owner-resolved system prompt and can read only its captured resources.
    pub async fn begin_instruction(
        &self,
        ctx: &InvocationContext,
        mut arm: TrialArm,
        item: Id,
        case: &FrozenTrial,
        repetitions: u16,
        proposal: Option<ProposalTrial>,
    ) -> Result<(), StorageError> {
        if arm.subject_field != SubjectField::Instructions {
            return Err(invalid(
                "instruction trial requires the instruction subject field",
            ));
        }
        let mut owner_input = None;
        let mut preparation = None;
        let mut source = if let Some(proposal) = proposal {
            let expected = if proposal.candidate {
                Some(&proposal.change.candidate)
            } else {
                proposal.change.baseline.as_ref()
            }
            .ok_or(StorageError::ViewUnavailable)?;
            if arm.subject != proposal.change.source_id || arm.revision != expected.revision {
                return Err(StorageError::ScopeDenied);
            }
            let bound = InstructionProposal {
                scope: (&proposal.scope).into(),
                change: proposal.change,
                candidate: proposal.candidate,
            };
            let arm_for_plan = arm.clone();
            let case_for_plan = case.clone();
            let plan = bound.clone();
            preparation = Some(
                store::read(&self.store, move |read| {
                    let scope = devworks_core::ports::storage::ConfigScope::from(&plan.scope);
                    authorize_case(
                        read,
                        &scope,
                        &plan.change.subject,
                        &arm_for_plan,
                        &case_for_plan,
                    )?;
                    devworks_core::services::evals::adoption::preparation(
                        read,
                        &scope,
                        &plan.change,
                    )
                })
                .await?,
            );
            let material = self.proposal_instruction(ctx, &bound).await?;
            owner_input = Some(bound);
            material
        } else {
            self.instruction(ctx, &arm, &item).await?
        };
        if owner_input.is_none()
            && matches!(
                source.subject.kind,
                devworks_core::protocol::records::EvalSubjectKind::Skill
            )
        {
            let service = self
                .instructions
                .clone()
                .ok_or(StorageError::ViewUnavailable)?;
            let (owner, logical, number) = (ctx.clone(), arm.subject.clone(), arm.revision.get());
            let (scope, change) = tokio::task::spawn_blocking(move || {
                service.instruction_trial_change(&owner, &logical, number)
            })
            .await
            .map_err(|_| invalid("instruction trial material unavailable"))??;
            let bound = InstructionProposal {
                scope: (&scope).into(),
                change,
                candidate: true,
            };
            source = self.proposal_instruction(ctx, &bound).await?;
            owner_input = Some(bound);
        }
        let skill = source.skill.as_ref().map(|skills| skills.subject.clone());
        let skill_controls = source.skill.as_ref().map(|skills| skills.controls.clone());
        arm.instructions = source.text;
        self.begin_bound(
            ctx,
            arm,
            case,
            repetitions,
            Some(OwnerInput::Instruction(Box::new(InstructionBinding {
                dreaming: None,
                settings: None,
                preparation,
                item,
                content: source.digest,
                subject: source.subject,
                proposal: owner_input,
                skill,
                skill_controls,
            }))),
        )
        .await
    }
    /// Evaluate a role change entered through settings, including inherited prompts. Both
    /// arms use the same settings owner that will apply the authenticated decision.
    #[allow(clippy::too_many_arguments)]
    pub async fn begin_settings_role(
        &self,
        ctx: &InvocationContext,
        mut arm: TrialArm,
        proposal: Id,
        role: devworks_core::settings::catalog::AgentRole,
        candidate: bool,
        case: &FrozenTrial,
        repetitions: u16,
    ) -> Result<(), StorageError> {
        if arm.subject_field != SubjectField::Instructions {
            return Err(invalid("a role trial requires instructions"));
        }
        let settings = SettingsRole {
            proposal,
            role: role.as_str().into(),
            candidate,
        };
        let (scope, change, text) = self.settings_role(ctx, &settings).await?;
        let expected = if candidate {
            Some(&change.candidate)
        } else {
            change.baseline.as_ref()
        }
        .ok_or(StorageError::ViewUnavailable)?;
        if arm.revision != expected.revision || arm.subject != change.source_id {
            return Err(StorageError::ScopeDenied);
        }
        arm.instructions = text;
        let content = expected.content.clone();
        let subject = change.subject.clone();
        let arm_for_plan = arm.clone();
        let case_for_plan = case.clone();
        let preparation = store::read(&self.store, move |read| {
            authorize_case(read, &scope, &change.subject, &arm_for_plan, &case_for_plan)?;
            devworks_core::services::evals::adoption::preparation(read, &scope, &change)
        })
        .await?;
        let item = arm.subject.clone();
        self.begin_bound(
            ctx,
            arm,
            case,
            repetitions,
            Some(OwnerInput::Instruction(Box::new(InstructionBinding {
                dreaming: None,
                settings: Some(settings),
                preparation: Some(preparation),
                item,
                content,
                subject,
                proposal: None,
                skill: None,
                skill_controls: None,
            }))),
        )
        .await
    }
    async fn settings_role(
        &self,
        ctx: &InvocationContext,
        settings: &SettingsRole,
    ) -> Result<
        (
            devworks_core::ports::storage::ConfigScope,
            devworks_core::services::evals::adoption::Change,
            String,
        ),
        StorageError,
    > {
        let ctx = ctx.clone();
        let settings = settings.clone();
        store::read(&self.store, move |snapshot| {
            let role = devworks_core::settings::catalog::AgentRole::parse(&settings.role)
                .ok_or(StorageError::ViewUnavailable)?;
            devworks_core::services::evals::adoption::settings::trial_role(
                snapshot,
                &ctx,
                &settings.proposal,
                role,
                settings.candidate,
            )
        })
        .await
    }
    /// Measure the actual selection of a pending tier policy with a fresh trial-local
    /// cursor. The production pin and cursor never enter the experiment.
    #[allow(clippy::too_many_arguments)]
    pub async fn begin_settings_tier(
        &self,
        ctx: &InvocationContext,
        arm: TrialArm,
        proposal: Id,
        key: String,
        candidate: bool,
        case: &FrozenTrial,
        repetitions: u16,
    ) -> Result<(), StorageError> {
        if arm.subject_field != SubjectField::Model
            || !devworks_core::services::router::TIERS
                .iter()
                .any(|(_, k)| *k == key)
        {
            return Err(StorageError::ScopeDenied);
        }
        let owner = ctx.clone();
        let logical = arm.subject.clone();
        let revision = arm.revision.clone();
        let arm_for_plan = arm.clone();
        let case_for_plan = case.clone();
        let bound = store::read(&self.store, move |read| {
            let (scope, change, _) =
                devworks_core::services::evals::adoption::settings::trial_value(
                    read, &owner, &proposal, &key, candidate,
                )?;
            let expected = if candidate {
                Some(&change.candidate)
            } else {
                change.baseline.as_ref()
            }
            .ok_or(StorageError::ScopeDenied)?;
            if logical != change.source_id || expected.revision != revision {
                return Err(StorageError::ScopeDenied);
            }
            authorize_case(read, &scope, &change.subject, &arm_for_plan, &case_for_plan)?;
            let preparation =
                devworks_core::services::evals::adoption::preparation(read, &scope, &change)?;
            Ok(TierBinding {
                proposal,
                key,
                candidate,
                content: expected.content.clone(),
                preparation,
            })
        })
        .await?;
        self.begin_bound(ctx, arm, case, repetitions, Some(OwnerInput::Tier(bound)))
            .await
    }
    async fn tier_route(
        &self,
        ctx: &InvocationContext,
        bound: &TierBinding,
        repetition: u16,
    ) -> Result<devworks_core::services::router::AuxiliaryRoute, StorageError> {
        let owner = ctx.clone();
        let bound = bound.clone();
        let router = self.router.clone();
        store::read(&self.store, move |read| {
            let (scope, change, value) =
                devworks_core::services::evals::adoption::settings::trial_value(
                    read,
                    &owner,
                    &bound.proposal,
                    &bound.key,
                    bound.candidate,
                )?;
            let expected = if bound.candidate {
                Some(&change.candidate)
            } else {
                change.baseline.as_ref()
            }
            .ok_or(StorageError::ScopeDenied)?;
            if expected.content != bound.content
                || devworks_core::services::evals::adoption::preparation(read, &scope, &change)?
                    != bound.preparation
            {
                return Err(StorageError::ScopeDenied);
            }
            let members =
                serde_json::from_value(value).map_err(|_| invalid("invalid tier member list"))?;
            router.trial_tier_route(read, &bound.key, members, repetition - 1)
        })
        .await
    }
    async fn proposal_instruction(
        &self,
        ctx: &InvocationContext,
        proposal: &InstructionProposal,
    ) -> Result<devworks_core::services::instructions::adoption::TrialInstruction, StorageError>
    {
        let service = self
            .instructions
            .clone()
            .ok_or(StorageError::ViewUnavailable)?;
        let ctx = ctx.clone();
        let proposal = proposal.clone();
        tokio::task::spawn_blocking(move || {
            service.proposal_trial_instruction(
                &ctx,
                &(&proposal.scope).into(),
                &proposal.change,
                proposal.candidate,
            )
        })
        .await
        .map_err(|_| invalid("instruction trial material unavailable"))?
    }

    async fn instruction(
        &self,
        ctx: &InvocationContext,
        arm: &TrialArm,
        item: &Id,
    ) -> Result<devworks_core::services::instructions::adoption::TrialInstruction, StorageError>
    {
        let service = self
            .instructions
            .clone()
            .ok_or(StorageError::ViewUnavailable)?;
        let (ctx, logical, item, revision) = (
            ctx.clone(),
            arm.subject.clone(),
            item.clone(),
            arm.revision.get(),
        );
        tokio::task::spawn_blocking(move || {
            service.trial_instruction(&ctx, &logical, &item, revision)
        })
        .await
        .map_err(|_| invalid("instruction trial material unavailable"))?
    }
    async fn begin_bound(
        &self,
        ctx: &InvocationContext,
        arm: TrialArm,
        case: &FrozenTrial,
        repetitions: u16,
        input: Option<OwnerInput>,
    ) -> Result<(), StorageError> {
        self.begin_arms(ctx, vec![(arm, None, None)], case, repetitions, input)
            .await
    }

    /// Bind both arms atomically to one release authorization, frozen case and common
    /// controls. No public tool accepts a path, public key, executable or backend.
    pub async fn begin_build_pair(
        &self,
        ctx: &InvocationContext,
        controls: TrialArm,
        images: [devworks_core::protocol::provider::ArtifactRef; 2],
        case: &FrozenTrial,
        repetitions: u16,
    ) -> Result<[Id; 2], StorageError> {
        if controls.subject_field != SubjectField::Build {
            return Err(invalid("build trials require build controls"));
        }
        let host = self
            .builds
            .as_ref()
            .ok_or_else(|| invalid("qualified build trial host unavailable"))?;
        let project = project(ctx, self.store.as_ref())?;
        self.authorize_build_case(host, &controls, case).await?;
        let roles = [BuildArm::Baseline, BuildArm::Candidate];
        let ids = build_arm_ids(&controls.id);
        let mut arms = Vec::new();
        for ((role, id), image) in roles.into_iter().zip(&ids).zip(images) {
            let bound = host
                .authority
                .bind(&project, &controls.subject, role, image)?;
            let (artifacts, store, owner, reference) = (
                self.artifacts.clone(),
                self.store.clone(),
                ctx.clone(),
                bound.artifact.clone(),
            );
            tokio::task::spawn_blocking(move || {
                artifacts
                    .open_exact_version(store.as_ref(), &owner, &reference)
                    .map(|_| ())
                    .map_err(|_| StorageError::ScopeDenied)
            })
            .await
            .map_err(|_| invalid("build artifact lookup unavailable"))??;
            let mut arm = controls.clone();
            arm.id = id.clone();
            arm.subject_field = SubjectField::Build;
            arm.revision = host.authority.revision(role)?.revision;
            arms.push((arm, Some(bound), None));
        }
        self.begin_arms(ctx, arms, case, repetitions, None).await?;
        Ok(ids)
    }
    pub(crate) async fn authorize_build_case(
        &self,
        host: &build::BuildTrials,
        arm: &TrialArm,
        case: &FrozenTrial,
    ) -> Result<(), StorageError> {
        self.authorize_build_measurement(
            host,
            &arm.check_id,
            arm.measurement_binding.as_ref(),
            case,
        )
        .await
    }
    async fn authorize_build_measurement(
        &self,
        host: &build::BuildTrials,
        check: &Id,
        measurement: Option<&Digest>,
        case: &FrozenTrial,
    ) -> Result<(), StorageError> {
        let Some((change, prepared)) = host.authority.proposal().cloned() else {
            return host
                .authority
                .permits_public_case(&case.case_identity())
                .then_some(())
                .ok_or_else(|| invalid("the frozen input is not authorized for build workers"));
        };
        if measurement.is_none()
            && case.case_identity() != build::public_case().map_err(invalid)?.case_identity()
        {
            return Err(invalid(
                "a suite-free build trial requires the built-in public fixture",
            ));
        }
        let check = check.clone();
        let measurement = measurement.cloned();
        let case = case.clone();
        store::read(&self.store, move |read| {
            let scope = devworks_core::ports::storage::ConfigScope::Workspace;
            if devworks_core::services::evals::adoption::preparation(read, &scope, &change)?
                != prepared
            {
                return Err(StorageError::ViewUnavailable);
            }
            authorize_case_measurement(
                read,
                &scope,
                &change.subject,
                measurement.as_ref(),
                &check,
                &case,
            )
        })
        .await
    }
    pub fn with_builds(mut self, builds: build::BuildTrials) -> Self {
        self.builds = Some(builds);
        self
    }

    async fn begin_arms(
        &self,
        ctx: &InvocationContext,
        arms: Vec<(TrialArm, Option<BuildEvidence>, Option<ManagedBinding>)>,
        case: &FrozenTrial,
        repetitions: u16,
        input: Option<OwnerInput>,
    ) -> Result<(), StorageError> {
        let arm = &arms[0].0;
        let max = if arms[0].2.is_some() || matches!(&input, Some(OwnerInput::Managed(_))) {
            crate::agent_turns::output_headroom(None) as u32
        } else {
            4096
        };
        if !(1..=1000).contains(&repetitions)
            || !(1..=max).contains(&arm.max_tokens)
            || arm.instructions.len() > 32768
            || arm
                .temperature
                .is_some_and(|t| !t.is_finite() || !(0.0..=2.0).contains(&t))
        {
            return Err(invalid("invalid live trial configuration"));
        }
        let project = project(ctx, self.store.as_ref())?;
        let source = serde_json::to_string(case.private_snapshot())
            .map_err(|_| invalid("snapshot unavailable"))?;
        let chunks = evidence_chunks(&source);
        let (instruction, tier, managed, optimization) = match input {
            Some(OwnerInput::Managed(policy)) => (None, None, Some(policy), None),
            Some(OwnerInput::Instruction(bound)) => (Some(*bound), None, None, None),
            Some(OwnerInput::Tier(bound)) => (None, Some(bound), None, None),
            Some(OwnerInput::Optimization(pair)) => {
                let (instruction, draft) = *pair;
                (Some(instruction), None, None, Some(draft))
            }
            None => (None, None, None, None),
        };
        let manifests: Vec<_> = arms
            .into_iter()
            .map(|(arm, build, managed_trial)| {
                (
                    campaign(ctx, &arm.id),
                    Manifest {
                        owner: ctx.principal().clone(),
                        project: project.clone(),
                        arm,
                        build_preparation: build.as_ref().and_then(|_| {
                            self.builds
                                .as_ref()?
                                .authority
                                .proposal()
                                .map(|(_, prepared)| prepared.clone())
                        }),
                        build,
                        managed,
                        managed_trial,
                        instruction: instruction.clone(),
                        optimization: optimization.clone(),
                        tier: tier.clone(),
                        snapshot: case.identity.clone().try_into().expect("snapshot digest"),
                        repetitions,
                        chunks: chunks.len(),
                    },
                )
            })
            .collect();
        let ctx = ctx.clone();
        store::write(&self.store, WriteOptions::host_state(), move |tx| {
            authorize(tx, &ctx, &project)?;
            for (id, manifest) in manifests {
                if let Some(binding) = &manifest.managed_trial {
                    let key = managed_manifest_key(binding.policy);
                    let link = json!(&id);
                    match tx.evals().eval_evidence(&project, &binding.campaign, key)? {
                        Some(old) if old == link => {}
                        Some(_) => return Err(invalid("managed trial arm already bound")),
                        None => put(tx, &project, &binding.campaign, key.into(), link)?,
                    }
                }
                let body = json!(manifest);
                if let Some(old) = tx.evals().eval_evidence(&project, &id, "trial/manifest")? {
                    if body != old {
                        return Err(invalid("trial arm already bound to different inputs"));
                    }
                    continue;
                }
                for (i, chunk) in chunks.iter().enumerate() {
                    put(
                        tx,
                        &project,
                        &id,
                        format!("trial/snapshot/{i}"),
                        Value::String(chunk.clone()),
                    )?;
                }
                put(
                    tx,
                    &project,
                    &id,
                    "trial/start-tracking-v1".into(),
                    json!(true),
                )?;
                put(tx, &project, &id, "trial/manifest".into(), body)?;
            }
            Ok(())
        })
        .await
    }
    /// Reload exactly the host-sealed snapshot. Private material never enters a trial prompt.
    async fn inputs(
        &self,
        ctx: &InvocationContext,
        arm: &Id,
    ) -> Result<(Manifest, FrozenTrial), StorageError> {
        let project = project(ctx, self.store.as_ref())?;
        let id = campaign(ctx, arm);
        let ctx = ctx.clone();
        store::read(&self.store, move |read| {
            if read.stamp().store_id != *ctx.store_id()
                || read.stamp().restore_epoch != ctx.restore_epoch().get()
                || read.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
                || !read
                    .projects()
                    .project(&project)?
                    .is_some_and(|p| p.lifecycle == ACTIVE)
            {
                return Err(StorageError::ScopeDenied);
            }
            let m = saved_manifest(read.evals(), &project, &id)?
                .ok_or_else(|| invalid("unknown trial arm"))?;
            if m.owner != *ctx.principal() || m.project != project || m.chunks > 70 {
                return Err(StorageError::ScopeDenied);
            }
            let mut text = String::new();
            for i in 0..m.chunks {
                let chunk = read
                    .evals()
                    .eval_evidence(&project, &id, &format!("trial/snapshot/{i}"))?
                    .ok_or_else(|| invalid("missing snapshot chunk"))?;
                text.push_str(
                    chunk
                        .as_str()
                        .ok_or_else(|| invalid("invalid snapshot chunk"))?,
                );
            }
            let case = FrozenTrial::freeze(
                serde_json::from_str(&text).map_err(|_| invalid("invalid trial snapshot"))?,
            )
            .map_err(invalid)?;
            if case.identity() != m.snapshot.as_str() {
                return Err(invalid("frozen trial identity mismatch"));
            }
            Ok((m, case))
        })
        .await
    }
    /// Stable per-repetition read and execution boundary for suites and paired comparisons.
    /// Replaying a completed repetition returns its receipt. Interrupted attempts replay from
    /// accounted request identities into a fresh disposable workspace.
    pub async fn repetition(
        &self,
        ctx: &InvocationContext,
        arm: &Id,
        repetition: u16,
        cancel: Cancellation,
    ) -> Result<TrialReceipt, StorageError> {
        let (m, case) = self.inputs(ctx, arm).await?;
        self.execute_repetition(ctx, ctx, &m, &case, repetition, cancel)
            .await
    }

    pub(crate) async fn repetition_with_source(
        &self,
        ctx: &InvocationContext,
        source_ctx: &InvocationContext,
        arm: &Id,
        repetition: u16,
        cancel: Cancellation,
    ) -> Result<TrialReceipt, StorageError> {
        let (manifest, case) = self.inputs(ctx, arm).await?;
        self.execute_repetition(ctx, source_ctx, &manifest, &case, repetition, cancel)
            .await
    }

    async fn execute_repetition(
        &self,
        ctx: &InvocationContext,
        source_ctx: &InvocationContext,
        m: &Manifest,
        case: &FrozenTrial,
        repetition: u16,
        cancel: Cancellation,
    ) -> Result<TrialReceipt, StorageError> {
        if m.managed.is_some() {
            return Err(StorageError::ScopeDenied);
        }
        if repetition == 0 || repetition > m.repetitions {
            return Err(invalid("repetition outside frozen configuration"));
        }
        let campaign = campaign(ctx, &m.arm.id);
        let id = receipt_id(ctx, &m.arm.id, repetition);
        static OWNERS: std::sync::OnceLock<Repetitions> = std::sync::OnceLock::new();
        let slot = OWNERS
            .get_or_init(Repetitions::default)
            .slot(ctx.store_id(), &id);
        let wake = devworks_core::ports::storage::Wake::new();
        let generation = wake.generation();
        cancel.wake_on_cancel(&wake);
        if cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        let _owner = tokio::select! {biased;
            _=wake.changed_after(generation)=>return Err(StorageError::Cancelled),
            guard=slot.lock()=>guard,
        };
        if let Some(evidence) = &m.build {
            let host = self
                .builds
                .as_ref()
                .ok_or_else(|| invalid("qualified build trial host unavailable"))?;
            self.authorize_build_case(host, &m.arm, case).await?;
            host.current(&m.project, &m.arm.subject, evidence)
                .map_err(invalid)?;
        }
        let (project, run_id) = (m.project.clone(), id.clone());
        if let Some(old) = store::read(&self.store, move |read| {
            load_receipt(read.evals(), &project, &run_id)
        })
        .await?
        {
            return Ok(old);
        }
        let manifest = campaign.clone();
        let (project, run, scope) = (m.project.clone(), id.clone(), ctx.clone());
        store::write(&self.store, WriteOptions::observed(), move |tx| {
            authorize(tx, &scope, &project)?;
            devworks_core::services::evals::comparison::rsi::start_trial(
                tx, &project, &run, &manifest,
            )
        })
        .await?;
        if m.managed_trial.is_some() {
            return Box::pin(self.execute_managed_repetition(ctx, m, case, repetition, id, cancel))
                .await;
        }
        let started = std::time::Instant::now();
        let mut workspace = self.workspace.clone();
        let mut reviewed_material = None;
        if let Some(draft) = &m.optimization {
            self.apply_optimization(ctx, m, draft, &mut workspace)
                .await?;
        } else if let Some(bound) = &m.instruction
            && let Some(w) = &bound.dreaming
        {
            let (verified, material) = self
                .dreaming_material(source_ctx, &w.proposal, &m.arm.subject, w.candidate)
                .await?;
            if &verified != w
                || verified.content != bound.content
                || Some(&verified.preparation) != bound.preparation.as_ref()
                || verified.subject_revision != m.arm.revision
                || m.arm.subject_field != SubjectField::ProposalMaterial
            {
                return Err(StorageError::ScopeDenied);
            }
            reviewed_material = Some(material);
        } else if let Some(bound) = &m.instruction
            && let Some(settings) = &bound.settings
        {
            let (scope, change, text) = self.settings_role(ctx, settings).await?;
            let expected = if settings.candidate {
                Some(&change.candidate)
            } else {
                change.baseline.as_ref()
            }
            .ok_or(StorageError::ViewUnavailable)?;
            if text != m.arm.instructions
                || m.arm.subject != change.source_id
                || expected.content != bound.content
                || expected.revision != m.arm.revision
            {
                return Err(StorageError::ScopeDenied);
            }
            let current = store::read(&self.store, move |read| {
                devworks_core::services::evals::adoption::preparation(read, &scope, &change)
            })
            .await?;
            if bound.preparation.as_ref() != Some(&current) {
                return Err(StorageError::ScopeDenied);
            }
        } else if let Some(bound) = &m.instruction {
            let material = if let Some(proposal) = &bound.proposal {
                if let Some(sealed) = &bound.preparation {
                    let expected = sealed.clone();
                    let proposal = proposal.clone();
                    let arm = m.arm.clone();
                    let case = case.clone();
                    store::read(&self.store, move |read| {
                        let scope = (&proposal.scope).into();
                        authorize_case(read, &scope, &proposal.change.subject, &arm, &case)?;
                        if devworks_core::services::evals::adoption::preparation(
                            read,
                            &scope,
                            &proposal.change,
                        )? != expected
                        {
                            return Err(StorageError::ViewUnavailable);
                        }
                        Ok(())
                    })
                    .await?;
                }
                self.proposal_instruction(ctx, proposal).await?
            } else {
                self.instruction(ctx, &m.arm, &bound.item).await?
            };
            if material.digest != bound.content
                || material.text != m.arm.instructions
                || material.skill.as_ref().map(|set| &set.subject) != bound.skill.as_ref()
                || material.skill.as_ref().map(|set| &set.controls) != bound.skill_controls.as_ref()
                || (matches!(
                    material.subject.kind,
                    devworks_core::protocol::records::EvalSubjectKind::Skill
                ) && material.skill.is_none())
            {
                return Err(invalid("instruction revision or catalog changed"));
            }
            workspace.instruction_resources = Arc::new(
                material
                    .resources
                    .into_iter()
                    .map(|r| (format!("instruction/{}", r.path), r.bytes))
                    .collect(),
            );
            workspace.skills = material.skill.map(|catalog| {
                Arc::new(tools::SandboxSkills {
                    catalog,
                    draft: None,
                })
            });
        }
        let mut execution = m.clone();
        let selected = match &m.tier {
            Some(bound) => Some(self.tier_route(ctx, bound, repetition).await?),
            None => None,
        };
        if let Some(route) = &selected {
            execution.arm.model = route.model_id.clone();
        }
        let opening = match (&m.build, m.arm.subject_field) {
            (Some(bound), SubjectField::Build) => {
                let host = self
                    .builds
                    .as_ref()
                    .ok_or_else(|| invalid("qualified build trial host unavailable"))?;
                if host.authority.revision(bound.role)?.revision != m.arm.revision {
                    return Err(StorageError::ScopeDenied);
                }
                host.open(
                    self.store.clone(),
                    self.artifacts.clone(),
                    ctx.clone(),
                    bound,
                    &cancel,
                )
                .await
                .map(Some)
            }
            (None, SubjectField::Instructions | SubjectField::Model) => Ok(None),
            (None, SubjectField::ProposalMaterial)
                if m.instruction
                    .as_ref()
                    .is_some_and(|binding| binding.dreaming.is_some()) =>
            {
                Ok(None)
            }
            _ => return Err(invalid("missing or incompatible build arm authorization")),
        };
        let enforced = opening
            .as_ref()
            .ok()
            .and_then(|w| w.as_ref())
            .map(|w| w.environment.clone());
        let run = match opening {
            Err(reason) => {
                let is_cancelled = cancel.is_cancelled() || reason == "cancelled";
                TrialRun {
                    repetition,
                    steps: vec![],
                    score: None,
                    passed: None,
                    unavailable: Some(if is_cancelled {
                        "cancelled".into()
                    } else {
                        reason.into()
                    }),
                    outcome: if is_cancelled {
                        TrialOutcome::Cancelled {
                            cancellation_stage: CancellationStage::DuringSetup,
                            turns_completed: 0,
                        }
                    } else {
                        TrialOutcome::InfrastructureFailure {
                            infra_error_class: InfraErrorClass::WorkerProtocol,
                            detail: reason.into(),
                        }
                    },
                    git_version: None,
                    base_commit: None,
                }
            }
            Ok(worker) => {
                // Grant creation is a human-scoped accounting operation. Trial tools receive no
                // store, project authority, provider connection, credential, or host filesystem.
                let (store, owner, op) = (
                    self.store.clone(),
                    ctx.clone(),
                    OperationId(ctx.invocation_id().clone()),
                );
                let managed_suite = self.suite_custody.is_some();
                let grant = tokio::task::spawn_blocking(move || {
                    if managed_suite {
                        crate::package_host::inference::evaluation_grant(
                            store.as_ref(),
                            &owner,
                            &op,
                        )
                    } else {
                        person_grant(store.as_ref(), &owner, &op)
                    }
                })
                .await
                .map_err(|_| invalid("trial inference session unavailable"))?
                .map_err(|_| StorageError::ScopeDenied)?;
                let agent = Agent {
                    suite_trial: self.ordinary_suite.then(|| OrdinarySuiteTrial {
                        receipt: id.clone(),
                        arm: execution.arm.id.clone(),
                        snapshot: execution.snapshot.clone(),
                        repetition,
                    }),
                    cache_revision: FrozenTrialCache::for_manifest(&execution, &id),
                    owner: self,
                    grant,
                    arm: &execution.arm,
                    policy: execution
                        .optimization
                        .as_ref()
                        .map(|d| d.policy)
                        .unwrap_or_default(),
                    route: selected.clone(),
                    reviewed_material,
                    skill_catalog: workspace
                        .skills
                        .as_ref()
                        .and_then(|set| set.catalog.stamp.as_ref())
                        .map(|stamp| stamp.text_block().text),
                };
                run_one_with_worker(
                    &campaign,
                    case,
                    repetition,
                    workspace,
                    &agent,
                    &cancel,
                    worker.map(|w| w.worker),
                )
                .await
            }
        };
        if let Some(route) = selected
            && run
                .steps
                .iter()
                .filter_map(|s| s.inference.as_ref())
                .any(|s| {
                    s.model != route.model_id
                        || s.connection != route.connection_id
                        || s.upstream != route.upstream_model_id
                        || s.endpoint_profile != route.endpoint_profile
                })
        {
            return Err(invalid(
                "the executing provider differed from the trial's selected tier route",
            ));
        }
        let mut receipt = receipt(&execution, case, &run, id)?;
        if let Some(build) = &m.build {
            let host = self
                .builds
                .as_ref()
                .ok_or_else(|| invalid("qualified build trial host unavailable"))?;
            receipt.settings.environment = build_environment(
                &receipt.settings.environment,
                host,
                build,
                enforced.as_ref(),
            );
            receipt.isolation_verified = host.native
                && enforced.is_some()
                && run.git_version.is_some()
                && run.unavailable.is_none();
            if receipt.isolation_verified {
                receipt.verified_subject = Some(devworks_core::protocol::records::EvalSubjectRef {
                    kind: devworks_core::protocol::records::EvalSubjectKind::Build,
                    name: devworks_core::protocol::support::BoundedText("DevWorks".into()),
                });
                receipt.proposal_preparation = m.build_preparation.clone();
            } else {
                receipt.passed = None;
                receipt.score = None;
                if receipt.unavailable.is_none() {
                    receipt.unavailable = Some("scripted build boundary".into());
                    receipt.outcome = Some(TrialOutcome::InfrastructureFailure {
                        infra_error_class: InfraErrorClass::SandboxSetup,
                        detail: "scripted build boundary".into(),
                    });
                }
            }
        }
        let dreaming_witness = execution.instruction.and_then(|binding| binding.dreaming);
        self.persist_repetition(ctx, receipt, run, None, dreaming_witness, started.elapsed())
            .await
    }

    async fn persist_repetition(
        &self,
        ctx: &InvocationContext,
        receipt: TrialReceipt,
        run: TrialRun,
        managed: Option<Arc<managed_assignment::ManagedProfile>>,
        dreaming_witness: Option<dreaming::Witness>,
        elapsed: std::time::Duration,
    ) -> Result<TrialReceipt, StorageError> {
        let managed_tools = if let (Some(profile), Some(binding)) = (&managed, &receipt.managed) {
            let session = binding.child_session.clone();
            Some(
                store::read(profile.store(), move |read| {
                    devworks_core::services::evals::economics::tool_count(read, &session, i64::MAX)
                })
                .await?,
            )
        } else {
            None
        };
        let project = receipt.project.clone();
        let ctx = ctx.clone();
        store::write(&self.store, WriteOptions::observed(), move |tx| {
            authorize(tx, &ctx, &project)?;
            if let Some(old) = load_receipt(tx.evals(), &project, &receipt.id)? {
                return Ok(old);
            }
            if let Some(profile) = managed {
                profile.authorize_parent(tx)?;
                profile.authorize_measurement(tx)?;
                if let Some(proof) = &receipt.managed {
                    use devworks_core::services::evals::managed_profile::assignment::FrozenAssignment;
                    let state = FrozenAssignment::capture_in(tx, &ctx, &proof.source_assignment)?;
                    if state.digest()? != proof.source_state
                        || tx.running_image().as_ref() != Some(&proof.evaluation_producer)
                    {
                        return Err(StorageError::ViewUnavailable);
                    }
                }
            }
            // An interrupted caller may have left the owned provider worker settling its
            // recorded attempt. The next owner must observe that completion on retry.
            for step in run
                .steps
                .iter()
                .filter(|s| s.inference.is_none() && s.action.is_null())
            {
                if let Some(route) = tx.router().route_request(&step.request_id)?
                    && let Some(op) = tx.operations().operation(&route.operation_id)?
                {
                    for reference in op.attempts {
                        if let Some(attempt) = tx.usage().inference_attempt(&reference.id.0)? {
                            use devworks_core::ports::storage::{AttemptState, EventFilter};
                            let unfinished = matches!(
                                attempt.state,
                                AttemptState::Admitted | AttemptState::Dispatched
                            );
                            let result = tx.history().page(
                                &EventFilter::Aggregate {
                                    kind: "provider_result".into(),
                                    id: reference.id.0.as_str().into(),
                                },
                                0,
                                1,
                            )?;
                            if unfinished
                                || result.events.first().is_some_and(|e| {
                                    matches!(
                                        e.payload["outcome"].as_str(),
                                        Some("Completed" | "Incomplete")
                                    )
                                })
                            {
                                return Err(StorageError::Busy);
                            }
                        }
                    }
                }
            }
            let mut context_delivery = Vec::new();
            for step in &run.steps {
                let Some(stats) = &step.context_delivery else { continue };
                let mut delivery = json!(stats);
                if stats.delivery.policy.stable_cache_prefixes {
                    let selected = if let Some(binding) = &step.inference {
                        let page = tx.history().page(&devworks_core::ports::storage::EventFilter::Aggregate {
                            kind:"provider_result".into(), id:binding.attempt.as_str().into()
                        },0,1)?;
                        page.events.first().and_then(|e| e.payload.pointer("/contextDelivery/cachePrefixSelected")).and_then(Value::as_bool)
                    } else { None };
                    delivery["cachePrefixSelected"] = json!(selected);
                }
                context_delivery.push(json!({"requestId":step.request_id,"turn":step.turn,"delivery":delivery}));
            }
            for step in run.steps {
                let entry = TrialStepEvidence {
                    id: step.request_id.clone(),
                    run: receipt.id.clone(),
                    turn: step.turn,
                    action: step.action,
                    observation: step.observation,
                    resolved: step.resolved.into_iter().map(|r| json!(r)).collect(),
                    inference: step.inference,
                };
                put(
                    tx,
                    &project,
                    &receipt.id,
                    format!("trial/step/{}", entry.id.as_str()),
                    json!(entry),
                )?;
            }
            if let Some(witness) = &dreaming_witness {
                put(
                    tx,
                    &project,
                    &receipt.id,
                    "trial/dreaming-source".into(),
                    json!(witness),
                )?;
            }
            // Bind the executable that produced this receipt. Historical trials without this
            // evidence remain readable but cannot confirm a frozen harness revision.
            if let Some(image) = tx.running_image() {
                put(tx, &project, &receipt.id, "trial/producer-v1".into(), json!(image))?;
            }
            // Keep volatile timing out of the frozen measurement and receipt identity.
            let resumed = devworks_core::services::evals::comparison::rsi::trial_resumed(
                tx.evals(), &project, &receipt.id,
            )?;
            let elapsed_ms = (!resumed).then_some(elapsed.as_millis());
            put(tx,&project,&receipt.id,"trial/economics-v1".into(),
                json!({"elapsedMs":elapsed_ms,"managedTools":managed_tools,"contextDelivery":context_delivery}))?;
            put(
                tx,
                &project,
                &receipt.id,
                "trial/receipt".into(),
                json!(receipt),
            )?;
            Ok(receipt)
        })
        .await
    }
    /// Run all configured repetitions and return the immutable receipts and their aggregate.
    pub async fn run(
        &self,
        ctx: &InvocationContext,
        arm: &Id,
        cancel: Cancellation,
    ) -> Result<NativeTrialReport, StorageError> {
        let (m, case) = self.inputs(ctx, arm).await?;
        let mut runs = Vec::new();
        let mut receipts = Vec::new();
        for n in 1..=m.repetitions {
            let receipt = self
                .execute_repetition(ctx, ctx, &m, &case, n, cancel.clone())
                .await?;
            runs.push(TrialRun {
                repetition: n,
                steps: vec![],
                score: receipt.score,
                passed: receipt.passed,
                unavailable: receipt.unavailable.clone(),
                outcome: outcome_from_receipt(&receipt),
                git_version: receipt.configuration.git_version.clone(),
                base_commit: None,
            });
            receipts.push(receipt);
        }
        let summary = summarize(&case, runs);
        Ok(NativeTrialReport {
            source: summary.source,
            captured_at_ms: summary.captured_at_ms,
            snapshot_id: summary.snapshot_id,
            receipts,
            scored: summary.scored,
            unavailable: summary.unavailable,
            contaminated: summary.contaminated,
            outcomes: summary.outcomes,
            pass_share: summary.pass_share,
            every_run_passed: summary.every_run_passed,
            detection_limit: summary.detection_limit,
        })
    }
}

fn outcome_from_receipt(receipt: &TrialReceipt) -> TrialOutcome {
    if let Some(outcome) = &receipt.outcome {
        return outcome.clone();
    }
    let turns = receipt.steps.len().min(u8::MAX as usize) as u8;
    match receipt.unavailable.as_deref() {
        Some("contaminated") => TrialOutcome::Contaminated {
            contaminated_resources: vec![ContaminatedResourceEvidence {
                category: ContaminationCategory::PrivateResource,
                resource_kind: "artifact".into(),
                resource_locator: "legacy-recorded-contamination".into(),
            }],
            turn: turns.max(1),
        },
        Some("cancelled") => TrialOutcome::Cancelled {
            cancellation_stage: CancellationStage::DuringInference,
            turns_completed: turns,
        },
        Some("budget_exhausted") => TrialOutcome::BudgetExhausted {
            budget_turns_used: receipt.configuration.max_turns,
            budget_limit: receipt.configuration.max_turns,
        },
        Some(detail) => TrialOutcome::InfrastructureFailure {
            infra_error_class: InfraErrorClass::InferenceTransport,
            detail: detail.to_owned(),
        },
        None => TrialOutcome::Completed {
            turns_used: turns.max(1),
            budget_limit: receipt.configuration.max_turns.max(1),
        },
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeTrialReport {
    pub source: String,
    pub captured_at_ms: i64,
    pub snapshot_id: String,
    pub receipts: Vec<TrialReceipt>,
    pub scored: usize,
    pub unavailable: usize,
    pub contaminated: usize,
    pub outcomes: TrialOutcomeCounts,
    pub pass_share: Option<f64>,
    pub every_run_passed: Option<bool>,
    pub detection_limit: String,
}

/// Minted only after apply_optimization verified this exact persisted draft against
/// its active source. The digest binds owner, project, arm, revision, fixture and receipt.
#[derive(Clone)]
pub(crate) struct FrozenTrialCache(Digest);

impl FrozenTrialCache {
    fn for_manifest(manifest: &Manifest, receipt: &Id) -> Option<Self> {
        let draft = manifest.optimization.as_ref()?;
        (manifest.build.is_none()
            && draft.policy.context.version == 1
            && draft.policy.context.stable_cache_prefixes)
            .then(|| Self(digest(&("trial-cache-scope-v1", manifest, receipt))))
    }

    pub(crate) fn revision(&self) -> &Digest {
        &self.0
    }
}

/// A native trial run ID minted only after its persisted manifest and start are checked.
pub(crate) struct OrdinarySuiteTrial {
    receipt: Id,
    arm: Id,
    snapshot: Digest,
    repetition: u16,
}

impl OrdinarySuiteTrial {
    pub(crate) fn binding(&self, turn: u8) -> Value {
        json!({"receipt":self.receipt,"arm":self.arm,"snapshot":self.snapshot,
            "repetition":self.repetition,"turn":turn})
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrdinarySuiteTurn {
    receipt: Id,
    arm: Id,
    snapshot: Digest,
    repetition: u16,
    turn: u8,
}

impl OrdinarySuiteTurn {
    fn matches_request(
        &self,
        manifest: &Manifest,
        owner: &ActorId,
        campaign: &Id,
        receipt: &Id,
        request: &Id,
    ) -> bool {
        manifest.owner == *owner
            && manifest.arm.id == self.arm
            && manifest.snapshot == self.snapshot
            && (1..=manifest.repetitions).contains(&self.repetition)
            && (1..=MAX_TURNS).contains(&self.turn)
            && self.receipt == *receipt
            && trial_request_id(
                campaign,
                self.snapshot.as_str(),
                self.repetition,
                self.turn,
                None,
            )
            .is_ok_and(|derived| derived == *request)
    }
}

pub(crate) fn verify_ordinary_suite_trial(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    request: &devworks_core::protocol::provider::InferenceRequest,
    binding: &Value,
) -> Result<bool, StorageError> {
    use devworks_core::{protocol::provider::ModelSelection, services::evals::runs};
    let (Some(project), ModelSelection::Model { model_id }, Ok(binding)) = (
        ctx.project_id(),
        &request.options.selection,
        serde_json::from_value::<OrdinarySuiteTurn>(binding.clone()),
    ) else {
        return Ok(false);
    };
    let campaign = campaign(ctx, &binding.arm);
    let Some(manifest) = saved_manifest(read.evals(), project, &campaign)? else {
        return Ok(false);
    };
    let Some(run) = runs::read_run(read.evals(), project, ctx.invocation_id())? else {
        return Ok(false);
    };
    Ok(run.id == *ctx.invocation_id()
        && run.runner == *ctx.principal()
        && run.plan.request.project_id == *project
        && manifest.project == *project
        && manifest.arm.subject == run.plan.request.suite_id
        && manifest.arm.revision == run.plan.request.suite_revision
        && manifest.arm.model == *model_id
        && manifest.arm.subject_field == SubjectField::Model
        && manifest.arm.instructions.is_empty()
        && manifest.arm.max_tokens == run.plan.request.max_tokens
        && manifest.arm.temperature.is_none()
        && manifest.repetitions == run.plan.request.repetitions
        && binding.matches_request(
            &manifest,
            ctx.principal(),
            &campaign,
            &receipt_id(ctx, &binding.arm, binding.repetition),
            &request.request_id,
        )
        && read
            .evals()
            .eval_evidence(project, &binding.receipt, "trial/start-v1")?
            == Some(json!({"registration":null})))
}

struct Agent<'a> {
    suite_trial: Option<OrdinarySuiteTrial>,
    cache_revision: Option<FrozenTrialCache>,
    policy: devworks_core::services::evals::policy::Policy,
    owner: &'a NativeTrials,
    grant: SamplingGrant,
    arm: &'a TrialArm,
    skill_catalog: Option<String>,
    route: Option<devworks_core::services::router::AuxiliaryRoute>,
    reviewed_material: Option<Value>,
}
impl TrialInference for Agent<'_> {
    fn cache_revision(&self) -> Option<&Digest> {
        self.cache_revision.as_ref().map(FrozenTrialCache::revision)
    }
    fn context_policy(&self) -> devworks_core::providers::context_policy::ContextPolicy {
        self.policy.context
    }
    fn guarded(&self) -> bool {
        self.policy.guarded
    }
    async fn generate(
        &self,
        turn: TrialTurn,
        cancel: Cancellation,
    ) -> Result<TrialResponse, &'static str> {
        let a = self.owner;
        let sampler = McpSampling::for_evaluation(
            a.store.clone(),
            a.artifacts.clone(),
            a.providers.clone(),
            a.router.clone(),
            turn.request_id.clone(),
            self.arm.model.clone(),
        )
        .with_training_capture(a.training_capture.clone())
        .with_evaluation_route(self.route.clone())
        .with_evaluation_custody(a.suite_custody.clone())
        .with_ordinary_suite_trial(self.suite_trial.as_ref().map(|trial| (trial, turn.turn)))
        .with_frozen_trial_cache(self.cache_revision.clone());
        let call = SamplingCall {
            ordinal: turn.turn,
            messages: vec![SamplingMessage {
                assistant: false,
                text: match &self.reviewed_material {
                    Some(material) => {
                        json!({"trial":turn.prompt,"reviewMaterial":material}).to_string()
                    }
                    None => turn.prompt,
                },
            }],
            system_prompt: Some(match &self.skill_catalog {
                Some(catalog) if self.arm.instructions.is_empty() => catalog.clone(),
                Some(catalog) => format!(
                    "{}

{catalog}",
                    self.arm.instructions
                ),
                None => self.arm.instructions.clone(),
            }),
            max_tokens: self.arm.max_tokens,
            temperature: self.arm.temperature,
            stop_sequences: vec![],
        };
        let sampled = sampler
            .sample_with_attempt(&self.grant, &call, Some(cancel.clone()))
            .await;
        let (text, terminal, attempt, binding) = match sampled {
            Ok((out, attempt, binding)) => (
                out.text,
                out.truncated
                    .then_some("trial response reached the output limit"),
                attempt,
                binding,
            ),
            Err(failure) => {
                let reason = match failure {
                    SamplingRefusal::Unauthorized(reason)
                    | SamplingRefusal::Failed(reason)
                    | SamplingRefusal::InvalidRequest(reason) => reason,
                };
                // A terminal provider result may have been journalled before its stream was
                // cancelled or its text artifact exceeded the sampler's own read bound.
                let record = a
                    .providers
                    .recorded_result(&turn.request_id, &turn.request_id)
                    .map_err(|_| reason)?;
                let Some(binding) = record.binding else {
                    return Err(reason);
                };
                if record.outcome.is_none()
                    || binding.model_id != self.arm.model
                    || reason == "a different sampling request was already recorded"
                {
                    return Err(reason);
                }
                let reason = if cancel.is_cancelled() {
                    "cancelled"
                } else {
                    reason
                };
                (String::new(), Some(reason), record.attempt_id, binding)
            }
        };
        let attempt = attempt.ok_or("missing trial inference attempt")?.0;
        let (project, actor) = (
            self.grant.context.project_id().cloned(),
            self.grant.context.principal().clone(),
        );
        let info = store::read(&a.store, move |read| {
            let row = read
                .usage()
                .inference_attempt(&attempt)?
                .ok_or_else(|| invalid("missing trial inference attempt"))?;
            if row.actor_id != actor
                || row.project_id != project
                || row.request_id != turn.request_id
                || row.catalog_model_id != binding.model_id
            {
                return Err(StorageError::ScopeDenied);
            }
            let snap = accounting::snapshot(&row)?;
            let effort = match snap.selection {
                AttemptSelection::NativeGeneration {
                    effective_effort, ..
                } => effective_effort,
                _ => None,
            };
            Ok(TrialInferenceEvidence {
                request: turn.request_id,
                attempt,
                model: row.catalog_model_id,
                upstream: snap
                    .quoted_provider_model_id
                    .ok_or_else(|| invalid("missing admitted model"))?,
                reported_model: row.provider_model_id,
                connection: row.connection_id,
                account_revision: binding.account_revision,
                endpoint_profile: row.endpoint_profile,
                effective_effort: effort,
            })
        })
        .await
        .map_err(|_| "trial inference accounting unavailable")?;

        Ok(TrialResponse {
            terminal,
            text,
            inference: Some(info),
        })
    }
}

fn read_skill_document(step: &TrialStep, instruction_id: &Id) -> bool {
    if let Some(results) = step.observation["guardedResults"].as_array() {
        let skill = json!(Resource::Skill(instruction_id.as_str().into()));
        return results.iter().any(|r| {
            r["observation"]["result"]["kind"] == "artifacts.read"
                && r["resolved"]
                    .as_array()
                    .is_some_and(|resolved| resolved.contains(&skill))
        });
    }
    step.observation["result"]["kind"] == "artifacts.read"
        && step.resolved.iter().any(
            |resource| matches!(resource, Resource::Skill(id) if id == instruction_id.as_str()),
        )
}

fn build_environment(
    base: &Digest,
    host: &build::BuildTrials,
    evidence: &BuildEvidence,
    enforced: Option<&Digest>,
) -> Digest {
    digest(&(
        digest(&(base, &host.profile, &evidence.authorization, worker::ARG)),
        enforced,
    ))
}
fn trial_environment(git_version: &Option<String>) -> Digest {
    digest(&(
        std::env::consts::OS,
        std::env::consts::ARCH,
        git_version,
        include_str!("repository.rs"),
    ))
}

fn receipt(
    m: &Manifest,
    case: &FrozenTrial,
    run: &TrialRun,
    id: Id,
) -> Result<TrialReceipt, StorageError> {
    let arm = &m.arm;
    let mut bindings = BTreeSet::new();
    let mut effective_models = BTreeMap::new();
    for s in &run.steps {
        let Some(b) = &s.inference else {
            if run.unavailable.is_some() && s.action.is_null() {
                continue;
            }
            return Err(invalid("unaccounted native trial step"));
        };
        effective_models.insert(b.model.as_str(), b.model.clone());
        bindings.insert(
            json!((
                b.model.clone(),
                &b.upstream,
                &b.reported_model,
                &b.connection,
                &b.account_revision,
                &b.endpoint_profile,
                &b.effective_effort
            ))
            .to_string(),
        );
    }
    let field_model = arm.subject_field == SubjectField::Model;
    let subject_content = if let Some(build) = &m.build {
        build.artifact.sha256.clone()
    } else if let Some(bound) = &m.tier {
        bound.content.clone()
    } else if let Some(bound) = &m.instruction {
        bound.content.clone()
    } else if field_model {
        digest(&(&arm.model, &bindings))
    } else {
        sha256_hex(arm.instructions.as_bytes())
            .try_into()
            .expect("SHA-256")
    };
    let settings = TrialSettings {
        models: if field_model {
            digest(&"subject-model")
        } else {
            digest(&(&arm.model, &bindings))
        },
        tools: tools::tool_digest(),
        budgets: digest(&(MAX_TURNS, arm.max_tokens)),
        environment: trial_environment(&run.git_version),
        other: digest(&(
            arm.temperature,
            if field_model
                || arm.subject_field == SubjectField::ProposalMaterial
                || m.build.is_some()
                || m.instruction
                    .as_ref()
                    .is_some_and(|binding| binding.skill.is_some())
            {
                Some(&arm.instructions)
            } else {
                None
            },
            m.instruction
                .as_ref()
                .and_then(|binding| binding.skill_controls.as_ref()),
            include_str!("mod.rs"),
        )),
    };
    use devworks_core::services::instructions::adoption::TrialSkillSubject;
    let skill_evidence = m
        .instruction
        .as_ref()
        .and_then(|binding| binding.skill.as_ref())
        .map(|subject| match subject {
            TrialSkillSubject::Absent => TrialSkillEvidence::Absent,
            TrialSkillSubject::Present(instruction_id)
                if run
                    .steps
                    .iter()
                    .any(|step| read_skill_document(step, instruction_id)) =>
            {
                TrialSkillEvidence::Read {
                    instruction_id: instruction_id.clone(),
                }
            }
            TrialSkillSubject::Present(instruction_id) => TrialSkillEvidence::Unread {
                instruction_id: instruction_id.clone(),
            },
        });
    let unread = matches!(skill_evidence, Some(TrialSkillEvidence::Unread { .. }));
    let outcome = if unread && run.unavailable.is_none() {
        TrialOutcome::InfrastructureFailure {
            infra_error_class: InfraErrorClass::ToolExecution,
            detail: "the subject skill content was never read".into(),
        }
    } else {
        run.outcome.clone()
    };
    let c = case.private_snapshot();
    Ok(TrialReceipt {
        id,
        project: m.project.clone(),
        owner: m.owner.clone(),
        repetition: run.repetition,
        subject: arm.subject.clone(),
        subject_field: arm.subject_field,
        verified_subject: m
            .instruction
            .as_ref()
            .map(|binding| binding.subject.clone())
            .or_else(|| {
                m.tier
                    .as_ref()
                    .map(|b| devworks_core::protocol::records::EvalSubjectRef {
                        kind: devworks_core::protocol::records::EvalSubjectKind::Routing,
                        name: devworks_core::protocol::support::BoundedText(b.key.clone()),
                    })
            }),
        proposal_preparation: m
            .instruction
            .as_ref()
            .and_then(|binding| binding.preparation.clone())
            .or_else(|| m.tier.as_ref().map(|b| b.preparation.clone())),
        build: m.build.clone(),
        managed: None,
        skill_evidence,
        subject_revision: SubjectRevision {
            revision: arm.revision.clone(),
            content: subject_content,
        },
        snapshot: m.snapshot.clone(),
        fixture: case.fixture_digest(),
        settings,
        configuration: TrialConfiguration {
            requested_model: arm.model.clone(),
            effective_models: effective_models.into_values().collect(),
            instructions_digest: sha256_hex(arm.instructions.as_bytes())
                .try_into()
                .expect("SHA-256"),
            max_output_tokens: arm.max_tokens,
            max_turns: MAX_TURNS,
            temperature: arm.temperature,
            read_only: c.read_only,
            git_version: run.git_version.clone(),
            operating_system: std::env::consts::OS.into(),
            architecture: std::env::consts::ARCH.into(),
        },
        isolation_verified: run.git_version.is_some()
            && run.unavailable.as_deref() != Some("contaminated"),
        check_id: arm.check_id.clone(),
        measurement: case.measurement_digest(&arm.check_id),
        measurement_binding: arm.measurement_binding.clone(),
        case_identity: Some(case.case_identity()),
        score: run.score.filter(|_| !unread),
        passed: run.passed.filter(|_| !unread),
        unavailable: run
            .unavailable
            .clone()
            .or_else(|| unread.then(|| "the subject skill content was never read".into())),
        outcome: Some(outcome),
        detection_limit: LIMITATION.into(),
        steps: run.steps.iter().map(|s| s.request_id.clone()).collect(),
    })
}

impl crate::Runtime {
    /// Open the same trial executor with the owning native Runtime available to managed roles.
    pub fn managed_trial_executor(
        self: &Arc<Self>,
        git: PathBuf,
        storage: Arc<dyn GitTransportFiles>,
    ) -> Option<NativeTrials> {
        self.managed_assignments()?;
        let mut trials = self.trial_executor(git, storage)?;
        trials.parent_runtime = Some(Arc::downgrade(self));
        Some(trials)
    }

    pub fn trial_executor(
        &self,
        git: PathBuf,
        storage: Arc<dyn GitTransportFiles>,
    ) -> Option<NativeTrials> {
        let mut trials = NativeTrials::new(
            self.store().clone(),
            self.artifacts().clone(),
            self.providers()?.clone(),
            self.turn_engine().inference_router.clone()?,
            git,
            storage,
            self.accounting().process_host()?,
        );
        trials.instructions = self.instructions().cloned();
        trials.managed_assignments = self.managed_assignments().cloned();
        Some(trials)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_private_skill_access_cannot_prove_delivery() {
        let skill = Id::new("protected-skill").unwrap();
        let mut step = TrialStep {
            context_delivery: None,
            turn: 1,
            request_id: Id::new("request").unwrap(),
            action: json!({"operation":"artifacts.read"}),
            observation: json!({"kind":"Rejected"}),
            resolved: vec![Resource::Skill(skill.as_str().into())],
            inference: None,
        };
        assert!(!read_skill_document(&step, &skill));
        step.observation = json!({"kind":"Result","result":{"kind":"artifacts.read","value":{"kind":"Text","content":"text"}}});
        assert!(read_skill_document(&step, &skill));
    }

    fn test_case() -> FrozenTrial {
        FrozenTrial::freeze(TrialCase {
            source: "native receipt roundtrip".into(),
            captured_at_ms: 100,
            task: "Fix greeting".into(),
            files: BTreeMap::from([("src/greeting.txt".into(), "hello".into())]),
            source_files: Default::default(),
            new_paths: Default::default(),
            read_only: false,
            checks_pass: true,
            review_approved: true,
            grade: Grade {
                expected_answer: "done".into(),
                accepted_answers: vec![],
                expected_files: BTreeMap::new(),
                require_delivery: false,
                private_resources: BTreeSet::new(),
            },
        })
        .expect("valid trial case")
    }

    fn test_manifest(case: &FrozenTrial) -> Manifest {
        Manifest {
            owner: ActorId(Id::new("human-1").unwrap()),
            project: ProjectId(Id::new("proj-1").unwrap()),
            arm: TrialArm {
                id: Id::new("arm-1").unwrap(),
                subject: Id::new("subj-1").unwrap(),
                revision: Revision::new(1).unwrap(),
                subject_field: SubjectField::Instructions,
                instructions: "solve the task".into(),
                model: Id::new("model-1").unwrap(),
                max_tokens: 1024,
                temperature: Some(0.0),
                check_id: Id::new("check-1").unwrap(),
                measurement_binding: None,
            },
            snapshot: Digest::try_from(case.identity().to_owned()).unwrap(),
            repetitions: 5,
            chunks: 1,
            instruction: None,
            optimization: None,
            build: None,
            build_preparation: None,
            tier: None,
            managed: None,
            managed_trial: None,
        }
    }

    #[test]
    fn ordinary_suite_turn_refuses_forged_request_receipt_and_owner() {
        let manifest = test_manifest(&test_case());
        let campaign = Id::new("native-suite-campaign").unwrap();
        let receipt = Id::new("native-suite-receipt").unwrap();
        let other = Id::new("different-id").unwrap();
        let witness = OrdinarySuiteTurn {
            receipt: receipt.clone(),
            arm: manifest.arm.id.clone(),
            snapshot: manifest.snapshot.clone(),
            repetition: 1,
            turn: 2,
        };
        let request = trial_request_id(&campaign, witness.snapshot.as_str(), 1, 2, None).unwrap();
        assert!(witness.matches_request(&manifest, &manifest.owner, &campaign, &receipt, &request));
        assert!(!witness.matches_request(&manifest, &manifest.owner, &campaign, &receipt, &other));
        assert!(!witness.matches_request(&manifest, &manifest.owner, &campaign, &other, &request));
        assert!(!witness.matches_request(
            &manifest,
            &ActorId(other),
            &campaign,
            &receipt,
            &request
        ));
    }

    #[test]
    fn receipt_round_trip_preserves_distinct_outcomes_into_native_trial_report() {
        let case = test_case();
        let manifest = test_manifest(&case);

        let inputs = [
            (
                1u16,
                Some(1.0),
                Some(true),
                None,
                TrialOutcome::Completed {
                    turns_used: 3,
                    budget_limit: MAX_TURNS,
                },
            ),
            (
                2u16,
                Some(0.0),
                Some(false),
                None,
                TrialOutcome::BudgetExhausted {
                    budget_turns_used: MAX_TURNS,
                    budget_limit: MAX_TURNS,
                },
            ),
            (
                3u16,
                None,
                None,
                Some("cancelled".to_owned()),
                TrialOutcome::Cancelled {
                    cancellation_stage: CancellationStage::DuringSetup,
                    turns_completed: 0,
                },
            ),
            (
                4u16,
                None,
                None,
                Some("provider connection reset".to_owned()),
                TrialOutcome::InfrastructureFailure {
                    infra_error_class: InfraErrorClass::InferenceTransport,
                    detail: "provider connection reset".into(),
                },
            ),
            (
                5u16,
                None,
                None,
                Some("contaminated".to_owned()),
                TrialOutcome::Contaminated {
                    contaminated_resources: vec![ContaminatedResourceEvidence {
                        category: ContaminationCategory::ProductionCredentials,
                        resource_kind: "file".into(),
                        resource_locator: "private/prod-credentials.json".into(),
                    }],
                    turn: 1,
                },
            ),
        ];

        let mut summary_runs = Vec::new();
        let mut receipts = Vec::new();
        for (rep, score, passed, unavailable, expected_outcome) in inputs {
            let run = TrialRun {
                repetition: rep,
                steps: vec![],
                score,
                passed,
                unavailable,
                outcome: expected_outcome.clone(),
                git_version: Some("git version 2.40.0".into()),
                base_commit: Some("0000000000000000000000000000000000000000".into()),
            };
            let built = receipt(
                &manifest,
                &case,
                &run,
                Id::new(format!("run-{rep}")).unwrap(),
            )
            .unwrap();
            // Round-trip through JSON to verify persistence fidelity.
            let serialized = serde_json::to_value(&built).expect("serialize receipt");
            let reloaded: TrialReceipt =
                serde_json::from_value(serialized).expect("deserialize receipt");
            assert_eq!(reloaded.outcome.as_ref(), Some(&expected_outcome));

            let recovered_outcome = outcome_from_receipt(&reloaded);
            assert_eq!(recovered_outcome, expected_outcome);

            summary_runs.push(TrialRun {
                repetition: rep,
                steps: vec![],
                score: reloaded.score,
                passed: reloaded.passed,
                unavailable: reloaded.unavailable.clone(),
                outcome: recovered_outcome,
                git_version: reloaded.configuration.git_version.clone(),
                base_commit: None,
            });
            receipts.push(reloaded);
        }

        let summary = summarize(&case, summary_runs);
        let report = NativeTrialReport {
            source: summary.source,
            captured_at_ms: summary.captured_at_ms,
            snapshot_id: summary.snapshot_id,
            receipts,
            scored: summary.scored,
            unavailable: summary.unavailable,
            contaminated: summary.contaminated,
            outcomes: summary.outcomes,
            pass_share: summary.pass_share,
            every_run_passed: summary.every_run_passed,
            detection_limit: summary.detection_limit,
        };
        assert_eq!(
            report.outcomes,
            TrialOutcomeCounts {
                completed: 1,
                budget_exhausted: 1,
                cancelled: 1,
                infrastructure_failure: 1,
                contaminated: 1,
            }
        );
        assert_eq!(report.scored, 2);
        assert_eq!(report.unavailable, 3);
        assert_eq!(report.contaminated, 1);

        // Legacy receipt without `outcome` field still deserializes and produces a valid
        // Contaminated outcome with non-empty host-resolved evidence.
        let mut legacy_json = serde_json::to_value(&report.receipts[4]).unwrap();
        legacy_json.as_object_mut().unwrap().remove("outcome");
        let legacy: TrialReceipt =
            serde_json::from_value(legacy_json).expect("legacy receipt deserializes");
        assert!(legacy.outcome.is_none());
        let fallback = outcome_from_receipt(&legacy);
        match fallback {
            TrialOutcome::Contaminated {
                contaminated_resources,
                turn,
            } => {
                assert!(!contaminated_resources.is_empty());
                assert!(turn >= 1);
            }
            other => panic!("expected Contaminated fallback, got {other:?}"),
        }
    }
}
