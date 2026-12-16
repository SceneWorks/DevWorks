//! The shell's one boundary to the application (ARCH-02/03/08).
//!
//! [`Backend`] admits a framed query or command for a host-selected operation through the
//! runtime's gateway — the same validation, authority, receipts and use cases an agent tool
//! reaches. The shell has no store, no SQL and no second implementation of any rule.
//!
//! [`Client`] runs every request off the UI thread (the runtime blocks its caller on the store),
//! on a small worker pool, and hands replies back to the frame loop tagged with the [`Slot`]
//! that asked. A newer request for the same slot supersedes an older one, so a late reply never
//! overwrites fresher state. [`Client::wait_idle`] is the synchronization point tests use
//! (a condition variable, never a sleep).
use devworks_core::gateway::{CommandOutcome, QueryOutcome};
use devworks_core::locks::LockExt;
use devworks_core::ports::secrets::Secret;
use devworks_core::protocol::CommandReply;
use devworks_core::protocol::helpers::ControlEpoch;
use devworks_core::protocol::{Id, ProjectId, records::EvalSuiteRunEstimate};
use devworks_core::settings::view::Health;
use devworks_engine::evals::rubric::{DirectEvaluation, DirectJudgeApproval};
use devworks_engine::providers::live::{LiveTurn, PreviewOutcome};
use devworks_engine::trials::native::DreamingComparison;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Wakes the frame loop from another thread (egui `request_repaint`).
pub type Waker = Box<dyn Fn() + Send + Sync>;

/// A preview lookup tied to the exact captured source revision and freshly authorized epoch.
pub struct TextPreviewRead {
    pub revisions: [u64; 2],
    pub epoch: Option<i64>,
    pub outcome: PreviewOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct BuildEvaluationInput {
    pub project: ProjectId,
    pub model: Id,
    pub suite: Option<Id>,
    pub repetitions: u16,
    pub max_output_tokens: u32,
    pub judge_approval: Option<DirectJudgeApproval>,
}

pub enum EvalRollbackOutcome {
    Submitted,
    Dreaming(devworks_core::protocol::records::DreamRevertOutcome),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostedChatWorktree {
    pub id: Id,
    pub branch: String,
    pub path: String,
}

#[derive(Clone, Debug)]
pub struct HostedChatProbe {
    pub offers: Vec<devworks_core::protocol::records::HostedAgentSelection>,
    pub notice: Option<String>,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum HostedProvider {
    ClaudeCode,
    Antigravity,
}

impl HostedProvider {
    pub const ALL: [Self; 2] = [Self::ClaudeCode, Self::Antigravity];

    pub fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Antigravity => "Antigravity",
        }
    }
}

#[derive(Clone, Debug)]
pub struct HostedProviderAccount {
    pub status: &'static str,
    pub guidance: &'static str,
    pub sign_in_command: Option<String>,
}

/// The application operations the shell may use.
pub trait Backend: Send + Sync {
    fn hosted_provider_account(&self, _provider: HostedProvider) -> HostedProviderAccount {
        HostedProviderAccount {
            status: "Unavailable",
            guidance: "This desktop runtime does not support this provider.",
            sign_in_command: None,
        }
    }

    fn assess_eval_failure(
        &self,
        _group: &Id,
        _index: usize,
        _fingerprint: devworks_core::protocol::provider::Digest,
        _assessment: devworks_core::services::evals::failure_review::Assessment,
        _reason: String,
        _received: ControlEpoch,
    ) -> Result<Id, String> {
        Err("Failure review unavailable".into())
    }
    fn draft_eval_improvements(
        &self,
        _drafts: devworks_engine::evals::failures::ImprovementDrafts,
        _received: ControlEpoch,
    ) -> Result<(), String> {
        Err("Failure review unavailable".into())
    }
    fn eval_regression(&self, _id: &Id) -> Result<serde_json::Value, String> {
        Err("Evaluation monitor unavailable".into())
    }
    fn eval_opportunities(
        &self,
        _project: &devworks_core::protocol::ProjectId,
    ) -> Result<Vec<devworks_core::services::evals::opportunities::Opportunity>, String> {
        Err("Recorded opportunities are unavailable.".into())
    }
    fn optimize(
        &self,
        _project: &devworks_core::protocol::ProjectId,
        _command: devworks_engine::evals::runs::optimization::Command,
        _received: ControlEpoch,
    ) -> Result<serde_json::Value, String> {
        Err("Optimization is unavailable.".into())
    }
    fn eval_task_economics(
        &self,
        _project: Option<&devworks_core::protocol::ProjectId>,
        _report: Id,
    ) -> Result<serde_json::Value, String> {
        Err("Whole-task quality and cost are unavailable.".into())
    }
    fn eval_run_economics(
        &self,
        _input: devworks_core::operations::evals::SuiteRunEvidenceInput,
    ) -> Result<serde_json::Value, String> {
        Err("Suite run costs are unavailable.".into())
    }
    fn confirm_eval_rollback(
        &self,
        _id: &Id,
        _reviewed: &serde_json::Value,
        _received: ControlEpoch,
    ) -> Result<EvalRollbackOutcome, String> {
        Err("Evaluation monitor unavailable".into())
    }

    /// Boot-local automatic scheduling state. The native implementation never reads the store
    /// or waits for a command from the frame thread.
    fn keep_working_status(
        &self,
        _project: &devworks_core::protocol::ProjectId,
    ) -> Option<devworks_engine::KeepWorkingStatus> {
        None
    }
    fn set_keep_working(
        &self,
        _project: &devworks_core::protocol::ProjectId,
        _enabled: bool,
        _received: ControlEpoch,
    ) -> Result<(), String> {
        Err("Project keep-working is unavailable.".into())
    }
    /// Publishes the current host observation without appending a transcript notice.
    fn publish_current_screen(
        &self,
        _screen: Option<(Id, devworks_core::protocol::records::ScreenContext)>,
        _selection_key: &str,
    ) {
    }
    /// Admits a `sessions.append_screen_context` frame as the host: the screen the user is on
    /// is host observation, so its notice is the host's, through the same gateway, receipt and
    /// history as every command. Only the native host implements it.
    fn append_screen_context(&self, _frame: &[u8]) -> CommandOutcome {
        Err(devworks_core::gateway::GatewayFailure::NoUseCase(
            "coordinator screen context".into(),
        ))
    }
    fn read_coordinator_notice(
        &self,
        _reference: &devworks_core::protocol::provider::ArtifactRef,
    ) -> Result<String, String> {
        Err("coordinator context is unavailable".into())
    }
    /// Admits a query frame for `operation` with the host-bound user context.
    fn query(&self, operation: &str, frame: &[u8]) -> QueryOutcome;
    /// Uses the active native panel's narrower project lineage with the normal gateway.
    fn query_in_project(
        &self,
        _project: &ProjectId,
        operation: &str,
        _frame: &[u8],
    ) -> QueryOutcome {
        Err(devworks_core::gateway::GatewayFailure::NoUseCase(
            operation.into(),
        ))
    }
    fn command_in_project(
        &self,
        _project: &ProjectId,
        operation: &str,
        _frame: &[u8],
    ) -> CommandOutcome {
        Err(devworks_core::gateway::GatewayFailure::NoUseCase(
            operation.into(),
        ))
    }
    fn read_stream_in_project(
        &self,
        _project: &ProjectId,
        _stream: &Id,
        _max: u64,
    ) -> Result<Vec<u8>, String> {
        Err("Project source access is unavailable".into())
    }
    /// Only a host that forwards the token to the real gateway may advertise this seam.
    fn supports_query_cancellation(&self) -> bool {
        false
    }
    fn query_cancellable(
        &self,
        _operation: &str,
        _frame: &[u8],
        _options: &devworks_core::ports::storage::ReadOptions,
    ) -> QueryOutcome {
        Err(devworks_core::gateway::GatewayFailure::NoUseCase(
            "cancellable query ingress".into(),
        ))
    }
    /// Admits a command frame for `operation` with the host-bound user context.
    fn command(&self, operation: &str, frame: &[u8]) -> CommandOutcome;
    /// Resolve an accepted process operation to its scoped typed result once it settles.
    fn process_completion(
        &self,
        _operation: &devworks_core::protocol::OperationId,
    ) -> Result<
        Option<devworks_core::protocol::results::OperationCompletion>,
        devworks_core::protocol::DomainFault,
    > {
        Ok(None)
    }
    fn local_snapshot_settings(
        &self,
        _request: crate::settings_screen::local_snapshots::Request,
        _cancellation: devworks_core::ports::storage::Cancellation,
        _progress: Arc<std::sync::atomic::AtomicU64>,
        _received: ControlEpoch,
    ) -> Result<crate::settings_screen::local_snapshots::View, String> {
        Ok(crate::settings_screen::local_snapshots::View::Unsupported)
    }
    fn update_status(&self) -> Result<devworks_core::services::update::UpdateStatus, String> {
        Err("App updates are unavailable.".into())
    }
    fn evaluate_dreaming(
        &self,
        _request: DreamingComparison,
        _received: ControlEpoch,
    ) -> Result<DirectEvaluation<()>, String> {
        Err("Dreaming trials are unavailable.".into())
    }
    fn evaluate_app_update(
        &self,
        _proposal: &Id,
        _input: BuildEvaluationInput,
        _received: ControlEpoch,
    ) -> Result<DirectEvaluation<devworks_core::services::update::UpdateStatus>, String> {
        Err("Build evaluation is unavailable.".into())
    }
    fn review_app_update(
        &self,
        _proposal: &Id,
    ) -> Result<devworks_core::services::update::UpdateStatus, String> {
        Err("App updates are unavailable.".into())
    }
    fn review_eval_build_rollback(
        &self,
        _regression: &Id,
        _received: ControlEpoch,
    ) -> Result<devworks_core::services::update::UpdateStatus, String> {
        Err("App updates are unavailable.".into())
    }
    fn poll_updates(&self, _manual: bool) -> Result<(), String> {
        Err("App updates are unavailable.".into())
    }
    fn cancel_update_download(&self) {}
    fn set_update_channel(
        &self,
        _channel: devworks_core::protocol::records::UpdateChannel,
        _received: ControlEpoch,
    ) -> Result<(), String> {
        Err("App updates are unavailable.".into())
    }
    fn approve_app_update(
        &self,
        _frame: &[u8],
        _proposal: &Id,
        _received: ControlEpoch,
    ) -> Result<(), String> {
        Err("App updates are unavailable.".into())
    }
    fn workspace_archive_command(
        &self,
        operation: &str,
        frame: &[u8],
        _received: ControlEpoch,
    ) -> CommandOutcome {
        self.command(operation, frame)
    }
    fn workspace_backup_folder(
        &self,
        _path: &Path,
        _received: ControlEpoch,
    ) -> Result<(Id, i64), String> {
        Err("Workspace backup is unavailable.".into())
    }
    fn workspace_restore_plan(
        &self,
        _path: &Path,
        _received: ControlEpoch,
        _cancel: &devworks_core::ports::storage::Cancellation,
    ) -> Result<devworks_core::ports::storage::StoredWorkspaceArchive, String> {
        Err("Workspace restore is unavailable.".into())
    }
    fn workspace_migration_plan(
        &self,
        _received: ControlEpoch,
    ) -> Result<devworks_core::ports::storage::StoredWorkspaceArchive, String> {
        Err("Workspace migration check is unavailable.".into())
    }
    fn cancel_workspace_archive(
        &self,
        _id: &Id,
        _revision: i64,
        _received: ControlEpoch,
    ) -> Result<(), String> {
        Err("Workspace archive cancellation is unavailable.".into())
    }
    fn observe_archived_workspace_git(
        &self,
        _id: i64,
        _received: ControlEpoch,
    ) -> Result<bool, String> {
        Err("Archived Git observation is unavailable.".into())
    }
    fn observe_archived_workspace_export(
        &self,
        _id: i64,
        _path: &Path,
        _received: ControlEpoch,
    ) -> Result<bool, String> {
        Err("Archived export observation is unavailable.".into())
    }
    fn workspace_archive_status(&self) -> Result<crate::settings_screen::archives::Status, String> {
        Err("Workspace archive status is unavailable.".into())
    }
    fn request_workspace_restore_shutdown(
        &self,
        _proposal: &Id,
        _received: ControlEpoch,
    ) -> Result<(), String> {
        Err("Workspace restore is unavailable.".into())
    }
    /// Scoped completion of a journaled desktop input; injection alone is not a test assertion.
    fn desktop_completion(
        &self,
        _operation: &devworks_core::protocol::OperationId,
    ) -> Result<
        Option<devworks_core::protocol::results::OperationCompletion>,
        devworks_core::protocol::DomainFault,
    > {
        Ok(None)
    }
    /// The desktop control state now. A human-only confirmation captures it when the UI receives
    /// the click and its worker passes it on, so the host can tell whether desktop automation
    /// could have produced the click. Unknown here: treated as held.
    fn control_epoch(&self) -> ControlEpoch {
        ControlEpoch::UNKNOWN
    }
    /// The database restore epoch that owns this workspace's pending desktop requests.
    fn workspace_restore_epoch(&self) -> i64 {
        0
    }
    fn systemone_completion(
        &self,
        _operation: &devworks_core::protocol::OperationId,
    ) -> Result<
        Option<devworks_core::protocol::results::OperationCompletion>,
        Box<devworks_core::protocol::DomainFault>,
    > {
        Ok(None)
    }
    /// Trusted native user interaction only. Generic commands never select this ingress.
    /// `received` is the control state when the UI received the click.
    fn append_home_reply(&self, frame: &[u8], _received: ControlEpoch) -> CommandOutcome {
        self.command("sessions.append_message", frame)
    }

