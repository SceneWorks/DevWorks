use super::*;
use devworks_core::{
    ports::storage::{
        ConfigScope, DiagnosticFilter, ReadOptions, StorageError, WriteOptions, read_snapshot,
        run_write,
    },
    protocol::{
        data::GraphResult,
        records::{IndexFreshnessState, RepositoryRecord},
    },
    services::diagnostics::channels::REPOSITORY_INDEXING,
    settings::catalog::descriptor,
};
use devworks_desktop::{backend::Backend, host::Engine, ops, shell::Shell};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};
fn git(path: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
/// What the runtime recorded about its discovery scans (shown when a discovery assertion fails).
fn discovery_problems(engine: &Engine) -> Vec<String> {
    read_snapshot(
        &**engine.host().runtime().store(),
        &ReadOptions::default(),
        |s| {
            s.diagnostics().diagnostics(
                &DiagnosticFilter {
                    component: Some(REPOSITORY_INDEXING.into()),
                    operation: Some("indexing.discover".into()),
                    ..DiagnosticFilter::default()
                },
                50,
            )
        },
    )
    .map_or_else(
        |e| vec![format!("diagnostics unreadable: {e}")],
        |rows| {
            rows.into_iter()
                .map(|d| format!("{}: {}", d.severity, d.message))
                .collect()
        },
    )
}
struct Fx {
    root: Root,
    engine: Engine,
    repo: PathBuf,
    record: RepositoryRecord,
}
impl Fx {
    fn new(name: &str) -> Self {
        let mut rust = String::from(
            "pub fn target() {}\npub fn caller(){target();}\npub fn outer(){caller();}\n",
        );
        for i in 0..120 {
            rust.push_str(&format!("pub fn item_{i}() {{}}\n"));
        }
        Self::with(
            name,
            &[
                ("src/lib.rs", rust),
                (
                    "README.md",
                    "# Original guide\nCaptured repository instructions.\n".into(),
                ),
                (
                    "long.txt",
                    format!("{}\nsecond line\n", "世界".repeat(40000)),
                ),
                ("empty.txt", String::new()),
            ],
        )
    }
    /// A registered, discovered repository `svc` of `files` (path and text).
    fn with(name: &str, files: &[(&str, String)]) -> Self {
        let root = Root::new(name);
        let base = devworks_core::ports::indexing::SourceTree::canonical_dir(
            &devworks_adapters::index::NativeSourceTree::new(),
            &root.dir("sources"),
        )
        .unwrap();
        let repo = base.join("svc");
        for (path, text) in files {
            let path = repo.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "original"]);
        let engine = start(&root);
        let d = descriptor("repositories.baseDirectory").unwrap();
        let assignment=serde_json::from_value(json!({"key":"repositories.baseDirectory","value":{"schema":d.schema_ref(),"value":base.display().to_string()}})).unwrap();
        let user = engine.host().user().clone();
        run_write(
            &**engine.host().runtime().store(),
            WriteOptions::fixture(),
            move |tx| {
                devworks_core::services::settings::apply_human_assignments(
                    tx,
                    &user,
                    &ConfigScope::Workspace,
                    &[assignment],
                    json!({}),
                )
                .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
            },
        )
        .unwrap();
        let b = engine.backend();
        let (records, more) =
            ops::discover_result(b.query("indexing.discover", &ops::discover(&*b))).unwrap();
        assert!(!more);
        assert_eq!(
            records.len(),
            1,
            "recorded discovery problems: {:?}",
            discovery_problems(&engine)
        );
        Self {
            root,
            engine,
            repo,
            record: records.into_iter().next().unwrap(),
        }
    }
    fn index(&self, rebuild: bool) {
        let b = self.engine.backend();
        if rebuild {
            // Re-observe the actual repository head before requesting a new immutable index.
            ops::discover_result(b.query("indexing.discover", &ops::discover(&*b))).unwrap();
        }
        let op = if rebuild {
            "indexing.reindex"
        } else {
            "indexing.index"
        };
        ops::index_run_result(b.command(
            op,
            &ops::index_repository(
                &*b,
                self.record.id.as_str(),
                rebuild,
                b.index_sources(None).unwrap().revision,
            ),
        ))
        .unwrap();
        // The bound is on progress, not on the whole run: a large repository on a slow runner
        // keeps changing its run record (revision, stage, counts); only a run that stops changing fails.
        let mut until = Instant::now() + SETTLE_BOUND;
        let mut seen = None;
        loop {
            let status = ops::index_status_result(b.query(
                "indexing.status",
                &ops::index_status(&*b, self.record.id.as_str()),
            ))
            .unwrap();
            if status
                .freshness
                .as_ref()
                .is_some_and(|f| matches!(f.state, IndexFreshnessState::Current))
            {
                break;
            }
            let progress = status.last_run.as_ref().map(|run| format!("{run:?}"));
            if progress != seen {
                seen = progress;
                until = Instant::now() + SETTLE_BOUND;
            }
            assert!(
                Instant::now() < until,
                "actual index publishes (no progress for {SETTLE_BOUND:?}): {status:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn ui(&self, backend: Arc<dyn Backend>) -> egui_kittest::Harness<'static, Shell> {
        let mut h = harness(
            shell_with(Ok(backend), &self.root, Script::default(), None),
            1300.0,
            950.0,
        );
        settle(&mut h);
        h.state_mut()
            .chat
            .drafts
            .entry(devworks_desktop::chat::NEW_DRAFT.into())
            .or_default()
            .text = "Keep graph exploration draft".into();
        h.state_mut()
            .open_repository_graph(self.record.id.as_str(), "svc");
        settle(&mut h);
        h
    }
}
fn pin(h: &egui_kittest::Harness<'_, Shell>) -> String {
    h.state()
        .graph
        .pin
        .as_ref()
        .expect("real index yields retained pin")
        .pin_id
        .as_str()
        .into()
}
fn graph_tab(h: &mut egui_kittest::Harness<'_, Shell>, label: &str) {
    settle(h);
    h.query_all_by_role_and_label(Role::Button, label)
        .find(|node| node.rect().left() > devworks_desktop::theme::NAV)
        .expect("repository pane tab")
        .click();
    settle(h);
}

#[test]
fn native_repository_review_history_keeps_scope_and_exact_sources() {
    use devworks_core::{
        ports::storage::StoredCodeReview,
        protocol::{DomainErrorCode, Id, RootId, results::OperationResult},
        services::work::workflow::default_status_id,
    };
    use devworks_desktop::{analysis_screen::Query, work_ops};

    let f = Fx::with(
        "graph-native-review-history",
        &[("README.md", "# Review home".into())],
    );
    f.index(false);
    let other_path = f.repo.parent().unwrap().join("other");
    std::fs::create_dir(&other_path).unwrap();
    git(&other_path, &["init", "-q"]);
    git(
        &other_path,
        &["commit", "-q", "--allow-empty", "-m", "other"],
    );
    let backend = f.engine.backend();
    let other = ops::discover_result(backend.query("indexing.discover", &ops::discover(&*backend)))
        .unwrap()
        .0
        .into_iter()
        .find(|record| record.id != f.record.id)
        .unwrap();
    let project = |name, members: &[String]| {
        ops::project_changed(backend.command(
            "projects.create",
            &ops::project_create(&*backend, name, "", members),
        ))
        .unwrap()
        .id
    };
    let selected = f.record.id.as_str();
    let other_id = other.id.as_str();
    let owner = project("Review project", &[selected.into(), other_id.into()]);
    let empty = project("Empty review project", &[selected.into()]);
    let issue = work_ops::work_changed(backend.command("issues.create", json!({
        "mode":"Command", "protocol":ops::PROTOCOL, "requestKey":backend.token("review-fixture"),
        "body":{"kind":"issues.create", "projectId":owner, "title":"Recorded final review",
            "description":"Review history fixture", "statusId":default_status_id(&owner, "backlog"),
            "repositoryIds":[selected, other_id], "priority":1}
    }).to_string().as_bytes())).unwrap();

    let sha = |c: char| c.to_string().repeat(40);
    let source = |repo: &str, pr: u32, count: u32, c: char| {
        json!({
            "sourceId":"github-bot-42", "sourceKind":"GitHubAutomation", "repositoryId":repo,
            "pullRequestNumber":pr.to_string(), "head":{"format":"Sha1","hex":sha(c)},
            "headDigest":"e".repeat(64), "policyRevision":"1", "cycle":"1", "state":"Completed",
            "completedAt":"100", "findingCount":count.to_string(), "zeroFindingsConfirmed":count == 0,
            "findingsCoverage":{"state":"Complete","gaps":[],"moreGaps":false}, "evidence":[]
        })
    };
    let mut fallback = source(selected, 11, 0, 'a');
    fallback["sourceId"] = json!("fallback-reviewer-agent");
    fallback["sourceKind"] = json!("InAppFallback");
    fallback["state"] = json!("Failed");
    fallback["zeroFindingsConfirmed"] = json!(false);
    let mut independent = source(selected, 12, 0, 'b');
    independent["sourceId"] = json!("independent-reviewer");
    independent["sourceKind"] = json!("InAppIndependent");
    independent["runId"] = json!("review-session");
    let independent_binding = json!({
        "assignment_id":"review-assignment","session_id":"review-session",
        "actor":"independent-reviewer-agent","repositories":[selected]
    });
    let root = RootId(issue.id);
    let targets: Vec<_> = [selected, other_id]
        .into_iter()
        .map(|repository| {
            json!({
                "repositoryId": repository, "pullRequestId": format!("pull-{repository}"),
                "baseRef":"refs/heads/main", "expectedHead":{"format":"Sha1","hex":sha('a')},
                "observedBase":{"format":"Sha1","hex":sha('d')}, "reviewSource":"GitHubAutomated",
                "mergeMethod":"Squash", "policyRevision":"1",
                "evidence":{"artifactId":"fixture-artifact", "versionId":"fixture-version",
                    "sha256":"0".repeat(64), "byteLength":"0", "mediaType":"text/plain"}
            })
        })
        .collect();
    let target = json!({
        "kind":"PullRequests",
        "barrier":{"protocol":ops::PROTOCOL,"deliveryId":"review-delivery","rootId":root,
            "kind":"StandaloneIssue","revision":"1","approvedScopeDigest":"e".repeat(64),
            "dependencies":[],"repositories":targets}
    });
    let store = f.engine.host().runtime().store();
    let actor = store.info().host_actor.clone();
    let project_id = owner.clone();
    let root_id = root.clone();
    let mut fixtures = vec![
        ("review-01".into(), vec![source(other_id, 99, 0, 'c')]),
        (
            "review-02".into(),
            vec![
                source(selected, 11, 2, 'a'),
                fallback,
                source(other_id, 98, 1, 'c'),
            ],
        ),
        ("review-03".into(), vec![independent]),
    ];
    fixtures.extend((0..24).map(|i| {
        (
            format!("review-extra-{i:02}"),
            vec![source(selected, 100 + i, 0, 'b')],
        )
    }));
    run_write(&**store, WriteOptions::fixture(), move |tx| {
        for (id, sources) in fixtures {
            let local_binding = (id == "review-03").then_some(&independent_binding);
            let id = Id::new(id).unwrap();
            tx.git().put_code_review(&StoredCodeReview {
                id: id.clone(), project_id: project_id.clone(), root_id: root_id.clone(),
                revision: 1, state: "ChangesRequired".into(),
                body: json!({
                    "value":{"id":id,"revision":"1","rootId":root_id,"state":"ChangesRequired",
                        "findingIds":["aggregate-finding"],"headDigest":"e".repeat(64),"sources":sources},
                    "target":target,"requested_by":actor,"revision_of_policy":1,
                    "source_artifacts":[],"local_binding":local_binding,"operation":"review-operation",
                    "restore_epoch":1,"failure":null
                }),
            }, None)?;
        }
        Ok(())
    }).unwrap();

    let listing = |revision, scope, repository: Option<&str>, cursor: Option<&str>, limit| {
        let mut body = json!({"kind":"reviews.list", "scope":scope, "page":{"limit":limit}});
        if let Some(repo) = repository {
            body["repositoryId"] = json!(repo);
        }
        if let Some(cursor) = cursor {
            body["page"]["cursor"] = json!(cursor);
        }
        ops::query_result(
            backend.query(
                "reviews.list",
                json!({
                    "mode":"Query", "protocol":ops::PROTOCOL, "queryId":backend.token("q"),
                    "schemaRevision":revision, "body":body
                })
                .to_string()
                .as_bytes(),
            ),
        )
        .map(|(result, _)| match result {
            OperationResult::ReviewsList { value } => value,
            _ => panic!("expected the review list result"),
        })
        .map_err(|error| match error {
            ops::Failure::Refused(fault) => fault.code,
            error => panic!("unexpected review query failure {error:?}"),
        })
    };
    let scope = json!({"kind":"Project","projectId":owner});
    for revision in [1, 15] {
        assert_eq!(
            listing(revision, scope.clone(), None, None, 1)
                .unwrap()
                .items
                .0[0]
                .id
                .as_str(),
            "review-01"
        );
        assert_eq!(
            listing(revision, scope.clone(), Some(selected), None, 1).unwrap_err(),
            DomainErrorCode::InvalidArgument
        );
    }
    let first = listing(32, scope.clone(), Some(selected), None, 1).unwrap();
    assert_eq!(first.items.0[0].id.as_str(), "review-02");
    let cursor = first.next_cursor.as_ref().unwrap().0.as_str();
    let last = listing(32, scope.clone(), Some(selected), Some(cursor), 25).unwrap();
    assert_eq!(last.items.0[0].id.as_str(), "review-03");
    assert_eq!(last.items.0.len(), 25);
    assert!(last.next_cursor.is_none());
    let empty_scope = json!({"kind":"Project","projectId":empty});
    for (scope, repo) in [
        (scope.clone(), Some(other_id)),
        (scope.clone(), None),
        (empty_scope.clone(), Some(selected)),
    ] {
        assert_eq!(
            listing(32, scope, repo, Some(cursor), 1).unwrap_err(),
            DomainErrorCode::CursorExpired
        );
    }
    assert_eq!(
        listing(32, empty_scope, Some(other_id), None, 1).unwrap_err(),
        DomainErrorCode::NotFound
    );

    let gate = Gate::holding_replies("reviews.list");
    let mut h = f.ui(gate.over(backend));
    struct Release(Gate);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.open();
        }
    }
    let _release = Release(gate.clone());
    click(&mut h, Role::Button, "Back to repositories");
    h.state_mut().select_project(Some(owner.0.as_str().into()));
    graph_tab(&mut h, "Nodes");
    assert!(!h.state().graph.opened);
    assert!(has_text(
        &h,
        "Select a repository to browse its nodes, graph, health, or reviews."
    ));
    h.query_all_by_label_contains("svc  ·")
        .find(|node| {
            node.accesskit_node()
                .label()
                .is_some_and(|label| label.starts_with("svc  ·"))
        })
        .expect("selected project repository row")
        .click();
    settle(&mut h);
    for (label, tab, operation) in [
        ("Nodes", 1, "repositories.nodes"),
        ("Graph", 2, "code.repository_dependencies"),
    ] {
        graph_tab(&mut h, label);
        let graph = &h.state().graph;
        assert!(graph.opened, "{label} opens the selected repository");
        assert_eq!(graph.repository, selected);
        assert_eq!(graph.project.as_deref(), Some(owner.0.as_str()));
        assert_eq!(graph.tab, tab);
        let read = graph.read.as_ref().expect("tab issued a graph read");
        assert_eq!(read.operation, operation);
        assert!(read.page.is_some(), "{label} result: {:?}", graph.error);
        click(&mut h, Role::Button, "Back to repositories");
    }
    click(&mut h, Role::Button, "Open repository");
    assert_eq!(h.state().graph.tab, 0);
    assert_eq!(h.state().graph.repository, selected);
    assert!(has_text(&h, "Overview"));
    click(&mut h, Role::Button, "Back to repositories");
    graph_tab(&mut h, "Health");
    assert_eq!(h.state().graph.tab, 3);
    assert_eq!(h.state().graph.repository, selected);
    assert!(matches!(
        h.state().graph.analysis.query,
        Some(Query::Health)
    ));
    assert!(h.state().graph.analysis.result.is_some());
    click(&mut h, Role::Button, "Back to repositories");
    graph_tab(&mut h, "Reviews");
    assert_eq!(h.state().graph.tab, 4);
    assert_eq!(h.state().graph.repository, selected);
    assert_eq!(h.query_all_by_label("PR #11").count(), 2);
    for label in [
        "PR #12",
        "GitHub bot 42",
        "In-app fallback reviewer · fallback-reviewer-agent",
        "Independent reviewer · independent-reviewer-agent",
        "Findings recorded · 2",
        "Findings recorded · 0",
        "Outcome · Completed",
        "Outcome · Failed",
    ] {
        assert!(has_text(&h, label), "missing {label}");
    }
    assert!(has_text(&h, &format!("Reviewed head · {}", sha('a'))));
    assert!(!has_text(&h, "PR #98"));

    click(&mut h, Role::Button, "More reviews");
    assert_eq!(h.query_all_by_label("PR #123").count(), 1);
    assert!(
        h.query_by_role_and_label(Role::Button, "More reviews")
            .is_none()
    );
    h.get_by_role_and_label(Role::Button, "Refresh reviews")
        .scroll_to_me();
    settle(&mut h);
    assert_eq!(h.query_all_by_label("PR #11").count(), 2);

    gate.close();
    h.get_by_role_and_label(Role::Button, "Refresh reviews")
        .click();
    step_until(&mut h, "review refresh reply waits", |_| gate.has_waiter());
    h.state_mut().open_repository_graph(other_id, "other");
    h.step();
    h.get_by_role_and_label(Role::Button, "Reviews").click();
    step_until(&mut h, "both repository review replies wait", |_| {
        gate.waiters() == 2
    });
    gate.open();
    settle(&mut h);
    assert_eq!(h.query_all_by_label("PR #98").count(), 1);
    assert!(has_text(&h, "PR #99"));
    assert!(!has_text(&h, "PR #11"));

    h.state_mut().select_project(Some(empty.0.as_str().into()));
    h.state_mut().open_repository_graph(selected, "svc");
    graph_tab(&mut h, "Reviews");
    assert!(has_text(&h, "No pull request reviews for this repository."));
    assert!(!has_text(&h, "PR #11"));
}

