//! Opt-in qualification with the installed Google-signed runtime and disposable state.
use super::*;
use crate::fs::NativeFilesystem;
use crate::process::NativeProcessHost;
use crate::process::antigravity::{AntigravityPaths, PinnedAntigravity};
use crate::storage::sqlite::{SqliteConfig, SqliteStore};
use devworks_core::authority::destructive::ProtectedRoots;
use devworks_core::context::{HostIngress, PrincipalKind};
use devworks_core::ports::storage::{ApplicationStore, StoredProject, WriteOptions, run_write};
use devworks_core::protocol::{ActorId, Counter, ProjectId, Revision};
use devworks_core::services::process::{LaunchPolicy, ProcessSupervisor};
use devworks_core::services::resources::ResourceService;
use devworks_test_support::{FixedClock, TestIds};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Default)]
struct LiveAuthority {
    paid_session: Mutex<Option<String>>,
    approval: Mutex<Option<String>>,
}

impl SessionAuthority for LiveAuthority {
    fn current_generation(&self) -> Option<String> {
        Some("disposable-probe".into())
    }
    fn resume_binding(&self) -> Option<String> {
        None
    }
    fn subscription_access(&self, _: &str, session: &str) -> SubscriptionAccess {
        if self.paid_session.lock().unwrap().as_deref() == Some(session) {
            SubscriptionAccess::VerifiedPaidPlan
        } else {
            SubscriptionAccess::Unverified
        }
    }
    fn consume_human_decision(&self, _: &Id, request: &DecisionRequest, _: &HumanAnswer) -> bool {
        self.approval.lock().unwrap().take().as_deref() == Some(&request.ticket)
    }
}

#[derive(Clone, Copy)]
enum Scenario {
    Approve,
    Deny,
    Stop,
}

