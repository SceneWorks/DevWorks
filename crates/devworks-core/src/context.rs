//! Host-created invocation identity and receipt identity.
//!
//! [`InvocationContext`] is the only source of actor, scope, lineage and authority references
//! for an admitted request. It deliberately implements neither `Deserialize` nor `Default`, so no
//! tool argument, model message, package frame or JSON body can produce one; adapters (UI, tool,
//! schedule, package host, MCP) construct it from records the host has already resolved.
//!
//! ```compile_fail
//! // A context can never be decoded from untrusted JSON.
//! let _: devworks_core::context::InvocationContext = serde_json::from_str("{}").unwrap();
//! ```
use crate::fingerprint::Fingerprint;
use crate::protocol::{
    ActorId, AssignmentId, Counter, Id, ProjectId, RequestKey, Revision, RootId, StoreId,
};
use crate::services::desktop::ControlEpoch;

/// Who is acting. An agent stays attributed to itself even when a human authorization source
/// is linked; it never becomes the human actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PrincipalKind {
    Human,
    Agent,
    Package,
    /// An authorized incoming MCP client identity (MCP server surface).
    McpClient,
    Schedule,
    Host,
}

impl PrincipalKind {
    /// Every variant, for exhaustive tests.
    pub const ALL: [PrincipalKind; 6] = [
        PrincipalKind::Human,
        PrincipalKind::Agent,
        PrincipalKind::Package,
        PrincipalKind::McpClient,
        PrincipalKind::Schedule,
        PrincipalKind::Host,
    ];

    /// The persisted name. These strings are stored data and must not change; they equal the
    /// variant names that earlier versions wrote with `{:?}`.
    pub const fn as_str(self) -> &'static str {
        match self {
            PrincipalKind::Human => "Human",
            PrincipalKind::Agent => "Agent",
            PrincipalKind::Package => "Package",
            PrincipalKind::McpClient => "McpClient",
            PrincipalKind::Schedule => "Schedule",
            PrincipalKind::Host => "Host",
        }
    }

    /// The only parser of a persisted kind. An unrecognised string is `None`; callers refuse it.
    pub fn parse(value: &str) -> Option<PrincipalKind> {
        match value {
            "Human" => Some(PrincipalKind::Human),
            "Agent" => Some(PrincipalKind::Agent),
            "Package" => Some(PrincipalKind::Package),
            "McpClient" => Some(PrincipalKind::McpClient),
            "Schedule" => Some(PrincipalKind::Schedule),
            "Host" => Some(PrincipalKind::Host),
            _ => None,
        }
    }
}

/// A worktree identity resolved by trusted ingress from the durable ownership ledger.
/// Tool arguments cannot construct this value or replace its ownership revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundWorktree {
    id: Id,
    repository_id: Id,
    work_id: Id,
    ownership_revision: i64,
}
impl BoundWorktree {
    pub(crate) fn resolved(
        id: Id,
        repository_id: Id,
        work_id: Id,
        ownership_revision: i64,
    ) -> Self {
        Self {
            id,
            repository_id,
            work_id,
            ownership_revision,
        }
    }

    pub fn id(&self) -> &Id {
        &self.id
    }
    pub fn repository_id(&self) -> &Id {
        &self.repository_id
    }
    pub fn work_id(&self) -> &Id {
        &self.work_id
    }
    pub fn ownership_revision(&self) -> i64 {
        self.ownership_revision
    }
}

/// Read-only exact human-reviewed owner evidence. Only core restoration mints this value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewedOperation {
    pub(crate) approval_id: Id,
    pub(crate) approver: ActorId,
    pub(crate) operation: String,
    pub(crate) schema_revision: u32,
    pub(crate) request_digest: String,
    pub(crate) owner_binding: serde_json::Value,
}
impl ReviewedOperation {
    pub fn approval_id(&self) -> &Id {
        &self.approval_id
    }
    pub fn approver(&self) -> &ActorId {
        &self.approver
    }
    pub fn operation(&self) -> &str {
        &self.operation
    }
    pub fn schema_revision(&self) -> u32 {
        self.schema_revision
    }
    pub fn request_digest(&self) -> &str {
        &self.request_digest
    }
    pub fn owner_binding(&self) -> &serde_json::Value {
        &self.owner_binding
    }
}