    fn human_decision(&self, _frame: &[u8], _received: ControlEpoch) -> CommandOutcome {
        Err(devworks_core::gateway::GatewayFailure::NoUseCase(
            "trusted native human decision ingress".into(),
        ))
    }
    fn confirm_project_purge(&self, _frame: &[u8], _received: ControlEpoch) -> CommandOutcome {
        Err(devworks_core::gateway::GatewayFailure::NoUseCase(
            "trusted native project purge confirmation ingress".into(),
        ))
    }
    fn antigravity_delegation_available(&self, _project: &ProjectId) -> Result<(), String> {
        Err("Antigravity task delegation is unavailable on this host.".into())
    }
    fn confirm_hosted_delegation(&self, _frame: &[u8], _received: ControlEpoch) -> CommandOutcome {
        Err(devworks_core::gateway::GatewayFailure::NoUseCase(
            "trusted project delegation confirmation".into(),
        ))
    }
    fn capture_release_build(
        &self,
        _request: devworks_core::services::releases::BuildArtifactRequest,
        _received: ControlEpoch,
    ) -> Result<devworks_core::protocol::provider::ArtifactRef, String> {
        Err("GitHub Actions artifact capture is unavailable".into())
    }
    fn confirm_release(
        &self,
        _operation: &str,
        _frame: &[u8],
        _received: ControlEpoch,
    ) -> CommandOutcome {
        Err(devworks_core::gateway::GatewayFailure::NoUseCase(
            "trusted native release confirmation ingress".into(),
        ))
    }
    /// Whether this host can delete a repository folder at all (its filesystem adapter performs
    /// destructive steps on this platform).
    fn repository_deletion_supported(&self) -> bool {
        false
    }
    /// What deleting a registered primary repository's folder would remove (SEC-04). It
    /// confers nothing.
    fn repository_deletion_preview(
        &self,
        _repository: &Id,
    ) -> Result<devworks_core::authority::deletion::DeletionPreview, String> {
        Err("Repository deletion is unavailable".into())
    }
    /// Trusted native user confirmation only: deletes the folder exactly as `reviewed` describes
    /// it, refused when anything it binds changed since the review.
    fn delete_repository(
        &self,
        _reviewed: &devworks_core::authority::deletion::DeletionPreview,
        _received: ControlEpoch,
    ) -> Result<devworks_core::authority::destructive::RemovalOutcome, String> {
        Err("Repository deletion is unavailable".into())
    }
    fn purge_client_publish(
        &self,
        _memory: crate::memory::Memory,
        _live: crate::project_purge::Live,
        _save: bool,
    ) -> Result<Option<Vec<devworks_core::ports::storage::ProjectPurgeClientScope>>, String> {
        Ok(None)
    }
    fn purge_client_acknowledge(
        &self,
        _scope: &devworks_core::ports::storage::ProjectPurgeClientScope,
    ) {
    }
    fn purge_client_freeze(&self, _project: &str, _frozen: bool) -> Result<(), String> {
        Err("Native project purge custody is unavailable".into())
    }
    /// Offers, history and state for the host-bound human's project Chat.
    /// Owned checkouts available for the selected project's hosted Chat.
    fn hosted_chat_worktrees(
        &self,
        _project: &ProjectId,
    ) -> Result<Vec<HostedChatWorktree>, String> {
        Ok(Vec::new())
    }
    /// Pre-prompt qualification of the exact worktree and installed runtime.
    fn probe_hosted_chat(
        &self,
        _project: ProjectId,
        _worktree: Id,
        _received: ControlEpoch,
    ) -> Result<HostedChatProbe, String> {
        Err("Hosted project Chat is unavailable.".into())
    }
    fn hosted_chat_models(
        &self,
        _project: &devworks_core::protocol::ProjectId,
    ) -> Result<Vec<devworks_core::protocol::records::HostedAgentSelection>, String> {
        Ok(Vec::new())
    }
    fn hosted_chat_history(
        &self,
        _project: &devworks_core::protocol::ProjectId,
        _after: Option<&devworks_core::ports::storage::SessionPosition>,
    ) -> Result<devworks_engine::hosted_agent::ChatPage, String> {
        Ok(devworks_engine::hosted_agent::ChatPage {
            sessions: Vec::new(),
            next: None,
        })
    }
    fn hosted_chat_state(
        &self,
        _session: &Id,
    ) -> Result<Option<devworks_engine::hosted_agent::ChatState>, String> {
        Ok(None)
    }
    fn steer_hosted_chat(
        &self,
        _steer: &devworks_engine::hosted_agent::ChatStop,
        _text: &str,
        _received: ControlEpoch,
    ) -> Result<(), String> {
        Err("Live Chat steering is unavailable.".into())
    }
    fn stop_hosted_chat(
        &self,
        _stop: &devworks_engine::hosted_agent::ChatStop,
        _received: ControlEpoch,
    ) -> Result<(), String> {
        Err("Hosted Chat is unavailable.".into())
    }
    /// Reads a durable reply for the host-bound human's conversation.
    fn workspace_reply_status(
        &self,
        _session: &Id,
    ) -> Result<Option<devworks_engine::WorkspaceReplyStatus>, String> {
        Ok(None)
    }
    /// Volatile host-owned response text, authorized against the current session on each read.
    /// This is not a transcript entry or a generic tool operation.
    fn text_preview(&self, _session: &Id) -> Result<Option<LiveTurn>, String> {
        Ok(None)
    }
    fn read_text_preview(
        &self,
        session: &Id,
        revisions: [u64; 2],
    ) -> Result<TextPreviewRead, String> {
        self.text_preview(session).map(|preview| TextPreviewRead {
            revisions,
            epoch: preview.as_ref().map(|turn| turn.context_epoch),
            outcome: PreviewOutcome::Current(preview),
        })
    }
    /// In-memory revisions used to coalesce preview reads on the frame loop.
    fn text_preview_revisions(&self, _session: &str) -> [u64; 2] {
        [0; 2]
    }
    /// Native window focus is host input, not an agent-controlled command argument.
    fn set_application_focus(&self, _focused: Option<bool>) {}
    /// Cached permission only; never opens an OS prompt on the frame loop.
    fn os_notification_permission(
        &self,
    ) -> devworks_core::ports::os_notifications::OsNotificationPermission {
        devworks_core::ports::os_notifications::OsNotificationPermission::Unavailable(
            "Native notifications are unavailable".into(),
        )
    }
    /// Called off the frame loop only after an explicit native user action.
    fn request_os_notification_permission(
        &self,
    ) -> devworks_core::ports::os_notifications::OsNotificationPermission {
        self.os_notification_permission()
    }
    /// Mints a workspace upload ticket for a file the user picked, dropped or pasted (user
    /// ingress only; the artifact service resolves and verifies it at `artifacts.save`).
    fn mint_workspace_upload(&self, file: &Path) -> Result<Id, String>;
    /// Mints a ticket for a user-selected or staged file. The save places the artifact in
    /// the ticket's project so its authorized agents can read it.
    fn mint_project_upload(
        &self,
        project: &devworks_core::protocol::ProjectId,
        file: &Path,
    ) -> Result<Id, String>;
    /// Keep-awake runtime health, distinct from the configured value (SET-02).
    fn keep_awake_health(&self) -> Health;
    /// "Queue state may have changed" hints.
    fn hints(&self) -> Option<watch::Receiver<u64>>;
    /// Registers the frame-loop waker hints call.
    fn set_waker(&self, waker: Waker);
    /// A fresh opaque token for request keys and query IDs.
    fn token(&self, prefix: &str) -> String;
    /// A directory for files the UI materializes before attaching them (pasted images).
    fn scratch_dir(&self) -> PathBuf;
    /// Stage native paste bytes under the stored session's scope before exposing a path.
    fn stage_pasted_image(&self, _session: Option<&Id>, _png: &[u8]) -> Result<PathBuf, String> {
        Err("pasted-image custody is not available here".into())
    }
    fn stage_project_text(
        &self,
        _project: Option<&devworks_core::protocol::ProjectId>,
        _extension: &str,
        _bytes: &[u8],
    ) -> Result<PathBuf, String> {
        Err("project text staging is not available here".into())
    }
    /// Reads at most `max` bytes of an `artifacts.read` stream handle through the artifact
    /// service's verified stream (re-authorized, liveness-checked, reader-held).
    fn read_stream(&self, stream: &Id, max: u64) -> Result<Vec<u8>, String>;
    /// Writes an `artifacts.export` stream to `destination` through the artifact service's
    /// shared export writer (stream re-authorization, human-only, destination preflight, never
    /// into application data). An existing file is replaced only with `overwrite`.
    fn write_export(
        &self,
        _stream: &Id,
        _destination: &std::path::Path,
        _overwrite: bool,
    ) -> Result<(), String> {
        Err("exports are not available here".into())
    }
    /// Probes package runtimes and refreshes the signed package indexes (blocking; off the UI
    /// thread).
    fn refresh_packages(&self) -> Result<(), String> {
        Err("packages are not available here".into())
    }
    /// Downloads the bundle a verified index offers into the UI staging directory (verified
    /// against the signed digests) and returns its path.
    fn fetch_index_bundle(&self, _package: &str, _digest: &str) -> Result<PathBuf, String> {
        Err("packages are not available here".into())
    }
    fn package_views(
        &self,
        _package: &str,
        _digest: &str,
    ) -> Result<devworks_engine::package_host::native_ui::NativeViews, String> {
        Err("package views are not available here".into())
    }
    fn load_package_view_data(
        &self,
        _package: &str,
        _digest: &str,
        _view: &str,
        _form: &serde_json::Value,
    ) -> Result<devworks_engine::package_host::native_ui::ViewData, String> {
        Err("package view data is not available here".into())
    }
    fn prepare_package_view_action(
        &self,
        _package: &str,
        _digest: &str,
        _view: &str,
        _action: &str,
        _form: &serde_json::Value,
    ) -> Result<devworks_core::protocol::provider::ArtifactRef, String> {
        Err("package view actions are not available here".into())
    }
    fn generate_repository_documentation(
        &self,
        _run: &Id,
        _project: &devworks_core::protocol::ProjectId,
        _binding: &devworks_core::protocol::records::AnalysisViewBinding,
        _revision: &devworks_core::protocol::Revision,
        _delivery: devworks_core::protocol::records::RepositoryDocsDelivery,
    ) -> Result<String, String> {
        Err("Repository documentation generation is unavailable".into())
    }
    /// The index source configuration of the workspace (or a project) section, read for the
    /// form that edits it through `indexing.configure_sources` (none without indexing).
    fn index_sources(
        &self,
        _project: Option<&str>,
    ) -> Result<devworks_core::ports::storage::StoredSourceConfig, String> {
        Err("repository indexing is not available".into())
    }
    /// The native maintenance capabilities a scheduled job may run in this build (only those
    /// with a registered use case; none are advertised otherwise).
    fn native_job_capabilities(&self) -> Vec<devworks_core::protocol::helpers::NativeCapability> {
        Vec::new()
    }
    /// Human-only retained AES key utility. The returned value is transient and redacted.
    fn generate_database_encryption_key(&self) -> Result<Secret, String> {
        Err("Encryption key generation is unavailable".into())
    }
    /// Human-only purpose-bound database password intake; only its opaque handle enters commands.
    fn stage_database_password(&self, _password: Secret) -> Result<Id, String> {
        Err("Database credential intake is unavailable".into())
    }
    /// Stages the user's provider API key without putting raw bytes in a frame or receipt.
    fn stage_api_key(&self, _key: Secret) -> Result<Id, String> {
        Err("credential entry is not available".into())
    }
    /// The executable and active data root for the local Settings copy action.
    fn incoming_mcp_stdio_paths(&self) -> Option<(PathBuf, PathBuf)> {
        None
    }

