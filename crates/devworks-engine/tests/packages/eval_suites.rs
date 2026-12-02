//! Signed package inventory, installed files, real SQLite and the normal gateway.
use super::*;
use devworks_adapters::{fs::skills::NativeSkillFiles, index::NativeSourceTree};
use devworks_core::services::instructions::{SkillRoots, SuiteFolders};
use devworks_engine::runtime::InstructionComposition;
use devworks_test_support::{FaultFiles, FileOp};

const R: u32 = 34;
const LEGACY: u32 = 23;
const DOC: &str = "# Echo\n\n## What it measures\nThe recorded package echo call.\n\n## Graders\n### echo-ok\nChecks: the recorded call succeeded.\nCannot check: whether the call was necessary.\n\n## How to run\nGrade a recorded session.\n\n## Reading results\nOnly graded instances enter the pass rate.\n";

#[derive(Clone)]
pub(super) struct Declaration {
    pub(super) name: &'static str,
    pub(super) directory: &'static str,
    pub(super) files: Vec<(&'static str, Vec<u8>)>,
}

fn check() -> Value {
    json!({"id": "echo-ok", "ruleRef": "EXT-01", "measurement": "Proxy",
        "predicate": {"kind": "ToolSucceeded", "operation": "suite-pack/echo"}})
}

fn declaration(name: &'static str, directory: &'static str, measures: Value) -> Declaration {
    Declaration {
        name,
        directory,
        files: vec![
            ("SUITE.md", DOC.as_bytes().to_vec()),
            (
                "suite.json",
                serde_json::to_vec(&json!({"measures": measures, "checks": [check()]})).unwrap(),
            ),
            ("fixtures/expected.txt", b"recorded response".to_vec()),
        ],
    }
}

fn owned(name: &'static str, directory: &'static str) -> Declaration {
    declaration(
        name,
        directory,
        json!([
            {"kind": "PackageContribution", "name": "suite-pack/echo"},
            {"kind": "PackageContribution", "name": "suite-pack/skill"},
        ]),
    )
}

fn spec() -> Spec {
    Spec {
        content: true,
        contributions: vec!["echo", "skill"],
        eval_suites: vec![owned("quality", "evals/quality")],
        ..Spec::new("suite-pack", "1.0.0")
    }
}

fn boot_suites(a: &mut App) {
    let mut composition = a.composition();
    composition.authority = Arc::new(approvals::RealAuthority {
        store: a.store.clone(),
        clock: a.h.clock(),
    });
    composition.config.approval_resume_interval = Duration::from_secs(3600);
    let skills = a.h.root.join("managed-skills");
    let evals = a.h.root.join("managed-evals");
    composition.config.instructions = Some(InstructionComposition {
        source: Arc::new(NativeSourceTree::new()),
        files: Arc::new(NativeSkillFiles::new(&skills)),
        roots: SkillRoots {
            shared: None,
            harness: skills,
        },
        suites: Some(SuiteFolders {
            files: Arc::new(NativeSkillFiles::new(&evals)),
            roots: SkillRoots {
                shared: None,
                harness: evals,
            },
        }),
    });
    a.app = Some(a.rt.block_on(boot(composition)).unwrap());
}

fn query(
    a: &App,
    ctx: &InvocationContext,
    op: &str,
    revision: u32,
    mut body: Value,
) -> Result<Value, DomainErrorCode> {
    body["kind"] = json!(op);
    let frame = serde_json::to_vec(&json!({
        "mode": "Query", "protocol": "1.0-draft.1", "queryId": a.key("q"),
        "schemaRevision": revision, "body": body,
    }))
    .unwrap();
    match a.app().query(ctx, op, &frame).unwrap() {
        DomainQueryReply::Result { result, .. } => {
            Ok(serde_json::to_value(result).unwrap()["value"].clone())
        }
        DomainQueryReply::Rejected { fault, .. } => Err(fault.code),
    }
}

fn list(a: &App, ctx: &InvocationContext, revision: u32) -> Vec<Value> {
    query(
        a,
        ctx,
        "evals.suites",
        revision,
        json!({"page":{"limit":100}}),
    )
    .unwrap()["items"]
        .as_array()
        .unwrap()
        .clone()
}

fn get(a: &App, id: &Value) -> Value {
    query(a, &a.user, "evals.suite", R, json!({"suiteId": id})).unwrap()
}

fn command(
    a: &App,
    ctx: &InvocationContext,
    op: &str,
    revision: u32,
    mut body: Value,
) -> DomainCommandReply {
    body["kind"] = json!(op);
    let frame = serde_json::to_vec(&json!({
        "mode": "Command", "protocol": "1.0-draft.1", "requestKey": a.key("cmd"),
        "schemaRevision": revision, "body": body,
    }))
    .unwrap();
    a.app().command(ctx, op, &frame).unwrap()
}

fn value(reply: DomainCommandReply) -> Value {
    serde_json::to_value(applied(reply)).unwrap()["value"].clone()
}

fn proposed(a: &App, ctx: &InvocationContext, suite: &Value) -> Value {
    value(command(
        a,
        ctx,
        "evals.propose_suite",
        R,
        json!({
            "suiteId": suite["id"], "expectedRevision": suite["revision"],
            "contentDigest": suite["contentDigest"],
        }),
    ))
}

fn decision(a: &App, proposal: &Value) -> DomainCommandReply {
    let frame = serde_json::to_vec(&json!({
        "mode": "Command", "protocol": "1.0-draft.1", "requestKey": a.key("decision"),
        "schemaRevision": 3,
        "body": {"kind": "approvals.record_human_decision", "proposalId": proposal["id"],
            "expectedRevision": proposal["revision"], "contentDigest": proposal["contentDigest"],
            "decision": "Approve", "rationale": "Approve the exact tested measurement."},
    }))
    .unwrap();
    a.app().record_human_decision(&a.user, &frame).unwrap()
}

fn approve(a: &App, proposal: &Value) {
    applied(decision(a, proposal));
    a.rt.block_on(a.app().approval_resumes().tick()).unwrap();
}

fn activate(suite: &Value, target: &str) -> Value {
    json!({"suiteId": suite["id"], "expectedRevision": suite["latestRevision"], "targetRevision": target})
}

fn exception(suite: &Value) -> Value {
    json!({"suiteId": suite["id"], "expectedRevision": suite["latestRevision"], "checkId": "echo-ok",
        "matchedInstance": {"sessionId": "fixture-session", "sequence": "3",
            "entryId": "call-3", "kind": "tool_call"},
        "reason": "The fixture intentionally omits this call."})
}

fn configured(a: &App, projects: &[&str]) {
    package(a.domain(
        &a.user,
        "addons.configure",
        json!({
            "kind": "addons.configure", "packageId": "suite-pack",
            "expectedRevision": a.record("suite-pack").revision.get().to_string(),
            "config": {"schema": host_schema_ref(PROJECT_ENABLEMENT_SCHEMA).unwrap(),
                "value": {"disabledProjects": projects}},
        }),
    ));
}

fn rollback(a: &App, digest: &str) {
    package(a.lifecycle(
        &a.user,
        "addons.rollback",
        json!({
            "kind":"Rollback", "packageId":"suite-pack",
            "targetManifestDigest":digest,
            "expectedRegistryRevision":a.registry().to_string(),
            "expectedStateGeneration":a.record("suite-pack").state_generation.unwrap(),
        }),
    ));
}

#[test]
fn installed_signed_bundle_discloses_only_verified_owned_suites() {
    let _serial = serial();
    let mut a = App::unbooted(Harness::new(), None, None);
    boot_suites(&mut a);
    package(a.install(&a.user, &Spec::new("foreign-pack", "1.0.0")));
    let mut pack = spec();
    pack.contributions.push("role");
    let mut coupled = declaration(
        "coupled",
        "evals/coupled",
        json!([
            {"kind":"PackageContribution","name":"suite-pack/echo"},
            {"kind":"PackageContribution","name":"suite-pack/role"},
        ]),
    );
    coupled.files.push((
        "role.md",
        b"Reusable package content.
"
        .to_vec(),
    ));
    pack.eval_suites.extend([
        declaration(
            "foreign",
            "evals/foreign",
            json!([{"kind":"PackageContribution","name":"foreign-pack/echo"}]),
        ),
        declaration(
            "made-up",
            "evals/made-up",
            json!([{"kind":"PackageContribution","name":"suite-pack/missing"}]),
        ),
        declaration(
            "global",
            "evals/global",
            json!([{"kind":"Skill","name":"global-skill"}]),
        ),
        declaration(
            "self",
            "evals/self",
            json!([{"kind":"PackageContribution","name":"suite-pack/self"}]),
        ),
        owned("exceptions", "evals/exceptions"),
        owned("subject", "evals/subject"),
        owned("tampered", "evals/tampered"),
        owned("linked", "evals/linked"),
    ]);
    let mut unbound = owned("unbound", "evals/unbound");
    let definition = &mut unbound.files[1].1;
    let mut altered: Value = serde_json::from_slice(definition).unwrap();
    altered["checks"][0]["predicate"] = json!({
        "kind":"RecordFieldEquals","source":"WorkState","pointer":"/status","expected":"complete",
    });
    *definition = serde_json::to_vec(&altered).unwrap();
    pack.eval_suites.push(unbound);
    let mut foreign_check = owned("foreign-check", "evals/foreign-check");
    let definition = &mut foreign_check.files[1].1;
    let mut altered: Value = serde_json::from_slice(definition).unwrap();
    altered["checks"][0]["predicate"]["operation"] = json!("foreign-pack/echo");
    *definition = serde_json::to_vec(&altered).unwrap();
    pack.eval_suites
        .extend([foreign_check, coupled, owned("schemas", "schemas")]);
    pack.eval_suites[5]
        .files
        .push(("exceptions.json", b"[]".to_vec()));
    pack.eval_suites[6]
        .files
        .push(("inputs/SKILL.md", b"Change the subject.".to_vec()));
    let installed = package(a.install(&a.user, &pack));
    let digest = digest_of(&installed);
    let directory = a.h.root.join("packages/suite-pack").join(&digest);
    std::fs::write(
        directory.join("evals/tampered/fixtures/expected.txt"),
        b"changed! response",
    )
    .unwrap();
    let linked = directory.join("evals/linked/fixtures/expected.txt");
    std::fs::remove_file(&linked).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        directory.join("evals/quality/fixtures/expected.txt"),
        &linked,
    )
    .unwrap();
    #[cfg(not(unix))]
    {
        // Both names of a hard-linked file are refused by the verified reader.
        let target = a.h.root.join("linked-suite-target.txt");
        std::fs::copy(
            directory.join("evals/quality/fixtures/expected.txt"),
            &target,
        )
        .unwrap();
        std::fs::hard_link(target, &linked).unwrap();
    }

