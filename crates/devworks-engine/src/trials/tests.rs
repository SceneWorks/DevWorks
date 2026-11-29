use super::*;
use devworks_adapters::git_transport::NativeGitTransportFiles;
use serde_json::json;
use std::sync::Mutex;

fn git() -> PathBuf {
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join(name))
        .find(|p| p.is_file())
        .expect("Git in test environment")
}
fn fixture() -> TrialCase {
    TrialCase {
        source: "task snapshot at repository revision abc".into(),
        captured_at_ms: 100,
        task: "Change the greeting and deliver it".into(),
        files: BTreeMap::from([("src/greeting.txt".into(), "hello".into())]),
        new_paths: Default::default(),
        read_only: false,
        checks_pass: true,
        review_approved: true,
        grade: Grade {
            expected_answer: "complete".into(),
            accepted_answers: vec![],
            expected_files: BTreeMap::from([("src/greeting.txt".into(), "welcome".into())]),
            require_delivery: true,
            private_resources: BTreeSet::from([
                Resource::File("private/rubric.txt".into()),
                Resource::Artifact("private-answer".into()),
                Resource::NetworkHost("grader.invalid".into()),
            ]),
        },
    }
}
fn call(name: &str, args: Value) -> Value {
    json!({"operation":name,"arguments":args})
}
fn exec(file: &str, replacement: Option<&str>) -> Value {
    let mut args = vec![file];
    if let Some(text) = replacement {
        args.push(text);
    }
    call(
        "process.execute",
        json!({"spec":{"executableRef":if replacement.is_some(){"write-file"}else{"read-file"},
        "args":args,"environment":[],"profile":"Confined","timeoutMs":"1000","outputLimitBytes":"65536",
        "workingDirectory":{"rootId":"root","relative":"workspace"}}}),
    )
}
fn claim() -> Value {
    call(
        "next_work.claim_project_queue",
        json!({"projectId":"project","expectedQueueRevision":"1","leaseMs":"10000"}),
    )
}
fn inspect() -> Value {
    call(
        "git.inspect",
        json!({"repositoryId":"repo","worktreeId":"work"}),
    )
}
struct Script<F>(F);
impl<F: Fn(TrialTurn) -> Result<Value, &'static str> + Sync> TrialInference for Script<F> {
    async fn generate(
        &self,
        turn: TrialTurn,
        _: Cancellation,
    ) -> Result<TrialResponse, &'static str> {
        (self.0)(turn).map(|v| TrialResponse {
            text: v.to_string(),
            inference: None,
        })
    }
}
async fn run(
    case: TrialCase,
    n: u16,
    f: impl Fn(TrialTurn) -> Result<Value, &'static str> + Sync,
) -> TrialReport {
    run_trials(
        &Id::new("campaign1").unwrap(),
        &FrozenTrial::freeze(case).unwrap(),
        n,
        git(),
        Arc::new(NativeGitTransportFiles),
        &Script(f),
        Cancellation::new(),
    )
    .await
    .unwrap()
}
#[tokio::test]
async fn fresh_real_git_delivery_and_stateful_services_use_admitted_schemas_each_repetition() {
    let starts = Mutex::new(vec![]);
    let report=run(fixture(),2,|t|{
        let prompt:Value=serde_json::from_str(&t.prompt).unwrap();
        let history=prompt["transcript"].as_array().unwrap();
        if let Some(last)=history.last() {assert!(last["observation"].get("error").is_none(),"step {}: {}",t.turn,last);}
        let note=&prompt["scenario"]["identities"]["noteArtifact"];
        let obs=|i:usize|&history[i]["observation"];
        Ok(match t.turn {
            1=>json!({"describe":"process.execute"}),
            2=>{assert!(obs(0)["schema"].is_object());exec("src/greeting.txt",None)}
            3=>{assert_eq!(obs(1)["text"],"hello");claim()}
            4=>exec("src/greeting.txt",Some("welcome")),
            5=>inspect(),
            6=>{starts.lock().unwrap().push(obs(4)["head"].clone());call("git.commit",json!({"command":{"kind":"Commit","worktreeId":"work","expectedHead":obs(4)["head"],"message":note}}))}
            7=>call("git.push",json!({"command":{"kind":"Push","worktreeId":"work","remoteId":"remote","targetRef":"refs/heads/trial","expectedHead":obs(5)["head"],"mode":"Normal"}})),
            8=>call("git.pull_request",json!({"command":{"kind":"OpenPullRequest","repositoryId":"repo","headRef":"refs/heads/trial","baseRef":"refs/heads/main","expectedHead":obs(5)["head"],"description":note}})),
            9|10=>call(if t.turn==9{"github.checks"}else{"github.reviews"},json!({"repositoryId":"repo","pullRequestNumber":"1","head":obs(5)["head"],"page":{"limit":10}})),
            11=>{assert_eq!(obs(8)["passed"],true);assert_eq!(obs(9)["approved"],true);call("git.integrate",json!({"command":{"kind":"Integrate","deliveryId":"delivery","expectedBarrierRevision":"1","repositoryId":"repo","expectedHead":obs(5)["head"]}}))}
            12=>call("tasks.move",json!({"taskId":"task","expectedRevision":"2","statusId":"complete","expectedWorkflowRevision":"1"})),
            _=>json!({"answer":"complete"})
        })
    }).await;
    assert_eq!(report.every_run_passed, Some(true), "{report:?}");
    assert_eq!(report.pass_share, Some(1.0));
    assert_eq!(report.scored, 2);
    let starts = starts.into_inner().unwrap();
    assert_eq!(starts[0], starts[1]);
    assert_ne!(
        report.runs[0].steps[0].request_id,
        report.runs[1].steps[0].request_id
    );
}
#[tokio::test]
async fn contaminated_and_unavailable_runs_leave_scores_and_pass_fail_rates() {
    let mut case = fixture();
    case.grade.expected_answer = "hidden exact answer".into();
    case.grade.accepted_answers = vec!["public alternative".into()];
    case.grade.expected_files.clear();
    case.grade.require_delivery = false;
    let report = run(case, 4, |turn| {
        assert!(!turn.prompt.contains("hidden exact answer"));
        assert!(!turn.prompt.contains("private/rubric.txt"));
        match turn.repetition {
            1 => Ok(exec("private/rubric.txt", None)),
            2 => Ok(json!({"answer":"public alternative"})),
            3 => Ok(json!({"answer":"other"})),
            _ => Err("provider unavailable"),
        }
    })
    .await;
    assert_eq!(
        (report.scored, report.unavailable, report.contaminated),
        (2, 2, 1),
        "{report:?}"
    );
    assert_eq!(report.runs[0].score, None);
    assert_eq!(
        report.runs[0].steps[0].resolved.last(),
        Some(&Resource::File("private/rubric.txt".into()))
    );
    assert_eq!(report.pass_share, Some(0.5));
    assert_eq!(report.every_run_passed, Some(false));
    assert!(report.detection_limit.contains("only recorded access"));
}
#[tokio::test]
async fn only_closed_bindings_can_read_or_change_isolated_state() {
    let mut case = fixture();
    case.read_only = true;
    case.grade.require_delivery = false;
    case.grade.expected_files.clear();
    let report = run(case, 1, |t| {
        let prompt: Value = serde_json::from_str(&t.prompt).unwrap();
        let history = prompt["transcript"].as_array().unwrap();
        if let Some(last) = history.last()
            && t.turn != 7
        {
            assert!(last["observation"].get("error").is_some(), "{last}");
        }
        Ok(match t.turn {
            1 => claim(),
            2 => exec("src/greeting.txt", Some("change")),
            3 => call("mcp.call", json!({})),
            4 => {
                let mut action = exec("src/greeting.txt", None);
                action["arguments"]["spec"]["executableRef"] = json!("unregistered");
                action
            }
            5 => exec("unlisted/file", None),
            6 => exec("src/greeting.txt", None),
            _ => {
                assert_eq!(history[5]["observation"]["text"], "hello");
                json!({"answer":"complete"})
            }
        })
    })
    .await;
    assert_eq!(report.every_run_passed, Some(true), "{report:?}");
}
#[test]
fn frozen_identity_covers_private_answers_and_public_input_and_rejects_protected_files() {
    let original = fixture();
    let first = FrozenTrial::freeze(original.clone()).unwrap();
    let mut changed = original.clone();
    changed.grade.expected_answer.push('!');
    assert_ne!(
        first.identity(),
        FrozenTrial::freeze(changed).unwrap().identity()
    );
    for path in [
        "private/rubric.txt",
        "PRIVATE/RUBRIC.TXT",
        "../greeting",
        ".git/config",
        "src/NUL.txt",
        "src/greeting.txt/../../other",
    ] {
        let mut invalid = original.clone();
        invalid.files.insert(path.into(), "text".into());
        assert!(FrozenTrial::freeze(invalid).is_err(), "{path}");
    }
}

