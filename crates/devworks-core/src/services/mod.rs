//! Application use cases and the registry every entry point dispatches through.
//!
//! [`UseCases`] maps a host-selected operation to its one registered use case and submits it to
//! the [`Gateway`]; a UI action, an agent tool, a schedule or the package host therefore reach
//! the same validation, authority, receipts and implementation (ARCH-02). An operation with no
//! registered use case is reported as [`GatewayFailure::NoUseCase`] before any store access, so
//! nothing unimplemented is advertised or recorded.
pub mod agents;
pub mod approvals;
pub mod artifacts;
pub mod browser;
pub mod containers;
pub mod conventions;
pub mod cursor;
pub mod database;
pub mod desktop;
pub mod diagnostics;
pub mod documents;
pub mod dreaming;
pub mod effect;
pub(crate) mod effect_job;
pub mod evals;
pub mod fences;
pub use crate::kernel::failure;
pub mod git;
pub mod github;
pub mod graph;
pub mod help;
pub mod history;
pub mod imports;
pub mod indexing;
pub mod instructions;
pub mod jobs;
pub mod kernel;
pub mod knowledge;
pub mod maintenance;
pub mod mcp;
pub mod mcp_inbound;
pub mod navigation;
pub mod notifications;
pub mod packages;
pub mod power;
pub mod prices;
pub mod process;
pub mod projects;
pub mod queue;
pub mod releases;
pub mod resources;
pub mod reviews;
pub mod router;
pub mod runs;
pub mod schemas;
pub mod sessions;
pub mod update;
pub mod usage;
pub mod watch;
pub mod web;
pub mod work;
pub mod workspace_archive;
pub mod write_fence;

use crate::context::InvocationContext;
use crate::gateway::{CommandOutcome, Gateway, GatewayFailure, PreparedReceive, QueryOutcome};
use crate::ports::storage::{ReadOptions, WriteOptions};
use crate::ports::{CommandHandler, QueryHandler};
use crate::protocol::results::DomainDecision;
use crate::protocol::support::BoundedList;
use crate::protocol::{CommandReply, CorrelationId, DomainErrorCode, DomainFault, RetryAdvice};
use crate::registry::{self, Mode};
use crate::settings;
use std::collections::BTreeMap;
use std::sync::Arc;

/// A use-case fault without target details, correlated with the request (a query uses its
/// host invocation identity; a command allocates one in its transaction).
pub(crate) fn fault(
    code: DomainErrorCode,
    retry: RetryAdvice,
    correlation: &CorrelationId,
) -> DomainFault {
    DomainFault {
        code,
        retry,
        correlation_id: correlation.clone(),
        target_id: None,
        target_kind: None,
        revision_dimension: None,
        expected_revision: None,
        current_revision: None,
        blocker_ids: BoundedList(Vec::new()),
        diagnostic_id: None,
    }
}

/// Registered use cases by operation name.
#[derive(Clone, Default)]
pub struct UseCases {
    queries: BTreeMap<&'static str, Arc<dyn QueryHandler>>,
    commands: BTreeMap<&'static str, Arc<dyn CommandHandler>>,
    inference_router: Option<Arc<router::InferenceRouter>>,
    connection_service: Option<Arc<router::connections::ConnectionService>>,
    mcp_service: Option<Arc<mcp::McpClientService>>,
    run_control: Option<Arc<runs::ControlService>>,
    /// Signalled when a command commits, so a waiting `agents.receive` looks again at once.
    delivery_wake: Option<Arc<crate::ports::storage::Wake>>,
}

/// The operations of the agents family (`AgentService`).
pub const AGENT_OPERATIONS: [&str; 12] = [
    "agents.list",
    "agents.inspect",
    "agents.delegate",
    "agents.messages",
    "agents.post",
    "agents.receive",
    "agents.ack",
    "agents.history",
    "agents.events",
    "agents.inbox",
    "agents.acknowledge",
    "agents.checkpoint",
];