    /// Only the human Settings action can request protected manual client pairing.
    fn provision_inbound_mcp_credential(
        &self,
        _client: &Id,
        _revision: &devworks_core::protocol::Revision,
    ) -> Result<Secret, String> {
        Err("Incoming MCP pairing is unavailable".into())
    }
    fn stage_mcp_api_key(&self, _key: Secret) -> Result<Id, String> {
        Err("MCP credential entry is not available".into())
    }
    /// Deletes the stored secrets of MCP handles that no saved server references any more.
    fn release_mcp_credentials(&self, _handles: Vec<Id>) -> Result<(), String> {
        Ok(())
    }
    /// Attaches the `code#state` value the user pasted to their open browser sign-in, for the
    /// `CompleteSignIn` command that follows (user ingress only; kept in memory).
    fn submit_sign_in_code(&self, _flow: &Id, _pasted: Secret) -> Result<(), String> {
        Err("sign-in is not available".into())
    }
    /// Writes a settings credential the user typed (a `{"secretRef": ...}` setting such as the web
    /// search key) into the OS secret store and returns its reference (user ingress only).
    fn stage_setting_secret(&self, _value: Secret) -> Result<String, String> {
        Err("credential entry is not available".into())
    }
    /// The secret facility in use, whether credentials are kept for this session only, and
    /// whether it refused its last request (structured, never parsed from a message).
    fn secret_store(&self) -> SecretStoreStatus {
        SecretStoreStatus {
            name: "unavailable".into(),
            session_only: false,
            unavailable: None,
        }
    }
    /// The user's explicit choice to keep credentials in memory for this session only (when
    /// the OS facility is unavailable). Never a silent plaintext disk fallback.
    fn use_session_only_secrets(&self) -> Result<(), String> {
        Err("session-only credentials are not available".into())
    }
}

/// The secret facility as Settings shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SecretStoreStatus {
    /// The facility's name (for example "macOS Keychain").
    pub name: String,
    /// Credentials are kept in memory for this session only.
    pub session_only: bool,
    /// Why the facility refused its last request (locked, missing or denied), until a request
    /// succeeds: staging a key, a sign-in exchange, a refresh or a credential read.
    pub unavailable: Option<String>,
}

/// Who is waiting for a reply. Equal slots supersede each other. Each variant holds one
/// screen's slot type and serializes as that value alone, so a persisted slot is the bare
/// variant name (or `{"Name": value}`) its screen's enum declares; those names stay unique
/// across every screen's slot type and never change.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum Slot {
    Help(crate::help_ops::HelpSlot),
    Usage(crate::usage_ops::UsageSlot),
    Graph(crate::graph_ops::GraphSlot),
    Databases(crate::databases_ops::DatabasesSlot),
    Imports(crate::shell::work_imports::WorkImportsSlot),
    Instructions(crate::instructions_ops::InstructionsSlot),
    Conventions(crate::conventions_ops::ConventionsSlot),
    Artifacts(crate::artifacts_screen::ArtifactsSlot),
    Resources(crate::artifacts_screen::ResourcesSlot),
    Agents(crate::agents_screen::AgentsSlot),
    Browser(crate::artifacts_screen::BrowserSlot),
    Projects(crate::projects_ops::ProjectsSlot),
    Indexing(crate::indexing_ops::IndexingSlot),
    Watch(crate::watch_ops::WatchSlot),
    Chat(crate::chat::ChatSlot),
    Jobs(crate::jobs_ops::JobsSlot),
    Decisions(crate::decision_ops::DecisionsSlot),
    Work(crate::work_ops::WorkSlot),
    Settings(crate::settings_ops::SettingsSlot),
    Updates(crate::shell::updates::UpdateSlot),
    AddOns(crate::addons_ops::AddonsSlot),
    Knowledge(crate::knowledge_ops::KnowledgeSlot),
    Dreaming(crate::dreaming_screen::DreamingSlot),
    Evals(crate::evals_screen::EvalsSlot),
    Purge(crate::purge_ops::PurgeSlot),
}
impl Slot {
    /// The screen whose replies this slot waits for.
    pub fn screen(&self) -> crate::screen::ScreenId {
        use crate::screen::ScreenId;
        match self {
            Self::Help(_) => ScreenId::Help,
            Self::Usage(_) => ScreenId::Usage,
            Self::Graph(_) => ScreenId::Graph,
            Self::Databases(_) => ScreenId::Databases,
            Self::Imports(_) => ScreenId::Imports,
            Self::Instructions(_) => ScreenId::Instructions,
            Self::Conventions(_) => ScreenId::Conventions,
            Self::Artifacts(_) => ScreenId::Artifacts,
            Self::Resources(_) => ScreenId::Resources,
            Self::Agents(_) => ScreenId::Agents,
            Self::Browser(_) => ScreenId::Browser,
            Self::Projects(_) => ScreenId::Projects,
            Self::Indexing(_) => ScreenId::Indexing,
            Self::Watch(_) => ScreenId::Watchers,
            Self::Chat(_) => ScreenId::Chat,
            Self::Jobs(_) => ScreenId::Jobs,
            Self::Decisions(_) => ScreenId::Decisions,
            Self::Work(_) => ScreenId::Work,
            Self::Settings(_) | Self::Updates(_) => ScreenId::Settings,
            Self::AddOns(_) => ScreenId::AddOns,
            Self::Knowledge(_) => ScreenId::Knowledge,
            Self::Dreaming(_) => ScreenId::Dreaming,
            Self::Evals(_) => ScreenId::Evals,
            Self::Purge(_) => ScreenId::Purge,
        }
    }
}