    let suites = list(&a, &a.user, R);
    assert_eq!(suites.len(), 1, "{suites:?}");
    let suite = &suites[0];
    assert_eq!(suite["name"], "suite-pack/quality");
    assert_eq!(suite["origin"], "Package");
    assert_eq!(
        suite["packageOrigin"],
        json!({
            "packageId": "suite-pack", "version": "1.0.0", "manifestDigest": digest,
            "contributionId": "suite-pack/quality", "directory": "evals/quality",
        })
    );
    assert_eq!(suite["state"], "Draft");
    assert!(suite["activeRevision"].is_null());
    assert_eq!(suite["measures"][0]["name"], "suite-pack/echo");
    assert_eq!(suite["measures"][1]["name"], "suite-pack/skill");
    assert_eq!(suite["resources"][0]["path"], "fixtures/expected.txt");
    assert_eq!(suite["resources"][0]["part"], "Fixture");
    assert!(list(&a, &a.user, LEGACY).is_empty());
}

#[test]
fn overlapping_package_suite_directories_are_refused_on_install() {
    let _serial = serial();
    let mut a = App::unbooted(Harness::new(), None, None);
    boot_suites(&mut a);
    let mut pack = spec();
    pack.eval_suites
        .push(owned("nested", "evals/quality/child"));
    let registry = a.registry();
    let reply = a.install(&a.user, &pack);
    assert_eq!(refused(reply).0, DomainErrorCode::InvalidArgument);
    assert_eq!(a.registry(), registry);
    assert!(list(&a, &a.user, R).is_empty());
}

