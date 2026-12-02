//! An inert local protocol peer exercises the actual adapter, supervisor and desktop turn loop.
//! The peer uses shell builtins only; it never invokes Claude or a network client.
use super::*;
use devworks_adapters::process::NativeProcessHost;
use devworks_adapters::storage::sqlite::{SqliteConfig, SqliteStore};
use devworks_core::context::{HostIngress, PrincipalKind};
use devworks_core::ports::process::ProcessSpec;
use devworks_core::ports::storage::ProcessPhase;
use devworks_core::protocol::{ActorId, Counter, Revision};
use devworks_core::services::resources::ResourceService;
use devworks_test_support::{FixedClock, TempRoot, TestIds, seed};
use std::cell::{Cell, RefCell};
use std::os::unix::fs::PermissionsExt;

const SESSION: &str = "bf703ae6-4a89-4ca8-b138-862fe7cb4353";
const MESSAGE: &str = "efc6c0ca-c304-42fe-9d37-9abe6bfb052f";
const SCRIPT: &str = r#"#!/bin/sh
IFS= read -r init || exit 2
printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{"account":{"apiProvider":"firstParty","subscriptionType":"Claude Pro"}}}}'
IFS= read -r prompt || exit 3
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"working"}}}'
printf '%s\n' '{"type":"control_request","request_id":"read","request":{"subtype":"can_use_tool","tool_use_id":"tool-1","tool_name":"Read","input":{"file_path":"example.txt"}}}'
IFS= read -r answer || exit 4
case "$answer" in
    *'"behavior":"deny"'*) answer=denied ;;
    *) exit 5 ;;
esac
printf '%s\n' '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","isUsingOverage":false}}'
printf '{"type":"result","subtype":"success","uuid":"result","user_message_uuid":"efc6c0ca-c304-42fe-9d37-9abe6bfb052f","session_id":"bf703ae6-4a89-4ca8-b138-862fe7cb4353","is_error":false,"result":"%s","usage":{"input_tokens":2,"output_tokens":1}}\n' "$answer"
IFS= read -r final
"#;

struct FixturePolicy {
    script: PathBuf,
    uncertain: bool,
}
impl HostedAgentCatalog for FixturePolicy {
    fn offers(&self, _: &ProjectId, _: HostedAgentPurpose) -> Vec<HostedAgentSelection> {
        Vec::new()
    }
}
impl QualifiedClaudeHost for FixturePolicy {
    fn authorize(
        &self,
        _: &InvocationContext,
        _: &HostedTurn,
    ) -> Result<ClaudeLaunch, ClaudeError> {
        Err(ClaudeError::Unavailable)
    }
    fn stage_permission(
        &self,
        _: &InvocationContext,
        _: &Value,
    ) -> Result<Option<Id>, StorageError> {
        // A stager returning an ID cannot itself grant the request. No such decision exists.
        Ok(Some(id("unrelated-approval")))
    }
}
impl ClaudeCodeHost for FixturePolicy {
    fn prepare(
        &self,
        opts: &ClaudeSessionOptions,
        args: &[String],
    ) -> Result<ProcessSpec, ClaudeError> {
        let mut argv = vec![self.script.to_str().unwrap().to_owned()];
        argv.extend_from_slice(args);
        let mut spec = ProcessSpec::new(&argv).unwrap();
        spec.cwd = Some(opts.worktree.clone());
        spec.clear_env = true;
        spec.env = vec![("CI".into(), "1".into())];
        Ok(spec)
    }
    fn admit_turn(
        &self,
        _: &ClaudeSessionOptions,
        _: &OwnedProcess,
        _: &str,
    ) -> Result<(), ClaudeError> {
        Ok(())
    }
    fn verify_stop(&self, _: &ClaudeSessionOptions, _: &OwnedProcess) -> StopOutcome {
        if self.uncertain {
            StopOutcome::Uncertain("fixture could not attest descendants".into())
        } else {
            StopOutcome::Reaped {
                graceful: true,
                exit_code: None,
                signal: None,
            }
        }
    }
}

fn id(s: &str) -> Id {
    Id::new(s).unwrap()
}