fn read(h: &mut egui_kittest::Harness<'_, Shell>, label: &str, operation: &str, expected: &str) {
    click(h, Role::Button, label);
    assert!(
        h.state().graph.error.is_none(),
        "{operation}: {:?}",
        h.state().graph.error
    );
    let read = h.state().graph.read.as_ref().unwrap();
    assert_eq!(read.operation, operation);
    let page = read
        .page
        .as_ref()
        .expect("actual gateway returns typed page");
    if let Some(view) = &page.view {
        assert_eq!(
            view.pin_id.as_str(),
            expected,
            "{operation} preserves the captured set"
        );
    }
    assert_eq!(pin(h), expected);
}
#[test]
fn native_indexed_graph_exposes_all_operations_and_recovers_exact_trust_request() {
    let f = Fx::new("graph-native-operators");
    f.index(false);
    let lost = LoseAcks::over(
        f.engine.backend(),
        "code.set_trust",
        devworks_desktop::backend::UNKNOWN_RESUBMISSIONS + 1,
    );
    let mut h = f.ui(lost.clone());
    let captured = pin(&h);
    assert!(has_text(&h, "Read captured README"));
    assert!(
        !has_text(&h, "Foundational: No"),
        "unknown repository metadata must not become a negative fact"
    );
    wait_for_screen_help(&f.engine, &f.root, "code-exploration", "code-exploration");
    click(&mut h, Role::Button, "Help for current screen");
    step_until_progressing(
        &mut h,
        "captured graph context documentation",
        || f.root.write_progress(),
        |s| matches!(&s.help.read,Some(devworks_core::protocol::records::HelpReadView::Available{topic,..})if topic.id.as_str()=="code-exploration"),
    );
    assert!(has_text(&h, "Explore repository code"));
    click(&mut h, Role::Button, "Back to previous screen");
    assert_eq!(pin(&h), captured);
    read(
        &mut h,
        "Repository architecture",
        "code.architecture",
        &captured,
    );
    assert!(has_text(
        &h,
        "No repository analysis summary has been recorded"
    ));
    read(&mut h, "Browse nodes", "repositories.nodes", &captured);
    assert!(
        h.state()
            .graph
            .read
            .as_ref()
            .unwrap()
            .page
            .as_ref()
            .unwrap()
            .next_cursor
            .is_some()
    );
    read(&mut h, "Next graph page", "repositories.nodes", &captured);
    read(
        &mut h,
        "Previous graph page",
        "repositories.nodes",
        &captured,
    );
    h.state_mut().graph.search_mode = 1;
    h.state_mut().graph.filter = "target".into();
    read(&mut h, "Search graph", "code.search", &captured);
    h.state_mut().graph.search_mode = 2;
    h.state_mut().graph.filter = "svc".into();
    read(&mut h, "Search graph", "code.search", &captured);
    assert!(
        !has_text(&h, "Foundational: No"),
        "Unified search preserves unknown foundational roles"
    );
    assert!(
        matches!(&h.state().graph.read.as_ref().unwrap().page.as_ref().unwrap().result,GraphResult::CodeSearch{value} if value.items.0.iter().any(|hit|matches!(hit,devworks_core::protocol::records::CodeSearchHit::Repository{..})))
    );
    h.state_mut().graph.search_mode = 0;
    h.state_mut().graph.filter = "target".into();
    read(&mut h, "Search graph", "code.search", &captured);
    read(&mut h, "target", "code.node_detail", &captured);
    let selected = h.state().graph.selected.as_ref().unwrap().clone();
    assert!(selected.source.is_some());
    read(&mut h, "Read node source", "code.source", &captured);
    read(&mut h, "Code snippet", "code.snippet", &captured);
    read(&mut h, "Read whole file", "code.source", &captured);
    click(
        &mut h,
        Role::DisclosureTriangle,
        "Explore calls, impact and data flow",
    );
    for (label, op) in [
        ("Calls", "code.call_path"),
        ("Impact", "code.impact"),
        ("Data lineage", "code.data_lineage"),
        ("Consumers", "code.consumers"),
        ("Publishers", "code.publishers"),
        ("Relationships", "code.traverse"),
        ("Node dependencies", "code.dependency"),
    ] {
        read(&mut h, label, op, &captured);
    }
    click(&mut h, Role::DisclosureTriangle, "Explore a source file");
    h.state_mut().graph.file = "src/lib.rs".into();
    read(&mut h, "Read line window", "code.source", &captured);
    read(&mut h, "Nodes in file", "code.nodes_by_file", &captured);
    read(&mut h, "File impact", "code.file_impact", &captured);
    read(
        &mut h,
        "Dependencies",
        "code.repository_dependencies",
        &captured,
    );
    read(&mut h, "Graph schema", "code.graph_schema", &captured);
    read(
        &mut h,
        "Index coverage",
        "code.graph_scope_status",
        &captured,
    );
    // Name lookup is also shared service behavior, including captured-scope rather than only
    // selected-repository resolution. This is an actual button request, not a forged page.
    h.state_mut().graph.target_name = "target".into();
    h.state_mut().graph.target_all = true;
    read(&mut h, "Calls", "code.call_path", &captured);
    h.state_mut().graph.target_name.clear();
    read(&mut h, "Search graph", "code.search", &captured);
    read(&mut h, "target", "code.node_detail", &captured);
    click(&mut h, Role::Button, "Mark untrusted");
    assert!(h.state().graph.trust_unknown);
    assert_eq!(
        lost.frames.lock().unwrap().len(),
        devworks_desktop::backend::UNKNOWN_RESUBMISSIONS + 1
    );
    let original = lost.frames.lock().unwrap()[0].clone();
    click(&mut h, Role::Button, "Confirm outcomes");
    assert!(!h.state().graph.trust_unknown);
    assert!(h.state().graph.selected.as_ref().unwrap().do_not_trust);
    assert_eq!(pin(&h), captured);
    assert!(
        lost.frames
            .lock()
            .unwrap()
            .iter()
            .all(|frame| frame == &original)
    );
    let frame: serde_json::Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(frame["command"]["pinId"], captured);
    assert_eq!(frame["command"]["scope"], json!({"kind":"Workspace"}));
    assert_eq!(frame["command"]["unitKey"], json!(selected.unit_key));
    assert_eq!(
        frame["command"]["expectedContentIdentity"],
        selected.content_identity.0
    );
    click(&mut h, Role::Button, "Back to repositories");
    click_nav(&mut h, "Chat");
    assert_eq!(
        h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
            .accesskit_node()
            .value()
            .as_deref(),
        Some("Keep graph exploration draft")
    );
}
#[test]
fn native_readme_long_lines_and_refresh_keep_one_capture_until_explicit_refresh() {
    let f = Fx::new("graph-native-capture");
    let mut h = f.ui(f.engine.backend());
    h.ctx
        .set_missing_glyph_policy(eframe::egui::MissingGlyphPolicy::Tofu);
    assert!(h.state().graph.pin.is_none());
    assert!(has_text(&h, "Indexed totals are unknown"));
    click(&mut h, Role::Button, "Graph schema");
    assert!(h.state().graph.error.is_none());
    assert!(h.state().graph.pin.is_none());
    f.index(false);
    click(&mut h, Role::Button, "Refresh selected graph view");
    let captured = pin(&h);
    // The last schema query remains schema; opening Overview explicitly recaptures no new pin.
    graph_tab(&mut h, "Overview");
    read(&mut h, "Read captured README", "code.source", &captured);
    assert!(has_text(&h, "Original guide"));
    click(&mut h, Role::Button, "Back to previous graph view");
    std::fs::write(f.repo.join("README.md"), "# New guide\nNew capture only.\n").unwrap();
    git(&f.repo, &["add", "-A"]);
    git(&f.repo, &["commit", "-q", "-m", "new guide"]);
    f.index(true);
    read(&mut h, "Read captured README", "code.source", &captured);
    assert!(has_text(&h, "Original guide"));
    assert!(!has_text(&h, "New guide"));
    click(&mut h, Role::DisclosureTriangle, "Explore a source file");
    h.state_mut().graph.file = "long.txt".into();
    read(&mut h, "Read whole source file", "code.source", &captured);
    // Test UI uses the app's missing-glyph fallback for real Unicode, rather than kittest's
    // default panic policy; exact passage bytes remain asserted from the gateway projection.
    let mut bytes = Vec::new();
    loop {
        let page = h
            .state()
            .graph
            .read
            .as_ref()
            .unwrap()
            .page
            .as_ref()
            .unwrap();
        let GraphResult::SourceText { value } = &page.result else {
            panic!("actual source result")
        };
        bytes.extend_from_slice(value.text.0.as_bytes());
        if page.next_cursor.is_none() {
            break;
        }
        read(&mut h, "Next graph page", "code.source", &captured);
    }
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        format!("{}\nsecond line\n", "世界".repeat(40000))
    );
    h.state_mut().graph.file = "empty.txt".into();
    read(&mut h, "Read whole source file", "code.source", &captured);
    assert!(has_text(&h, "This captured file is empty"));
    graph_tab(&mut h, "Overview");
    click(&mut h, Role::Button, "Refresh selected graph view");
    let refreshed = pin(&h);
    assert_ne!(captured, refreshed);
    read(&mut h, "Read captured README", "code.source", &refreshed);
    assert!(has_text(&h, "New guide"));
    let view = h.state().graph.pin.as_ref().unwrap().views[0]
        .view_id
        .as_str()
        .to_owned();
    h.state_mut().graph.view_mode = 2;
    h.state_mut().graph.exact_views = std::collections::BTreeSet::from([view.clone()]);
    click(&mut h, Role::Button, "Refresh selected graph view");
    assert!(h.state().graph.error.is_none());
    assert_eq!(
        h.state().graph.pin.as_ref().unwrap().views[0]
            .view_id
            .as_str(),
        view
    );
    h.state_mut()
        .graph
        .exact_views
        .insert("missing-indexed-view".into());
    click(&mut h, Role::Button, "Refresh selected graph view");
    assert!(
        h.state().graph.pin.is_none(),
        "strict Exact selection cannot adopt a published fallback"
    );
    assert!(h.state().graph.error.is_some());
    h.state_mut().graph.view_mode = 1;
    click(&mut h, Role::Button, "Refresh selected graph view");
    assert!(h.state().graph.error.is_none());
    assert_eq!(
        h.state().graph.pin.as_ref().unwrap().views[0]
            .view_id
            .as_str(),
        view
    );
}