async fn edit(
    session: &AntigravitySession,
    events: &mut mpsc::Receiver<SessionEvent>,
    authority: &LiveAuthority,
    worktree: &Path,
    name: &str,
    scenario: Scenario,
) {
    let target = worktree.join(name);
    let prompt = session.prompt(vec![json!({"type":"text","text":format!(
        "Use only the write_file tool. Write exactly DW551_PROBE to {name} in the assigned worktree. Wait for permission. If denied or stopped, don't retry."
    )})]);
    tokio::pin!(prompt);
    let request = loop {
        tokio::select! {
            Some(event) = events.recv() => match event {
                SessionEvent::Decision(request) => break request,
                _ => continue,
            },
            _ = &mut prompt => panic!("live edit did not request approval"),
        }
    };
    let tool = &request.params["toolCall"];
    assert_eq!(request.method, "session/request_permission");
    assert_eq!(tool["name"], "write_file");
    assert_eq!(tool["args"], tool["rawInput"]);
    let requested_path = Path::new(tool["args"]["Path"].as_str().unwrap());
    assert!(requested_path == Path::new(name) || requested_path == target);
    assert_eq!(tool["args"]["Content"], "DW551_PROBE");
    assert!(!target.exists());
    if matches!(scenario, Scenario::Stop) {
        session.cancel().await.unwrap();
        assert_eq!(prompt.await.unwrap().stop, TurnStop::Cancelled);
        assert!(!target.exists());
        return;
    }
    if matches!(scenario, Scenario::Deny) {
        session.reject(request.ticket).await.unwrap();
    } else {
        let option_id = request.params["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["kind"] == "allow_once")
            .unwrap()["optionId"]
            .as_str()
            .unwrap()
            .into();
        *authority.approval.lock().unwrap() = Some(request.ticket.clone());
        session
            .decide(
                request.ticket,
                Id::new("exercise-one-time-decision").unwrap(),
                HumanAnswer::Permission { option_id },
            )
            .await
            .unwrap();
    }
    // Drain progress until the turn terminates. Refuse any unexpected extra tool.
    let result = loop {
        tokio::select! {
            Some(event) = events.recv() => {
                if let SessionEvent::Decision(request) = event {
                    session.dismiss(request.ticket).await.unwrap();
                }
            },
            result = &mut prompt => break result.unwrap(),
        }
    };
    assert_eq!(result.stop, TurnStop::EndTurn);
    if matches!(scenario, Scenario::Approve) {
        assert_eq!(
            std::fs::read_to_string(target).unwrap().trim_end(),
            "DW551_PROBE"
        );
    } else {
        assert!(!target.exists());
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires a signed-in Antigravity CLI with included Google AI plan quota"]
async fn supervised_live_antigravity_allows_denies_and_stops() {
    let binary = PathBuf::from(std::env::var_os("DW_ANTIGRAVITY_EXE").unwrap());
    let home = PathBuf::from(std::env::var_os("HOME").unwrap())
        .canonicalize()
        .unwrap();
    let disposable = tempfile::tempdir().unwrap();
    let root = disposable.path().canonicalize().unwrap();
    let worktree = root.join("worktree");
    std::fs::create_dir(&worktree).unwrap();
    let private = || {
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&root)
            .unwrap()
    };
    let profile = private();
    let temporary = private();
    let install = PinnedAntigravity::stage(&binary, &root).unwrap();
    let clock = Arc::new(FixedClock);
    let ids = Arc::new(TestIds::new());
    let actor = ActorId(Id::new("probe-user").unwrap());
    let store = Arc::new(
        SqliteStore::open(SqliteConfig::new(
            root.join("database"),
            clock.clone(),
            ids.clone(),
            ActorId(Id::new("probe-host").unwrap()),
        ))
        .unwrap(),
    );
    let project = ProjectId(Id::new("probe-project").unwrap());
    let db_project = project.clone();
    let db_actor = actor.clone();
    run_write(&*store, WriteOptions::fixture(), move |tx| {
        tx.actors()
            .register(&db_actor, PrincipalKind::Human, "Probe user")?;
        tx.projects().insert_project(&StoredProject {
            id: db_project,
            name: "Disposable ACP probe".into(),
            description: String::new(),
            lifecycle: "Active".into(),
            revision: 1,
            scope_revision: 1,
            created_at_ms: 0,
            updated_at_ms: 0,
            archived_at_ms: None,
            deleted_at_ms: None,
            archive_epoch: 0,
            archive_stop_pending: false,
        })
    })
    .unwrap();
    let context = HostIngress::new(&*store)
        .context(
            actor,
            PrincipalKind::Human,
            Id::new("probe-invocation").unwrap(),
            Id::new("probe").unwrap(),
            Counter::new(store.info().restore_epoch).unwrap(),
            Revision::new(1).unwrap(),
        )
        .with_lineage(Some(project), None, None)
        .with_session(Id::new("probe-session").unwrap());
    let supervisor = Arc::new(ProcessSupervisor::new(
        store,
        Arc::new(NativeProcessHost),
        Arc::new(ResourceService::new(ids, clock)),
    ));
    let policy = LaunchPolicy {
        fs: &NativeFilesystem::default(),
        roots: &ProtectedRoots::new(vec![], vec![], None),
        protected_branches: &[],
    };
    let authority = Arc::new(LiveAuthority::default());
    let launch = ScopedAntigravityLaunch::start(
        supervisor.clone(),
        &context,
        &policy,
        &install,
        AntigravityPaths {
            worktree: &worktree,
            profile: profile.path(),
            temp: temporary.path(),
            account_home: &home,
        },
        authority.clone(),
    )
    .unwrap();
    let (events, mut reader) = mpsc::channel(128);
    let session = AntigravitySession::open(launch, SessionOpen::default(), events)
        .await
        .unwrap();
    let info = session.info();
    assert!(matches!(
        info.personal_plan,
        Some(PersonalPlan::GoogleAiPro | PersonalPlan::GoogleAiUltra)
    ));
    *authority.paid_session.lock().unwrap() = Some(info.id);
    session.set_mode("default".into()).await.unwrap();
    let model = json!("gemini-4-neon");
    assert!(session.info().allows_option("model", &model));
    session.set_option("model".into(), model).await.unwrap();
    session
        .set_option("thought_level".into(), json!("low"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(80), async {
        edit(
            &session,
            &mut reader,
            &authority,
            &worktree,
            "approved.txt",
            Scenario::Approve,
        )
        .await;
        edit(
            &session,
            &mut reader,
            &authority,
            &worktree,
            "denied.txt",
            Scenario::Deny,
        )
        .await;
        edit(
            &session,
            &mut reader,
            &authority,
            &worktree,
            "stopped.txt",
            Scenario::Stop,
        )
        .await;
    })
    .await
    .unwrap();
    session.close().await.unwrap();
    assert!(supervisor.owned().is_empty());
}