/// Host-bound invocation context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvocationContext {
    principal: ActorId,
    principal_kind: PrincipalKind,
    invocation_id: Id,
    session_id: Option<Id>,
    /// Actual durable job occurrence, bound only by the owning core job runner.
    job_run_id: Option<Id>,
    ingress_namespace: Id,
    store_id: StoreId,
    restore_epoch: Counter,
    policy_revision: Revision,
    project_id: Option<ProjectId>,
    root_id: Option<RootId>,
    assignment_id: Option<AssignmentId>,
    /// The host-owned activation of this agent turn, not caller-supplied tool data.
    activation: Option<(Id, i64)>,
    capability_registration: Option<Id>,
    authority_sources: Vec<Id>,
    worktree: Option<BoundWorktree>,
    /// Bound only by the trusted host's dedicated human interaction path, never wire data.
    human_decision: Option<String>,
    human_project_purge: Option<String>,
    human_hosted_delegation: Option<(ProjectId, i64, String)>,
    workspace_maintenance: Option<String>,
    human_release: Option<String>,
    home_reply_options: Option<(RequestKey, Fingerprint, ControlEpoch)>,
    keep_working_project: Option<(ProjectId, i64)>,
    workspace_reply: Option<WorkspaceReply>,
    reviewed_operation: Option<ReviewedOperation>,
    eval_write_fence: Option<std::sync::Arc<crate::services::evals::monitor::EvalWriteFence>>,
    mcp_client_proof: Option<crate::kernel::mcp_inbound::access::ClientProof>,
}

/// A reply claimed from the ordered workspace queue. The invocation ID is its durable operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceReply {
    pub user_sequence: i64,
    pub preference: Option<serde_json::Value>,
    pub output_schema: Option<crate::protocol::provider::SchemaRef>,
    pub thinking_off_model: Option<crate::protocol::Id>,
}
/// The host's trusted ingress for one store: the only public way to create an
/// [`InvocationContext`]. It is created from the store itself, so only code the composition
/// root gave the store (ingress adapters: UI, tool host, schedule runner, package host, MCP
/// server) can mint contexts; a use case receives a context, a command and a transaction, none
/// of which yields one.
///
/// ```compile_fail
/// // A context cannot be built without the trusted ingress.
/// use devworks_core::context::*;
/// let _ = InvocationContext::new(todo!(), PrincipalKind::Human, todo!(), todo!(), todo!(), todo!(), todo!());
/// ```
#[derive(Clone, Debug)]
pub struct HostIngress {
    store_id: StoreId,
}
impl HostIngress {
    pub fn new(store: &dyn crate::ports::storage::ApplicationStore) -> Self {
        Self {
            store_id: store.info().store_id,
        }
    }
    /// Binds the exact decision from a trusted native human interaction. Generic commands,
    /// tools and model messages cannot add this marker to an invocation or serialize it.
    /// The decision service also verifies the principal's registered human identity.
    pub fn human_decision_context(
        &self,
        context: &InvocationContext,
        decision: &crate::operations::approvals::RecordHumanDecisionInput,
    ) -> Option<InvocationContext> {
        if context.store_id != self.store_id || context.principal_kind != PrincipalKind::Human {
            return None;
        }
        let mut bound = context.clone();
        bound.human_decision = Some(decision_digest(decision)?);
        Some(bound)
    }

    /// Binds the native Send that selected per-reply options to its exact append request.
    pub fn home_reply_options_context(
        &self,
        context: &InvocationContext,
        request_key: &RequestKey,
        fingerprint: &Fingerprint,
        received: ControlEpoch,
    ) -> Option<InvocationContext> {
        if context.store_id != self.store_id
            || context.principal_kind != PrincipalKind::Human
            || context.ingress_namespace.as_str() != "desktop-ui"
            || received.held()
        {
            return None;
        }
        let mut bound = context.clone();
        bound.home_reply_options = Some((request_key.clone(), fingerprint.clone(), received));
        Some(bound)
    }