#[test]
fn native_project_selection_fences_graph_and_current_scope_reports_missing_indexes() {
    let f = Fx::new("graph-native-project");
    f.index(false);
    let missing = f.repo.parent().unwrap().join("missing");
    std::fs::create_dir_all(&missing).unwrap();
    git(&missing, &["init", "-q"]);
    git(
        &missing,
        &["commit", "-q", "--allow-empty", "-m", "unindexed"],
    );
    let b = f.engine.backend();
    let records = ops::discover_result(b.query("indexing.discover", &ops::discover(&*b)))
        .unwrap()
        .0;
    let missing_record = records.iter().find(|r| r.id != f.record.id).unwrap();
    let a = ops::project_changed(b.command(
        "projects.create",
        &ops::project_create(&*b, "Indexed project", "", &[f.record.id.as_str().into()]),
    ))
    .unwrap();
    let z = ops::project_changed(b.command(
        "projects.create",
        &ops::project_create(
            &*b,
            "Unindexed project",
            "",
            &[missing_record.id.as_str().into()],
        ),
    ))
    .unwrap();
    let mut h = f.ui(b);
    let page = h
        .state()
        .graph
        .read
        .as_ref()
        .unwrap()
        .page
        .as_ref()
        .unwrap();
    assert!(
        page.scope_coverage
            .as_ref()
            .unwrap()
            .unavailable_repositories
            .0
            .iter()
            .any(|gap| gap.repository_id == missing_record.id)
    );
    assert!(has_text(&h, "NotIndexed"));
    let workspace_pin = pin(&h);
    read(
        &mut h,
        "Captured scope overview",
        "code.overview",
        &workspace_pin,
    );
    assert!(
        h.state()
            .graph
            .read
            .as_ref()
            .unwrap()
            .page
            .as_ref()
            .unwrap()
            .scope_coverage
            .as_ref()
            .unwrap()
            .unavailable_repositories
            .0
            .iter()
            .any(|gap| gap.repository_id == missing_record.id)
    );
    h.state_mut().select_project(Some(a.id.0.as_str().into()));
    assert!(!h.state().graph.opened);
    h.state_mut()
        .open_repository_graph(f.record.id.as_str(), "svc");
    settle(&mut h);
    let captured = pin(&h);
    assert_eq!(h.state().graph.project.as_deref(), Some(a.id.0.as_str()));
    read(&mut h, "Browse nodes", "repositories.nodes", &captured);
    assert!(
        h.state()
            .graph
            .read
            .as_ref()
            .unwrap()
            .page
            .as_ref()
            .unwrap()
            .scope_coverage
            .as_ref()
            .unwrap()
            .unavailable_repositories
            .0
            .is_empty()
    );
    h.state_mut().select_project(Some(z.id.0.as_str().into()));
    assert!(!h.state().graph.opened);
    h.state_mut()
        .open_repository_graph(missing_record.id.as_str(), "missing");
    settle(&mut h);
    assert!(h.state().graph.pin.is_none());
    assert!(has_text(&h, "Indexed totals are unknown"));
    assert_eq!(h.state().graph.project.as_deref(), Some(z.id.0.as_str()));
    h.state_mut().select_project(None);
    assert!(!h.state().graph.opened);
    click_nav(&mut h, "Chat");
    assert_eq!(
        h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
            .accesskit_node()
            .value()
            .as_deref(),
        Some("Keep graph exploration draft")
    );
}

