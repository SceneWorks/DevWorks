//! Manual non-inference rehearsal against the pinned official Darwin/arm64 CLI. This host
//! denies external network and never grants a turn. The user's native sign-in stays with Claude.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use devworks_adapters::claude_code::{
    ClaudeCodeHost, ClaudeCodeSession, ClaudeError, ClaudeEvent, ClaudeSdkTool,
    ClaudeSessionOptions, PinnedClaudeBinary,
};
use devworks_adapters::fs::NativeFilesystem;
use devworks_adapters::process::NativeProcessHost;
use devworks_adapters::storage::sqlite::{SqliteConfig, SqliteStore};
use devworks_core::authority::destructive::ProtectedRoots;
use devworks_core::context::{HostIngress, PrincipalKind};
use devworks_core::ports::process::ProcessSpec;
use devworks_core::ports::storage::ApplicationStore;
use devworks_core::protocol::{ActorId, Counter, Id, Revision};
use devworks_core::services::process::{
    LaunchPolicy, OwnedProcess, ProcessSupervisor, StopOutcome,
};
use devworks_core::services::resources::ResourceService;
use devworks_test_support::{FixedClock, TestIds};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

struct Offline {
    binary: PinnedClaudeBinary,
    scratch: PathBuf,
    profile: Option<PathBuf>,
}
impl ClaudeCodeHost for Offline {
    fn prepare(
        &self,
        options: &ClaudeSessionOptions,
        args: &[String],
    ) -> Result<ProcessSpec, ClaudeError> {
        let policy = r#"(version 1)(allow default)(deny network*)(deny file-write*)
(allow file-write* (subpath (param "SCRATCH")))(deny process-exec*)
(allow process-exec* (literal (param "CLI")) (literal "/usr/bin/security"))"#;
        let bin = self.binary.path().to_str().unwrap();
        let scratch = self.scratch.to_str().unwrap();
        let mut argv = vec![
            "/usr/bin/sandbox-exec".into(),
            "-D".into(),
            format!("CLI={bin}"),
            "-D".into(),
            format!("SCRATCH={scratch}"),
            "-p".into(),
            policy.into(),
            bin.into(),
            "--no-session-persistence".into(),
        ];
        argv.extend_from_slice(args);
        let mut spec = ProcessSpec::new(&argv).unwrap();
        spec.cwd = Some(options.worktree.clone());
        spec.clear_env = true;
        spec.env = vec![
            ("CI".into(), "1".into()),
            ("TMPDIR".into(), scratch.into()),
            ("CLAUDE_CODE_TMPDIR".into(), scratch.into()),
            ("HOME".into(), std::env::var("HOME").unwrap()),
            ("USER".into(), std::env::var("USER").unwrap()),
            ("PATH".into(), "/usr/bin:/bin".into()),
            (
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(),
                "1".into(),
            ),
        ];
        if let Some(profile) = &self.profile {
            spec.env
                .push(("CLAUDE_CONFIG_DIR".into(), profile.to_str().unwrap().into()));
        }
        Ok(spec)
    }
    fn admit_turn(
        &self,
        _: &ClaudeSessionOptions,
        _: &OwnedProcess,
        _: &str,
    ) -> Result<(), ClaudeError> {
        Err(ClaudeError::UnverifiedFunding)
    }
    fn verify_stop(&self, _: &ClaudeSessionOptions, _: &OwnedProcess) -> bool {
        // This diagnostic policy cannot prove quiescence beyond the owned group. A reaped
        // process must still give the caller a visible hold under that policy.
        false
    }
}

#[test]
#[ignore = "manual offline control qualification requires the signed 2.1.336 binary and the user's own Claude login"]
fn supervised_native_controls_and_denied_turn() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let work = root.join("work");
    std::fs::create_dir(&work).unwrap();
    let install = std::env::var_os("DEVWORKS_TEST_CLAUDE_BINARY")
        .expect("path to signed Claude Code 2.1.336");
    let binary = PinnedClaudeBinary::stage(Path::new(&install), &root).unwrap();
    let host = Arc::new(Offline {
        binary,
        scratch: work.clone(),
        profile: std::env::var_os("DEVWORKS_TEST_CLAUDE_PROFILE").map(PathBuf::from),
    });
    let clock = Arc::new(FixedClock);
    let ids = Arc::new(TestIds::new());
    let actor = ActorId(Id::new("claude-test").unwrap());
    let store = Arc::new(
        SqliteStore::open(SqliteConfig::new(
            root.join("data"),
            clock.clone(),
            ids.clone(),
            actor.clone(),
        ))
        .unwrap(),
    );
    let supervisor = Arc::new(ProcessSupervisor::new(
        store.clone(),
        Arc::new(NativeProcessHost),
        Arc::new(ResourceService::new(ids, clock)),
    ));
    let ctx = HostIngress::new(&*store).context(
        actor,
        PrincipalKind::Host,
        Id::new("qualification").unwrap(),
        Id::new("offline").unwrap(),
        Counter::new(store.info().restore_epoch).unwrap(),
        Revision::new(1).unwrap(),
    );
    let roots = ProtectedRoots::new(Vec::new(), Vec::new(), None);
    let fs = NativeFilesystem::default();
    let options = ClaudeSessionOptions {
        sdk_tools: vec![ClaudeSdkTool::ReadFile, ClaudeSdkTool::WriteFile],
        checkout: None,
        worktree: work,
        model: "haiku".into(),
        session_id: "d089551f-2753-49e5-870e-28fb3ff2651b".into(),
        resume: false,
        tools: vec![],
    };
    let mut session = ClaudeCodeSession::start(
        supervisor,
        &ctx,
        &LaunchPolicy {
            fs: &fs,
            roots: &roots,
            protected_branches: &[],
        },
        host,
        options,
    )
    .unwrap();
    session.interrupt().unwrap();
    assert_eq!(
        session.next_event(Duration::from_secs(3)).unwrap(),
        Some(ClaudeEvent::InterruptAcknowledged)
    );
    assert_eq!(
        session.send_turn("must never leave DevWorks"),
        Err(ClaudeError::UncertainStop)
    );
    assert!(matches!(session.stop(), StopOutcome::Uncertain(_)));
}