    /// The desktop's explicit human interaction binds the exact reviewed proposal revision.
    pub fn dreaming_review_context(
        &self,
        context: &InvocationContext,
        input: &crate::operations::dreaming::ReviewInput,
    ) -> Option<InvocationContext> {
        if context.store_id != self.store_id || context.principal_kind != PrincipalKind::Human {
            return None;
        }
        let mut bound = context.clone();
        bound.human_decision = Some(dreaming_review_digest(input)?);
        Some(bound)
    }

    /// Dedicated native confirmation of one exact reviewed project purge. This
    /// private marker is never a wire argument, approval grant or agent capability.
    pub fn project_purge_context(
        &self,
        context: &InvocationContext,
        input: &crate::operations::projects::PurgeInput,
    ) -> Option<InvocationContext> {
        if context.store_id != self.store_id
            || context.principal_kind != PrincipalKind::Human
            || context
                .project_id
                .as_ref()
                .is_some_and(|project| *project != input.project_id)
        {
            return None;
        }
        let mut bound = context.clone();
        bound.human_project_purge = Some(project_purge_digest(context, input)?);
        Some(bound)
    }

    pub fn hosted_delegation_context(
        &self,
        context: &InvocationContext,
        input: &crate::operations::settings::SaveRevisionInput,
    ) -> Option<InvocationContext> {
        use crate::protocol::data::DataScope;
        let DataScope::Project { project_id } = &input.scope else {
            return None;
        };
        if context.store_id != self.store_id
            || context.principal_kind != PrincipalKind::Human
            || context
                .project_id
                .as_ref()
                .is_some_and(|id| id != project_id)
            || input.repository_id.is_some()
            || !input.entries.0.iter().any(|entry| {
                crate::settings::catalog::HOSTED_DELEGATION_KEYS.contains(&entry.key.0.as_str())
                    && entry.value.value.0.as_bool() == Some(true)
            })
        {
            return None;
        }
        let mut bound = context.clone();
        bound.human_hosted_delegation = Some((
            project_id.clone(),
            input.expected_revision.get(),
            settings_digest(input)?,
        ));
        Some(bound)
    }

    /// Binds the exact native workspace maintenance command that the person confirmed.
    pub fn workspace_maintenance_context(
        &self,
        context: &InvocationContext,
        input: &crate::operations::OperationInput,
    ) -> Option<InvocationContext> {
        if context.store_id != self.store_id || !context.workspace_maintenance_actor(input) {
            return None;
        }
        let mut bound = context.clone();
        bound.workspace_maintenance = Some(workspace_maintenance_digest(context, input)?);
        Some(bound)
    }

    /// Binds one exact publication or deployment command received by native human controls.
    pub fn human_release_context(
        &self,
        context: &InvocationContext,
        input: &crate::protocol::data::ReleaseCommandRequest,
    ) -> Option<InvocationContext> {
        if context.store_id != self.store_id || context.principal_kind != PrincipalKind::Human {
            return None;
        }
        let value = serde_json::to_value(input).ok()?;
        let mut bound = context.clone();
        bound.human_release = Some(crate::fingerprint::canonical_digest(&value).ok()?);
        Some(bound)
    }

    /// Binds an explicitly enabled native project scheduler to its own invocation namespace
    /// and to the archive epoch the person enabled. The regular gateway still checks authority.
    pub fn keep_working_context(
        &self,
        context: &InvocationContext,
        project: ProjectId,
        archive_epoch: i64,
        namespace: Id,
    ) -> Option<InvocationContext> {
        if context.store_id != self.store_id
            || context.principal_kind != PrincipalKind::Human
            || context.session_id.is_some()
            || context.root_id.is_some()
            || context.project_id.as_ref().is_some_and(|id| *id != project)
        {
            return None;
        }
        let mut bound = context
            .clone()
            .with_lineage(Some(project.clone()), None, None);
        bound.ingress_namespace = namespace.clone();
        bound.invocation_id = namespace;
        bound.keep_working_project = Some((project, archive_epoch));
        Some(bound)
    }

    /// Binds an invocation the host has authenticated (see [`InvocationContext`]).
    pub fn context(
        &self,
        principal: ActorId,
        principal_kind: PrincipalKind,
        invocation_id: Id,
        ingress_namespace: Id,
        restore_epoch: Counter,
        policy_revision: Revision,
    ) -> InvocationContext {
        InvocationContext::new(
            principal,
            principal_kind,
            invocation_id,
            ingress_namespace,
            self.store_id.clone(),
            restore_epoch,
            policy_revision,
        )
    }
}