fn interaction(cancel: bool, uncertain: bool) -> (HostedTurnEnd, Vec<HostedEvent>) {
    let root = TempRoot::new("dw-hosted-claude").created();
    let work = root.path().canonicalize().unwrap();
    let script = work.join("peer");
    std::fs::write(&script, SCRIPT).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let fixture = Arc::new(FixturePolicy { script, uncertain });
    let clock = Arc::new(FixedClock);
    let ids = Arc::new(TestIds::new());
    let actor = ActorId(id("fixture-host"));
    let store = Arc::new(
        SqliteStore::open(SqliteConfig::new(
            work.join("data"),
            clock.clone(),
            ids.clone(),
            actor.clone(),
        ))
        .unwrap(),
    );
    let project = ProjectId(id("fixture-project"));
    seed::projects(&*store, &[seed::ProjectSeed::new(project.0.as_str())]).unwrap();
    let context = HostIngress::new(&*store)
        .context(
            actor,
            PrincipalKind::Agent,
            id("invoke"),
            id("fixture"),
            Counter::new(store.info().restore_epoch).unwrap(),
            Revision::new(1).unwrap(),
        )
        .with_lineage(Some(project), None, None);
    let installation = Installation {
        store: store.clone(),
        supervisor: Arc::new(ProcessSupervisor::new(
            store.clone(),
            Arc::new(NativeProcessHost),
            Arc::new(ResourceService::new(ids, clock)),
        )),
        policy: fixture.clone(),
    };
    let session = ClaudeCodeSession::start(
        installation.supervisor.clone(),
        &context,
        &LaunchPolicy {
            fs: &NativeFilesystem::default(),
            roots: &ProtectedRoots::new(Vec::new(), Vec::new(), None),
            protected_branches: &[],
        },
        fixture,
        ClaudeSessionOptions {
            worktree: work,
            model: "haiku".into(),
            session_id: SESSION.into(),
            resume: false,
            tools: vec!["Read".into()],
        },
    )
    .unwrap();
    let process = session.process().id.clone();
    let seen = RefCell::new(Vec::new());
    let stop = Cell::new(false);
    let events = |event| {
        if cancel && matches!(event, HostedEvent::TextDelta(_)) {
            stop.set(true);
        }
        seen.borrow_mut().push(event);
        Ok(())
    };
    let end = ActiveTurn {
        installation: &installation,
        context: &context,
        id: &id("turn"),
        native_session: SESSION,
        native_message: MESSAGE,
        stopped: &|| stop.get(),
        record: &events,
    }
    .dispatch(session, "fixture", Instant::now() + Duration::from_secs(5));
    let row = read_snapshot(&*store, &ReadOptions::default(), |s| {
        s.resources().process(&process)
    })
    .unwrap()
    .unwrap();
    assert!(matches!(
        row.phase,
        ProcessPhase::Reaped | ProcessPhase::Uncertain
    ));
    (end, seen.into_inner())
}

#[test]
fn real_child_denies_missing_human_decision_and_records_result_usage() {
    let (end, events) = interaction(false, false);
    assert!(matches!(end,HostedTurnEnd::Completed(answer) if answer=="denied"));
    assert!(matches!(
        events.as_slice(),
        [
            HostedEvent::ProcessStarted { .. },
            HostedEvent::TextDelta(_),
            HostedEvent::Permission {
                decision: HostedPermissionDecision::Requested,
                ..
            },
            HostedEvent::Permission {
                decision: HostedPermissionDecision::Denied,
                ..
            },
            HostedEvent::RateLimit {
                overage: Some(false),
                ..
            },
            HostedEvent::Usage {
                input_tokens: Some(2),
                output_tokens: Some(1),
                cache_read_input_tokens: None,
                ..
            }
        ]
    ));
}

#[test]
fn cancellation_requires_verified_stop_and_never_publishes_a_late_result() {
    let (end, events) = interaction(true, false);
    assert!(matches!(end, HostedTurnEnd::Interrupted(_)));
    assert!(matches!(
        events.as_slice(),
        [
            HostedEvent::ProcessStarted { .. },
            HostedEvent::TextDelta(_)
        ]
    ));
    let (end, _) = interaction(true, true);
    assert!(matches!(end, HostedTurnEnd::Unresolved(_)));
}

#[test]
fn uncertain_launch_retains_process_for_reconciliation_and_unqualified_hosts_offer_nothing() {
    assert!(
        matches!(refused(ClaudeError::StartUncertain(id("process-123"))),HostedTurnEnd::Unresolved(text) if text.contains("process-123"))
    );
    for purpose in [HostedAgentPurpose::Chat, HostedAgentPurpose::Delegation] {
        assert!(
            ClaudeConnector::unavailable()
                .offers(&ProjectId(id("project")), purpose)
                .is_empty()
        );
    }
}