#[test]
fn native_recorded_module_pages_are_retained_without_inventing_source_or_program_totals() {
    use devworks_core::ports::storage::*;
    let root = Root::new("graph-native-recorded");
    let engine = start(&root);
    // A sealed SQLite index payload represents a previously recorded analysis. This tests
    // the actual read projection and native reader, without pretending to run its producer.
    run_write(&**engine.host().runtime().store(),WriteOptions::fixture(),|tx|{
        let id=|s:&str|devworks_core::protocol::Id::try_from(s.to_owned()).unwrap();
        let repository=id("recorded-repository");let generation=id("recorded-generation");let view=id("recorded-view");
        tx.projects().insert_repository(&StoredRepository{id:repository.clone(),location:"/captured/recorded".into(),name:"Recorded".into(),remote_url:None,primary:true,lifecycle:"Active".into(),languages:vec!["csharp".into()],revision:1,registered_at_ms:1})?;
        tx.indexing().insert_generation(&StoredGeneration{id:generation.clone(),repository_id:repository.clone(),layer:LAYER_BASELINE.into(),state:GEN_STAGING.into(),source_digest:"a".repeat(40),watermark:0,manifest:json!({})})?;
        let key="Recorded.csproj";
        let endpoints:Vec<_>=(0..650).map(|i|json!({"route":format!("/recorded/{i}"),"httpMethod":"GET","description":"Recorded endpoint"})).collect();
        let recorded=json!({"summary":"Recorded source summary","confidence":"high","endpoints":endpoints,"services":[],"externalDependencies":[],"databaseTables":[],"updatedAtMs":"17","modelUsed":"recorded-producer","programTotals":{"endpointCount":"999","serviceCount":"2","tableCount":"3"}});
        tx.indexing().put_unit(&StoredUnit{generation_id:generation.clone(),unit_key:key.into(),content_digest:"opaque-recorded-content".into(),action:UNIT_REPLACE.into(),payload:json!({})},&[
            StoredNode{unit_key:key.into(),node_id:"module-recorded".into(),kind:"DotnetProject".into(),name:"Recorded".into(),payload:json!({"properties":{"dotnet_project":"Recorded","analysis":recorded}})}
        ],&[])?;
        tx.indexing().put_unit(&StoredUnit{generation_id:generation.clone(),unit_key:"Other.csproj".into(),content_digest:"opaque-other-content".into(),action:UNIT_REPLACE.into(),payload:json!({})},&[
            StoredNode{unit_key:"Other.csproj".into(),node_id:"module-other".into(),kind:"DotnetProject".into(),name:"Other".into(),payload:json!({"properties":{"dotnet_project":"Other"}})}
        ],&[])?;
        tx.indexing().put_unit(&StoredUnit{generation_id:generation.clone(),unit_key:"/".into(),content_digest:"opaque-root-content".into(),action:UNIT_REPLACE.into(),payload:json!({})},&[
            StoredNode{unit_key:"/".into(),node_id:"recorded-root".into(),kind:"Repository".into(),name:"Recorded".into(),payload:json!({"properties":{"foundational":true}})}
        ],&[])?;
        tx.indexing().update_generation(&StoredGeneration{id:generation.clone(),repository_id:repository.clone(),layer:LAYER_BASELINE.into(),state:GEN_SEALED.into(),source_digest:"a".repeat(40),watermark:3,manifest:json!({})})?;
        tx.indexing().insert_view(&StoredView{view_id:view.clone(),repository_id:repository.clone(),view_digest:devworks_core::fingerprint::sha256_hex(b"recorded-view"),baseline_id:generation,branch_id:None,worktree_id:None,coverage:json!({"state":"Complete","commit":"a".repeat(40),"sourceRevision":1})})?;
        tx.indexing().publish(&repository,&view,0)?;
        tx.projects().publish_index_view(&StoredIndexView{view_id:view,repository_id:repository,source_revision:"a".repeat(40),coverage:"Complete".into(),published_at_ms:1})?;
        Ok(())
    }).unwrap();
    let mut h = harness(shell(&engine, &root, Script::default()), 1200.0, 850.0);
    settle(&mut h);
    h.state_mut()
        .open_repository_graph("recorded-repository", "Recorded");
    settle(&mut h);
    let captured = pin(&h);
    assert!(has_text(&h, "Foundational: Yes"));
    read(
        &mut h,
        "Repository architecture",
        "code.architecture",
        &captured,
    );
    assert!(has_text(&h, "Recorded source summary"));
    assert!(!has_text(&h, "Program totals have not been recorded"));
    assert!(has_text(
        &h,
        "No semantic analysis has been recorded for this module"
    ));
    assert!(has_text(&h, "999 endpoints"));
    for _ in 0..30 {
        if h.state()
            .graph
            .read
            .as_ref()
            .unwrap()
            .page
            .as_ref()
            .unwrap()
            .next_cursor
            .is_none()
        {
            break;
        }
        read(&mut h, "Next graph page", "code.architecture", &captured);
    }
    let count = |h: &egui_kittest::Harness<'_, Shell>| {
        h.state()
            .graph
            .read
            .as_ref()
            .unwrap()
            .module_pages
            .iter()
            .flat_map(|(_, p)| devworks_desktop::graph_screen::module_items(p))
            .filter_map(|item| item.recorded.as_ref())
            .map(|a| a.endpoints.0.len())
            .sum::<usize>()
    };
    assert_eq!(
        count(&h),
        650,
        "all recorded endpoint rows survive native paging"
    );
    assert!(has_text(&h, "/recorded/649"));
    read(
        &mut h,
        "Previous graph page",
        "code.architecture",
        &captured,
    );
    assert_eq!(count(&h), 650, "revisiting a cursor cannot duplicate rows");
    read(
        &mut h,
        "Inspect Recorded module",
        "code.node_detail",
        &captured,
    );
    assert!(has_text(&h, "No source location is retained for this node"));
    assert!(
        h.get_by_role_and_label(Role::Button, "Read node source")
            .accesskit_node()
            .is_disabled()
    );
    assert!(h.state().graph.selected.as_ref().unwrap().source.is_none());
    assert_eq!(
        h.state()
            .graph
            .selected
            .as_ref()
            .unwrap()
            .content_identity
            .0,
        "opaque-recorded-content"
    );
    click(&mut h, Role::Button, "Back to previous graph view");
    read(
        &mut h,
        "Browse Recorded module",
        "repositories.nodes",
        &captured,
    );
    let kind = match &h
        .state()
        .graph
        .read
        .as_ref()
        .unwrap()
        .page
        .as_ref()
        .unwrap()
        .result
    {
        GraphResult::CodeNodes { value } => {
            assert!(!value.nodes.0.is_empty());
            assert!(value.nodes.0.iter().all(|node| {
                node.internal_module
                    .as_ref()
                    .is_some_and(|m| m.0 == "Recorded")
            }));
            value.nodes.0[0].node_kind.0.clone()
        }
        other => panic!("actual filtered node page: {other:?}"),
    };
    h.state_mut().graph.node_kind = kind.clone();
    read(&mut h, "Browse nodes", "repositories.nodes", &captured);
    assert!(
        matches!(&h.state().graph.read.as_ref().unwrap().page.as_ref().unwrap().result,GraphResult::CodeNodes{value}if value.nodes.0.iter().all(|node|node.node_kind.0==kind))
    );
}