#[test]
fn package_suite_approval_versions_history_and_project_enablement() {
    let _serial = serial();
    let mut a = App::unbooted(Harness::new(), None, None);
    boot_suites(&mut a);
    let mut pack = spec();
    let installed = package(a.install(&a.user, &pack));
    let registry = a.registry();
    let first = list(&a, &a.user, R).remove(0);
    let id = first["id"].clone();
    assert_eq!(first["revision"], "1");

    // The legacy caller cannot follow a guessed or retained package suite ID.
    for op in ["evals.suite", "evals.suite_history"] {
        let body = if op.ends_with("history") {
            json!({"suiteId": id, "page":{"limit":20}})
        } else {
            json!({"suiteId": id})
        };
        assert_eq!(
            query(&a, &a.user, op, LEGACY, body),
            Err(DomainErrorCode::NotFound)
        );
    }
    assert_eq!(
        refused(command(
            &a,
            &a.user,
            "evals.activate_suite",
            LEGACY,
            activate(&first, "1")
        ))
        .0,
        DomainErrorCode::NotFound
    );
    assert_eq!(
        refused(command(
            &a,
            &a.user,
            "evals.propose_suite",
            LEGACY,
            json!({
                "suiteId": id, "expectedRevision":"1", "contentDigest":first["contentDigest"],
            })
        ))
        .0,
        DomainErrorCode::NotFound
    );
    assert_eq!(
        refused(command(
            &a,
            &a.user,
            "evals.activate_suite",
            R,
            activate(&first, "1")
        ))
        .0,
        DomainErrorCode::ApprovalRequired
    );
    let proposal = proposed(&a, &a.user, &first);
    assert_eq!(proposal["state"], "Pending");
    assert_eq!(proposal["operationKind"], "evals.activate_suite");
    assert!(get(&a, &id)["activeRevision"].is_null());
    approve(&a, &proposal);
    let approved = get(&a, &id);
    assert_eq!(approved["activeRevision"], "1", "{approved}");
    assert_eq!(approved["approvalOutcome"], "Approved");
    assert_eq!(a.registry(), registry);
    assert_eq!(digest_of(&a.record("suite-pack")), digest_of(&installed));

    // The recorded package run requires no provider or Git host. It freezes the exact approved
    // version, then grades a terminal source from the selected project through the usual gateway.
    let session_id = super::id("package-eval-session");
    let session = session_id.clone();
    write(&*a.store, move |tx| {
        let user = ActorId(super::id("user-a"));
        tx.sessions()
            .insert_session(&devworks_core::ports::storage::StoredSession {
                id: session,
                conversation_id: super::id("package-eval-conversation"),
                agent_id: user.clone(),
                project_id: Some(ProjectId(super::id("project-a"))),
                root_id: None,
                title: "Recorded package session".into(),
                context_epoch: 0,
                revision: 1,
                created_by: user.clone(),
                created_at_ms: 1,
                closed_at_ms: Some(2),
                closed_by: Some(user),
                next_sequence: 1,
                checkpoint_sequence: 0,
            })
    })
    .unwrap();
    let mut run_request = json!({"projectId":"project-a","suiteId":id,"suiteRevision":"1",
        "modelId":"unused-for-recorded-suite","repetitions":"1","maxTokens":"128"});
    let estimate = query(
        &a,
        &a.user,
        "evals.suite_run_estimate",
        41,
        run_request.clone(),
    )
    .unwrap();
    assert_eq!(estimate["package"], approved["packageOrigin"]);
    assert_eq!(estimate["expectedRecordedRuns"], "1", "{estimate}");
    assert_eq!(estimate["expectedTrials"], "0");
    assert_eq!(estimate["estimatedMicroUsd"], "0");
    run_request["expectedEstimate"] = estimate["fingerprint"].clone();
    let run = match command(&a, &a.user, "evals.start_suite_run", 41, run_request) {
        DomainCommandReply::Recorded { receipt, .. } => match receipt.decision {
            DomainDecision::Accepted { operation_id } => operation_id.0,
            other => panic!("package suite run denied: {other:?}"),
        },
        other => panic!("package suite run not recorded: {other:?}"),
    };
    let report = a.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let view = query(
                    &a,
                    &a.user,
                    "evals.suite_run",
                    41,
                    json!({"projectId":"project-a","runId":run}),
                )
                .unwrap();
                if !matches!(view["state"].as_str(), Some("Queued" | "Running")) {
                    break view;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap()
    });
    assert_eq!(report["state"], "Complete", "{report}");
    assert_eq!(report["recordedReportIds"].as_array().unwrap().len(), 1);
    assert_eq!(report["usage"]["attempts"], "0");
    let recorded = query(
        &a,
        &a.user,
        "evals.results",
        1,
        json!({"sessionId":session_id, "page":{"limit":8}}),
    )
    .unwrap();
    assert_eq!(recorded["items"][0]["suite"]["revision"], "1");

    assert_eq!(
        refused(command(
            &a,
            &a.user,
            "evals.accept_exception",
            LEGACY,
            exception(&approved)
        ))
        .0,
        DomainErrorCode::NotFound
    );
    let denied_exception = serde_json::to_value(command(
        &a,
        &a.agent,
        "evals.accept_exception",
        R,
        exception(&approved),
    ))
    .unwrap();
    assert_eq!(
        denied_exception["code"], "PermissionDenied",
        "{denied_exception}"
    );
    let accepted = value(command(
        &a,
        &a.user,
        "evals.accept_exception",
        R,
        exception(&approved),
    ));
    assert_eq!(accepted["activeRevision"], "2");
    assert_eq!(accepted["packageOrigin"], approved["packageOrigin"]);
    assert_eq!(accepted["exceptions"][0]["approver"], "user-a");

    pack.version = "1.1.0".into();
    let upgrade = package(a.update(&a.user, &pack));
    let draft = get(&a, &id);
    assert_eq!(draft["revision"], "3");
    assert_eq!(draft["state"], "Draft");
    assert!(draft["activeRevision"].is_null());
    assert!(draft["exceptions"].as_array().unwrap().is_empty());
    assert_eq!(draft["contentDigest"], first["contentDigest"]);
    assert_eq!(draft["packageOrigin"]["version"], "1.1.0");
    assert_eq!(
        draft["packageOrigin"]["manifestDigest"],
        digest_of(&upgrade)
    );
    assert_eq!(
        refused(command(
            &a,
            &a.user,
            "evals.activate_suite",
            R,
            activate(&draft, "1")
        ))
        .0,
        DomainErrorCode::SourceChanged
    );
    let second_proposal = proposed(&a, &a.agent, &draft);
    approve(&a, &second_proposal);
    assert_eq!(get(&a, &id)["activeRevision"], "3");
    let project = a
        .user
        .clone()
        .with_lineage(Some(ProjectId(super::id("project-a"))), None, None);
    configured(&a, &["project-a"]);
    assert!(list(&a, &project, R).is_empty());
    assert_eq!(get(&a, &id)["activeRevision"], "3");
    configured(&a, &[]);
    assert_eq!(list(&a, &project, R)[0]["activeRevision"], "3");

    package(a.simple(&a.user, "addons.disable", "Disable", "suite-pack"));
    assert!(list(&a, &a.user, R).is_empty());
    package(a.simple(&a.user, "addons.enable", "Enable", "suite-pack"));
    assert_eq!(get(&a, &id)["activeRevision"], "3");
    rollback(&a, &digest_of(&installed));
    let rolled = get(&a, &id);
    assert_eq!(rolled["packageOrigin"]["version"], "1.0.0");
    assert!(rolled["activeRevision"].is_null());
    let restored = value(command(
        &a,
        &a.user,
        "evals.activate_suite",
        R,
        activate(&rolled, "2"),
    ));
    assert_eq!(restored["activeRevision"], "2");
    a.shutdown();
    // The old store holds the exclusive data-root lease until its last handle drops.
    let parking = Harness::new();
    drop(std::mem::replace(&mut a.store, parking.open()));
    a.store = a.h.open();
    boot_suites(&mut a);
    assert_eq!(get(&a, &id)["activeRevision"], "2");

    package(a.simple(&a.user, "addons.uninstall", "Uninstall", "suite-pack"));
    assert!(list(&a, &a.user, R).is_empty());
    let history = query(
        &a,
        &a.user,
        "evals.suite_history",
        R,
        json!({"suiteId":id, "page":{"limit":20}}),
    )
    .unwrap();
    assert_eq!(history["items"].as_array().unwrap().len(), 3);
    assert_eq!(history["items"][0]["packageOrigin"]["version"], "1.1.0");
    assert_eq!(history["items"][1]["packageOrigin"]["version"], "1.0.0");
    assert!(history["items"][1]["activeRevision"].is_null());
}