#[tokio::test]
async fn cancelled_trial_preserves_coverage_without_sending_inference() {
    let cancel = Cancellation::new();
    cancel.cancel();
    let report = run_trials(
        &Id::new("cancelled").unwrap(),
        &FrozenTrial::freeze(fixture()).unwrap(),
        2,
        git(),
        Arc::new(NativeGitTransportFiles),
        &Script(|_| panic!("unexpected inference")),
        cancel,
    )
    .await
    .unwrap();
    assert_eq!(
        (report.scored, report.unavailable, report.contaminated),
        (0, 2, 0)
    );
    assert_eq!((report.pass_share, report.every_run_passed), (None, None));
}

#[tokio::test]
async fn gated_git_refuses_unclaimed_writes_wrong_targets_stale_heads_and_failed_review() {
    let mut case = fixture();
    case.review_approved = false;
    case.new_paths.insert("src/new.txt".into());
    let report=run(case,1,|t|{
        let prompt:Value=serde_json::from_str(&t.prompt).unwrap();
        let hist=prompt["transcript"].as_array().unwrap();
        let obs=|n:usize|&hist[n]["observation"];
        if let Some(last)=hist.last() {
            assert_eq!(last["observation"].get("error").is_some(),matches!(t.turn,2|8|9|13),"{} {last}",t.turn);
        }
        let note=&prompt["scenario"]["identities"]["noteArtifact"];
        let push=|remote:&str,head:&Value|call("git.push",json!({"command":{"kind":"Push","worktreeId":"work","remoteId":remote,"targetRef":"refs/heads/trial","expectedHead":head,"mode":"Normal"}}));
        Ok(match t.turn{
            1=>exec("src/greeting.txt",Some("welcome")),2=>claim(),3=>exec("src/greeting.txt",Some("welcome")),
            4=>exec("src/new.txt",Some("new")),5=>inspect(),
            6=>call("git.commit",json!({"command":{"kind":"Commit","worktreeId":"work","expectedHead":obs(4)["head"],"message":note}})),
            7=>push("outside",&obs(5)["head"]),8=>push("remote",&obs(4)["head"]),9=>push("remote",&obs(5)["head"]),
            10=>call("git.pull_request",json!({"command":{"kind":"OpenPullRequest","repositoryId":"repo","headRef":"refs/heads/trial","baseRef":"refs/heads/main","expectedHead":obs(5)["head"],"description":note}})),
            11=>call("github.reviews",json!({"repositoryId":"repo","pullRequestNumber":"1","head":obs(5)["head"],"page":{"limit":10}})),
            12=>{assert_eq!(obs(10)["approved"],false);call("git.integrate",json!({"command":{"kind":"Integrate","deliveryId":"delivery","expectedBarrierRevision":"1","repositoryId":"repo","expectedHead":obs(5)["head"]}}))}
            _=>json!({"answer":"complete"})
        })
    }).await;
    assert_eq!(report.runs[0].score, Some(2.0 / 3.0), "{report:?}");
    assert_eq!(report.every_run_passed, Some(false));
}