/// The queue service with the hook of every consumer that has rules of its own around operator
/// resolution. Adding such a consumer is one line here.
pub fn queue_service() -> queue::QueueService {
    queue::QueueService::new(vec![
        Arc::new(artifacts::replies::ReplyQueueHook),
        Arc::new(schemas::indexing::QueueHook),
        Arc::new(imports::QueueHook),
        Arc::new(maintenance::QueueHook),
        Arc::new(workspace_archive::QueueHook),
        Arc::new(documents::indexing::QueueHook),
        Arc::new(graph::repository_analysis::QueueHook),
    ])
}

impl UseCases {
    /// Outgoing MCP configuration and selected capabilities share the gateway with UI and tools.
    pub fn with_mcp(mut self, service: Arc<mcp::McpClientService>) -> Self {
        self.mcp_service = Some(service.clone());
        for operation in mcp::OPERATIONS {
            self.register(operation, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Incoming MCP administration is private to registered human ingress.
    pub fn with_inbound_mcp(mut self) -> Self {
        let service = Arc::new(mcp_inbound::Administration);
        for operation in mcp_inbound::OPERATIONS {
            self.register(operation, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    pub fn mcp_service(&self) -> Option<Arc<mcp::McpClientService>> {
        self.mcp_service.clone()
    }
    /// Recorded-work evaluation uses the same admission and receipt path on every surface.
    pub fn with_evals(mut self, service: Arc<evals::EvalService>) -> Self {
        for operation in evals::OPERATIONS {
            self.register(operation, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    pub fn with_approvals(mut self, service: Arc<approvals::ApprovalService>) -> Self {
        for op in approvals::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Skills and role instructions (`skills.*`, `roles.*`) through one owner on every surface.
    pub fn with_instructions(mut self, service: Arc<instructions::InstructionService>) -> Self {
        for operation in instructions::OPERATIONS {
            self.register(operation, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    pub fn with_prices(mut self, service: Arc<prices::PriceService>) -> Self {
        for operation in prices::OPERATIONS {
            self.register(operation, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `handler` for every mode `operation` declares. Panics on an unknown operation
    /// (a composition-root programming error, never request data).
    pub fn register(
        &mut self,
        operation: &'static str,
        query: Option<Arc<dyn QueryHandler>>,
        command: Option<Arc<dyn CommandHandler>>,
    ) -> &mut Self {
        let descriptor = registry::find(operation)
            .unwrap_or_else(|| panic!("{operation} is not a catalog operation"));
        if let Some(q) = query
            && descriptor.binding(Mode::Query).is_some()
        {
            self.queries.insert(descriptor.name, q);
        }
        if let Some(c) = command
            && descriptor.binding(Mode::Command).is_some()
        {
            self.commands.insert(descriptor.name, c);
        }
        self
    }

    /// Registers the queue family (`QueueDispatcher`).
    pub fn with_queue(mut self) -> Self {
        let service = Arc::new(queue_service());
        for op in queue::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Registers the settings family (`ConfigurationService`).
    pub fn with_settings(mut self, service: Arc<settings::service::SettingsService>) -> Self {
        for op in settings::service::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// The owned Git task operations share one service and gateway on every surface.
    pub fn with_git(mut self, service: Arc<git::GitService>) -> Self {
        for operation in [
            "git.worktree",
            "git.inspect",
            "git.diff",
            "git.commit",
            "git.push",
            "git.pull_request",
            "git.integrate",
            "git.cleanup",
        ] {
            self.register(operation, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    pub fn with_repository_documentation(mut self, service: Arc<git::GitService>) -> Self {
        self.register("repository_docs.generate", None, Some(service));
        self
    }

    /// Native preparation and effects share a single release owner.
    pub fn with_releases(mut self, service: Arc<releases::DeliveryService>) -> Self {
        self.register("releases.inspect", Some(service.clone()), None);
        for operation in ["releases.prepare", "releases.publish", "releases.deploy"] {
            self.register(operation, None, Some(service.clone()));
        }
        self
    }

    /// One review use case backs the workspace and agent tools.
    pub fn with_reviews(mut self, service: Arc<reviews::ReviewService>) -> Self {
        for operation in [
            "reviews.list",
            "reviews.inspect",
            "reviews.findings",
            "reviews.readiness",
        ] {
            self.register(operation, Some(service.clone()), None);
        }
        for operation in ["reviews.request", "reviews.respond", "reviews.adjudicate"] {
            self.register(operation, None, Some(service.clone()));
        }
        self
    }

    /// GitHub account, saved issue history and observations share the native gateway.
    pub fn with_github(mut self, service: Arc<github::GitHubService>) -> Self {
        self.register(
            "github.account",
            Some(service.clone()),
            Some(service.clone()),
        );
        for op in [
            "github.repositories",
            "github.poll_status",
            "github.checks",
            "github.reviews",
        ] {
            self.register(op, Some(service.clone()), None);
        }
        for op in ["github.issue_sync", "issues.link", "issues.publish"] {
            self.register(op, None, Some(service.clone()));
        }
        self
    }

    /// Registers the artifacts family (`ArtifactService`).
    pub fn with_artifacts(mut self, service: Arc<artifacts::ArtifactService>) -> Self {
        for op in artifacts::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Attaches the document library handlers to a selected gateway composition.
    pub fn with_document_library(mut self, service: Arc<documents::DocumentLibrary>) -> Self {
        for operation in documents::LIBRARY_OPERATIONS {
            self.register(operation, Some(service.clone()), Some(service.clone()));
        }
        if service.has_indexer() {
            for operation in documents::INDEX_OPERATIONS {
                self.register(operation, None, Some(service.clone()));
            }
            for operation in documents::RETRIEVAL_OPERATIONS {
                self.register(operation, Some(service.clone()), None);
            }
            if !self.has_command("indexing.cancel") {
                self.register("indexing.cancel", None, Some(service));
            }
        }
        self
    }

    /// Authored guidance shares one owner across native UI, tools and durable jobs.
    pub fn with_conventions(mut self, service: Arc<conventions::ConventionService>) -> Self {
        for operation in conventions::OPERATIONS {
            self.register(operation, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    pub fn with_maintenance(mut self, service: Arc<maintenance::MaintenanceService>) -> Self {
        for operation in maintenance::OPERATIONS {
            self.register(operation, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    pub fn with_work_imports(mut self, service: Arc<imports::ImportService>) -> Self {
        for operation in imports::OPERATIONS {
            self.register(operation, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// The same offline Help owner serves every gateway entry path.
    pub fn with_help(mut self, service: Arc<help::HelpService>) -> Self {
        for operation in help::OPERATIONS {
            self.register(operation, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Registers the sessions family (`ConversationService`).
    pub fn with_sessions(mut self, service: Arc<sessions::SessionService>) -> Self {
        for op in sessions::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// One agent-coordination owner for the selected UI and tool operations.
    pub fn with_agents(mut self, service: Arc<agents::AgentService>) -> Self {
        self.delivery_wake = Some(service.delivery_wake().clone());
        for op in AGENT_OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Registers the history family (`HistoryService`).
    pub fn with_history(mut self, service: Arc<history::HistoryService>) -> Self {
        for op in history::OPERATIONS {
            self.register(op, Some(service.clone()), None);
        }
        self
    }

    /// Registers the resources family (`ResourceService`).
    pub fn with_resources(mut self, service: Arc<resources::ResourceService>) -> Self {
        for op in resources::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Registers the runs family (`ControlService`).
    pub fn with_runs(mut self, service: Arc<runs::ControlService>) -> Self {
        for op in runs::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self.run_control = Some(service);
        self
    }

    /// Registers the router operations of the slice that resolves tiers, named models and
    /// availability (`InferenceRouter`).
    pub fn with_router(mut self, service: Arc<router::InferenceRouter>) -> Self {
        self.inference_router = Some(service.clone());
        for op in router::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// The same qualified routing owner used by native attempt admission.
    pub fn inference_router(&self) -> Option<Arc<router::InferenceRouter>> {
        self.inference_router.clone()
    }

    /// Installs decision writes only when the native host installed their owned consumer.
    pub fn with_systemone(mut self, service: Arc<router::decisions::DecisionService>) -> Self {
        self.register(router::decisions::OPERATION, None, Some(service));
        self
    }

    /// Canonical usage reports share the native gateway and its authority fences.
    pub fn with_usage(mut self, service: Arc<usage::UsageService>) -> Self {
        self.register("router.usage", Some(service), None);
        self
    }

    /// Registers the jobs family (`Scheduler`).
    pub fn with_jobs(mut self, service: Arc<jobs::JobService>) -> Self {
        for op in jobs::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Registers the provider-connection operations of the router family (`router.connections`,
    /// `router.configure`: `ConnectionService`).
    pub fn with_connections(
        mut self,
        service: Arc<router::connections::ConnectionService>,
    ) -> Self {
        self.connection_service = Some(service.clone());
        for op in router::connections::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Installs the persistent embedding configuration owner beside its actual connection owner.
    pub fn with_embedding_spaces(
        mut self,
        service: Arc<router::embedding_spaces::EmbeddingSpaceService>,
    ) -> Self {
        if let Some(connections) = self.connection_service.as_ref() {
            assert!(
                connections.install_embedding_spaces(service.clone()),
                "embedding configuration owner already installed"
            );
            self.register("router.embedding_spaces", Some(service), None);
        }
        self
    }

    pub fn connection_service(&self) -> Option<Arc<router::connections::ConnectionService>> {
        self.connection_service.clone()
    }

    /// Registers the unified Knowledge operations of the slice that manages claims, entities,
    /// evidence and lessons (`KnowledgeService`). The bundle, graph and summary reads keep no
    /// use case here (DW-31).
    pub fn with_knowledge(mut self, service: Arc<knowledge::KnowledgeService>) -> Self {
        for op in knowledge::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        if service.offers_summaries() {
            self.register(
                knowledge::SUMMARY_OPERATION,
                Some(service.clone()),
                Some(service.clone()),
            );
        }
        self
    }

    /// Registers the one Dreaming service when the native sweep owner is composed.
    pub fn with_dreaming(mut self, service: Arc<dreaming::DreamingService>) -> Self {
        for operation in dreaming::OPERATIONS {
            self.register(operation, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Registers the diagnostics operations of the workspace family (`DiagnosticService`).
    pub fn with_diagnostics(mut self, service: Arc<diagnostics::DiagnosticService>) -> Self {
        for op in diagnostics::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Registers the shared, signed application update service.
    pub fn with_updates(mut self, service: Arc<update::UpdateService>) -> Self {
        self.register(update::STATUS, Some(service.clone()), None);
        self.register(update::APPROVE, None, Some(service));
        self
    }

    /// Registers the native workspace manual archive and offline migration owner.
    pub fn with_workspace_archives(
        mut self,
        service: Arc<workspace_archive::WorkspaceArchiveService>,
    ) -> Self {
        for operation in workspace_archive::OPERATIONS {
            self.register(operation, None, Some(service.clone()));
        }
        self
    }

    /// Registers the browser family (`BrowserBackend`).
    pub fn with_browser(mut self, service: Arc<browser::BrowserService>) -> Self {
        for op in browser::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }
    /// Registers only the process operations whose native service is composed.
    pub fn with_process_tools(mut self, service: Arc<process::tools::ProcessToolService>) -> Self {
        self.register("process.execute", None, Some(service.clone()));
        self.register("process.output", Some(service.clone()), None);
        self.register("process.cancel", None, Some(service.clone()));
        self.register(
            "process.install_project_dependencies",
            None,
            Some(service.clone()),
        );
        self.register("process.request_system_install", None, Some(service));
        self
    }
    /// Registers the watcher operations once their process consumer and tick are composed.
    pub fn with_watchers(mut self, service: Arc<watch::WatchService>) -> Self {
        self.register("watch.create", None, Some(service.clone()));
        self.register("watch.cancel", None, Some(service.clone()));
        self.register("watch.list", Some(service.clone()), None);
        self.register("watch.inspect", Some(service), None);
        self
    }
    /// Registers the one selected-container domain owner when its effect consumer is composed.
    pub fn with_containers(mut self, service: Arc<containers::service::ContainerService>) -> Self {
        for op in [
            "containers.capabilities",
            "containers.build",
            "containers.pull",
            "containers.create",
            "containers.start",
            "containers.exec",
            "containers.inspect",
            "containers.logs",
            "containers.stop",
        ] {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }
    /// Registers native desktop queries and consent-bound computer control.
    pub fn with_desktop(mut self, service: Arc<desktop::DesktopService>) -> Self {
        for op in desktop::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }
    /// Registers the addons family (`PackageService`).
    pub fn with_packages(mut self, service: Arc<packages::PackageService>) -> Self {
        for op in packages::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Registers the shared web tools (`WebAdapter`): `web.search` and `web.fetch`.
    pub fn with_web(mut self, service: Arc<web::WebService>) -> Self {
        for op in web::OPERATIONS {
            self.register(op, Some(service.clone()), None);
        }
        self
    }

    /// Registers the projects family (`WorkService` projects).
    pub fn with_projects(mut self, service: Arc<projects::ProjectService>) -> Self {
        if service.supports_purge() {
            for op in [
                "projects.prepare_purge",
                "projects.purge_manifest",
                "projects.purge",
                "projects.purge_status",
            ] {
                self.register(op, Some(service.clone()), Some(service.clone()));
            }
        }
        for op in projects::PROJECT_OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Registers the repository registration operations (`RepositoryService`).
    pub fn with_repositories(mut self, service: Arc<projects::RepositoryService>) -> Self {
        for op in projects::REPOSITORY_OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// One shared metadata source owner for native UI and agent ingress.
    pub fn with_schemas(mut self, service: Arc<schemas::SchemaService>) -> Self {
        for op in [
            "schemas.connections",
            "schemas.objects",
            "schemas.relationships",
            "schemas.code_references",
            "schemas.index",
            "schemas.refresh",
            "schemas.remove_index",
            "schemas.configure",
        ] {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Native reads and durable mutations share the selected operation gateway.
    pub fn with_database(mut self, service: Arc<database::DataExecutor>) -> Self {
        for query in [
            "database.read",
            "database.sensitive_columns",
            "database.mysql_readonly_query",
        ] {
            self.register(query, Some(service.clone()), None);
        }
        for command in [
            "database.execute_write",
            "database.direct_schema_change",
            "database.configure_sensitive_columns",
            "database.edit_sensitive_column_rules",
        ] {
            self.register(command, None, Some(service.clone()));
        }
        if service.versioned_migrations_available() {
            self.register("database.apply_migration", None, Some(service));
        }
        self
    }

    /// Registers the shared exact-view graph query and trust operators.
    pub fn with_repository_analysis(
        mut self,
        service: Arc<graph::repository_analysis::AnalysisService>,
    ) -> Self {
        for operation in graph::repository_analysis::COMMANDS {
            self.register(operation, None, Some(service.clone()));
        }
        for operation in graph::repository_analysis::QUERIES {
            self.register(operation, Some(service.clone()), None);
        }
        self
    }

    pub fn with_graph(mut self, service: Arc<graph::GraphService>) -> Self {
        for op in graph::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Registers the indexing family (`IndexCoordinator`).
    pub fn with_indexing(mut self, service: Arc<indexing::IndexCoordinator>) -> Self {
        for op in indexing::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    pub fn with_work(mut self, service: Arc<work::WorkService>) -> Self {
        for op in work::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    pub fn with_notifications(mut self, service: Arc<notifications::NotificationService>) -> Self {
        for op in notifications::OPERATIONS {
            self.register(op, Some(service.clone()), Some(service.clone()));
        }
        self
    }

    /// Registers every operation of `other` over this set, so `other`'s handler replaces the one
    /// already registered for the same operation. Services `other` carries replace this set's.
    pub fn overlay(mut self, other: UseCases) -> Self {
        self.queries.extend(other.queries);
        self.commands.extend(other.commands);
        self.inference_router = other.inference_router.or(self.inference_router);
        self.connection_service = other.connection_service.or(self.connection_service);
        self.mcp_service = other.mcp_service.or(self.mcp_service);
        self
    }
    /// The name of every registered operation.
    pub fn operations(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.queries.keys().chain(self.commands.keys()).copied()
    }
    pub fn has_query(&self, operation: &str) -> bool {
        self.queries.contains_key(operation)
    }
    pub fn has_command(&self, operation: &str) -> bool {
        self.commands.contains_key(operation)
    }

    pub fn query(
        &self,
        gateway: &Gateway<'_>,
        ctx: &InvocationContext,
        operation: &str,
        raw: &[u8],
    ) -> QueryOutcome {
        self.query_with(gateway, ctx, operation, raw, ReadOptions::default())
    }

    /// [`UseCases::query`] with the caller's cancellation and deadline.
    pub fn query_with(
        &self,
        gateway: &Gateway<'_>,
        ctx: &InvocationContext,
        operation: &str,
        raw: &[u8],
        options: ReadOptions,
    ) -> QueryOutcome {
        match self.queries.get(operation) {
            Some(handler) => gateway.query_with(ctx, operation, raw, handler.as_ref(), options),
            None => Err(GatewayFailure::NoUseCase(operation.to_owned())),
        }
    }

    pub fn command(
        &self,
        gateway: &Gateway<'_>,
        ctx: &InvocationContext,
        operation: &str,
        raw: &[u8],
    ) -> CommandOutcome {
        self.command_with(gateway, ctx, operation, raw, WriteOptions::command())
    }

    pub fn command_with(
        &self,
        gateway: &Gateway<'_>,
        ctx: &InvocationContext,
        operation: &str,
        raw: &[u8],
        options: WriteOptions,
    ) -> CommandOutcome {
        match self.commands.get(operation) {
            Some(handler) => {
                let control = self.run_control.clone();
                let outcome = gateway.command_checked(
                    ctx,
                    operation,
                    raw,
                    handler.clone(),
                    options,
                    Some(Arc::new(move |tx, ctx, input| {
                        if let Some(fence) = ctx.eval_write_fence()
                            && !fence.holds(tx, ctx, input.operation())?
                        {
                            return Ok(Some(crate::kernel::failure::Refusal::new(
                                crate::protocol::DomainErrorCode::SourceChanged,
                                "evaluation_review",
                                None,
                            )));
                        }
                        runs::implementation_tool_refusal(tx, ctx, input, control.as_deref())
                    })),
                );
                self.signal_commit(&outcome);
                outcome
            }
            None => Err(GatewayFailure::NoUseCase(operation.to_owned())),
        }
    }

    /// A new receipt may have delivered a message; a replay or a refusal committed nothing new.
    fn signal_commit(&self, outcome: &CommandOutcome) {
        if let (Some(wake), Ok(CommandReply::CommandStatusUnknown { .. })) =
            (&self.delivery_wake, outcome)
        {
            // The command may have committed even when its caller could not receive the receipt.
            wake.notify();
            return;
        }
        if let (
            Some(wake),
            Ok(CommandReply::Recorded {
                receipt,
                replayed: false,
                ..
            }),
        ) = (&self.delivery_wake, outcome)
            && !matches!(receipt.decision, DomainDecision::Refused { .. })
        {
            wake.notify();
        }
    }

    pub fn prepare_receive(
        &self,
        gateway: &Gateway<'_>,
        ctx: &InvocationContext,
        raw: &[u8],
        options: WriteOptions,
    ) -> Result<PreparedReceive, CommandOutcome> {
        match self.commands.get("agents.receive") {
            Some(handler) => gateway.prepare_receive(ctx, raw, handler.clone(), options),
            None => Err(Err(GatewayFailure::NoUseCase("agents.receive".into()))),
        }
    }

    /// Phase one of a receive that holds no thread (see [`Gateway::start_receive`]).
    pub fn start_receive(
        &self,
        gateway: &Gateway<'_>,
        ctx: &InvocationContext,
        raw: &[u8],
        options: WriteOptions,
    ) -> Result<PreparedReceive, CommandOutcome> {
        match self.commands.get("agents.receive") {
            Some(handler) => gateway.start_receive(ctx, raw, handler.clone(), options),
            None => Err(Err(GatewayFailure::NoUseCase("agents.receive".into()))),
        }
    }

    /// Looks again at a receive that waited (see [`Gateway::recheck_receive`]).
    pub fn recheck_receive(
        &self,
        gateway: &Gateway<'_>,
        ctx: &InvocationContext,
        prepared: &mut PreparedReceive,
    ) -> Result<(), CommandOutcome> {
        gateway.recheck_receive(ctx, prepared)
    }

    pub fn finish_receive(
        &self,
        gateway: &Gateway<'_>,
        ctx: &InvocationContext,
        prepared: PreparedReceive,
    ) -> CommandOutcome {
        gateway.finish_receive(ctx, prepared)
    }
}