impl InvocationContext {
    /// Binds an invocation the host has authenticated. `ingress_namespace` separates retry-key
    /// namespaces (a UI surface, one durable tool-call lineage, a schedule): different sessions
    /// do not share one automatically. Outside core, contexts come from [`HostIngress`].
    pub(crate) fn new(
        principal: ActorId,
        principal_kind: PrincipalKind,
        invocation_id: Id,
        ingress_namespace: Id,
        store_id: StoreId,
        restore_epoch: Counter,
        policy_revision: Revision,
    ) -> Self {
        Self {
            principal,
            principal_kind,
            invocation_id,
            session_id: None,
            job_run_id: None,
            ingress_namespace,
            store_id,
            restore_epoch,
            policy_revision,
            project_id: None,
            root_id: None,
            assignment_id: None,
            activation: None,
            capability_registration: None,
            authority_sources: Vec::new(),
            worktree: None,
            human_decision: None,
            human_project_purge: None,
            human_hosted_delegation: None,
            workspace_maintenance: None,
            human_release: None,
            home_reply_options: None,
            keep_working_project: None,
            workspace_reply: None,
            reviewed_operation: None,
            eval_write_fence: None,
            mcp_client_proof: None,
        }
    }

    /// Adds a state precondition to an already authorized native Human action.
    pub fn with_eval_write_fence(
        &self,
        fence: crate::services::evals::monitor::EvalWriteFence,
    ) -> Self {
        let mut ctx = self.clone();
        ctx.eval_write_fence = Some(std::sync::Arc::new(fence));
        ctx
    }
    pub(crate) fn eval_write_fence(
        &self,
    ) -> Option<&crate::services::evals::monitor::EvalWriteFence> {
        self.eval_write_fence.as_deref()
    }

    pub(crate) fn set_mcp_client_proof(
        &mut self,
        proof: crate::kernel::mcp_inbound::access::ClientProof,
    ) {
        self.mcp_client_proof = Some(proof);
    }

    pub(crate) fn mcp_client_proof(
        &self,
    ) -> Option<&crate::kernel::mcp_inbound::access::ClientProof> {
        self.mcp_client_proof.as_ref()
    }

    /// Whether trusted human ingress bound this exact, complete decision. This is not a grant
    /// and is never carried in an approval proposal, a tool argument or a response.
    pub fn human_decision_matches(
        &self,
        decision: &crate::operations::approvals::RecordHumanDecisionInput,
    ) -> bool {
        self.principal_kind == PrincipalKind::Human
            && self.human_decision.is_some()
            && self.human_decision == decision_digest(decision)
    }

    pub(crate) fn home_reply_options_epoch(
        &self,
        request_key: &RequestKey,
        fingerprint: &Fingerprint,
    ) -> Option<ControlEpoch> {
        let (key, bound, received) = self.home_reply_options.as_ref()?;
        (key == request_key && bound == fingerprint).then_some(*received)
    }

    pub fn human_dreaming_review_matches(
        &self,
        input: &crate::operations::dreaming::ReviewInput,
    ) -> bool {
        self.principal_kind == PrincipalKind::Human
            && self.human_decision.is_some()
            && self.human_decision == dreaming_review_digest(input)
    }

    pub fn project_purge_matches(&self, input: &crate::operations::projects::PurgeInput) -> bool {
        self.principal_kind == PrincipalKind::Human
            && self.human_project_purge.is_some()
            && self.human_project_purge == project_purge_digest(self, input)
    }

    pub(crate) fn hosted_delegation_scope_matches(
        &self,
        project: &ProjectId,
        revision: i64,
    ) -> bool {
        self.principal_kind == PrincipalKind::Human
            && self
                .human_hosted_delegation
                .as_ref()
                .is_some_and(|(id, rev, _)| id == project && *rev == revision)
    }

    pub(crate) fn hosted_delegation_save_matches(
        &self,
        input: &crate::operations::settings::SaveRevisionInput,
    ) -> bool {
        self.human_hosted_delegation
            .as_ref()
            .is_some_and(|(_, _, digest)| settings_digest(input).as_ref() == Some(digest))
    }