#[test]
fn pending_suite_approval_cannot_follow_a_package_update_with_the_same_contribution_ids() {
    let _serial = serial();
    let mut a = App::unbooted(Harness::new(), None, None);
    boot_suites(&mut a);
    let mut pack = spec();
    let first = package(a.install(&a.user, &pack));
    let draft = list(&a, &a.user, R).remove(0);
    let pending = proposed(&a, &a.agent, &draft);
    pack.version = "1.1.0".into();
    let new = package(a.update(&a.user, &pack));
    let approval = decision(&a, &pending);
    assert_eq!(refused(approval).0, DomainErrorCode::SourceChanged);
    let next = get(&a, &draft["id"]);
    assert_eq!(next["state"], "Draft");
    assert_eq!(next["revision"], "2");
    assert_eq!(next["measures"], draft["measures"]);
    assert_eq!(next["packageOrigin"]["manifestDigest"], digest_of(&new));
    assert!(next["activeRevision"].is_null());

    rollback(&a, &digest_of(&first));
    let original = get(&a, &draft["id"]);
    assert_eq!(original["state"], "Proposed");
    assert!(original["activeRevision"].is_null());
    approve(&a, &pending);
    let restored = get(&a, &draft["id"]);
    assert_eq!(restored["activeRevision"], "1");
    assert_eq!(
        restored["packageOrigin"]["manifestDigest"],
        digest_of(&first)
    );
}