/// The typed input of `op` read from a JSON `body` at the operation's newest revision.
fn typed(
    op: &str,
    mode: devworks_core::registry::Mode,
    body: serde_json::Value,
) -> devworks_core::operations::OperationInput {
    let revision = devworks_core::registry::find(op)
        .and_then(|d| d.revisions.last().map(|r| r.0))
        .expect("a registered operation");
    let mut body = body;
    body["kind"] = json!(op);
    let key = match mode {
        devworks_core::registry::Mode::Query => "queryId",
        devworks_core::registry::Mode::Command => "requestKey",
    };
    let mode_name = match mode {
        devworks_core::registry::Mode::Query => "Query",
        devworks_core::registry::Mode::Command => "Command",
    };
    let frame = json!({"mode": mode_name, "protocol": "1.0-draft.1", key: "t",
        "schemaRevision": revision, "body": body});
    devworks_core::admission::decode(
        devworks_core::admission::Selection {
            operation: op,
            mode,
        },
        frame.to_string().as_bytes(),
    )
    .unwrap_or_else(|e| panic!("{op} input: {e:?}"))
    .input
}
/// A schema read of `op` at its newest revision, answered.
fn schema_read(engine: &Engine, op: &str, body: serde_json::Value) -> serde_json::Value {
    use devworks_core::protocol::results::DomainQueryReply;
    let b = engine.backend();
    match b
        .query(
            op,
            &devworks_desktop::databases_ops::query(
                &*b,
                typed(op, devworks_core::registry::Mode::Query, body),
            ),
        )
        .unwrap()
    {
        DomainQueryReply::Result { result, .. } => {
            serde_json::to_value(result).unwrap()["value"].clone()
        }
        other => panic!("{op}: {other:?}"),
    }
}
/// A schema command of `op` at its newest revision, applied.
fn schema_command(engine: &Engine, op: &str, body: serde_json::Value) -> serde_json::Value {
    use devworks_core::protocol::{CommandReply, results::DomainDecision};
    let b = engine.backend();
    let CommandReply::Recorded { receipt, .. } = b
        .command(
            op,
            &devworks_desktop::databases_ops::command(
                &*b,
                typed(op, devworks_core::registry::Mode::Command, body),
            ),
        )
        .unwrap()
    else {
        panic!("{op}: no receipt")
    };
    match receipt.decision {
        DomainDecision::Applied { result } => {
            serde_json::to_value(result).unwrap()["value"].clone()
        }
        // A capture runs in the background; the caller waits for its view.
        DomainDecision::Accepted { .. } => serde_json::Value::Null,
        other => panic!("{op}: {other:?}"),
    }
}

