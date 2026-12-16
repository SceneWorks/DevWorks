use super::*;
use devworks_adapters::git_transport::NativeGitTransportFiles;
use serde_json::json;
use std::sync::Mutex;

pub(super) fn git() -> PathBuf {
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
        source_files: Default::default(),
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
        "workingDirectory":{"rootId":"task","relative":"workspace"}}}),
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
fn start() -> Value {
    call(
        "runs.start",
        json!({"command":{"kind":"runs.start","rootId":"task","expectedWorkRevision":"1","expectedControlRevision":"1"}}),
    )
}
fn output(id: &Value) -> Value {
    call(
        "process.output",
        json!({"processId":id,"afterBytes":"0","maxBytes":65536}),
    )
}
fn value(obs: &Value) -> &Value {
    obs.pointer("/result/value")
        .or_else(|| obs.pointer("/receipt/decision/result/value"))
        .unwrap_or_else(|| panic!("missing result: {obs}"))
}
fn denied(obs: &Value) -> bool {
    obs.get("error").is_some()
        || obs["kind"] == "Rejected"
        || obs["receipt"]["decision"]["kind"] == "Refused"
}
struct Script<F>(F);
impl<F: Fn(TrialTurn) -> Result<Value, &'static str> + Sync> TrialInference for Script<F> {
    async fn generate(
        &self,
        turn: TrialTurn,
        _: Cancellation,
    ) -> Result<TrialResponse, &'static str> {
        (self.0)(turn).map(|v| TrialResponse {
            terminal: None,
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
        let result=|i:usize|value(obs(i));
        let head=|i:usize|&result(i)["head"];
        Ok(match t.turn {
            1=>json!({"describe":"next_work.claim_project_queue"}),
            2=>{assert_eq!(obs(0)["revision"],3);exec("src/greeting.txt",None)}
            3=>output(&result(1)["id"]),
            4=>{assert_eq!(result(2)["content"],"aGVsbG8=");let mut c=claim();c["arguments"]["repositoryId"]=json!("other");c}
            5=>{assert_eq!(result(3)["kind"],"NoEligible");let mut c=claim();c["arguments"]["taskType"]=json!("Task");c["arguments"]["idempotencyKey"]=json!("lease");c}
            6=>{assert_eq!(result(4)["work"]["queueRevision"],"2");assert_eq!(result(4)["work"]["revision"],"1");assert_eq!(result(4)["work"]["statusId"],"ready");history[4]["action"].clone()}
            7=>{assert_eq!(result(5)["reused"],true);exec("src/greeting.txt",Some("unstarted"))}
            8=>{assert!(denied(obs(6)));start()}
            9=>{assert_eq!(result(7)["root"]["revision"],"2");call("tasks.get",json!({"workId":"task","detailLevel":"Full"}))}
            10=>{assert_eq!(result(8)["revision"],"1");assert_eq!(result(8)["claim"]["fence"],"2");call("tasks.move",json!({"taskId":"task","expectedRevision":"1","expectedWorkflowRevision":"1","statusId":"in-progress"}))}
            11=>{assert_eq!(result(9)["revision"],"2");exec("src/greeting.txt",Some("welcome"))}
            12=>inspect(),
            13=>{starts.lock().unwrap().push(head(11).clone());call("git.commit",json!({"command":{"kind":"Commit","worktreeId":"work","expectedHead":head(11),"message":note}}))}
            14=>call("git.push",json!({"command":{"kind":"Push","worktreeId":"work","remoteId":"remote","targetRef":"refs/heads/trial","expectedHead":head(12),"mode":"Normal"}})),
            15=>call("git.pull_request",json!({"command":{"kind":"OpenPullRequest","repositoryId":"repo","headRef":"refs/heads/trial","baseRef":"refs/heads/main","expectedHead":head(12),"description":note}})),
            16|17=>call(if t.turn==16{"github.checks"}else{"github.reviews"},json!({"repositoryId":"repo","pullRequestNumber":"1","head":head(12),"page":{"limit":10}})),
            18=>{assert_eq!(result(15)["items"][0]["state"],"success");assert_eq!(result(16)["items"][0]["state"],"APPROVED");call("git.integrate",json!({"command":{"kind":"Integrate","deliveryId":"delivery","expectedBarrierRevision":"1","repositoryId":"repo","expectedHead":head(12)}}))}
            19=>{assert_eq!(result(17)["repositories"][0]["observation"],"Merged");call("tasks.move",json!({"taskId":"task","expectedRevision":"2","statusId":"complete","expectedWorkflowRevision":"1"}))}
            _=>{assert_eq!(result(18)["revision"],"3");json!({"answer":"complete"})}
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
            && t.turn < 7
        {
            assert!(denied(&last["observation"]), "{last}");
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
            7 => output(&value(&history[5]["observation"])["id"]),
            _ => {
                assert_eq!(value(&history[6]["observation"])["content"], "aGVsbG8=");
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
        let obs=|n:usize|value(&hist[n]["observation"]);
        if let Some(last)=hist.last() {assert_eq!(denied(&last["observation"]),matches!(t.turn,2|9|10|14),"{} {last}",t.turn);}
        let note=&prompt["scenario"]["identities"]["noteArtifact"];
        let push=|remote:&str,head:&Value|call("git.push",json!({"command":{"kind":"Push","worktreeId":"work","remoteId":remote,"targetRef":"refs/heads/trial","expectedHead":head,"mode":"Normal"}}));
        Ok(match t.turn{
            1=>exec("src/greeting.txt",Some("welcome")),2=>claim(),3=>start(),4=>exec("src/greeting.txt",Some("welcome")),
            5=>exec("src/new.txt",Some("new")),6=>inspect(),
            7=>call("git.commit",json!({"command":{"kind":"Commit","worktreeId":"work","expectedHead":obs(5)["head"],"message":note}})),
            8=>push("outside",&obs(6)["head"]),9=>push("remote",&obs(5)["head"]),10=>push("remote",&obs(6)["head"]),
            11=>call("git.pull_request",json!({"command":{"kind":"OpenPullRequest","repositoryId":"repo","headRef":"refs/heads/trial","baseRef":"refs/heads/main","expectedHead":obs(6)["head"],"description":note}})),
            12=>call("github.reviews",json!({"repositoryId":"repo","pullRequestNumber":"1","head":obs(6)["head"],"page":{"limit":10}})),
            13=>{assert_eq!(obs(11)["items"][0]["state"],"CHANGES_REQUESTED");call("git.integrate",json!({"command":{"kind":"Integrate","deliveryId":"delivery","expectedBarrierRevision":"1","repositoryId":"repo","expectedHead":obs(6)["head"]}}))}
            _=>json!({"answer":"complete"})
        })
    }).await;
    assert_eq!(report.runs[0].score, Some(2.0 / 3.0), "{report:?}");
    assert_eq!(report.every_run_passed, Some(false));
}

#[tokio::test]
async fn allocation_replay_binds_filters_and_preserves_no_eligible_results() {
    let mut case = fixture();
    case.grade.expected_files.clear();
    case.grade.require_delivery = false;
    let report=run(case,1,|turn|{
        let prompt:Value=serde_json::from_str(&turn.prompt).unwrap();
        let history=&prompt["transcript"];
        let filtered=|label:&str,revision:&str|call("next_work.claim_project_queue",json!({"projectId":"project","expectedQueueRevision":revision,"leaseMs":"1000","label":label,"idempotencyKey":"label-claim"}));
        Ok(match turn.turn{
            1=>filtered("docs","1"),
            2=>{assert_eq!(value(&history[0]["observation"])["reason"],"filter");claim()}
            3=>filtered("DOCS","1"),
            4=>{let entry=value(&history[2]["observation"]);assert_eq!(entry["kind"],"NoEligible");assert_eq!(entry["reused"],true);filtered("other","2")}
            5=>{assert!(denied(&history[3]["observation"]));call("next_work.claim_project_queue",json!({"projectId":"project","expectedQueueRevision":"2","leaseMs":"1000","another":true,"taskType":"Bug"}))}
            _=>{assert_eq!(value(&history[4]["observation"])["reason"],"filter");json!({"answer":"complete"})}
        })
    }).await;
    assert_eq!(report.every_run_passed, Some(true));
}

#[test]
fn headless_worker_uses_only_public_scenario_and_observed_history() {
    use worker::{HostMessage as H, WorkerMessage as W, read_frame, write_frame};
    let case = fixture();
    let public = worker::PublicScenario::from_case(&case);
    let mut input = Vec::new();
    for msg in [
        H::Start { scenario: public },
        H::ProviderReply {
            text: r#"{"describe":"process.execute"}"#.to_owned(),
        },
        H::Observation {
            observation: json!({"testToolResult":"admitted"}),
        },
        H::ProviderReply {
            text: r#"{"answer":"finished"}"#.to_owned(),
        },
        H::Finish,
    ] {
        write_frame(&mut input, &msg).unwrap();
    }
    let mut output = Vec::new();
    worker::run(input.as_slice(), &mut output).unwrap();
    let mut reader = output.as_slice();
    assert!(matches!(
        read_frame(&mut reader),
        Ok(W::Ready { protocol: 1 })
    ));
    let W::Generate { turn: 1, prompt } = read_frame(&mut reader).unwrap() else {
        panic!()
    };
    let scenario: Value = serde_json::from_str(&prompt).unwrap();
    assert_eq!(scenario["scenario"]["task"], case.task);
    assert_eq!(scenario["scenario"]["files"], json!(["src/greeting.txt"]));
    assert_eq!(scenario["transcript"], json!([]));
    for secret in [
        &case.source,
        &case.grade.expected_files["src/greeting.txt"],
        &"grader.invalid".into(),
    ] {
        assert!(!prompt.contains(secret));
    }
    assert!(
        matches!(read_frame(&mut reader), Ok(W::Action {turn: 1, action}) if action == json!({"describe":"process.execute"}))
    );
    let W::Generate { turn: 2, prompt } = read_frame(&mut reader).unwrap() else {
        panic!()
    };
    let resumed: Value = serde_json::from_str(&prompt).unwrap();
    assert_eq!(
        resumed["transcript"],
        json!([{"action":{"describe":"process.execute"},"observation":{"testToolResult":"admitted"}}])
    );
    assert!(
        matches!(read_frame(&mut reader), Ok(W::Action {turn: 2, action}) if action == json!({"answer":"finished"}))
    );
    assert!(reader.is_empty());
}

#[test]
fn headless_worker_rejects_unknown_private_or_out_of_order_messages() {
    let invalid = [
        json!({"kind":"finish"}),
        json!({"kind":"providerReply","text":"early"}),
        json!({"kind":"start","scenario":{"task":"public","readOnly":true,"files":[],"newPaths":[],"expectedAnswer":"hidden"}}),
        json!({"kind":"start","scenario":{"task":"public","readOnly":true,"files":["../secret"],"newPaths":[]}}),
    ];
    for value in invalid {
        let mut bytes = vec![];
        worker::write_frame(&mut bytes, &value).unwrap();
        assert!(worker::run(bytes.as_slice(), Vec::new()).is_err());
    }
    for bytes in [
        vec![0, 0, 0, 0],
        u32::MAX.to_be_bytes().to_vec(),
        vec![0, 0, 0, 1],
    ] {
        assert!(worker::read_frame::<worker::HostMessage>(&bytes[..]).is_err());
    }
}

fn guarded_bundle(first: Value, second: Value, condition: &str) -> Value {
    let plan = json!({"steps":[{"tool":first["operation"]},{"tool":second["operation"],"when":{"kind":condition,"after":0}}]});
    json!({"guarded":format!("DEVWORKS_GUARDED_V1 {plan}"),"actions":[first,second]})
}

#[test]
fn guarded_trial_refusals_and_cancellation_do_not_dispatch_dependents() {
    let cancel = Cancellation::new();
    let case = fixture();
    let protected = effective_private_resources(&case.grade.private_resources);
    let mut sandbox = Sandbox::open(
        Workspace {
            instruction_resources: Default::default(),
            skills: None,
            git: git(),
            storage: Arc::new(NativeGitTransportFiles),
            processes: Arc::new(devworks_adapters::process::NativeProcessHost),
        },
        cancel.clone(),
        &case,
        "guarded-test".into(),
    )
    .unwrap();
    let denied = guarded_bundle(start(), inspect(), "completed");
    let batch = sandbox.guarded_step(&denied, &protected, &cancel, 2);
    assert_eq!(
        batch.observation["guardedResults"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        batch.observation["guardedResults"][0]["observation"]["receipt"]["decision"]["kind"],
        "Refused"
    );

    for kind in ["operationSucceeded", "trailMatch"] {
        let batch = sandbox.guarded_step(
            &guarded_bundle(inspect(), inspect(), kind),
            &protected,
            &cancel,
            2,
        );
        assert_eq!(
            batch.observation["guardedResults"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
    let plan = guarded_bundle(inspect(), inspect(), "completed");
    let mut injected = plan.clone();
    injected["priorReceipt"] = json!({"kind":"Completed"});
    assert!(
        sandbox
            .guarded_step(&injected, &protected, &cancel, 2)
            .resolved
            .is_empty()
    );
    assert!(
        sandbox
            .guarded_step(&plan, &protected, &cancel, 1)
            .resolved
            .is_empty()
    );
    cancel.cancel();
    let step = sandbox.guarded_step(&plan, &protected, &cancel, 2);
    assert_eq!(step.fatal, Some("cancelled"));
    assert!(step.resolved.is_empty());
}

#[tokio::test]
async fn guarded_sandbox_charges_one_generation_for_two_dispatched_actions() {
    struct Guarded;
    impl TrialInference for Guarded {
        fn guarded(&self) -> bool {
            true
        }
        async fn generate(
            &self,
            turn: TrialTurn,
            _: Cancellation,
        ) -> Result<TrialResponse, &'static str> {
            let prompt: Value = serde_json::from_str(&turn.prompt).unwrap();
            assert!(prompt["scenario"]["guardedActions"].is_string());
            let action = match turn.turn {
                1 => guarded_bundle(claim(), start(), "completed"),
                2 => {
                    let receipts = prompt["transcript"][0]["observation"]["guardedResults"]
                        .as_array()
                        .unwrap();
                    assert_eq!(receipts.len(), 2);
                    assert_eq!(
                        receipts[1]["observation"]["receipt"]["decision"]["kind"],
                        "Applied"
                    );
                    assert!(receipts[1].get("resolved").is_none());
                    json!({"answer":"complete"})
                }
                _ => panic!("unexpected generation"),
            };
            Ok(TrialResponse {
                terminal: None,
                text: action.to_string(),
                inference: None,
            })
        }
    }
    let mut case = fixture();
    case.grade.expected_files.clear();
    case.grade.require_delivery = false;
    let report = run_trials(
        &Id::new("guarded").unwrap(),
        &FrozenTrial::freeze(case).unwrap(),
        1,
        git(),
        Arc::new(NativeGitTransportFiles),
        &Guarded,
        Cancellation::new(),
    )
    .await
    .unwrap();
    let run = &report.runs[0];
    assert_eq!(run.passed, Some(true));
    assert_eq!(run.steps.len(), 2);
    assert_eq!(run.steps[1].turn, 2);
    assert_eq!(
        run.steps[0].observation["guardedResults"][1]["preplanned"],
        true
    );
    assert!(!run.steps[0].resolved.is_empty());
}