#[test]
fn disabling_the_package_for_one_project_fences_an_exception_already_prepared_there() {
    let _serial = serial();
    let mut a = App::unbooted(Harness::new(), None, None);
    let gate = Arc::new(Gate::default());
    let files = FaultFiles::over(Arc::new(NativeArtifactFiles::new(
        a.h.root.clone(),
        a.h.root.with_extension("cache"),
    )));
    let fault_gate = gate.clone();
    files.after(FileOp::Publish, move |_, published| {
        if published {
            fault_gate.pass(IdKind::ArtifactVersion);
        }
    });
    a.artifact_files = Some(files);
    boot_suites(&mut a);
    package(a.install(&a.user, &spec()));
    let draft = list(&a, &a.user, R).remove(0);
    approve(&a, &proposed(&a, &a.user, &draft));
    let active = get(&a, &draft["id"]);
    let project = a
        .user
        .clone()
        .with_lineage(Some(ProjectId(id("project-a"))), None, None);
    assert_eq!(list(&a, &project, R)[0]["activeRevision"], "1");

    gate.arm(IdKind::ArtifactVersion);
    let outcome = std::thread::scope(|scope| {
        let _release = Release(gate.clone());
        let pending = scope.spawn(|| {
            command(
                &a,
                &project,
                "evals.accept_exception",
                R,
                exception(&active),
            )
        });
        if !gate.entered(Duration::from_secs(10)) {
            gate.release();
            panic!(
                "exception did not stage its artifact: {:?}",
                pending.join().unwrap()
            );
        }
        configured(&a, &["project-a"]);
        gate.release();
        pending.join().unwrap()
    });

    assert_eq!(refused(outcome).0, DomainErrorCode::NotFound);
    assert!(list(&a, &project, R).is_empty());
    assert_eq!(
        query(
            &a,
            &project,
            "evals.suite",
            R,
            json!({"suiteId":active["id"]})
        ),
        Err(DomainErrorCode::NotFound)
    );
    // Immutable, previously visible evidence keeps its normal workspace artifact visibility.
    let reference = serde_json::from_value(active["documentation"].clone()).unwrap();
    let (archived, _) = a
        .app()
        .artifacts()
        .read_exact(&*a.store, &project, &reference, 1 << 20)
        .unwrap();
    assert_eq!(archived, DOC.as_bytes());
    let current = get(&a, &active["id"]);
    assert_eq!(current["activeRevision"], "1");
    assert_eq!(current["latestRevision"], "1");
    assert!(current["exceptions"].as_array().unwrap().is_empty());
}