/// A SQLite source with `orders(id, total)` and `refunds(id)`, indexed and published: the
/// connection, the published views selection, and the `orders` table and its `total` column.
fn shop_source(
    f: &Fx,
) -> (
    String,
    serde_json::Value,
    serde_json::Value,
    serde_json::Value,
) {
    let path = f.root.file("shop.sqlite", b"");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE orders(id INTEGER PRIMARY KEY, total INTEGER); CREATE TABLE refunds(id INTEGER);")
        .unwrap();
    let source = schema_command(
        &f.engine,
        "schemas.configure",
        json!({"scope":{"kind":"Workspace"},"config":{"name":"Shop","engine":"Sqlite","endpoint":path,
            "catalogs":[],"schemas":[],"includePatterns":[],"excludePatterns":[],"writesEnabled":false,"enabled":true,"projectAccess":[],"workspaceExposed":false,"exposureMode":"SchemaOnly","authentication":"File"}}),
    );
    let connection = source["id"].as_str().unwrap().to_owned();
    schema_command(
        &f.engine,
        "schemas.refresh",
        json!({"connectionId":connection,"expectedRevision":source["revision"],"scope":{"kind":"Workspace"},"testOnly":false}),
    );
    let until = Instant::now() + SETTLE_BOUND;
    while schema_read(
        &f.engine,
        "schemas.connections",
        json!({"scope":{"kind":"Workspace"},"page":{"limit":10}}),
    )["items"][0]["currentViewId"]
        .is_null()
    {
        assert!(Instant::now() < until, "the schema view publishes");
        std::thread::sleep(Duration::from_millis(20));
    }
    let views = json!({"kind":"SchemaPublished","connectionIds":[connection]});
    let objects = schema_read(
        &f.engine,
        "schemas.objects",
        json!({"scope":{"kind":"Workspace"},"views":views,"connectionId":connection,"kinds":[],"text":"orders","page":{"limit":100}}),
    );
    let named = |objects: &serde_json::Value, kind: &str, name: &str| {
        objects["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["kind"] == kind && o["metadata"]["name"] == name)
            .unwrap_or_else(|| panic!("{kind} {name} in {objects}"))["id"]
            .clone()
    };
    let table = named(&objects, "Table", "orders");
    let columns = schema_read(
        &f.engine,
        "schemas.objects",
        json!({"scope":{"kind":"Workspace"},"views":views,"connectionId":connection,"kinds":["Column"],"parentId":table,"page":{"limit":100}}),
    );
    let total = named(&columns, "Column", "total");

    (connection, views, table, total)
}

/// Indexing code that queries a table a schema source knows records the link with its evidence,
/// and both the schema reads and the graph's node detail return it.
#[test]
fn indexed_code_that_queries_a_known_table_links_to_it_in_schema_and_graph_reads() {
    let _native_case = native_runtime_case();
    let f = Fx::with(
        "graph-schema-links",
        &[(
            "src/orders.py",
            "class Order(Base):\n    __tablename__ = \"orders\"\n\ndef load(cur, order_id):\n    return cur.execute(\"SELECT o.id, o.total FROM orders o WHERE o.id = ?\", (order_id,))\n\ndef label(text):\n    return \"Select an order from the list\"\n".into(),
        )],
    );
    f.index(false);
    let (connection, views, table, total) = shop_source(&f);
    // The schema read returns each use of the table with its evidence.
    let references = schema_read(
        &f.engine,
        "schemas.code_references",
        json!({"scope":{"kind":"Workspace"},"views":views,"connectionId":connection,"objectId":table,"page":{"limit":100}}),
    );
    let items = references["items"].as_array().unwrap();
    let by = |extractor: &str| {
        items
            .iter()
            .find(|r| r["extractor"] == extractor)
            .unwrap_or_else(|| panic!("a {extractor} use of orders: {references}"))
    };
    let literal = by("sql-literal");
    assert_eq!(literal["nodeName"], "load", "{literal}");
    assert_eq!(literal["unitKey"], "src/orders.py");
    assert_eq!(literal["line"], "5");
    assert_eq!(literal["statement"], "select");
    assert_eq!(literal["edgeKind"], "USES_TABLE");
    assert_eq!(literal["repositoryId"], f.record.id.as_str());
    assert!(
        literal["snippet"]
            .as_str()
            .unwrap()
            .contains("FROM orders o")
    );
    let mapping = by("orm:sqlalchemy");
    assert_eq!(mapping["nodeName"], "Order", "{mapping}");
    assert_eq!(items.len(), 2, "prose is not a query: {references}");
    // A column's read returns only the uses that name it.
    let columns = schema_read(
        &f.engine,
        "schemas.code_references",
        json!({"scope":{"kind":"Workspace"},"views":views,"connectionId":connection,"objectId":total,"page":{"limit":100}}),
    );
    let columns = columns["items"].as_array().unwrap();
    assert_eq!(columns.len(), 1, "{columns:?}");
    assert_eq!(columns[0]["column"], "total");
    assert_eq!(columns[0]["edgeKind"], "USES_COLUMN");
    // A table no code names has no uses.
    let refunds = schema_read(
        &f.engine,
        "schemas.objects",
        json!({"scope":{"kind":"Workspace"},"views":views,"connectionId":connection,"kinds":["Table"],"text":"refunds","page":{"limit":10}}),
    )["items"][0]["id"]
        .clone();
    assert!(
        schema_read(
            &f.engine,
            "schemas.code_references",
            json!({"scope":{"kind":"Workspace"},"views":views,"connectionId":connection,"objectId":refunds,"page":{"limit":100}}),
        )["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // The graph's node detail of `load` returns the same link to the file's table node.
    let b = f.engine.backend();
    let detail = {
        use devworks_core::protocol::results::DomainQueryReply;
        let frame = json!({"protocol":"1.0-draft.1","schemaRevision":3,"queryId":"schema-links","scope":{"kind":"Workspace"},"current":true,
            "query":{"kind":"Node","nodeId":literal["nodeId"]},"limits":{"maxResults":100,"maxVisited":100000,"deadlineMs":30000}});
        match b
            .query("code.node_detail", frame.to_string().as_bytes())
            .unwrap()
        {
            DomainQueryReply::Result { result, .. } => {
                serde_json::to_value(result).unwrap()["value"]["result"]["value"].clone()
            }
            other => panic!("node detail: {other:?}"),
        }
    };
    let edge = detail["outgoing"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["edgeKind"] == "USES_TABLE")
        .unwrap_or_else(|| panic!("the USES_TABLE edge: {detail}"));
    let property = |name: &str| {
        edge["properties"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
            .map(|p| p["jsonText"].as_str().unwrap().to_owned())
            .unwrap_or_else(|| panic!("{name} in {edge}"))
    };
    assert_eq!(property("extractor"), "\"sql-literal\"");
    assert_eq!(property("line"), "5");
    assert_eq!(property("table"), "\"orders\"");
    let neighbor = detail["neighbors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["nodeId"] == edge["targetId"])
        .unwrap_or_else(|| panic!("the table node: {detail}"));
    assert_eq!(neighbor["nodeKind"], "DatabaseTable");
    assert_eq!(neighbor["qualifiedName"], "db-table:orders");

    // The graph screen shows the use and leads to the table in Databases.
    let mut h = f.ui(f.engine.backend());
    let captured = pin(&h);
    h.state_mut().graph.search_mode = 0;
    h.state_mut().graph.filter = "load".into();
    read(&mut h, "Search graph", "code.search", &captured);
    read(&mut h, "load", "code.node_detail", &captured);
    assert!(has_text(&h, "Database tables"));
    assert!(
        has_text(&h, "orders.id · line 5 · sql-literal")
            || has_text(&h, "orders · line 5 · sql-literal")
    );
    click(&mut h, Role::Button, "Find orders in Databases");
    assert_eq!(h.state().route(), Route::Databases);
    assert_eq!(h.state().databases.filter, "orders");
    // Databases lists the code that uses the table and opens a use in the graph.
    step_until(&mut h, "the source is listed", |s| {
        !s.databases.connections.loading() && !s.databases.connections.items.is_empty()
    });
    h.query_by_label("Shop").expect("the source").click();
    settle(&mut h);
    click(&mut h, Role::Button, "Search schema objects");
    step_until(&mut h, "orders is found", |s| {
        !s.databases.read_loading()
            && s.databases
                .objects
                .items
                .iter()
                .any(|o| o.metadata.as_ref().is_some_and(|m| m.name.0 == "orders"))
    });
    let orders = h
        .state()
        .databases
        .objects
        .items
        .iter()
        .find(|o| o.metadata.as_ref().is_some_and(|m| m.name.0 == "orders"))
        .unwrap()
        .clone();
    click(
        &mut h,
        Role::Button,
        &format!("{:?} {}", orders.kind, orders.qualified_name.0),
    );
    click(&mut h, Role::Button, "Find code using this object");
    step_until(&mut h, "the code that uses orders", |s| {
        !s.databases.read_loading() && s.databases.code_references.items.len() == 2
    });
    assert!(has_text(&h, "Used by code"));
    assert!(
        has_text(
            &h,
            "src/orders.py:5 · Function load · USES_TABLE · sql-literal"
        ),
        "{:?}",
        h.state().databases.code_references
    );
    assert!(has_text(&h, "FROM orders o WHERE"));
    click(&mut h, Role::Button, "Open in code graph: load");
    step_until(&mut h, "the use opens in the graph", |s| {
        s.graph
            .read
            .as_ref()
            .is_some_and(|r| r.operation == "code.node_detail" && r.page.is_some())
    });
    assert_eq!(h.state().route(), Route::Repositories);
    assert!(has_text(&h, "Database tables"));
}

/// A table named in more files than one node page holds keeps every use.
#[test]
fn a_table_named_in_more_files_than_one_page_keeps_every_use() {
    let _native_case = native_runtime_case();
    const FILES: usize = 503;
    let files: Vec<(String, String)> = (0..FILES)
        .map(|n| {
            (
                format!("src/q{n:04}.py"),
                "def load(cur):\n    return cur.execute(\"SELECT id FROM orders WHERE id = ?\")\n"
                    .to_owned(),
            )
        })
        .collect();
    let files: Vec<(&str, String)> = files.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
    let f = Fx::with("graph-schema-links-many", &files);
    f.index(false);
    let (connection, views, table, _) = shop_source(&f);
    let mut seen = std::collections::BTreeSet::new();
    let mut cursor = serde_json::Value::Null;
    loop {
        let mut page = json!({"limit":100});
        if !cursor.is_null() {
            page["cursor"] = cursor.clone();
        }
        let read = schema_read(
            &f.engine,
            "schemas.code_references",
            json!({"scope":{"kind":"Workspace"},"views":views,"connectionId":connection,"objectId":table,"page":page}),
        );
        for item in read["items"].as_array().unwrap() {
            seen.insert(item["unitKey"].as_str().unwrap().to_owned());
        }
        if read["hasMore"] != true {
            break;
        }
        cursor = read["nextCursor"].clone();
    }
    assert_eq!(seen.len(), FILES, "every file's use is returned");
}

#[test]
fn native_repository_analysis_opens_the_measured_capture() {
    use devworks_core::protocol::{
        OperationState,
        data::{DataScope, ViewSelection},
        results::OperationResult,
    };
    let f = Fx::new("graph-native-analysis");
    f.index(false);
    let backend = f.engine.backend();
    let scope = DataScope::Workspace;
    let views = ViewSelection::Published {
        repository_ids: vec![f.record.id.clone()],
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        use devworks_desktop::analysis_screen::Query;
        let frame = Query::Status.frame(
            &*backend,
            Some(scope.clone()),
            Some(views.clone()),
            None,
            None,
        );
        if matches!(ops::query_result(backend.query("analysis.status", &frame)),
            Ok((OperationResult::AnalysisStatus { value }, _))
                if value.state == OperationState::ObservedComplete && value.report.is_some())
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "automatic repository analysis did not settle"
        );
        f.root.write_progress();
        std::thread::sleep(Duration::from_millis(20));
    }

    let mut h = f.ui(backend);
    graph_tab(&mut h, "Health");
    step_until_progressing(
        &mut h,
        "measured repository health",
        || f.root.write_progress(),
        |s| {
            matches!(&s.graph.analysis.result, Some(OperationResult::AnalysisHealth { value })
            if value.observation.as_ref().is_some_and(|data| data.base_score.is_some()))
        },
    );
    assert!(has_text(&h, "Health history"));
    assert!(has_text(&h, "Insufficient history"));
    click(&mut h, Role::Button, "Security");
    step_until_progressing(
        &mut h,
        "measured security evidence",
        || f.root.write_progress(),
        |s| matches!(&s.graph.analysis.result, Some(OperationResult::AnalysisSecurity { value }) if value.report.is_some()),
    );
    click(&mut h, Role::Button, "Hotspots");
    step_until_progressing(
        &mut h,
        "measured hotspots",
        || f.root.write_progress(),
        |s| {
            matches!(
                &s.graph.analysis.result,
                Some(OperationResult::AnalysisHotspots { .. })
            )
        },
    );
    click(&mut h, Role::Link, "src/lib.rs");
    step_until_progressing(
        &mut h,
        "source of the measured file",
        || f.root.write_progress(),
        |s| {
            s.graph
                .read
                .as_ref()
                .is_some_and(|read| read.operation == "code.source" && read.page.is_some())
        },
    );
    assert_eq!(
        h.state().graph.pin.as_ref().unwrap().views[0]
            .snapshot
            .repository_id,
        f.record.id
    );
}