/// `From<$slot> for Slot` and `TryFrom<Slot> for $slot` for a screen's slot type held by the
/// `Slot::$variant` variant.
macro_rules! screen_slot {
    ($slot:ty, $variant:ident) => {
        impl From<$slot> for $crate::backend::Slot {
            fn from(slot: $slot) -> Self {
                $crate::backend::Slot::$variant(slot)
            }
        }
        impl TryFrom<$crate::backend::Slot> for $slot {
            type Error = $crate::backend::Slot;
            fn try_from(slot: $crate::backend::Slot) -> Result<Self, $crate::backend::Slot> {
                match slot {
                    $crate::backend::Slot::$variant(slot) => Ok(slot),
                    other => Err(other),
                }
            }
        }
    };
}
pub(crate) use screen_slot;

/// A finished request.
pub enum Reply {
    OsNotificationPermission(devworks_core::ports::os_notifications::OsNotificationPermission),
    Query(QueryOutcome),
    Command(CommandOutcome),
    /// A request that ran several steps (attachment storage) or local work (preview decoding).
    Task(Result<TaskOutput, String>),
}

/// The output of a multi-step task.
pub enum TaskOutput {
    ReleaseArtifact(devworks_core::protocol::provider::ArtifactRef),
    /// The credential is already in SecretStore. Value is an opaque reference or null.
    SettingSecret {
        frame: Vec<u8>,
        key: String,
        value: serde_json::Value,
    },
    WorkspaceArchive(Box<crate::settings_screen::archives::Status>),
    LocalSnapshots(crate::settings_screen::local_snapshots::View),
    AppUpdateStatus(Box<devworks_core::services::update::UpdateStatus>),
    BuildEvaluationEstimate(Box<((Id, BuildEvaluationInput), EvalSuiteRunEstimate)>),
    DreamingEvaluationEstimate(Box<(DreamingComparison, EvalSuiteRunEstimate)>),
    WorkspaceBackupFolder(Id, i64),
    WorkspaceEffectObserved(bool),
    /// A prepared command frame (attachment, provider or package), not admitted yet.
    Prepared {
        frame: Vec<u8>,
    },
    /// A downloaded bundle stays owned until its artifact-save command is confirmed.
    PackagePrepared {
        frame: Vec<u8>,
        download: crate::addons::PreparedDownload,
    },
    /// An attachment's `artifacts.save` outcome with the exact frame it submitted (an unknown
    /// outcome is confirmed by resubmitting that frame, never a new one).
    Stored {
        outcome: CommandOutcome,
        frame: Vec<u8>,
    },
    /// A decoded preview image (RGBA, unmultiplied).
    Preview {
        size: [usize; 2],
        rgba: Vec<u8>,
    },
    /// The saved status of a workspace reply.
    WorkspaceReplyStatus(Option<devworks_engine::WorkspaceReplyStatus>),
    HostedChatWorktrees(Vec<HostedChatWorktree>),
    HostedChatProbe(HostedChatProbe),
    HostedProviderAccount(HostedProviderAccount),
    HostedChatModels(Vec<devworks_core::protocol::records::HostedAgentSelection>),
    HostedChatHistory(devworks_engine::hosted_agent::ChatPage),
    HostedChatState(Option<devworks_engine::hosted_agent::ChatState>),
    HostedChatStopRequested,
    HostedChatSteered(String),
    CurrentSummary(Box<crate::chat::current::Summary>),
    /// The result of an authorized volatile provider response lookup.
    TextPreview(TextPreviewRead),
    /// Exact original document text or a completed local export.
    DocumentSource(Option<String>),
    /// Exact native document versions still visible in the panel scope.
    DocumentAccess(Vec<Id>),
    /// A bounded convention editor or transfer task.
    Convention(crate::conventions_ops::TaskResult),
    /// Instruction text read or a staged draft (Roles and skills).
    Instruction(crate::instructions_ops::TaskResult),
    DreamingReport(String),
    /// Native host state was refreshed or updated.
    Refreshed,
    /// An artifact's preview for the Artifacts screen.
    ArtifactPreview(crate::artifacts_screen::PreviewView),
    /// An artifact's verified bytes were written to the named file.
    ArtifactExported(std::path::PathBuf),
    PackageViews {
        views: devworks_engine::package_host::native_ui::NativeViews,
        images: std::collections::BTreeMap<String, eframe::egui::ColorImage>,
    },
    PackageViewData(devworks_engine::package_host::native_ui::ViewData),
    /// The text of an MCP resource or prompt a person opened in Settings.
    McpContent(String),
    WorkImportReport(String),
    AnalysisEvidence(String),
    EvalRegression(serde_json::Value),
    EvalTaskEconomics(serde_json::Value),
    Optimization(serde_json::Value),
    EvalOpportunities(Vec<devworks_core::services::evals::opportunities::Opportunity>),
    RepositoryDocumentation(String),
    EvalRollback(EvalRollbackOutcome),
    SystemOneCompletion(Box<Option<devworks_core::protocol::results::OperationCompletion>>),
    IncomingMcp {
        status: Box<devworks_core::protocol::records::McpInboundStatus>,
        clients: Vec<devworks_core::protocol::records::McpClientAccess>,
        stdio_paths: Option<(PathBuf, PathBuf)>,
    },
    /// What deleting a repository's folder would remove, for the person to review.
    RepositoryDeletionPreview(Box<devworks_core::authority::deletion::DeletionPreview>),
    /// The outcome of a confirmed repository folder deletion.
    RepositoryDeleted(devworks_core::authority::destructive::RemovalOutcome),
    /// The coordinator conversation was told which screen the user is on.
    ScreenContextNoticed,
    /// The text of a host notice in a transcript (its artifact version ID, the text).
    NoticeText(String, String),
    /// A pasted image staged as a file under the store's custody.
    PastedImage(PathBuf),
    /// The workspace section's index source configuration.
    IndexSources(devworks_core::ports::storage::StoredSourceConfig),
}

type Job = Box<dyn FnOnce(&dyn Backend) -> Reply + Send>;

/// Identical resubmissions of a command whose outcome came back unknown, before the shell
/// reports it as not confirmed.
pub const UNKNOWN_RESUBMISSIONS: usize = 3;

/// Whether a command's outcome is not known (a lost acknowledgment).
pub fn is_unknown(outcome: &CommandOutcome) -> bool {
    matches!(outcome, Ok(CommandReply::CommandStatusUnknown { .. }))
}

/// Admits `frame`; while its outcome is unknown, resubmits the **identical** frame (same
/// request key and fingerprint) up to [`UNKNOWN_RESUBMISSIONS`] times. The gateway replays the
/// recorded receipt of a command that committed, and decides one that did not, so a
/// resubmission never duplicates an effect. A fresh request key is never used for a retry.
pub fn resolve_command(backend: &dyn Backend, operation: &str, frame: &[u8]) -> CommandOutcome {
    resolve_dispatched(
        backend,
        &CommandDispatch::Generic,
        operation,
        frame,
        ControlEpoch::UNKNOWN,
    )
}

/// [`resolve_command`] for a `sessions.append_screen_context` frame, admitted as the host
/// ([`Backend::append_screen_context`]).
pub fn resolve_screen_context(backend: &dyn Backend, frame: &[u8]) -> CommandOutcome {
    resolve_with(
        backend,
        &CommandDispatch::Generic,
        "sessions.append_screen_context",
        frame,
        || backend.append_screen_context(frame),
    )
}

/// `received` is the desktop control state when the UI received the interaction (it matters
/// only to the human-only dispatches).
fn resolve_dispatched(
    backend: &dyn Backend,
    dispatch: &CommandDispatch,
    operation: &str,
    frame: &[u8],
    received: ControlEpoch,
) -> CommandOutcome {
    resolve_with(backend, dispatch, operation, frame, || match dispatch {
        CommandDispatch::Generic => backend.command(operation, frame),
        CommandDispatch::Project(project) => backend.command_in_project(project, operation, frame),
        CommandDispatch::HumanDecision => backend.human_decision(frame, received),
        CommandDispatch::HomeReplyOptions => backend.append_home_reply(frame, received),
        CommandDispatch::ProjectPurge => backend.confirm_project_purge(frame, received),
        CommandDispatch::HostedDelegation => backend.confirm_hosted_delegation(frame, received),
        CommandDispatch::WorkspaceArchive => {
            backend.workspace_archive_command(operation, frame, received)
        }
        CommandDispatch::Release => backend.confirm_release(operation, frame, received),
    })
}

/// Admits `frame` through `invoke`, resubmitting it identically while its outcome is unknown.
/// A held receipt is resolved through the same project lineage as `dispatch`.
fn resolve_with(
    backend: &dyn Backend,
    dispatch: &CommandDispatch,
    operation: &str,
    frame: &[u8],
    invoke: impl Fn() -> CommandOutcome,
) -> CommandOutcome {
    let mut outcome = invoke();
    for _ in 0..UNKNOWN_RESUBMISSIONS {
        if !is_unknown(&outcome) {
            break;
        }
        outcome = invoke();
    }
    // An older command envelope cannot carry the current terminal representation.
    // Resolve only an explicit receipt hold, under the exact original fingerprint.
    if matches!(
        &outcome,
        Ok(CommandReply::Rejected {
            code: devworks_core::protocol::Rejection::UnsupportedSchema,
            retry: devworks_core::protocol::RetryAdvice::ResolveReceipt,
            ..
        })
    ) && let Ok(decoded) = devworks_core::admission::decode(
        devworks_core::admission::Selection {
            operation,
            mode: devworks_core::registry::Mode::Command,
        },
        frame,
    ) && let devworks_core::admission::CallerKey::Command(request_key) = decoded.key
    {
        let lookup = receipt_lookup(backend, &request_key);
        let inspected = match dispatch {
            CommandDispatch::Project(project) => {
                backend.query_in_project(project, "history.command_receipt", &lookup)
            }
            _ => backend.query("history.command_receipt", &lookup),
        };
        if let Ok(devworks_core::protocol::results::DomainQueryReply::Result {
            result:
                devworks_core::protocol::results::OperationResult::HistoryCommandReceipt { value },
            ..
        }) = inspected
            && value.request_key == request_key
            && let Some(purged) = value.purged
            && purged.request_digest.as_str() == decoded.fingerprint.as_str()
        {
            return Ok(CommandReply::ReceiptPurged {
                protocol: devworks_core::protocol::Protocol::Draft1,
                request_key,
                outcome: purged,
            });
        }
    }

    outcome
}