#[test]
fn a_package_suite_staging_failure_preserves_folder_suites_and_retries_once_available() {
    use devworks_core::ports::files::FileFault;
    use std::sync::atomic::AtomicBool;

    let _serial = serial();
    let mut a = App::unbooted(Harness::new(), None, None);
    let folder = a.h.root.join("managed-evals/local");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("SUITE.md"), DOC.replace("# Echo", "# Local")).unwrap();
    std::fs::write(
        folder.join("suite.json"),
        json!({
            "measures":[{"kind":"Skill", "name":"local"}],"checks":[check()],
        })
        .to_string(),
    )
    .unwrap();

    let files = FaultFiles::over(Arc::new(NativeArtifactFiles::new(
        a.h.root.clone(),
        a.h.root.with_extension("cache"),
    )));
    let unavailable = Arc::new(AtomicBool::new(true));
    let attempts = Arc::new(AtomicUsize::new(0));
    let fail = unavailable.clone();
    let count = attempts.clone();
    let target = sha256_hex(b"recorded response");
    files.before(FileOp::Publish, move |call| {
        if call.digest == target {
            count.fetch_add(1, Ordering::SeqCst);
            if fail.load(Ordering::SeqCst) {
                return Err(FileFault::Unsupported(
                    "fixture temporarily unavailable".into(),
                ));
            }
        }
        Ok(())
    });
    a.artifact_files = Some(files);
    boot_suites(&mut a);
    package(a.install(&a.user, &spec()));

    assert_eq!(list(&a, &a.user, R)[0]["name"], "local");
    assert_eq!(list(&a, &a.user, LEGACY).len(), 1);
    assert_eq!(list(&a, &a.user, R).len(), 1);
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "no retry during the cooldown"
    );

    unavailable.store(false, Ordering::SeqCst);
    a.h.advance(5_001);
    let listed = list(&a, &a.user, R);
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert!(
        listed
            .iter()
            .any(|suite| suite["name"] == "suite-pack/quality")
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}