    pub(crate) fn workspace_maintenance_matches(
        &self,
        input: &crate::operations::OperationInput,
    ) -> bool {
        self.workspace_maintenance_actor(input)
            && self.workspace_maintenance.is_some()
            && self.workspace_maintenance == workspace_maintenance_digest(self, input)
    }

    fn workspace_maintenance_actor(&self, input: &crate::operations::OperationInput) -> bool {
        use crate::operations::{OperationInput, workspace::Input};
        let human = self.principal_kind == PrincipalKind::Human;
        (match input {
            OperationInput::Workspace(
                Input::Backup(_) | Input::Restore(_) | Input::ApproveInstall(_),
            ) => human,
            OperationInput::Workspace(Input::Migrate(_)) => {
                human || self.principal_kind == PrincipalKind::Host
            }
            _ => false,
        }) && self.project_id.is_none()
            && self.root_id.is_none()
            && self.session_id.is_none()
            && self.assignment_id.is_none()
            && self.job_run_id.is_none()
            && self.capability_registration.is_none()
    }

    pub(crate) fn human_release_matches(
        &self,
        input: &crate::protocol::data::ReleaseCommandRequest,
    ) -> bool {
        self.principal_kind == PrincipalKind::Human
            && self.human_release.as_ref().is_some_and(|witness| {
                serde_json::to_value(input)
                    .ok()
                    .and_then(|value| crate::fingerprint::canonical_digest(&value).ok())
                    .as_ref()
                    == Some(witness)
            })
    }

    pub fn reviewed_operation(&self) -> Option<&ReviewedOperation> {
        self.reviewed_operation.as_ref()
    }
    pub(crate) fn with_reviewed_operation(mut self, reviewed: ReviewedOperation) -> Self {
        self.reviewed_operation = Some(reviewed);
        self
    }

    pub(crate) fn with_job_run(mut self, run_id: Id) -> Self {
        self.job_run_id = Some(run_id);
        self
    }
    pub(crate) fn without_job_run(mut self) -> Self {
        self.job_run_id = None;
        self
    }
    /// Original scheduled occurrence; this is provenance, never permission or a dispatch grant.
    pub fn job_run_id(&self) -> Option<&Id> {
        self.job_run_id.as_ref()
    }

    pub fn with_session(mut self, session_id: Id) -> Self {
        self.session_id = Some(session_id);
        self
    }
    pub fn with_workspace_reply(mut self, scope: WorkspaceReply) -> Self {
        self.workspace_reply = Some(scope);
        self
    }
    pub fn workspace_reply(&self) -> Option<&WorkspaceReply> {
        self.workspace_reply.as_ref()
    }
    /// Host-resolved project/work/assignment lineage of the invoking agent or surface.
    pub fn with_lineage(
        mut self,
        project_id: Option<ProjectId>,
        root_id: Option<RootId>,
        assignment_id: Option<AssignmentId>,
    ) -> Self {
        self.worktree = None;
        self.reviewed_operation = None;
        self.project_id = project_id;
        self.root_id = root_id;
        self.assignment_id = assignment_id;
        self.activation = None;
        self
    }
    pub(crate) fn historical_workspace_scope(&self, epoch: &Counter) -> Option<ScopeKey> {
        if self.principal_kind != PrincipalKind::Human
            || self.project_id.is_some()
            || self.root_id.is_some()
            || self.session_id.is_some()
            || self.assignment_id.is_some()
            || epoch.get() >= self.restore_epoch.get()
        {
            return None;
        }
        let mut previous = self.clone();
        previous.restore_epoch = epoch.clone();
        Some(ScopeKey::of(&previous))
    }

    /// The same invocation working in `project` (its session's project, resolved by a service
    /// that reads the session); everything else is unchanged.
    pub(crate) fn in_project(&self, project: ProjectId) -> Self {
        let mut bound = self.clone();
        bound.project_id = Some(project);
        bound
    }
    /// Binds the exact activation epoch from the trusted launch path after lineage resolution.
    pub fn with_activation(mut self, id: Id, owner_epoch: i64) -> Self {
        self.activation = Some((id, owner_epoch));
        self
    }
    pub fn activation(&self) -> Option<(&Id, i64)> {
        self.activation.as_ref().map(|(id, epoch)| (id, *epoch))
    }
    /// Current capability registration (tool/package contribution) the call was made through.
    pub fn with_capability_registration(mut self, registration: Id) -> Self {
        self.capability_registration = Some(registration);
        self
    }
    /// Links a host authority-source record (for example a user-minted authorization receipt).
    /// The authority port still resolves and revalidates it; the reference alone grants nothing.
    pub fn with_authority_source(mut self, source: Id) -> Self {
        self.authority_sources.push(source);
        self
    }