/// The `history.command_receipt` query that resolves the receipt held for `request_key`.
pub(crate) fn receipt_lookup(
    backend: &dyn Backend,
    request_key: &devworks_core::protocol::RequestKey,
) -> Vec<u8> {
    use crate::frame::{self, Negotiate};
    use devworks_core::operations::{OperationInput, history};
    use devworks_core::protocol::{Query, QueryRequest};
    frame::with(backend, Negotiate::Latest, || {
        Some(OperationInput::History(history::Input::CommandReceipt(
            QueryRequest {
                protocol: frame::protocol(),
                query_id: frame::text(&backend.token("purged-receipt"))?,
                query: Query::Receipt {
                    request_key: request_key.clone(),
                },
            },
        )))
    })
}

/// The host ingress chosen by the native interaction, retained with exact retry frames.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CommandDispatch {
    #[default]
    Generic,
    Project(ProjectId),
    HumanDecision,
    HomeReplyOptions,
    ProjectPurge,
    HostedDelegation,
    WorkspaceArchive,
    Release,
}

struct PendingQuery {
    operation: &'static str,
    project: Option<ProjectId>,
    frame: Vec<u8>,
    options: Option<devworks_core::ports::storage::ReadOptions>,
}

struct Pending {
    slot: Slot,
    ticket: u64,
    label: String,
    started: Instant,
    show_activity: bool,
    /// A command's operation and exact frame, kept until its outcome is known.
    command: Option<(&'static str, Vec<u8>, CommandDispatch)>,
    query: Option<PendingQuery>,
}

/// Whether the core registry binds `operation` in command mode: every such operation is
/// restorable, so a command the shell adds later is never dropped at relaunch.
fn registered_command(operation: &str) -> Option<&'static str> {
    devworks_core::registry::find(operation)
        .filter(|d| {
            d.modes
                .iter()
                .any(|m| m.mode == devworks_core::registry::Mode::Command)
        })
        .map(|d| d.name)
}

/// A command whose outcome is still not known after its resubmissions.
#[derive(Clone, Debug)]
pub struct Unresolved {
    pub slot: Slot,
    pub label: String,
    operation: &'static str,
    frame: Vec<u8>,
    pub dispatch: CommandDispatch,
}
impl Unresolved {
    pub fn operation(&self) -> &'static str {
        self.operation
    }
    pub fn frame(&self) -> &[u8] {
        &self.frame
    }
    /// One kept across a restart; `None` for an operation the shell does not admit.
    pub fn restored(slot: Slot, label: String, operation: &str, frame: Vec<u8>) -> Option<Self> {
        Self::restored_dispatch(slot, label, operation, frame, CommandDispatch::Generic)
    }
    pub fn restored_dispatch(
        slot: Slot,
        label: String,
        operation: &str,
        frame: Vec<u8>,
        dispatch: CommandDispatch,
    ) -> Option<Self> {
        let operation = registered_command(operation)?;
        if dispatch == CommandDispatch::HumanDecision
            && operation != "approvals.record_human_decision"
        {
            return None;
        }
        if dispatch == CommandDispatch::HomeReplyOptions && operation != "sessions.append_message" {
            return None;
        }
        if dispatch == CommandDispatch::ProjectPurge && operation != "projects.purge" {
            return None;
        }
        if dispatch == CommandDispatch::HostedDelegation && operation != "settings.save_revision" {
            return None;
        }
        if matches!(dispatch, CommandDispatch::Project(_))
            && !matches!(
                operation,
                "documents.import"
                    | "documents.index"
                    | "documents.retry"
                    | "documents.disable_retrieval"
                    | "documents.remove_index"
                    | "indexing.cancel"
            )
        {
            return None;
        }
        if dispatch == CommandDispatch::Release
            && !matches!(operation, "releases.publish" | "releases.deploy")
        {
            return None;
        }
        // Restored disk state can resolve an existing receipt, but cannot create
        // a new native Human confirmation. A missing original receipt requires
        // another explicit review; a dispatch flag is never consent.
        let dispatch = if matches!(
            dispatch,
            CommandDispatch::HomeReplyOptions
                | CommandDispatch::ProjectPurge
                | CommandDispatch::HostedDelegation
                | CommandDispatch::WorkspaceArchive
                | CommandDispatch::Release
        ) {
            CommandDispatch::Generic
        } else {
            dispatch
        };
        Some(Self {
            slot,
            label,
            operation,
            frame,
            dispatch,
        })
    }
}

struct Shared {
    in_flight: Mutex<usize>,
    idle: Condvar,
    /// Worker threads still running (a guard decrements it on exit, panics included).
    alive: Mutex<usize>,
    exited: Condvar,
}

/// Decrements [`Shared::alive`] when a worker thread ends, however it ends.
struct Alive(Arc<Shared>);
impl Drop for Alive {
    fn drop(&mut self) {
        let mut n = self.0.alive.locked();
        *n = n.saturating_sub(1);
        self.0.exited.notify_all();
    }
}

/// Longest wait for request workers when the client is dropped. A request stuck in the
/// operating system (for example a read that never returns) must not keep the app from
/// exiting: after this bound its thread is detached and ends with the process.
pub const WORKER_JOIN_BOUND: Duration = Duration::from_secs(15);

/// A long-running request as the status surface shows it (UI-06).
#[derive(Clone, Debug)]
pub struct Activity {
    pub label: String,
    pub elapsed: Duration,
    pub show_activity: bool,
}

/// Runs requests on worker threads and returns their replies to the frame loop.
pub struct Client {
    purge_reviewing: bool,
    background_refresh: bool,
    backend: Arc<dyn Backend>,
    jobs: Sender<(u64, Job)>,
    /// Network-bound tasks, served by their own workers (see [`Client::network_task`]).
    network_jobs: Sender<(u64, Job)>,
    replies: Receiver<(u64, Reply)>,
    reply_tx: Sender<(u64, Reply)>,
    pending: Vec<Pending>,
    latest: HashMap<Slot, u64>,
    next: u64,
    shared: Arc<Shared>,
    waker: Arc<Mutex<Option<Waker>>>,
    open: bool,
    unresolved: Vec<Unresolved>,
    workers: Vec<std::thread::JoinHandle<()>>,
    join_bound: Duration,
}

/// Worker threads for store queries, commands and local tasks; requests rarely contend, but an
/// attachment upload must not hold up a settings read.
const WORKERS: usize = 3;
/// Worker threads for tasks that wait on the network (package indexes, add-on downloads, MCP
/// servers). They have their own queue, so slow remote calls never hold a store worker.
const NETWORK_WORKERS: usize = 2;

impl Client {
    pub fn new(backend: Arc<dyn Backend>) -> Self {
        let (jobs, job_rx) = channel::<(u64, Job)>();
        let (network_jobs, network_rx) = channel::<(u64, Job)>();
        let (reply_tx, replies) = channel::<(u64, Reply)>();
        let job_rx = Arc::new(Mutex::new(job_rx));
        let network_rx = Arc::new(Mutex::new(network_rx));
        let shared = Arc::new(Shared {
            in_flight: Mutex::new(0),
            idle: Condvar::new(),
            alive: Mutex::new(0),
            exited: Condvar::new(),
        });
        let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
        let mut workers = Vec::with_capacity(WORKERS + NETWORK_WORKERS);
        let pools = std::iter::repeat_n(("request", &job_rx), WORKERS).chain(std::iter::repeat_n(
            ("network", &network_rx),
            NETWORK_WORKERS,
        ));
        for (n, (pool, queue)) in pools.enumerate() {
            let (rx, tx, be, sh, wk) = (
                queue.clone(),
                reply_tx.clone(),
                backend.clone(),
                shared.clone(),
                waker.clone(),
            );
            *shared.alive.locked() += 1;
            let guard = Alive(shared.clone());
            let spawned = std::thread::Builder::new()
                .name(format!("devworks-ui-{pool}-{n}"))
                .spawn(move || {
                    let _alive = guard;
                    loop {
                        let next = rx.locked().recv();
                        let Ok((ticket, job)) = next else { return };
                        let reply =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&*be)))
                                .unwrap_or_else(|_| {
                                    Reply::Task(Err("the request panicked".into()))
                                });
                        let _ = tx.send((ticket, reply));
                        {
                            let mut n = sh.in_flight.locked();
                            *n = n.saturating_sub(1);
                            sh.idle.notify_all();
                        }
                        if let Some(w) = wk.locked().as_ref() {
                            w();
                        }
                    }
                });
            // A worker that could not start already dropped its guard with the closure.
            if let Ok(handle) = spawned {
                workers.push(handle);
            }
        }
        Self {
            purge_reviewing: false,
            background_refresh: false,
            backend,
            jobs,
            network_jobs,
            replies,
            reply_tx,
            pending: Vec::new(),
            latest: HashMap::new(),
            next: 0,
            shared,
            waker,
            open: true,
            unresolved: Vec::new(),
            workers,
            join_bound: WORKER_JOIN_BOUND,
        }
    }

    /// Changes how long dropping the client waits for its workers (tests).
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_join_bound(&mut self, bound: Duration) {
        self.join_bound = bound;
    }

    pub fn set_purge_reviewing(&mut self, reviewing: bool) {
        self.purge_reviewing = reviewing;
    }
    pub fn backend(&self) -> &Arc<dyn Backend> {
        &self.backend
    }

    /// Registers the frame-loop waker for replies and runtime hints.
    pub fn set_waker(&self, make: impl Fn() -> Waker) {
        *self.waker.locked() = Some(make());
        self.backend.set_waker(make());
    }

    /// Whether new requests are admitted (closed once shutdown begins).
    pub fn is_open(&self) -> bool {
        self.open
    }
    /// Stops admitting new requests (shutdown: Quiescing).
    pub fn close(&mut self) {
        self.open = false;
    }

    fn submit(
        &mut self,
        slot: Slot,
        label: &str,
        job: Job,
        command: Option<(&'static str, Vec<u8>, CommandDispatch)>,
    ) -> Option<u64> {
        self.submit_to(false, slot, label, job, command)
    }

    fn submit_to(
        &mut self,
        network: bool,
        slot: Slot,
        label: &str,
        job: Job,
        command: Option<(&'static str, Vec<u8>, CommandDispatch)>,
    ) -> Option<u64> {
        if !self.open {
            return None;
        }
        self.next += 1;
        let ticket = self.next;
        self.latest.insert(slot.clone(), ticket);
        let chat_poll = matches!(
            &slot,
            Slot::Chat(
                crate::chat::ChatSlot::TextPreview(..)
                    | crate::chat::ChatSlot::WorkspaceReplyStatus(_)
            )
        );
        let show_activity = command.is_some() || !(self.background_refresh || chat_poll);
        self.pending.push(Pending {
            slot,
            ticket,
            label: label.to_owned(),
            started: Instant::now(),
            show_activity,
            command,
            query: None,
        });
        *self.shared.in_flight.locked() += 1;
        let queue = if network {
            &self.network_jobs
        } else {
            &self.jobs
        };
        if queue.send((ticket, job)).is_err() {
            // No worker could start: report the request as failed rather than leave it pending.
            let mut n = self.shared.in_flight.locked();
            *n = n.saturating_sub(1);
            let _ = self.reply_tx.send((
                ticket,
                Reply::Task(Err("no request worker is running".into())),
            ));
        }
        Some(ticket)
    }

    /// Submits a query; `false` when the client is closed and nothing was submitted.
    pub fn query(
        &mut self,
        slot: Slot,
        label: &str,
        operation: &'static str,
        frame: Vec<u8>,
    ) -> bool {
        self.query_in(None, slot, label, operation, frame)
    }

    pub(crate) fn query_in(
        &mut self,
        project: Option<ProjectId>,
        slot: Slot,
        label: &str,
        operation: &'static str,
        frame: Vec<u8>,
    ) -> bool {
        let scope = project.clone();
        let kept = frame.clone();
        let ticket = self.submit(
            slot,
            label,
            Box::new(move |b| {
                Reply::Query(match &project {
                    Some(project) => b.query_in_project(project, operation, &frame),
                    None => b.query(operation, &frame),
                })
            }),
            None,
        );
        if let Some(ticket) = ticket
            && let Some(p) = self.pending.iter_mut().find(|p| p.ticket == ticket)
        {
            p.query = Some(PendingQuery {
                operation,
                project: scope,
                frame: kept,
                options: None,
            });
        }
        ticket.is_some()
    }

    pub fn query_cancellable(
        &mut self,
        slot: Slot,
        label: &str,
        operation: &'static str,
        frame: Vec<u8>,
        options: devworks_core::ports::storage::ReadOptions,
    ) -> bool {
        let kept = frame.clone();
        let kept_options = options.clone();
        let ticket = self.submit(
            slot,
            label,
            Box::new(move |b| Reply::Query(b.query_cancellable(operation, &frame, &options))),
            None,
        );
        if let Some(ticket) = ticket
            && let Some(p) = self.pending.iter_mut().find(|p| p.ticket == ticket)
        {
            p.query = Some(PendingQuery {
                operation,
                project: None,
                frame: kept,
                options: Some(kept_options),
            });
        }
        ticket.is_some()
    }

    /// Admits a command through [`resolve_command`]. If its outcome is still unknown, the exact
    /// frame is kept as [`Unresolved`] until [`Self::resubmit`] confirms it.
    ///
    /// Returns whether it was submitted now (`false`: the client is closed, and the command is
    /// kept unresolved).
    pub fn command(
        &mut self,
        slot: Slot,
        label: &str,
        operation: &'static str,
        frame: Vec<u8>,
    ) -> bool {
        self.command_in(None, slot, label, operation, frame)
    }

    pub(crate) fn command_in(
        &mut self,
        project: Option<ProjectId>,
        slot: Slot,
        label: &str,
        operation: &'static str,
        frame: Vec<u8>,
    ) -> bool {
        let dispatch = project.map_or(CommandDispatch::Generic, CommandDispatch::Project);
        self.dispatched_command(slot, label, operation, frame, dispatch)
    }

    /// Called only by the native approval decision controls, never generic command dispatch.
    pub fn human_decision(&mut self, slot: Slot, label: &str, frame: Vec<u8>) -> bool {
        self.dispatched_command(
            slot,
            label,
            "approvals.record_human_decision",
            frame,
            CommandDispatch::HumanDecision,
        )
    }

    /// Called only after the user reviews and confirms the exact purge manifest.
    pub fn confirm_project_purge(&mut self, slot: Slot, label: &str, frame: Vec<u8>) -> bool {
        self.dispatched_command(
            slot,
            label,
            "projects.purge",
            frame,
            CommandDispatch::ProjectPurge,
        )
    }

    pub fn confirm_hosted_delegation(&mut self, slot: Slot, label: &str, frame: Vec<u8>) -> bool {
        self.dispatched_command(
            slot,
            label,
            "settings.save_revision",
            frame,
            CommandDispatch::HostedDelegation,
        )
    }

    pub fn workspace_archive(
        &mut self,
        slot: Slot,
        label: &str,
        operation: &'static str,
        frame: Vec<u8>,
    ) -> bool {
        self.dispatched_command(
            slot,
            label,
            operation,
            frame,
            CommandDispatch::WorkspaceArchive,
        )
    }

    pub fn confirm_release(&mut self, slot: Slot, operation: &'static str, frame: Vec<u8>) -> bool {
        self.dispatched_command(
            slot,
            "Submitting delivery action",
            operation,
            frame,
            CommandDispatch::Release,
        )
    }

    pub(crate) fn append_home_reply(
        &mut self,
        slot: Slot,
        label: &str,
        frame: Vec<u8>,
        received: ControlEpoch,
    ) -> bool {
        self.dispatched_command_received(
            slot,
            label,
            "sessions.append_message",
            frame,
            CommandDispatch::HomeReplyOptions,
            received,
        )
    }

    fn dispatched_command(
        &mut self,
        slot: Slot,
        label: &str,
        operation: &'static str,
        frame: Vec<u8>,
        dispatch: CommandDispatch,
    ) -> bool {
        // Captured as the UI receives the interaction, before any worker runs it.
        let received = self.backend.control_epoch();
        self.dispatched_command_received(slot, label, operation, frame, dispatch, received)
    }

    fn dispatched_command_received(
        &mut self,
        slot: Slot,
        label: &str,
        operation: &'static str,
        frame: Vec<u8>,
        dispatch: CommandDispatch,
        received: ControlEpoch,
    ) -> bool {
        if self.purge_reviewing && !matches!(operation, "projects.prepare_purge" | "projects.purge")
        {
            return false;
        }
        // A slot holding an unresolved command keeps it until `resubmit_unresolved` settles
        // that exact frame: a new request would replace it, and could commit a second time.
        if self.unresolved.iter().any(|u| u.slot == slot) {
            return false;
        }
        let kept = frame.clone();
        let live_dispatch = dispatch.clone();
        // A disk or manual retry never authorizes new protected options. Only this live job
        // may resubmit its exact frame under the original Send epoch.
        let dispatch = if dispatch == CommandDispatch::HomeReplyOptions {
            CommandDispatch::Generic
        } else {
            dispatch
        };
        let job: Job = Box::new(move |b| {
            Reply::Command(resolve_dispatched(
                b,
                &live_dispatch,
                operation,
                &frame,
                received,
            ))
        });
        if self
            .submit(
                slot.clone(),
                label,
                job,
                Some((operation, kept.clone(), dispatch.clone())),
            )
            .is_some()
        {
            self.unresolved.retain(|u| u.slot != slot);
            return true;
        } else if !self.unresolved.iter().any(|u| u.slot == slot) {
            // Closed: nothing ran, so an unknown outcome stays unresolved (never dropped).
            self.unresolved.push(Unresolved {
                slot,
                label: label.to_owned(),
                operation,
                frame: kept,
                dispatch,
            });
        }
        false
    }

    /// Keeps an unresolved command restored from a previous run.
    pub fn keep_unresolved(&mut self, u: Unresolved) {
        self.unresolved.retain(|k| k.slot != u.slot);
        self.unresolved.push(u);
    }

    /// Commands whose outcome is still not known.
    pub fn unresolved(&self) -> &[Unresolved] {
        &self.unresolved
    }

    /// Every command whose outcome is not known: the unresolved ones and those still running
    /// (newest per slot). A close keeps these, so the next launch confirms each exact frame.
    pub fn unconfirmed(&self) -> Vec<Unresolved> {
        let mut out = self.unresolved.clone();
        for p in self.pending.iter().rev() {
            if let Some((operation, frame, dispatch)) = &p.command
                && !out.iter().any(|u| u.slot == p.slot)
            {
                out.push(Unresolved {
                    slot: p.slot.clone(),
                    label: p.label.clone(),
                    operation,
                    frame: frame.clone(),
                    dispatch: dispatch.clone(),
                });
            }
        }
        out
    }

    /// Resubmits every unresolved command with its identical frame.
    pub fn resubmit_unresolved(&mut self) {
        for u in std::mem::take(&mut self.unresolved) {
            self.dispatched_command(u.slot, &u.label, u.operation, u.frame, u.dispatch);
        }
    }

    /// Explicit native permission interaction, off the GUI frame loop.
    pub fn request_notification_permission(&mut self) -> bool {
        self.submit(
            crate::decision_ops::DecisionsSlot::OsNotificationPermission.into(),
            "Requesting native notification permission",
            Box::new(|b| Reply::OsNotificationPermission(b.request_os_notification_permission())),
            None,
        )
        .is_some()
    }

    /// The desktop control state now, captured by a human-only confirmation as the UI receives
    /// its click ([`Backend::control_epoch`]).
    pub fn control_epoch(&self) -> ControlEpoch {
        self.backend.control_epoch()
    }

    pub(crate) fn workspace_restore_epoch(&self) -> i64 {
        self.backend.workspace_restore_epoch()
    }

    /// Runs a multi-step task (for example: mint a ticket, hash the file, save the artifact).
    pub fn task(
        &mut self,
        slot: Slot,
        label: &str,
        task: impl FnOnce(&dyn Backend) -> Result<TaskOutput, String> + Send + 'static,
    ) -> bool {
        if self.purge_reviewing {
            return false;
        }
        self.submit(slot, label, Box::new(move |b| Reply::Task(task(b))), None)
            .is_some()
    }

    /// A [`Self::task`] that waits on the network. It runs on the network workers, so however
    /// long it takes, store queries and commands keep their own workers.
    pub fn network_task(
        &mut self,
        slot: Slot,
        label: &str,
        task: impl FnOnce(&dyn Backend) -> Result<TaskOutput, String> + Send + 'static,
    ) -> bool {
        if self.purge_reviewing {
            return false;
        }
        self.submit_to(
            true,
            slot,
            label,
            Box::new(move |b| Reply::Task(task(b))),
            None,
        )
        .is_some()
    }

    /// Replies that arrived since the last call, for the slots still waiting for them, each
    /// with its ticket. Handling one reply can submit a newer request for the slot of a later
    /// reply in the same batch; check [`Self::is_superseded`] before handling each one.
    pub fn poll(&mut self) -> Vec<(Slot, u64, Reply)> {
        let mut out = Vec::new();
        while let Ok((ticket, reply)) = self.replies.try_recv() {
            let Some(at) = self.pending.iter().position(|p| p.ticket == ticket) else {
                continue;
            };
            let p = self.pending.remove(at);
            // Unknown, or no definite outcome at all (no worker ran it): kept unresolved.
            let decided = matches!(&reply, Reply::Command(outcome) if !is_unknown(outcome));
            if let Some((operation, frame, dispatch)) = &p.command
                && !decided
            {
                self.unresolved.push(Unresolved {
                    slot: p.slot.clone(),
                    label: p.label.clone(),
                    operation,
                    frame: frame.clone(),
                    dispatch: dispatch.clone(),
                });
            }
            // Superseded by a newer request for the same slot: drop the stale reply.
            if self.latest.get(&p.slot) == Some(&ticket) {
                self.latest.remove(&p.slot);
                out.push((p.slot, ticket, reply));
            }
        }
        out
    }

    /// Fence replies already in flight when a project is removed. Commands retain their
    /// exact original frames and receipt outcomes; later queries get fresh tickets.
    pub fn invalidate_project_queries(
        &mut self,
        _scope: &devworks_core::ports::storage::ProjectPurgeClientScope,
    ) {
        // Workspace lists can include the removed project without naming it. Re-read every
        // outstanding data query at a fresh snapshot, retaining command receipts unchanged.
        let queries = self
            .pending
            .iter()
            .filter(|p| self.latest.get(&p.slot) == Some(&p.ticket))
            .filter_map(|p| {
                p.query
                    .as_ref()
                    .filter(|q| !q.operation.starts_with("projects.purge_"))
                    .map(|q| {
                        (
                            p.slot.clone(),
                            p.label.clone(),
                            q.operation,
                            q.frame.clone(),
                            q.options.clone(),
                            q.project.clone(),
                        )
                    })
            })
            .collect::<Vec<_>>();
        for (slot, label, op, frame, options, project) in queries {
            if let Some(options) = options {
                self.query_cancellable(slot, &label, op, frame, options);
            } else {
                self.query_in(project, slot, &label, op, frame);
            }
        }
    }

    pub fn has_local_tasks(&self) -> bool {
        self.pending
            .iter()
            .any(|p| p.command.is_none() && p.query.is_none())
    }

    /// Whether a request for `slot` newer than `ticket` was submitted after `ticket`'s reply
    /// was polled, so that reply is stale.
    pub fn is_superseded(&self, slot: &Slot, ticket: u64) -> bool {
        self.latest.get(slot).is_some_and(|newer| *newer > ticket)
    }

    /// Whether a request for `slot` is waiting for its reply.
    pub fn is_pending(&self, slot: &Slot) -> bool {
        self.latest.contains_key(slot)
    }

    /// Marks reads issued during a periodic or change-driven refresh as background work.
    pub(crate) fn set_background_refresh(&mut self, background_refresh: bool) {
        self.background_refresh = background_refresh;
    }

    /// Requests in flight, oldest first (including reads that the status bar omits).
    pub fn activities(&self) -> Vec<Activity> {
        self.pending
            .iter()
            .filter(|p| self.latest.get(&p.slot) == Some(&p.ticket))
            .map(|p| Activity {
                label: p.label.clone(),
                elapsed: p.started.elapsed(),
                show_activity: p.show_activity,
            })
            .collect()
    }

    /// Blocks until every submitted request has a reply waiting in [`Self::poll`], or `bound`
    /// passes. Returns whether it became idle.
    pub fn wait_idle(&self, bound: Duration) -> bool {
        let deadline = Instant::now() + bound;
        let mut n = self.shared.in_flight.locked();
        while *n > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            n = self
                .shared
                .idle
                .wait_timeout(n, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        true
    }
}

/// Stops the workers and waits for them, so the backend (and with it the runtime and its store)
/// is released before the caller continues: a closed window leaves nothing running.
impl Drop for Client {
    fn drop(&mut self) {
        let (closed, _) = channel();
        drop(std::mem::replace(&mut self.jobs, closed));
        let (closed, _) = channel();
        drop(std::mem::replace(&mut self.network_jobs, closed));
        // Wait (bounded) for every worker to end; join only then, so no join can block.
        let deadline = Instant::now() + self.join_bound;
        let mut alive = self.shared.alive.locked();
        while *alive > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            alive = self
                .shared
                .exited
                .wait_timeout(alive, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        let all_ended = *alive == 0;
        drop(alive);
        if all_ended {
            for w in self.workers.drain(..) {
                let _ = w.join();
            }
        } else {
            // A stuck worker is detached; it holds its backend until the process exits.
            self.workers.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every operation the core registry binds in command mode survives a relaunch, and a
    /// query-only or unknown operation does not. The shell cannot send a command that is
    /// missing from the registry, so no source scan is needed.
    #[test]
    fn every_registered_command_is_restorable() {
        let mut commands = 0;
        for d in devworks_core::registry::all() {
            let is_command = d
                .modes
                .iter()
                .any(|m| m.mode == devworks_core::registry::Mode::Command);
            let restored = Unresolved::restored(
                Slot::Settings(crate::settings_ops::SettingsSlot::SettingsSave),
                "l".into(),
                d.name,
                Vec::new(),
            );
            assert_eq!(
                restored.is_some(),
                is_command,
                "{} restorable must match its command mode",
                d.name
            );
            commands += usize::from(is_command);
        }
        assert!(commands > 0);
        for op in [
            "roles.draft",
            "skills.draft",
            "roles.rollback",
            "skills.rollback",
            "skills.set_enabled",
            "agents.post",
            "agents.ack",
            "schemas.configure",
            "schemas.refresh",
            "schemas.remove_index",
        ] {
            assert!(
                Unresolved::restored(
                    Slot::Settings(crate::settings_ops::SettingsSlot::SettingsSave),
                    "l".into(),
                    op,
                    Vec::new()
                )
                .is_some(),
                "{op}"
            );
        }
        assert!(
            Unresolved::restored(
                Slot::Settings(crate::settings_ops::SettingsSlot::SettingsSave),
                "l".into(),
                "no.such_operation",
                Vec::new()
            )
            .is_none()
        );
    }
}

#[cfg(test)]
mod human_dispatch_tests {
    use super::*;
    use devworks_core::gateway::GatewayFailure;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct NoHuman {
        generic: AtomicUsize,
        queries: AtomicUsize,
        frames: std::sync::Mutex<Vec<Vec<u8>>>,
        command_reply:
            std::sync::Mutex<Option<devworks_core::protocol::results::DomainCommandReply>>,
        query_reply: std::sync::Mutex<Option<devworks_core::protocol::results::DomainQueryReply>>,
    }
    impl Backend for NoHuman {
        fn query(&self, op: &str, _: &[u8]) -> QueryOutcome {
            self.queries.fetch_add(1, Ordering::SeqCst);
            self.query_reply
                .lock()
                .unwrap()
                .clone()
                .map(Ok)
                .unwrap_or_else(|| Err(GatewayFailure::NoUseCase(op.into())))
        }
        fn command(&self, op: &str, frame: &[u8]) -> CommandOutcome {
            self.generic.fetch_add(1, Ordering::SeqCst);
            self.frames.lock().unwrap().push(frame.to_vec());
            self.command_reply
                .lock()
                .unwrap()
                .clone()
                .map(Ok)
                .unwrap_or_else(|| Err(GatewayFailure::NoUseCase(op.into())))
        }
        fn mint_workspace_upload(&self, _: &Path) -> Result<Id, String> {
            Err("unavailable".into())
        }
        fn mint_project_upload(
            &self,
            _: &devworks_core::protocol::ProjectId,
            _: &Path,
        ) -> Result<Id, String> {
            Err("unavailable".into())
        }
        fn keep_awake_health(&self) -> Health {
            Health::Available
        }
        fn hints(&self) -> Option<watch::Receiver<u64>> {
            None
        }
        fn set_waker(&self, _: Waker) {}
        fn token(&self, prefix: &str) -> String {
            prefix.into()
        }
        fn scratch_dir(&self) -> PathBuf {
            PathBuf::new()
        }
        fn read_stream(&self, _: &Id, _: u64) -> Result<Vec<u8>, String> {
            Err("unavailable".into())
        }
    }
    #[test]
    fn chat_polls_stay_pending_without_showing_in_the_status_bar() {
        use crate::chat::ChatSlot;

        let mut client = Client::new(Arc::new(NoHuman::default()));
        for (slot, label) in [
            (
                ChatSlot::TextPreview("session-a".into(), 0),
                "Reading the live response",
            ),
            (
                ChatSlot::WorkspaceReplyStatus("session-a".into()),
                "Reading the coordinator reply status",
            ),
            (ChatSlot::SessionStart, "Starting a new conversation"),
        ] {
            assert!(client.task(slot.into(), label, |_| Ok(TaskOutput::Refreshed)));
        }

        let activities = client.activities();
        assert_eq!(activities.len(), 3, "polls still count as pending work");
        let visible: Vec<_> = activities
            .iter()
            .filter(|activity| activity.show_activity)
            .map(|activity| activity.label.as_str())
            .collect();
        assert_eq!(visible, ["Starting a new conversation"]);
    }

    #[test]
    fn slow_network_tasks_never_hold_the_worker_a_transcript_read_needs() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Arc::new(AtomicUsize::new(0));
        let mut client = Client::new(Arc::new(NoHuman::default()));
        for slot in [
            Slot::AddOns(crate::addons_ops::AddonsSlot::AddonsDiscovery),
            Slot::Settings(crate::settings_ops::SettingsSlot::McpRelease),
            Slot::Settings(crate::settings_ops::SettingsSlot::McpCommand),
        ] {
            let (gate, started) = (gate.clone(), started.clone());
            assert!(client.network_task(slot, "Slow network call", move |_| {
                started.fetch_add(1, Ordering::SeqCst);
                let mut open = gate.0.lock().unwrap();
                while !*open {
                    open = gate.1.wait(open).unwrap();
                }
                Ok(TaskOutput::Refreshed)
            }));
        }
        assert!(client.query(
            Slot::Chat(crate::chat::ChatSlot::Transcript("session-a".into())),
            "Reading the transcript",
            "sessions.transcript",
            b"frame".to_vec(),
        ));
        // The read is answered while every slow task is still waiting on its network call.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut answered = false;
        while !answered && Instant::now() < deadline {
            answered = client.poll().into_iter().any(|(slot, _, reply)| {
                slot == Slot::Chat(crate::chat::ChatSlot::Transcript("session-a".into()))
                    && matches!(reply, Reply::Query(_))
            });
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(answered, "the transcript read waited behind network tasks");
        assert!(started.load(Ordering::SeqCst) >= 1);
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        assert!(client.wait_idle(Duration::from_secs(10)));
        assert_eq!(started.load(Ordering::SeqCst), 3);
    }
    #[test]
    fn unsupported_human_ingress_never_falls_back_to_generic_commands() {
        let b = NoHuman::default();
        assert!(matches!(
            resolve_dispatched(
                &b,
                &CommandDispatch::HumanDecision,
                "approvals.record_human_decision",
                b"exact",
                ControlEpoch::QUIET
            ),
            Err(GatewayFailure::NoUseCase(_))
        ));
        assert_eq!(b.generic.load(Ordering::SeqCst), 0);
    }
    #[test]
    fn unsupported_purge_confirmation_never_falls_back_to_generic_commands() {
        let b = NoHuman::default();
        assert!(matches!(
            resolve_dispatched(
                &b,
                &CommandDispatch::ProjectPurge,
                "projects.purge",
                b"exact",
                ControlEpoch::QUIET
            ),
            Err(GatewayFailure::NoUseCase(_))
        ));
        assert_eq!(b.generic.load(Ordering::SeqCst), 0);
    }
    #[test]
    fn restored_delegation_reads_the_receipt_without_trusted_native_consent() {
        let slot = crate::projects_ops::ProjectsSlot::ProjectSettingsSave("project-a".into());
        let restored = Unresolved::restored_dispatch(
            slot.clone().into(),
            "Enable task delegation".into(),
            "settings.save_revision",
            b"original settings frame".to_vec(),
            CommandDispatch::HostedDelegation,
        )
        .unwrap();
        assert_eq!(restored.dispatch, CommandDispatch::Generic);
        assert_eq!(restored.operation(), "settings.save_revision");
        assert_eq!(restored.frame(), b"original settings frame");
        assert!(
            Unresolved::restored_dispatch(
                slot.into(),
                "Wrong operation".into(),
                "projects.purge",
                Vec::new(),
                CommandDispatch::HostedDelegation,
            )
            .is_none()
        );
    }
    #[test]
    fn restored_purge_frames_preserve_the_original_frame_without_minting_human_consent() {
        let restored = Unresolved::restored_dispatch(
            crate::projects_ops::ProjectsSlot::ProjectCommand("project-a".into()).into(),
            "purge".into(),
            "projects.purge",
            b"original exact frame".to_vec(),
            CommandDispatch::ProjectPurge,
        )
        .unwrap();
        assert_eq!(restored.dispatch, CommandDispatch::Generic);
        assert_eq!(restored.operation(), "projects.purge");
        assert_eq!(restored.frame(), b"original exact frame");
        assert!(
            Unresolved::restored_dispatch(
                Slot::Settings(crate::settings_ops::SettingsSlot::SettingsSave),
                "wrong purpose".into(),
                "settings.save_revision",
                vec![],
                CommandDispatch::ProjectPurge
            )
            .is_none()
        );
        let backend = NoHuman::default();
        let _ = resolve_dispatched(
            &backend,
            &restored.dispatch,
            restored.operation(),
            restored.frame(),
            ControlEpoch::QUIET,
        );
        assert_eq!(backend.generic.load(Ordering::SeqCst), 1);
        assert_eq!(
            backend.frames.lock().unwrap().as_slice(),
            &[b"original exact frame".to_vec()]
        );
    }
    #[test]
    fn restored_document_dispatch_keeps_its_project_and_refuses_generic_fallback() {
        use crate::{documents_ops::DocumentSlot, knowledge_ops::KnowledgeSlot};
        let slot: Slot = KnowledgeSlot::Documents(DocumentSlot::Write).into();
        let dispatch = CommandDispatch::Project(ProjectId(Id::new("project-documents").unwrap()));
        let restored = Unresolved::restored_dispatch(
            slot.clone(),
            "import".into(),
            "documents.import",
            b"exact project frame".to_vec(),
            dispatch.clone(),
        )
        .unwrap();
        assert_eq!(restored.dispatch, dispatch);
        let backend = NoHuman::default();
        assert!(matches!(
            resolve_dispatched(
                &backend,
                &restored.dispatch,
                restored.operation(),
                restored.frame(),
                ControlEpoch::QUIET
            ),
            Err(devworks_core::gateway::GatewayFailure::NoUseCase(_))
        ));
        assert_eq!(backend.generic.load(Ordering::SeqCst), 0);
        assert!(
            Unresolved::restored_dispatch(
                slot,
                "other operation".into(),
                "projects.purge",
                vec![],
                dispatch,
            )
            .is_none()
        );
    }

    #[test]
    fn restart_keeps_the_explicit_dispatch_and_never_upgrades_old_generic_frames() {
        let legacy = Unresolved::restored(
            crate::decision_ops::DecisionsSlot::ApprovalDecision("p".into()).into(),
            "old".into(),
            "approvals.record_human_decision",
            b"original".to_vec(),
        )
        .unwrap();
        assert_eq!(legacy.dispatch, CommandDispatch::Generic);
        let native = Unresolved::restored_dispatch(
            crate::decision_ops::DecisionsSlot::ApprovalDecision("p".into()).into(),
            "native".into(),
            "approvals.record_human_decision",
            b"original".to_vec(),
            CommandDispatch::HumanDecision,
        )
        .unwrap();
        assert_eq!(native.dispatch, CommandDispatch::HumanDecision);
        assert_eq!(native.frame(), b"original");
        assert!(
            Unresolved::restored_dispatch(
                Slot::Settings(crate::settings_ops::SettingsSlot::SettingsSave),
                "invalid".into(),
                "settings.save_revision",
                vec![],
                CommandDispatch::HumanDecision
            )
            .is_none()
        );
        let stored = serde_json::json!({"slot":"SettingsSave","label":"old","operation":"settings.save_revision","frame":[1,2]});
        let old: crate::memory::PendingCommand = serde_json::from_value(stored).unwrap();
        assert_eq!(old.dispatch, CommandDispatch::Generic);
    }
    fn purged_backend() -> (NoHuman, Vec<u8>) {
        let b = NoHuman::default();
        let frame = serde_json::json!({
            "protocol": "1.0-draft.1",
            "mode": "Command",
            "requestKey": "original-key",
            "body": {
                "kind": "projects.create",
                "name": "private original name",
                "description": "",
                "repositoryIds": []
            }
        })
        .to_string()
        .into_bytes();
        let decoded = devworks_core::admission::decode(
            devworks_core::admission::Selection {
                operation: "projects.create",
                mode: devworks_core::registry::Mode::Command,
            },
            &frame,
        )
        .unwrap();
        *b.command_reply.lock().unwrap() = Some(
            serde_json::from_value(serde_json::json!({
                "kind": "Rejected",
                "protocol": "1.0-draft.1",
                "requestKey": "original-key",
                "code": "UnsupportedSchema",
                "retry": "ResolveReceipt",
                "correlationId": "correlation-a"
            }))
            .unwrap(),
        );
        *b.query_reply.lock().unwrap() = Some(
            serde_json::from_value(serde_json::json!({
                "kind": "Result",
                "protocol": "1.0-draft.1",
                "queryId": "purged-receipt",
                "stamp": {
                    "storeId": "store-a",
                    "restoreEpoch": "0",
                    "sequence": "9",
                    "policyRevision": "1",
                    "scopeRevision": "1"
                },
                "result": {
                    "kind": "history.command_receipt",
                    "value": {
                        "requestKey": "original-key",
                        "commandId": "committed-command",
                        "committedSequence": "8",
                        "state": "Recorded",
                        "purged": {
                            "commandId": "committed-command",
                            "committedSequence": "8",
                            "acceptedAtMs": "100",
                            "requestDigest": decoded.fingerprint.as_str(),
                            "originalDecision": "Applied",
                            "purgeId": "purge-a"
                        }
                    }
                }
            }))
            .unwrap(),
        );
        (b, frame)
    }
    #[test]
    fn purged_legacy_command_resolves_once_without_resubmission_or_new_identity() {
        let (b, frame) = purged_backend();
        assert!(matches!(
            resolve_command(&b, "projects.create", &frame),
            Ok(CommandReply::ReceiptPurged {
                request_key,
                outcome,
                ..
            }) if request_key.0.as_str() == "original-key"
                && outcome.command_id.0.as_str() == "committed-command"
        ));
        assert_eq!(b.generic.load(Ordering::SeqCst), 1);
        assert_eq!(b.queries.load(Ordering::SeqCst), 1);
        assert_eq!(*b.frames.lock().unwrap(), [frame]);
    }
    #[test]
    fn purged_lookup_for_another_key_or_intent_cannot_replace_the_original_outcome() {
        for another_key in [false, true] {
            let (b, frame) = purged_backend();
            if let Some(devworks_core::protocol::results::DomainQueryReply::Result {
                result:
                    devworks_core::protocol::results::OperationResult::HistoryCommandReceipt { value },
                ..
            }) = b.query_reply.lock().unwrap().as_mut()
            {
                if another_key {
                    value.request_key =
                        devworks_core::protocol::RequestKey(Id::new("another-key").unwrap());
                } else {
                    value.purged.as_mut().unwrap().request_digest =
                        devworks_core::protocol::provider::Digest::try_from("b".repeat(64))
                            .unwrap();
                }
            }
            assert!(matches!(
                resolve_command(&b, "projects.create", &frame),
                Ok(CommandReply::Rejected {
                    code: devworks_core::protocol::Rejection::UnsupportedSchema,
                    ..
                })
            ));
            assert_eq!(b.generic.load(Ordering::SeqCst), 1);
            assert_eq!(b.queries.load(Ordering::SeqCst), 1);
            assert_eq!(*b.frames.lock().unwrap(), [frame]);
        }
    }
}