    pub(crate) fn bind_worktree(mut self, binding: BoundWorktree) -> Self {
        self.worktree = Some(binding);
        self
    }
    pub fn worktree(&self) -> Option<&BoundWorktree> {
        self.worktree.as_ref()
    }

    pub fn principal(&self) -> &ActorId {
        &self.principal
    }
    pub fn principal_kind(&self) -> PrincipalKind {
        self.principal_kind
    }
    pub fn invocation_id(&self) -> &Id {
        &self.invocation_id
    }
    pub fn session_id(&self) -> Option<&Id> {
        self.session_id.as_ref()
    }
    pub fn ingress_namespace(&self) -> &Id {
        &self.ingress_namespace
    }
    pub fn store_id(&self) -> &StoreId {
        &self.store_id
    }
    pub fn restore_epoch(&self) -> &Counter {
        &self.restore_epoch
    }
    pub fn policy_revision(&self) -> &Revision {
        &self.policy_revision
    }
    pub fn project_id(&self) -> Option<&ProjectId> {
        self.project_id.as_ref()
    }
    pub(crate) fn keep_working_project(&self) -> Option<(&ProjectId, i64)> {
        self.keep_working_project
            .as_ref()
            .map(|(id, epoch)| (id, *epoch))
    }
    pub fn root_id(&self) -> Option<&RootId> {
        self.root_id.as_ref()
    }
    pub fn assignment_id(&self) -> Option<&AssignmentId> {
        self.assignment_id.as_ref()
    }
    pub fn capability_registration(&self) -> Option<&Id> {
        self.capability_registration.as_ref()
    }
    pub fn authority_sources(&self) -> &[Id] {
        &self.authority_sources
    }
}

fn dreaming_review_digest(input: &crate::operations::dreaming::ReviewInput) -> Option<String> {
    let value = serde_json::to_value(input).ok()?;
    let material = crate::jcs::canonicalize(&value).ok()?;
    Some(format!(
        "dreaming:{}",
        crate::fingerprint::sha256_hex(material.as_bytes())
    ))
}

fn decision_digest(
    decision: &crate::operations::approvals::RecordHumanDecisionInput,
) -> Option<String> {
    let value = serde_json::to_value(decision).ok()?;
    crate::fingerprint::canonical_digest(&value).ok()
}

fn settings_digest(input: &crate::operations::settings::SaveRevisionInput) -> Option<String> {
    crate::fingerprint::canonical_digest(&serde_json::to_value(input).ok()?).ok()
}

fn workspace_maintenance_digest(
    ctx: &InvocationContext,
    input: &crate::operations::OperationInput,
) -> Option<String> {
    let witness = serde_json::to_vec(&(
        &ctx.store_id,
        &ctx.restore_epoch,
        &ctx.principal,
        input.operation(),
        input.body().ok()?,
    ))
    .ok()?;
    Some(crate::fingerprint::sha256_hex(&witness))
}

fn project_purge_digest(
    context: &InvocationContext,
    input: &crate::operations::projects::PurgeInput,
) -> Option<String> {
    use crate::protocol::Check;
    input.check().ok()?;
    if !input.confirm {
        return None;
    }
    let worktree = context.worktree.as_ref().map(|tree| serde_json::json!({
        "id":tree.id,"repository":tree.repository_id,"work":tree.work_id,"revision":tree.ownership_revision
    }));
    let reviewed = context.reviewed_operation.as_ref().map(|reviewed| serde_json::json!({
        "approval":reviewed.approval_id,"approver":reviewed.approver,"operation":reviewed.operation,
        "schemaRevision":reviewed.schema_revision,"requestDigest":reviewed.request_digest,"ownerBinding":reviewed.owner_binding
    }));
    let value = serde_json::json!({
        "purpose":"projects.purge", "input":input,
        "actor":context.principal,"invocation":context.invocation_id,"ingress":context.ingress_namespace,
        "store":context.store_id,"restore":context.restore_epoch,"policy":context.policy_revision,
        "project":context.project_id,"root":context.root_id,"assignment":context.assignment_id,
        "session":context.session_id,"jobRun":context.job_run_id,"registration":context.capability_registration,
        "authoritySources":context.authority_sources,"worktree":worktree,"reviewed":reviewed
    });
    crate::fingerprint::canonical_digest(&value).ok()
}

/// Host encoding of store identity, restore epoch and ingress namespace. Opaque IDs cannot
/// contain `/`, so the encoding is injective. A caller cannot choose it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScopeKey(String);
impl ScopeKey {
    pub fn of(ctx: &InvocationContext) -> Self {
        let base = format!(
            "{}/{}/{}",
            ctx.store_id.0.as_str(),
            ctx.restore_epoch.as_str(),
            ctx.ingress_namespace.as_str()
        );
        // Preserve every unbound receipt namespace. A bound retry selects the immutable
        // worktree identity, not its changing head or ownership epoch.
        Self(match ctx.worktree() {
            Some(tree) => format!("{base}/worktree/{}", tree.id().as_str()),
            None => base,
        })
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Receipt identity `(actorId, scopeKey, requestKey)`. Formed only by the gateway from a host
/// context; the request key is a retry identity within that namespace, not authority.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ReceiptIdentity {
    actor_id: ActorId,
    scope_key: ScopeKey,
    request_key: RequestKey,
}
impl ReceiptIdentity {
    pub(crate) fn bind(ctx: &InvocationContext, request_key: RequestKey) -> Self {
        Self {
            actor_id: ctx.principal.clone(),
            scope_key: ScopeKey::of(ctx),
            request_key,
        }
    }
    /// The identity of a receipt the gateway recorded, from its stored parts (the receipt reply
    /// publisher reads them from the intent the gateway committed with the receipt). Never from
    /// a request.
    pub(crate) fn recorded(actor_id: ActorId, scope_key: String, request_key: RequestKey) -> Self {
        Self {
            actor_id,
            scope_key: ScopeKey(scope_key),
            request_key,
        }
    }
    pub fn actor_id(&self) -> &ActorId {
        &self.actor_id
    }
    pub fn scope_key(&self) -> &ScopeKey {
        &self.scope_key
    }
    pub fn request_key(&self) -> &RequestKey {
        &self.request_key
    }
}

#[cfg(test)]
mod human_decision_tests {
    use super::*;
    use crate::operations::approvals::RecordHumanDecisionInput;
    use serde_json::json;

    fn id(value: &str) -> Id {
        Id::new(value).unwrap()
    }
    fn decision() -> RecordHumanDecisionInput {
        serde_json::from_value(json!({"proposalId":"proposal-1", "expectedRevision":"1",
            "contentDigest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "decision":"Approve", "rationale":"Approve this exact change"}))
        .unwrap()
    }
    fn context(ingress: &HostIngress, kind: PrincipalKind) -> InvocationContext {
        ingress.context(
            ActorId(id("user-1")),
            kind,
            id("invocation-1"),
            id("native-ui"),
            Counter::new(0).unwrap(),
            Revision::new(1).unwrap(),
        )
    }

    #[test]
    fn only_human_ingress_binds_the_exact_complete_decision() {
        let ingress = HostIngress {
            store_id: StoreId(id("store-1")),
        };
        let original = decision();
        let generic = context(&ingress, PrincipalKind::Human);
        assert!(!generic.human_decision_matches(&original));
        let bound = ingress.human_decision_context(&generic, &original).unwrap();
        assert!(bound.human_decision_matches(&original));
        for kind in [
            PrincipalKind::Agent,
            PrincipalKind::Host,
            PrincipalKind::Schedule,
            PrincipalKind::Package,
            PrincipalKind::McpClient,
        ] {
            assert!(
                ingress
                    .human_decision_context(&context(&ingress, kind), &original)
                    .is_none()
            );
        }
        let other = HostIngress {
            store_id: StoreId(id("store-2")),
        };
        assert!(other.human_decision_context(&generic, &original).is_none());
        for (field, value) in [
            ("proposalId", json!("proposal-2")),
            ("expectedRevision", json!("2")),
            (
                "contentDigest",
                json!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            ),
            ("decision", json!("Reject")),
            ("rationale", json!("Different rationale")),
        ] {
            let mut changed = serde_json::to_value(&original).unwrap();
            changed[field] = value;
            let changed: RecordHumanDecisionInput = serde_json::from_value(changed).unwrap();
            assert!(!bound.human_decision_matches(&changed));
        }
    }

    #[test]
    fn project_purge_proof_requires_native_human_confirmation_and_exact_content_and_context() {
        use crate::operations::projects::PurgeInput;
        let ingress = HostIngress {
            store_id: StoreId(id("store-1")),
        };
        let input: PurgeInput = serde_json::from_value(json!({
            "projectId": "project-a",
            "manifestId": "manifest-a",
            "expectedRevision": "1",
            "expectedDigest": "a".repeat(64),
            "expectedProjectRevision": "2",
            "confirm": true
        }))
        .unwrap();
        let generic = context(&ingress, PrincipalKind::Human);
        assert!(!generic.project_purge_matches(&input));
        let bound = ingress.project_purge_context(&generic, &input).unwrap();
        assert!(bound.project_purge_matches(&input));
        for kind in [
            PrincipalKind::Agent,
            PrincipalKind::Host,
            PrincipalKind::Schedule,
            PrincipalKind::Package,
            PrincipalKind::McpClient,
        ] {
            assert!(
                ingress
                    .project_purge_context(&context(&ingress, kind), &input)
                    .is_none()
            );
        }
        let other = HostIngress {
            store_id: StoreId(id("store-2")),
        };
        assert!(other.project_purge_context(&generic, &input).is_none());
        let foreign_scope =
            generic
                .clone()
                .with_lineage(Some(ProjectId(id("project-b"))), None, None);
        assert!(
            ingress
                .project_purge_context(&foreign_scope, &input)
                .is_none()
        );
        for (field, value) in [
            ("projectId", json!("project-b")),
            ("manifestId", json!("manifest-b")),
            ("expectedRevision", json!("2")),
            ("expectedDigest", json!("b".repeat(64))),
            ("expectedProjectRevision", json!("3")),
            ("confirm", json!(false)),
        ] {
            let mut changed = serde_json::to_value(&input).unwrap();
            changed[field] = value;
            let changed: PurgeInput = serde_json::from_value(changed).unwrap();
            assert!(!bound.project_purge_matches(&changed), "{field}");
            if !changed.confirm {
                assert!(ingress.project_purge_context(&generic, &changed).is_none());
            }
        }
        let changed = bound.clone().with_lineage(
            Some(ProjectId(id("project-a"))),
            Some(RootId(id("new-root"))),
            None,
        );
        assert!(!changed.project_purge_matches(&input));
        for field in [
            "store",
            "restore",
            "policy",
            "actor",
            "invocation",
            "ingress",
            "session",
            "authority",
        ] {
            let mut changed = bound.clone();
            match field {
                "store" => changed.store_id = StoreId(id("store-2")),
                "restore" => changed.restore_epoch = Counter::new(1).unwrap(),
                "policy" => changed.policy_revision = Revision::new(2).unwrap(),
                "actor" => changed.principal = ActorId(id("another-human")),
                "invocation" => changed.invocation_id = id("another-invocation"),
                "ingress" => changed.ingress_namespace = id("another-ingress"),
                "session" => changed.session_id = Some(id("another-session")),
                "authority" => changed.authority_sources.push(id("another-grant")),
                _ => unreachable!(),
            }
            assert!(!changed.project_purge_matches(&input), "{field}");
        }
    }

    #[test]
    fn principal_kind_strings_match_legacy_debug_text_and_round_trip() {
        for kind in PrincipalKind::ALL {
            assert_eq!(kind.as_str(), format!("{kind:?}"));
            assert_eq!(PrincipalKind::parse(kind.as_str()), Some(kind));
        }
        for bad in ["", "human", "Unknown", "Agent ", "Service"] {
            assert_eq!(PrincipalKind::parse(bad), None, "{bad:?}");
        }
    }
}
