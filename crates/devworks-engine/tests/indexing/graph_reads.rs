//! Real registered read operators, retained source pages and exact trust mutations.
use super::*;
use devworks_core::protocol::data::{GraphPage, GraphResult};
fn page(
    app: &Runtime,
    ctx: &InvocationContext,
    operation: &str,
    query: Value,
    view: Option<Value>,
    cursor: Option<&str>,
) -> GraphPage {
    let mut frame = json!({"protocol":"1.0-draft.1","schemaRevision":3,"queryId":"reads-native","scope":{"kind":"Workspace"},"query":query,"limits":{"maxResults":100,"maxVisited":100000,"deadlineMs":30000}});
    if let Some(view) = view {
        frame["view"] = view;
    } else {
        frame["current"] = json!(true);
    }
    if let Some(cursor) = cursor {
        frame["cursor"] = json!(cursor);
    }
    let reply = app
        .query(ctx, operation, frame.to_string().as_bytes())
        .unwrap();
    let value = match reply {
        DomainQueryReply::Result { result, .. } => serde_json::to_value(result).unwrap(),
        other => panic!("{operation}: {other:?}"),
    };
    serde_json::from_value(value["value"].clone()).unwrap()
}
#[test]
fn native_graph_reads_reuse_one_pin_and_stream_exact_source_after_checkout_removal() {
    let _case = native_runtime_case();
    let h = Harness::new();
    let executor = runtime();
    let store = h.open();
    let src = sources();
    let repo = src.join("reads");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn target() {}\npub fn caller(){target();}\npub fn outer(){caller();}\n",
    )
    .unwrap();
    let large = format!("{}\0end\n", "Unicode 世界\n".repeat(10000));
    std::fs::write(repo.join("README"), &large).unwrap();
    std::fs::write(repo.join("empty.txt"), "").unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "read operators"]);
    let app = executor
        .block_on(boot(composition(&h, store.clone(), "git")))
        .unwrap();
    let ctx = principal(&*store, "user", PrincipalKind::Human);
    base_directory(&store, &ctx, &src);
    let repositories = discovered(&app, &ctx);
    let run = index(&app, &ctx, &repositories[0], "reads-index");
    executor.block_on(within("read source publishes", async {
        loop {
            let state = run_state(&store, &run);
            if state.state == RUN_SUCCEEDED {
                break;
            }
            assert!(!run_terminal(&state.state), "{state:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }));
    let unified = page(
        &app,
        &ctx,
        "code.search",
        json!({"kind":"Search","selection":{"mode":"Unified","text":"reads"}}),
        None,
        None,
    );
    let GraphResult::CodeSearch { value: unified } = unified.result else {
        panic!("unified repository search")
    };
    let repository = unified
        .items
        .0
        .iter()
        .find_map(|hit| match hit {
            devworks_core::protocol::records::CodeSearchHit::Repository { repository }
                if repository.repository_id.as_str() == repositories[0].as_str() =>
            {
                Some(repository)
            }
            _ => None,
        })
        .expect("actual registered repository hit");
    assert!(
        repository.foundational.is_none(),
        "unrecorded classification stays unknown"
    );
    let found = page(
        &app,
        &ctx,
        "code.search",
        json!({"kind":"Search","selection":{"mode":"NodeList","text":"target","repositoryId":repositories[0]}}),
        None,
        None,
    );
    let GraphResult::CodeSearch { value } = &found.result else {
        panic!("{found:?}")
    };
    let target = value
        .items
        .0
        .iter()
        .find_map(|hit| match hit {
            devworks_core::protocol::records::CodeSearchHit::Node { node }
                if node.name.0 == "target" =>
            {
                Some(node.clone())
            }
            _ => None,
        })
        .unwrap();
    let pinned = json!({"kind":"Pinned","pinId":found.view.as_ref().unwrap().pin_id});
    std::fs::remove_dir_all(&repo).unwrap();
    let detail = page(
        &app,
        &ctx,
        "code.node_detail",
        json!({"kind":"Node","nodeId":target.node_id}),
        Some(pinned.clone()),
        None,
    );
    let GraphResult::NodeDetail { value } = detail.result else {
        panic!("detail")
    };
    assert_eq!(
        value
            .incoming
            .0
            .iter()
            .filter(|e| e.edge_kind.0 == "CALLS")
            .count(),
        1
    );
    for (operation, query) in [
        (
            "code.nodes_by_file",
            json!({"kind":"NodesByFile","selection":{"repositoryId":repositories[0],"path":"src/lib.rs","line":"1"}}),
        ),
        (
            "code.call_path",
            json!({"kind":"Path","selection":{"target":{"kind":"Node","nodeId":target.node_id},"direction":"Inbound","depth":3}}),
        ),
        (
            "code.traverse",
            json!({"kind":"Traverse","startIds":[target.node_id],"direction":"Reverse","edgeKinds":["CALLS"],"maxDepth":3}),
        ),
        (
            "code.dependency",
            json!({"kind":"Traverse","startIds":[target.node_id],"direction":"Reverse","edgeKinds":["CALLS"],"maxDepth":3}),
        ),
        (
            "code.consumers",
            json!({"kind":"Consumers","selection":{"kind":"Node","nodeId":target.node_id}}),
        ),
        (
            "code.publishers",
            json!({"kind":"Publishers","selection":{"kind":"Node","nodeId":target.node_id}}),
        ),
        (
            "code.data_lineage",
            json!({"kind":"DataLineage","selection":{"kind":"Node","nodeId":target.node_id}}),
        ),
        ("code.graph_scope_status", json!({"kind":"ScopeStatus"})),
    ] {
        let answer = page(&app, &ctx, operation, query, Some(pinned.clone()), None);
        assert_eq!(
            answer.view.as_ref().unwrap().pin_id,
            found.view.as_ref().unwrap().pin_id,
            "{operation}"
        );
    }
    let query = json!({"kind":"Source","selection":{"kind":"File","repositoryId":repositories[0],"path":"README","startLine":"0","endLine":"0"}});
    let mut cursor = None;
    let mut bytes = Vec::<u8>::new();
    let mut pages = 0;
    loop {
        let answer = page(
            &app,
            &ctx,
            "code.source",
            query.clone(),
            Some(pinned.clone()),
            cursor.as_deref(),
        );
        let GraphResult::SourceText { value } = answer.result else {
            panic!("source")
        };
        assert_eq!(value.start_byte.get() as usize, bytes.len());
        assert!(value.text.0.len() <= 65536);
        bytes.extend_from_slice(value.text.0.as_bytes());
        pages += 1;
        cursor = answer.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert!(pages > 1);
    assert_eq!(bytes, large.as_bytes());
    let empty = page(
        &app,
        &ctx,
        "code.snippet",
        json!({"kind":"Source","selection":{"kind":"File","repositoryId":repositories[0],"path":"empty.txt","startLine":"0","endLine":"0"}}),
        Some(pinned.clone()),
        None,
    );
    let GraphResult::SourceText { value } = empty.result else {
        panic!("empty")
    };
    assert_eq!(value.total_bytes.get(), 0);
    assert_eq!(value.first_line.get(), 0);
    let file_id = read(&*store, |snapshot| {
        let view = snapshot.indexing().view(&target.view_id)?.unwrap();
        let scope = GraphScope {
            views: vec![GraphViewBinding {
                repository_id: target.repository_id.clone(),
                view_id: view.view_id,
                view_digest: view.view_digest,
            }],
        };
        let page = snapshot.graph().graph_nodes(
            &scope,
            &GraphNodeFilter {
                unit_key: Some("README".into()),
                kinds: vec!["File".into()],
                ..Default::default()
            },
            None,
            2,
        )?;
        Ok(id(&page.items[0].node.node_id))
    });
    let legacy = json!({"protocol":"1.0-draft.1","schemaRevision":1,"queryId":"legacy-source","scope":{"kind":"Workspace"},"view":pinned,"query":{"kind":"Source","nodeId":file_id,"maxLines":1000},"limits":{"maxResults":100,"maxVisited":100000,"deadlineMs":30000}});
    let old = app
        .query(&ctx, "code.source", legacy.to_string().as_bytes())
        .unwrap();
    let DomainQueryReply::Result {
        result: OperationResult::CodeSource { value: old },
        ..
    } = old
    else {
        panic!("{old:?}")
    };
    let GraphResult::Source { citation, text } = old.result else {
        panic!("legacy source")
    };
    assert_eq!(text.lines().count(), 1000);
    assert!(matches!(
        citation.locator,
        devworks_core::protocol::data::Locator::Code {
            first_line: 1,
            last_line: 1000,
            ..
        }
    ));
    let listed = json!({"protocol":"1.0-draft.1","schemaRevision":3,"mode":"Query","queryId":"listed","body":{"kind":"repositories.nodes","repositoryId":target.repository_id,"scope":{"kind":"Workspace"},"views":pinned,"page":{"limit":100}}});
    let listed = app
        .query(&ctx, "repositories.nodes", listed.to_string().as_bytes())
        .unwrap();
    assert!(
        matches!(
            &listed,
            DomainQueryReply::Result {
                result: OperationResult::RepositoriesNodes { .. },
                ..
            }
        ),
        "{listed:?}"
    );
    let command = json!({"protocol":"1.0-draft.1","schemaRevision":3,"requestKey":"trust-native","command":{"kind":"SetTrust","repositoryId":target.repository_id,"nodeId":target.node_id,"expectedRevision":target.trust_revision,"viewId":target.view_id,"trusted":false,"unitKey":target.unit_key,"expectedViewDigest":target.view_digest,"expectedContentIdentity":target.content_identity,"scope":{"kind":"Workspace"},"pinId":found.view.unwrap().pin_id}});
    let reply = app
        .command(&ctx, "code.set_trust", command.to_string().as_bytes())
        .unwrap();
    assert!(
        matches!(&reply,CommandReply::Recorded{receipt,..}if matches!(receipt.decision,DomainDecision::Applied{..})),
        "{reply:?}"
    );
    let after = page(
        &app,
        &ctx,
        "code.node_detail",
        json!({"kind":"Node","nodeId":target.node_id}),
        Some(pinned),
        None,
    );
    let GraphResult::NodeDetail { value } = after.result else {
        panic!("trust detail")
    };
    assert!(value.node.do_not_trust);
    assert_eq!(value.node.trust_revision.get(), 2);
    executor.block_on(app.shutdown());
    let _ = std::fs::remove_dir_all(src);
}

#[test]
fn native_graph_pin_keeps_selection_gaps_and_rechecks_authority_for_every_member() {
    let _case = native_runtime_case();
    let h = Harness::new();
    let executor = runtime();
    let store = h.open();
    let src = sources();
    for name in ["indexed", "missing", "added"] {
        let repo = src.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("README"), format!("{name}\n")).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "pin member"]);
    }
    let app = executor
        .block_on(boot(composition(&h, store.clone(), "git")))
        .unwrap();
    let user = principal(&*store, "user", PrincipalKind::Human);
    base_directory(&store, &user, &src);
    let registered = discovered(&app, &user);
    let mut by_name = std::collections::BTreeMap::new();
    for repository in registered {
        let row = read(&*store, |read| read.projects().repository(&id(&repository))).unwrap();
        by_name.insert(row.name, repository);
    }
    let run = index(&app, &user, &by_name["indexed"], "pin-first");
    executor.block_on(within("first pin member publishes", async {
        loop {
            let state = run_state(&store, &run);
            if state.state == RUN_SUCCEEDED {
                break;
            }
            assert!(!run_terminal(&state.state));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }));
    let members: Vec<_> = by_name
        .iter()
        .filter(|(name, _)| name.as_str() != "added")
        .map(|(_, s)| id(s))
        .collect();
    write(&*store, move |tx| {
        let now = tx.now_ms();
        let project = StoredProject {
            id: devworks_core::protocol::ProjectId(id("graph-project")),
            name: "Graph".into(),
            description: String::new(),
            lifecycle: ACTIVE.into(),
            revision: 1,
            scope_revision: 1,
            created_at_ms: now,
            updated_at_ms: now,
            archived_at_ms: None,
            deleted_at_ms: None,
            archive_epoch: 1,
            archive_stop_pending: false,
        };
        tx.projects().insert_project(&project)?;
        tx.projects().set_members(&project.id, &members)
    })
    .unwrap();
    let ctx = user.clone().with_lineage(
        Some(devworks_core::protocol::ProjectId(id("graph-project"))),
        None,
        None,
    );
    let mut frame = json!({"protocol":"1.0-draft.1","schemaRevision":3,"queryId":"pin-members","scope":{"kind":"Project","projectId":"graph-project"},"current":true,"query":{"kind":"Search","selection":{"mode":"NodeList","text":"%"}},"limits":{"maxResults":100,"maxVisited":100000,"deadlineMs":30000}});
    let query = |frame: &Value| {
        app.query(&ctx, "code.search", frame.to_string().as_bytes())
            .unwrap()
    };
    let first = match query(&frame) {
        DomainQueryReply::Result { result, .. } => serde_json::to_value(result).unwrap(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        first["value"]["scopeCoverage"]["coverage"]["state"],
        "Partial"
    );
    assert_eq!(first["value"]["view"]["views"].as_array().unwrap().len(), 1);
    let pin = first["value"]["view"]["pinId"].clone();
    // Broad authority may grow after selection; the retained selection itself must not.
    let expanded: Vec<_> = by_name.values().map(|value| id(value)).collect();
    write(&*store, move |tx| {
        let key = devworks_core::protocol::ProjectId(id("graph-project"));
        let mut project = tx.projects().project(&key)?.unwrap();
        let expected = project.revision;
        project.revision += 1;
        project.scope_revision += 1;
        tx.projects().update_project(&project, expected)?;
        tx.projects().set_members(&key, &expanded)
    })
    .unwrap();
    let mut overview = frame.clone();
    overview.as_object_mut().unwrap().remove("current");
    overview["view"] = json!({"kind":"Pinned","pinId":pin});
    overview["query"] = json!({"kind":"Overview"});
    let overview = app
        .query(&ctx, "code.overview", overview.to_string().as_bytes())
        .unwrap();
    let DomainQueryReply::Result {
        result: OperationResult::CodeOverview { value },
        ..
    } = overview
    else {
        panic!("{overview:?}")
    };
    let GraphResult::RepositoryOverview { value } = value.result else {
        panic!("overview")
    };
    assert_eq!(
        value.repositories.0.len(),
        2,
        "new project members cannot widen the retained selection"
    );
    let mut status = frame.clone();
    status.as_object_mut().unwrap().remove("current");
    status["view"] = json!({"kind":"Pinned","pinId":pin});
    status["query"] = json!({"kind":"ScopeStatus"});
    status["limits"]["maxResults"] = json!(1);
    let mut status_ids = std::collections::BTreeSet::new();
    let mut status_pages = 0;
    loop {
        let reply = app
            .query(
                &ctx,
                "code.graph_scope_status",
                status.to_string().as_bytes(),
            )
            .unwrap();
        let DomainQueryReply::Result {
            result: OperationResult::CodeGraphScopeStatus { value },
            ..
        } = reply
        else {
            panic!("{reply:?}")
        };
        let GraphResult::ScopeDetails { value: scope } = value.result else {
            panic!("scope")
        };
        for row in scope.repositories.0 {
            assert!(
                status_ids.insert(row.repository_id.as_str().to_owned()),
                "status page repeated"
            );
        }
        status_pages += 1;
        assert!(status_pages <= 2);
        if let Some(cursor) = value.next_cursor {
            status["cursor"] = json!(cursor);
        } else {
            break;
        }
    }
    assert_eq!(status_ids.len(), 2);

    let run = index(&app, &user, &by_name["missing"], "pin-second");
    executor.block_on(within("second pin member publishes", async {
        loop {
            let state = run_state(&store, &run);
            if state.state == RUN_SUCCEEDED {
                break;
            }
            assert!(!run_terminal(&state.state));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }));
    frame.as_object_mut().unwrap().remove("current");
    frame["view"] = json!({"kind":"Pinned","pinId":pin});
    let retained = match query(&frame) {
        DomainQueryReply::Result { result, .. } => serde_json::to_value(result).unwrap(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        retained["value"]["view"]["views"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        retained["value"]["scopeCoverage"]["unavailableRepositories"][0]["repositoryId"],
        by_name["missing"]
    );
    let remaining = id(&by_name["indexed"]);
    write(&*store, move |tx| {
        let key = devworks_core::protocol::ProjectId(id("graph-project"));
        let mut project = tx.projects().project(&key)?.unwrap();
        let expected = project.revision;
        project.revision += 1;
        project.scope_revision += 1;
        tx.projects().update_project(&project, expected)?;
        tx.projects().set_members(&key, &[remaining])
    })
    .unwrap();
    assert!(
        matches!(query(&frame), DomainQueryReply::Rejected { .. }),
        "removing even the frozen missing member must invalidate authority for the whole pin"
    );
    executor.block_on(app.shutdown());
    let _ = std::fs::remove_dir_all(src);
}

/// A deterministic interruption trigger around the real native verified file reader. It does
/// not provide bytes, alter hashes, or replace the filesystem/storage/backend.
struct ControlledFiles {
    /// The store to compose: the native one, with the interruption trigger on controlled opens.
    files: Arc<devworks_test_support::FaultFiles>,
    mode: Arc<std::sync::atomic::AtomicU8>,
    checks: Arc<std::sync::atomic::AtomicUsize>,
}
impl ControlledFiles {
    /// Mode 1 cancels at the third control check, mode 2 reaches the deadline there.
    fn new(
        inner: Arc<NativeArtifactFiles>,
        cancel: Cancellation,
        clock: Arc<SimulatedClock>,
    ) -> Self {
        use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
        let files = devworks_test_support::FaultFiles::over(inner);
        // Only the open reaches the controlled reader; ranges and project-cache custody stay refused.
        files.refuse_defaults(&[
            devworks_test_support::FileOp::ReadRangeControlled,
            devworks_test_support::FileOp::DerivedRoot,
            devworks_test_support::FileOp::RemoveDerivedRemnants,
        ]);
        let (mode, checks) = (Arc::new(AtomicU8::new(0)), Arc::new(AtomicUsize::new(0)));
        let (m, c) = (mode.clone(), checks.clone());
        files.on_stop_check(devworks_test_support::FileOp::OpenControlled, move |_| {
            let check = c.fetch_add(1, Ordering::SeqCst);
            match m.load(Ordering::SeqCst) {
                1 if check == 2 => cancel.cancel(),
                2 if check == 2 => clock.monotonic.advance(Duration::from_secs(1)),
                _ => {}
            }
        });
        Self {
            files,
            mode,
            checks,
        }
    }
}
#[test]
fn native_source_verification_obeys_cancel_deadline_and_work_bounds_without_poisoning_reads() {
    let _case = native_runtime_case();
    let h = Harness::new();
    let executor = runtime();
    let store = h.open();
    let src = sources();
    let repo = src.join("bounded-source");
    std::fs::create_dir_all(&repo).unwrap();
    let source = "actual native verified bytes\n".repeat(10000);
    std::fs::write(repo.join("README"), &source).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "bounded source"]);
    let cancellation = Cancellation::new();
    let clock = Arc::new(SimulatedClock::over(h.clock.clone()));
    let files = ControlledFiles::new(
        Arc::new(NativeArtifactFiles::new(
            h.root.clone(),
            h.root.with_extension("cache"),
        )),
        cancellation.clone(),
        clock.clone(),
    );
    let mut composed = composition(&h, store.clone(), "git");
    composed.clock = clock.clone();
    composed.artifacts = ArtifactComposition::new(
        files.files.clone(),
        Arc::new(HostArtifactSources::new(h.clock(), h.ids.clone())),
        Arc::new(NativeFilesystem::new()),
    );
    let app = executor.block_on(boot(composed)).unwrap();
    let ctx = principal(&*store, "user", PrincipalKind::Human);
    base_directory(&store, &ctx, &src);
    let repository = discovered(&app, &ctx).remove(0);
    let run = index(&app, &ctx, &repository, "bounded-source-index");
    executor.block_on(within("bounded source publishes", async {
        loop {
            let state = run_state(&store, &run);
            if state.state == RUN_SUCCEEDED {
                break;
            }
            assert!(!run_terminal(&state.state));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }));
    let mut frame = json!({"protocol":"1.0-draft.1","schemaRevision":3,"queryId":"bounded-source","scope":{"kind":"Workspace"},"view":{"kind":"Published","repositoryIds":[repository]},"query":{"kind":"Source","selection":{"kind":"File","repositoryId":repository,"path":"README","startLine":"0","endLine":"0"}},"limits":{"maxResults":100,"maxVisited":2,"deadlineMs":30000}});
    let work = app
        .query(&ctx, "code.source", frame.to_string().as_bytes())
        .unwrap();
    assert!(
        matches!(&work,DomainQueryReply::Rejected{fault,..}if fault.target_kind.as_ref().is_some_and(|kind|kind.0=="graph_visited_limit")),
        "{work:?}"
    );
    frame["limits"]["maxVisited"] = json!(100000);
    files.checks.store(0, std::sync::atomic::Ordering::SeqCst);
    files.mode.store(1, std::sync::atomic::Ordering::SeqCst);
    let cancelled = app
        .query_with(
            &ctx,
            "code.source",
            frame.to_string().as_bytes(),
            &ReadOptions {
                cancellation: Some(cancellation),
                deadline_ms: None,
            },
        )
        .unwrap();
    assert!(
        matches!(&cancelled,DomainQueryReply::Rejected{fault,..}if fault.code==devworks_core::protocol::DomainErrorCode::Cancelled),
        "{cancelled:?}"
    );
    assert!(files.checks.load(std::sync::atomic::Ordering::SeqCst) >= 3);
    files.checks.store(0, std::sync::atomic::Ordering::SeqCst);
    files.mode.store(2, std::sync::atomic::Ordering::SeqCst);
    frame["limits"]["deadlineMs"] = json!(1000);
    let deadline = app
        .query(&ctx, "code.source", frame.to_string().as_bytes())
        .unwrap();
    assert!(
        matches!(&deadline,DomainQueryReply::Rejected{fault,..}if fault.target_kind.as_ref().is_some_and(|kind|kind.0=="graph_deadline")),
        "{deadline:?}"
    );
    assert!(files.checks.load(std::sync::atomic::Ordering::SeqCst) >= 3);
    files.mode.store(0, std::sync::atomic::Ordering::SeqCst);
    let recovered = app
        .query(&ctx, "code.source", frame.to_string().as_bytes())
        .unwrap();
    assert!(
        matches!(recovered, DomainQueryReply::Result { .. }),
        "{recovered:?}"
    );

    // Move time after real query preparation and before the prepared answer reads its
    // first repository. Starting a fresh budget there would publish a complete answer.
    struct AtAnswer {
        service: devworks_core::services::graph::GraphService,
        clock: Arc<SimulatedClock>,
    }
    impl devworks_core::ports::QueryHandler for AtAnswer {
        fn prepare(
            &self,
            ctx: &InvocationContext,
            query: &devworks_core::gateway::AdmittedQuery,
            env: &devworks_core::ports::Preparation<'_>,
        ) -> Result<Option<devworks_core::ports::Prepared>, devworks_core::protocol::DomainFault>
        {
            devworks_core::ports::QueryHandler::prepare(&self.service, ctx, query, env)
        }
        fn query(
            &self,
            ctx: &InvocationContext,
            query: &devworks_core::gateway::AdmittedQuery,
            snapshot: &dyn ReadSnapshot,
        ) -> Result<devworks_core::ports::QueryAnswer, devworks_core::protocol::DomainFault>
        {
            self.clock.monotonic.advance(Duration::from_secs(1));
            devworks_core::ports::QueryHandler::query(&self.service, ctx, query, snapshot)
        }
    }
    let at_answer = AtAnswer {
        service: devworks_core::services::graph::GraphService::new(
            store.clone(),
            clock.clone(),
            h.ids.clone(),
            app.artifacts().clone(),
        ),
        clock,
    };
    let gateway = devworks_core::gateway::Gateway {
        authority: &Authority,
        store: &*store,
        ids: &*h.ids,
    };
    frame["query"] = json!({"kind":"Overview","repositoryId":repository});
    let answer = gateway
        .query(
            &ctx,
            "code.overview",
            frame.to_string().as_bytes(),
            &at_answer,
        )
        .unwrap();
    let DomainQueryReply::Result { result, .. } = answer else {
        panic!("{answer:?}");
    };
    let value = serde_json::to_value(result).unwrap();
    assert_eq!(value["value"]["completion"], "Deadline", "{value}");

    // The store interrupts a read snapshot at its deadline in real time, and reports that as
    // `Cancelled`. An answer still reading when its deadline passes ends with the budget's partial
    // page instead: the store waits a grace period beyond the deadline (DW-585). Here the answer
    // takes longer than its whole deadline in real time while its budget's clock also passes it.
    struct PastDeadline(AtAnswer);
    impl devworks_core::ports::QueryHandler for PastDeadline {
        fn read_deadline_ms(&self, query: &devworks_core::gateway::AdmittedQuery) -> Option<i64> {
            devworks_core::ports::QueryHandler::read_deadline_ms(&self.0.service, query)
        }
        fn prepare(
            &self,
            ctx: &InvocationContext,
            query: &devworks_core::gateway::AdmittedQuery,
            env: &devworks_core::ports::Preparation<'_>,
        ) -> Result<Option<devworks_core::ports::Prepared>, devworks_core::protocol::DomainFault>
        {
            self.0.prepare(ctx, query, env)
        }
        fn query(
            &self,
            ctx: &InvocationContext,
            query: &devworks_core::gateway::AdmittedQuery,
            snapshot: &dyn ReadSnapshot,
        ) -> Result<devworks_core::ports::QueryAnswer, devworks_core::protocol::DomainFault>
        {
            std::thread::sleep(Duration::from_millis(1100));
            self.0.query(ctx, query, snapshot)
        }
    }
    let past = PastDeadline(at_answer);
    let answer = gateway
        .query(&ctx, "code.overview", frame.to_string().as_bytes(), &past)
        .unwrap();
    let DomainQueryReply::Result { result, .. } = answer else {
        panic!("a graph answer past its deadline is refused instead of partial: {answer:?}");
    };
    let value = serde_json::to_value(result).unwrap();
    assert_eq!(value["value"]["completion"], "Deadline", "{value}");
    executor.block_on(app.shutdown());
    let _ = std::fs::remove_dir_all(src);
}

#[test]
fn native_swift_dependency_pin_does_not_duplicate_its_declared_cross_repository_link() {
    let _case = native_runtime_case();
    let h = Harness::new();
    let executor = runtime();
    let store = h.open();
    let src = sources();
    for (name, manifest) in [
        (
            "swift-core",
            "// swift-tools-version: 5.9\nimport PackageDescription\nlet package = Package(name: \"swift-core\")\n",
        ),
        (
            "swift-consumer",
            "// swift-tools-version: 5.9\nimport PackageDescription\nlet package = Package(name: \"swift-consumer\", dependencies: [.package(url: \"https://example.invalid/swift-core.git\", from: \"1.0.0\")])\n",
        ),
    ] {
        let repo = src.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("Package.swift"), manifest).unwrap();
        if name == "swift-consumer" {
            std::fs::write(repo.join("Package.resolved"),json!({"version":2,"pins":[{"identity":"swift-core","kind":"remoteSourceControl","location":"https://example.invalid/swift-core.git","state":{"revision":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","version":"1.0.0"}}]}).to_string()).unwrap();
        }
        git(&repo, &["init", "-q"]);
        if name == "swift-core" {
            git(
                &repo,
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://example.invalid/swift-core.git",
                ],
            );
        }
        git(&repo, &["add", "-A"]);
        git(
            &repo,
            &["commit", "-q", "-m", "Swift captured dependencies"],
        );
    }
    let app = executor
        .block_on(boot(composition(&h, store.clone(), "git")))
        .unwrap();
    let ctx = principal(&*store, "user", PrincipalKind::Human);
    base_directory(&store, &ctx, &src);
    let repositories = discovered(&app, &ctx);
    let mut consumer = None;
    for repository in &repositories {
        let record = read(&*store, |s| s.projects().repository(&id(repository))).unwrap();
        if record.name == "swift-consumer" {
            consumer = Some(repository.clone());
        }
        let run = index(&app, &ctx, repository, &format!("swift-index-{repository}"));
        executor.block_on(within("Swift manifests publish", async {
            loop {
                let state = run_state(&store, &run);
                if state.state == RUN_SUCCEEDED {
                    break;
                }
                assert!(!run_terminal(&state.state), "{state:?}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }));
    }
    let answer = page(
        &app,
        &ctx,
        "code.repository_dependencies",
        json!({"kind":"RepositoryDependencies","repositoryId":consumer.unwrap()}),
        Some(json!({"kind":"Published","repositoryIds":repositories})),
        None,
    );
    let GraphResult::Dependencies { value } = answer.result else {
        panic!("dependencies")
    };
    let count: u64 = value
        .outbound
        .0
        .iter()
        .filter(|link| link.edge_kind.0 == "REFERENCES_PACKAGE")
        .map(|link| link.count.get() as u64)
        .sum();
    assert_eq!(
        count, 1,
        "a resolved pin repeats one declared logical dependency"
    );
    executor.block_on(app.shutdown());
    let _ = std::fs::remove_dir_all(src);
}

#[test]
fn native_current_maps_owned_git_identity_to_the_actual_indexed_worktree_without_main_fallback() {
    let _case = native_runtime_case();
    let h = Harness::new();
    let executor = runtime();
    let store = h.open();
    let src = sources();
    let main = src.join("main");
    let owned = src.join("owned");
    std::fs::create_dir_all(&main).unwrap();
    std::fs::write(main.join("README"), "published main\n").unwrap();
    git(&main, &["init", "-q"]);
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-q", "-m", "baseline"]);
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "owned",
            owned.to_str().unwrap(),
        ],
    );
    std::fs::write(owned.join("README"), "owned dirty capture\n").unwrap();
    let app = executor
        .block_on(boot(composition(&h, store.clone(), "git")))
        .unwrap();
    let user = principal(&*store, "user", PrincipalKind::Human);
    let agent = principal(&*store, "agent", PrincipalKind::Agent);
    base_directory(&store, &user, &src);
    let repositories = discovered(&app, &user);
    assert_eq!(repositories.len(), 1);
    let repository = id(&repositories[0]);
    let run = index(&app, &user, &repositories[0], "owned-baseline");
    executor.block_on(within("owned baseline publishes", async {
        loop {
            let state = run_state(&store, &run);
            if state.state == RUN_SUCCEEDED {
                break;
            }
            assert!(!run_terminal(&state.state));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }));
    let tree = read(&*store, |snapshot| {
        let rows = snapshot.indexing().worktrees(&repository)?;
        Ok(rows.into_iter().find(|tree| !tree.main).unwrap())
    });
    assert_ne!(tree.worktree_id, id("git-owned-record"));
    let actor = agent.principal().clone();
    let path = tree.path.clone();
    let head = tree.head_oid.clone().unwrap();
    let repo_id = repository.clone();
    write(&*store, move |tx| {
        let now = tx.now_ms();
        let project = StoredProject {
            id: devworks_core::protocol::ProjectId(id("owned-project")),
            name: "Owned".into(),
            description: String::new(),
            lifecycle: ACTIVE.into(),
            revision: 1,
            scope_revision: 1,
            created_at_ms: now,
            updated_at_ms: now,
            archived_at_ms: None,
            deleted_at_ms: None,
            archive_epoch: 1,
            archive_stop_pending: false,
        };
        tx.projects().insert_project(&project)?;
        tx.projects()
            .set_members(&project.id, std::slice::from_ref(&repo_id))?;
        let work = StoredWork {
            id: id("owned-work"),
            project_id: project.id.clone(),
            kind: TASK.into(),
            parent_feature_id: None,
            status_id: None,
            title: "Owned".into(),
            priority: 0,
            manual_order: 1,
            revision: 1,
            scope_revision: 1,
            created_at_ms: now,
            updated_at_ms: now,
            created_by: Some(actor.clone()),
            updated_by: Some(actor.clone()),
            search_key: "owned".into(),
            caller_ref: None,
            completion: None,
            brief: devworks_core::services::work::model::WorkBrief::default().value(),
        };
        tx.work().insert_work(&work)?;
        tx.work()
            .set_work_repositories(&work.id, std::slice::from_ref(&repo_id))?;
        tx.git().insert_git_worktree(&StoredGitWorktree {
            id: id("git-owned-record"),
            repository_id: repo_id,
            work_id: work.id,
            owner: actor,
            ownership_revision: 1,
            owner_root_id: Some(devworks_core::protocol::RootId(id("owned-work"))),
            owner_assignment_id: None,
            registered_root_id: id("fixture-native-root"),
            path,
            branch: "refs/heads/owned".into(),
            head: serde_json::from_value(json!({"format":"Sha1","hex":head})).unwrap(),
            revision: 1,
            removed: false,
            location: None,
            pending_operation_id: None,
            last_operation_id: None,
            last_result: None,
        })
    })
    .unwrap();
    let context = devworks_core::services::git::context::bind_worktree(
        &*store,
        agent.with_lineage(
            Some(devworks_core::protocol::ProjectId(id("owned-project"))),
            Some(devworks_core::protocol::RootId(id("owned-work"))),
            None,
        ),
        &id("git-owned-record"),
    )
    .unwrap();
    let frame = json!({"protocol":"1.0-draft.1","schemaRevision":3,"queryId":"owned-current","scope":{"kind":"Project","projectId":"owned-project"},"current":true,"query":{"kind":"Source","selection":{"kind":"File","repositoryId":repository,"path":"README","startLine":"0","endLine":"0"}},"limits":{"maxResults":100,"maxVisited":100000,"deadlineMs":30000}});
    assert!(
        matches!(app.query(&context,"code.source",frame.to_string().as_bytes()).unwrap(),DomainQueryReply::Rejected{fault,..}if fault.code==devworks_core::protocol::DomainErrorCode::ViewUnavailable),
        "an unprepared owned view must never fall back to main"
    );
    let mut status = frame.clone();
    status["query"] = json!({"kind":"ScopeStatus"});
    let unavailable = app
        .query(
            &context,
            "code.graph_scope_status",
            status.to_string().as_bytes(),
        )
        .unwrap();
    let DomainQueryReply::Result {
        result: OperationResult::CodeGraphScopeStatus { value },
        ..
    } = unavailable
    else {
        panic!("{unavailable:?}")
    };
    assert!(value.view.is_none());
    let GraphResult::ScopeDetails { value } = value.result else {
        panic!("owned status")
    };
    assert!(!value.current);
    assert!(value.unavailable_reason.is_some());
    let revision = read(&*store, |s| {
        devworks_core::services::indexing::section_config(
            s.indexing(),
            &devworks_core::services::indexing::section_key(None),
        )
    })
    .revision;
    let refresh = json!({"protocol":"1.0-draft.1","schemaRevision":2,"requestKey":"owned-overlay","command":{"kind":"RefreshOverlay","repositoryId":repository,"worktreeId":tree.worktree_id,"expectedSourceRevision":revision.to_string()}});
    let reply = app
        .command(
            &user,
            "indexing.refresh_overlay",
            refresh.to_string().as_bytes(),
        )
        .unwrap();
    let CommandReply::Recorded { receipt, .. } = reply else {
        panic!("{reply:?}")
    };
    let DomainDecision::Applied {
        result: OperationResult::IndexingRefreshOverlay { value },
    } = receipt.decision
    else {
        panic!("{:?}", receipt.decision)
    };
    executor.block_on(within("owned overlay publishes", async {
        loop {
            let state = run_state(&store, value.id.as_str());
            if state.state == RUN_SUCCEEDED {
                break;
            }
            assert!(!run_terminal(&state.state), "{state:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }));
    let answer = app
        .query(&context, "code.source", frame.to_string().as_bytes())
        .unwrap();
    let DomainQueryReply::Result {
        result: OperationResult::CodeSource { value },
        ..
    } = answer
    else {
        panic!("{answer:?}")
    };
    let owned_pin = value.view.as_ref().unwrap().pin_id.clone();
    assert_eq!(
        value.view.unwrap().views[0].snapshot.worktree_id.as_ref(),
        Some(&tree.worktree_id)
    );
    let GraphResult::SourceText { value } = value.result else {
        panic!("owned source")
    };
    assert_eq!(value.text.0, "owned dirty capture\n");
    write(&*store, |tx| {
        let mut tree = tx.git().git_worktree(&id("git-owned-record"))?.unwrap();
        let expected = tree.revision;
        tree.revision += 1;
        tree.ownership_revision += 1;
        tree.owner = devworks_core::protocol::ActorId(id("user"));
        tx.git().update_git_worktree(&tree, expected)
    })
    .unwrap();
    let stale = app
        .query(
            &context,
            "code.graph_scope_status",
            status.to_string().as_bytes(),
        )
        .unwrap();
    assert!(
        matches!(&stale,DomainQueryReply::Rejected{fault,..}if fault.code==devworks_core::protocol::DomainErrorCode::PermissionDenied),
        "{stale:?}"
    );
    let owner = context.principal().clone();
    write(&*store, move |tx| {
        let mut tree = tx.git().git_worktree(&id("git-owned-record"))?.unwrap();
        let expected = tree.revision;
        tree.owner = owner;
        tree.revision += 1;
        tree.ownership_revision += 1;
        tx.git().update_git_worktree(&tree, expected)
    })
    .unwrap();
    let rebound = devworks_core::services::git::context::bind_worktree(
        &*store,
        context.clone(),
        &id("git-owned-record"),
    )
    .unwrap();
    let mut old_pin = frame.clone();
    old_pin.as_object_mut().unwrap().remove("current");
    old_pin["view"] = json!({"kind":"Pinned","pinId":owned_pin});
    let denied = app
        .query(&rebound, "code.source", old_pin.to_string().as_bytes())
        .unwrap();
    assert!(
        matches!(&denied,DomainQueryReply::Rejected{fault,..}if fault.code==devworks_core::protocol::DomainErrorCode::ViewUnavailable),
        "an ABA owner cannot inherit an earlier custody pin: {denied:?}"
    );
    executor.block_on(app.shutdown());
    let _ = std::fs::remove_dir_all(src);
}

#[test]
fn native_overlay_read_operators_expose_only_relevant_formerly_mapped_callers() {
    let _case = native_runtime_case();
    let h = Harness::new();
    let executor = runtime();
    let store = h.open();
    let src = sources();
    let repo = src.join("endpoint-metadata");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/changed.rs"), "pub fn target() {}\n").unwrap();
    std::fs::write(repo.join("src/lib.rs"),"pub mod changed;\nuse crate::changed::target;\npub fn caller(){target();never_indexed();}\n").unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "endpoint baseline"]);
    let app = executor
        .block_on(boot(composition(&h, store.clone(), "git")))
        .unwrap();
    let ctx = principal(&*store, "user", PrincipalKind::Human);
    base_directory(&store, &ctx, &src);
    let repository = discovered(&app, &ctx).remove(0);
    let run = index(&app, &ctx, &repository, "endpoint-index");
    executor.block_on(within("endpoint baseline publishes", async {
        loop {
            let state = run_state(&store, &run);
            if state.state == RUN_SUCCEEDED {
                break;
            }
            assert!(!run_terminal(&state.state));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }));
    git(&repo, &["rm", "src/changed.rs"]);
    git(&repo, &["commit", "-q", "-m", "delete target"]);
    let revision = read(&*store, |s| {
        devworks_core::services::indexing::section_config(
            s.indexing(),
            &devworks_core::services::indexing::section_key(None),
        )
    })
    .revision;
    let refresh = json!({"protocol":"1.0-draft.1","schemaRevision":2,"requestKey":"endpoint-overlay","command":{"kind":"RefreshOverlay","repositoryId":repository,"ref":"refs/heads/main","expectedSourceRevision":revision.to_string()}});
    let CommandReply::Recorded { receipt, .. } = app
        .command(
            &ctx,
            "indexing.refresh_overlay",
            refresh.to_string().as_bytes(),
        )
        .unwrap()
    else {
        panic!("overlay")
    };
    let DomainDecision::Applied {
        result: OperationResult::IndexingRefreshOverlay { value },
    } = receipt.decision
    else {
        panic!("{:?}", receipt.decision)
    };
    let overlay = executor.block_on(within("endpoint overlay publishes", async {
        loop {
            let state = run_state(&store, value.id.as_str());
            if state.state == RUN_SUCCEEDED {
                break state;
            }
            assert!(!run_terminal(&state.state), "{state:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }));
    let view = json!({"kind":"Exact","viewIds":[overlay.output_view_id.unwrap()]});
    let target = json!({"kind":"Name","name":"target","repositoryId":repository});
    let calls = page(
        &app,
        &ctx,
        "code.call_path",
        json!({"kind":"Path","selection":{"target":target,"direction":"Inbound","depth":3}}),
        Some(view.clone()),
        None,
    );
    let GraphResult::CallTrace { value } = calls.result else {
        panic!("calls")
    };
    assert!(value.start.is_none());
    assert_eq!(value.unmapped_inbound_edges.unwrap().get(), 1);
    for operation in ["code.consumers", "code.publishers"] {
        let query = json!({"kind":if operation=="code.consumers"{"Consumers"}else{"Publishers"},"selection":target});
        let answer = page(&app, &ctx, operation, query, Some(view.clone()), None);
        let GraphResult::Related { value } = answer.result else {
            panic!("related")
        };
        assert_eq!(value.unmapped_inbound_edges.unwrap().get(), 1);
    }
    let lineage = page(
        &app,
        &ctx,
        "code.data_lineage",
        json!({"kind":"DataLineage","selection":target}),
        Some(view.clone()),
        None,
    );
    let GraphResult::Lineage { value } = lineage.result else {
        panic!("lineage")
    };
    assert_eq!(value.model_name.0, "target");
    assert_eq!(
        value.unmapped_inbound_edges.unwrap().get(),
        0,
        "CALLS is not a data-lineage relation"
    );
    let unknown = page(
        &app,
        &ctx,
        "code.call_path",
        json!({"kind":"Path","selection":{"target":{"kind":"Name","name":"never_indexed","repositoryId":repository},"direction":"Inbound","depth":3}}),
        Some(view.clone()),
        None,
    );
    let GraphResult::CallTrace { value } = unknown.result else {
        panic!("unknown")
    };
    assert_eq!(
        value.unmapped_inbound_edges.unwrap().get(),
        0,
        "an unresolved symbol was never mapped"
    );
    executor.block_on(app.shutdown());
    let _ = std::fs::remove_dir_all(src);
}

/// Controlled recorded metadata on actual Tree-sitter facts; this does not run a semantic
/// compiler or model, and does not claim that either failed during this fixture.
struct CapturedConfidence(TreeSitterParser);
impl devworks_core::ports::indexing::StructuralParser for CapturedConfidence {
    fn languages(&self) -> &[devworks_core::ports::indexing::LanguageInfo] {
        devworks_core::ports::indexing::StructuralParser::languages(&self.0)
    }
    fn language_of(&self, path: &str) -> Option<&devworks_core::ports::indexing::LanguageInfo> {
        devworks_core::ports::indexing::StructuralParser::language_of(&self.0, path)
    }
    fn extract(
        &self,
        language: &str,
        path: &str,
        repository: &str,
        source: &[u8],
        stop: &(dyn Fn() -> bool + Sync),
        budget_ms: u64,
    ) -> Result<
        devworks_core::ports::indexing::FileExtract,
        devworks_core::ports::indexing::ExtractFault,
    > {
        let mut result = devworks_core::ports::indexing::StructuralParser::extract(
            &self.0, language, path, repository, source, stop, budget_ms,
        )?;
        for node in &mut result.nodes {
            if node.name == "fallback" {
                node.properties.insert("confidence".into(), json!("low"));
                node.properties
                    .insert("extractionSource".into(), json!("tree-sitter-fallback"));
                node.properties.insert(
                    "fallbackReason".into(),
                    json!("scripted-captured-confidence"),
                );
            } else if node.name == "caller" {
                node.properties
                    .insert("analysis_confidence".into(), json!("low"));
            }
        }
        Ok(result)
    }
}
#[test]
fn native_fallback_confidence_survives_publication_and_counts_distinct_answer_nodes() {
    let _case = native_runtime_case();
    let h = Harness::new();
    let executor = runtime();
    let store = h.open();
    let src = sources();
    let repo = src.join("confidence");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn fallback(){fallback();}\npub fn caller(){fallback();}\n",
    )
    .unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "captured metadata"]);
    let mut composed = composition(&h, store.clone(), "git");
    composed.indexing.as_mut().unwrap().parser =
        Arc::new(CapturedConfidence(TreeSitterParser::new()));
    let app = executor.block_on(boot(composed)).unwrap();
    let ctx = principal(&*store, "user", PrincipalKind::Human);
    base_directory(&store, &ctx, &src);
    let repository = discovered(&app, &ctx).remove(0);
    let run = index(&app, &ctx, &repository, "confidence-index");
    executor.block_on(within("captured confidence publishes", async {
        loop {
            let state = run_state(&store, &run);
            if state.state == RUN_SUCCEEDED {
                break;
            }
            assert!(!run_terminal(&state.state));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }));
    let found = page(
        &app,
        &ctx,
        "code.search",
        json!({"kind":"Search","selection":{"mode":"NodeList","text":"%","repositoryId":repository}}),
        None,
        None,
    );
    let GraphResult::CodeSearch { value } = found.result else {
        panic!("search")
    };
    assert_eq!(value.low_confidence_count.get(), 1);
    let fallback = value
        .items
        .0
        .iter()
        .find_map(|hit| match hit {
            devworks_core::protocol::records::CodeSearchHit::Node { node }
                if node.name.0 == "fallback" =>
            {
                Some(node)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(fallback.confidence.as_ref().unwrap().0, "low");
    assert_eq!(
        fallback.extraction_source.as_ref().unwrap().0,
        "tree-sitter-fallback"
    );
    let calls = page(
        &app,
        &ctx,
        "code.call_path",
        json!({"kind":"Path","selection":{"target":{"kind":"Node","nodeId":fallback.node_id},"direction":"Inbound","depth":3}}),
        None,
        None,
    );
    let GraphResult::CallTrace { value } = calls.result else {
        panic!("calls")
    };
    let mut callers: Vec<_> = value
        .entries
        .0
        .iter()
        .map(|entry| entry.node.name.0.as_str())
        .collect();
    callers.sort_unstable();
    assert_eq!(callers, ["caller", "fallback"], "follow the self-call once");
    assert_eq!(
        value.low_confidence_count.get(),
        1,
        "loops and model analysis confidence do not inflate the fallback-node count"
    );
    executor.block_on(app.shutdown());
    let _ = std::fs::remove_dir_all(src);
}

/// Controlled semantic facts over real Tree-sitter definitions; no compiler execution.
struct CapturedForeignCall {
    parser: TreeSitterParser,
    target: devworks_core::protocol::Id,
    qualified: String,
    name: String,
}
impl devworks_core::ports::indexing::StructuralParser for CapturedForeignCall {
    fn languages(&self) -> &[devworks_core::ports::indexing::LanguageInfo] {
        devworks_core::ports::indexing::StructuralParser::languages(&self.parser)
    }
    fn language_of(&self, path: &str) -> Option<&devworks_core::ports::indexing::LanguageInfo> {
        devworks_core::ports::indexing::StructuralParser::language_of(&self.parser, path)
    }
    fn extract(
        &self,
        language: &str,
        path: &str,
        repository: &str,
        source: &[u8],
        stop: &(dyn Fn() -> bool + Sync),
        budget_ms: u64,
    ) -> Result<
        devworks_core::ports::indexing::FileExtract,
        devworks_core::ports::indexing::ExtractFault,
    > {
        use devworks_core::ports::indexing::*;
        let mut result = StructuralParser::extract(
            &self.parser,
            language,
            path,
            repository,
            source,
            stop,
            budget_ms,
        )?;
        // Tree-sitter intentionally merges duplicate qualified definitions. The controlled
        // semantic capture records the second source declaration as a distinct fact.
        if repository == "callee" && source == b"pub fn target(){}\npub fn target(){}\n" {
            let mut duplicate = result
                .nodes
                .iter()
                .find(|node| node.name == "target")
                .unwrap()
                .clone();
            duplicate.span.start_line = 2;
            duplicate.span.end_line = 2;
            duplicate.span.start_byte += 18;
            duplicate.span.end_byte += 18;
            duplicate
                .properties
                .insert("fixtureSource".into(), json!("ScriptedSemanticCapture"));
            result.nodes.push(duplicate);
        }
        if repository == "caller"
            && let Some(index) = result.nodes.iter().position(|node| node.name == "caller")
        {
            result.edges.push(ExtractedEdge {
                kind: "CALLS".into(),
                source: index,
                target: EdgeTarget::RepositoryNode {
                    repository_id: self.target.clone(), unit: "src/lib.rs".into(),
                    kind: "Function".into(), qualified_name: self.qualified.clone(),
                    target_name: Some(self.name.clone()),
                },
                resolution: Resolution::Resolved, confidence: 1.0,
                properties: json!({"fixtureSource":"ScriptedSemanticCapture","resolutionBasis":"scripted-exact-capture"}).as_object().unwrap().clone(),
            });
        }
        Ok(result)
    }
}
/// For every node of the published views of `repositories` together, the edges the graph's node
/// detail and walks read through the endpoint indexes at either end are the full scan's, in its
/// order. Returns how many node ends were compared.
fn foreign_walk_parity(store: &Arc<dyn ApplicationStore>, repositories: &[String]) -> usize {
    use devworks_core::protocol::data::Direction;
    use devworks_core::services::graph::{indexed_incident, scanned_incident};
    use devworks_core::services::indexing::views;
    let repositories: Vec<devworks_core::protocol::Id> =
        repositories.iter().map(|r| id(r)).collect();
    read(&**store, move |s| {
        let failed = |f| StorageError::InvalidRecord(format!("{f:?}"));
        let mut layers = Vec::new();
        for repository in &repositories {
            let published = s.indexing().published(repository)?.expect("published");
            layers.push(views::layers(s.indexing(), &published.view_id).map_err(failed)?);
        }
        let scope = GraphScope {
            views: layers
                .iter()
                .map(|v| GraphViewBinding {
                    repository_id: v.view.repository_id.clone(),
                    view_id: v.view.view_id.clone(),
                    view_digest: v.view.view_digest.clone(),
                })
                .collect(),
        };
        let (checked, differences) =
            devworks_core::services::graph::node_lookup_parity(s, &scope).map_err(failed)?;
        assert!(checked > 0 && differences.is_empty(), "{differences:#?}");
        let mut compared = 0;
        for view in &layers {
            for unit in views::visible_units(s.indexing(), view, 10_000)? {
                for node in views::unit_nodes(s.indexing(), view, &unit)? {
                    let node = GraphNodeIdentity {
                        repository_id: view.view.repository_id.clone(),
                        unit_key: unit.clone(),
                        node_id: node.node_id,
                    };
                    for direction in [Direction::Forward, Direction::Reverse] {
                        let expected = scanned_incident(s, &scope, &layers, &node, &direction)
                            .map_err(failed)?;
                        if let Some(found) = indexed_incident(s, &scope, &layers, &node, &direction)
                            .map_err(failed)?
                        {
                            assert_eq!(found, expected, "{direction:?} edges of {node:?}");
                            compared += 1;
                        }
                    }
                }
            }
        }
        Ok(compared)
    })
}
#[test]
fn native_captured_foreign_identity_never_selects_ordinal_zero_when_the_view_is_ambiguous() {
    let _case = native_runtime_case();
    use devworks_core::ports::indexing::StructuralParser;
    let h = Harness::new();
    let executor = runtime();
    let store = h.open();
    let src = sources();
    for (name, body) in [
        ("callee", "pub fn target(){}\n"),
        ("caller", "pub fn caller(){}\n"),
    ] {
        let repo = src.join(name);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), body).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "foreign definition"]);
    }
    let warm = executor
        .block_on(boot(composition(&h, store.clone(), "git")))
        .unwrap();
    let ctx = principal(&*store, "user", PrincipalKind::Human);
    base_directory(&store, &ctx, &src);
    let repositories = discovered(&warm, &ctx);
    let ids: std::collections::BTreeMap<_, _> = repositories
        .iter()
        .map(|key| {
            let row = read(&*store, |s| s.projects().repository(&id(key))).unwrap();
            (row.name, key.clone())
        })
        .collect();
    executor.block_on(warm.shutdown());
    let parser = TreeSitterParser::new();
    let extracted = parser
        .extract(
            "rust",
            "src/lib.rs",
            "callee",
            b"pub fn target(){}\n",
            &|| false,
            1000,
        )
        .unwrap();
    let target = extracted
        .nodes
        .iter()
        .find(|node| node.name == "target")
        .unwrap();
    let mut composed = composition(&h, store.clone(), "git");
    composed.indexing.as_mut().unwrap().parser = Arc::new(CapturedForeignCall {
        parser: TreeSitterParser::new(),
        target: id(&ids["callee"]),
        qualified: target.qualified_name.clone(),
        name: target.name.clone(),
    });
    let app = executor.block_on(boot(composed)).unwrap();
    for repository in &repositories {
        let run = index(&app, &ctx, repository, &format!("foreign-{repository}"));
        executor.block_on(within("foreign captured baseline publishes", async {
            loop {
                let state = run_state(&store, &run);
                if state.state == RUN_SUCCEEDED {
                    break;
                }
                assert!(!run_terminal(&state.state));
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }));
    }
    let query = json!({"kind":"Path","selection":{"target":{"kind":"Name","name":"caller","repositoryId":ids["caller"]},"direction":"Outbound","depth":1}});
    let base = page(
        &app,
        &ctx,
        "code.call_path",
        query.clone(),
        Some(json!({"kind":"Published","repositoryIds":repositories})),
        None,
    );
    let GraphResult::CallTrace { value } = base.result else {
        panic!("baseline")
    };
    assert_eq!(
        value.entries.0.len(),
        1,
        "the captured fact initially resolves"
    );
    // The callee's inbound path finds the foreign call; so it does when the call's stored target
    // ID is stale, because the graph matches an edge into another repository by its target's
    // qualified name (read through the qualified-name index).
    let inbound = || {
        let answer = page(
            &app,
            &ctx,
            "code.call_path",
            json!({"kind":"Path","selection":{"target":{"kind":"Name","name":"target","repositoryId":ids["callee"]},"direction":"Inbound","depth":1}}),
            Some(json!({"kind":"Published","repositoryIds":repositories})),
            None,
        );
        let GraphResult::CallTrace { value } = answer.result else {
            panic!("inbound")
        };
        let callers: Vec<_> = value
            .entries
            .0
            .iter()
            .map(|e| e.node.name.0.clone())
            .collect();
        (value.start.expect("the callee").node_id, callers)
    };
    let (target_id, callers) = inbound();
    assert_eq!(callers, ["caller"]);
    assert!(foreign_walk_parity(&store, &repositories) > 0);
    let database = rusqlite::Connection::open(
        h.root
            .join(devworks_adapters::storage::sqlite::DATABASE_FILE),
    )
    .unwrap();
    let retarget = |from: &str, to: &str| {
        let changed = database
            .execute(
                "UPDATE graph_edges SET target_node_id=?2 WHERE target_node_id=?1 AND \
                 json_extract(payload_json,'$.targetQualifiedName') IS NOT NULL",
                [from, to],
            )
            .unwrap();
        assert_eq!(changed, 1);
    };
    retarget(target_id.as_str(), "n-stale");
    assert_eq!(inbound(), (target_id.clone(), vec!["caller".to_owned()]));
    assert!(foreign_walk_parity(&store, &repositories) > 0);
    retarget("n-stale", target_id.as_str());
    let callee = src.join("callee");
    std::fs::write(
        callee.join("src/lib.rs"),
        "pub fn target(){}\npub fn target(){}\n",
    )
    .unwrap();
    git(&callee, &["add", "-A"]);
    git(
        &callee,
        &["commit", "-q", "-m", "ambiguous intermediate definitions"],
    );
    let revision = read(&*store, |s| {
        devworks_core::services::indexing::section_config(
            s.indexing(),
            &devworks_core::services::indexing::section_key(None),
        )
    })
    .revision;
    let request = json!({"protocol":"1.0-draft.1","schemaRevision":2,"requestKey":"ambiguous-overlay","command":{"kind":"RefreshOverlay","repositoryId":ids["callee"],"ref":"refs/heads/main","expectedSourceRevision":revision.to_string()}});
    let CommandReply::Recorded { receipt, .. } = app
        .command(
            &ctx,
            "indexing.refresh_overlay",
            request.to_string().as_bytes(),
        )
        .unwrap()
    else {
        panic!("overlay")
    };
    let DomainDecision::Applied {
        result: OperationResult::IndexingRefreshOverlay { value },
    } = receipt.decision
    else {
        panic!("{:?}", receipt.decision)
    };
    let overlay = executor.block_on(within("ambiguous overlay publishes", async {
        loop {
            let state = run_state(&store, value.id.as_str());
            if state.state == RUN_SUCCEEDED {
                break state;
            }
            assert!(!run_terminal(&state.state));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }));
    let caller_view = read(&*store, |s| s.indexing().published(&id(&ids["caller"])))
        .unwrap()
        .view_id;
    let answer = page(
        &app,
        &ctx,
        "code.call_path",
        query,
        Some(json!({"kind":"Exact","viewIds":[caller_view,overlay.output_view_id.unwrap()]})),
        None,
    );
    let GraphResult::CallTrace { value } = answer.result else {
        panic!("ambiguous answer")
    };
    assert!(
        value.entries.0.is_empty(),
        "two exact qualified definitions must remain unresolved: {:?}",
        value
    );
    assert_eq!(value.unmapped_inbound_edges.unwrap().get(), 1);
    executor.block_on(app.shutdown());
    let _ = std::fs::remove_dir_all(src);
}

#[test]
fn native_tied_spans_select_methods_and_complete_overlay_coverage_matches_its_manifests() {
    let _case = native_runtime_case();
    let h = Harness::new();
    let executor = runtime();
    let store = h.open();
    let src = sources();
    let repo = src.join("tied-spans");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join("Program.cs"),
        "class Example { void Target() {} }",
    )
    .unwrap();
    std::fs::write(repo.join("Example.csproj"),"<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>").unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "tied source"]);
    let app = executor
        .block_on(boot(composition(&h, store.clone(), "git")))
        .unwrap();
    let ctx = principal(&*store, "user", PrincipalKind::Human);
    base_directory(&store, &ctx, &src);
    let repository = discovered(&app, &ctx).remove(0);
    let run = index(&app, &ctx, &repository, "tied-baseline");
    executor.block_on(within("tied source baseline", async {
        loop {
            let state = run_state(&store, &run);
            if state.state == RUN_SUCCEEDED {
                break;
            }
            assert!(!run_terminal(&state.state), "{state:?}");
            tokio::task::yield_now().await;
        }
    }));
    let mut failures = Vec::new();
    let nodes = page(
        &app,
        &ctx,
        "code.nodes_by_file",
        json!({"kind":"NodesByFile","selection":{"repositoryId":repository,"path":"Program.cs","line":"1"}}),
        None,
        None,
    );
    let GraphResult::CodeNodes { value: nodes } = nodes.result else {
        panic!("file nodes")
    };
    let selected = nodes
        .nodes
        .0
        .iter()
        .find(|n| Some(&n.node_id) == nodes.selected_node_id.as_ref())
        .unwrap();
    if selected.node_kind.0 != "Method" {
        failures.push(format!("tied span selected {}", selected.node_kind.0));
    }
    std::fs::write(
        repo.join("Program.cs"),
        "class Example { void Target() { return; } }",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "overlay source"]);
    let revision = read(&*store, |s| {
        devworks_core::services::indexing::section_config(
            s.indexing(),
            &devworks_core::services::indexing::section_key(None),
        )
    })
    .revision;
    let request = json!({"protocol":"1.0-draft.1","schemaRevision":2,"requestKey":"tied-overlay","command":{"kind":"RefreshOverlay","repositoryId":repository,"ref":"refs/heads/main","expectedSourceRevision":revision.to_string()}});
    let CommandReply::Recorded { receipt, .. } = app
        .command(
            &ctx,
            "indexing.refresh_overlay",
            request.to_string().as_bytes(),
        )
        .unwrap()
    else {
        panic!("overlay admission")
    };
    let DomainDecision::Applied {
        result: OperationResult::IndexingRefreshOverlay { value },
        ..
    } = receipt.decision
    else {
        panic!("overlay result")
    };
    let overlay = executor.block_on(within("tied overlay publishes", async {
        loop {
            let state = run_state(&store, value.id.as_str());
            if state.state == RUN_SUCCEEDED {
                break state;
            }
            assert!(!run_terminal(&state.state), "{state:?}");
            tokio::task::yield_now().await;
        }
    }));
    let overview = page(
        &app,
        &ctx,
        "code.overview",
        json!({"kind":"Overview"}),
        Some(json!({"kind":"Exact","viewIds":[overlay.output_view_id.unwrap()]})),
        None,
    );
    assert!(matches!(
        overview.scope_coverage.as_ref().unwrap().coverage.state,
        devworks_core::protocol::data::CoverageState::Complete
    ));
    let GraphResult::RepositoryOverview { value } = overview.result else {
        panic!("overview")
    };
    let value = serde_json::to_value(value).unwrap();
    if value["graphCoverage"]["state"] != "Complete" {
        failures.push("overlay overview coverage is partial".into());
    }
    let modules = value["internalModules"].as_array().unwrap();
    assert!(
        !modules.is_empty(),
        "actual captured project supplies a module"
    );
    if modules
        .iter()
        .any(|m| m["observedCoverage"]["state"] != "Complete")
    {
        failures.push("overlay module coverage is partial".into());
    }
    executor.block_on(app.shutdown());
    let _ = std::fs::remove_dir_all(src);
    assert!(failures.is_empty(), "{}", failures.join("; "));
}

/// Indexes one repository, `src/lib.rs` (`target`, its caller and theirs) beside `files` unrelated
/// files of 30 functions that each call `calls` others of their file, and returns the store work
/// of one node detail and of each neighbour walk from `target`, and the edges the index stores.
fn neighbour_work(files: usize, calls: usize) -> (Vec<(&'static str, StoreWork)>, usize) {
    let h = Harness::new();
    let executor = runtime();
    let store = h.open();
    let src = sources();
    let repo = src.join("neighbours");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn target() {}\npub fn caller(){target();}\npub fn outer(){caller();}\n",
    )
    .unwrap();
    for i in 0..files {
        let body: String = (0..30)
            .map(|j| {
                let called: String = (1..=calls)
                    .map(|k| format!("u{i}_{}();", (j + k) % 30))
                    .collect();
                format!("pub fn u{i}_{j}() {{ {called} }}\n")
            })
            .collect();
        std::fs::write(repo.join(format!("src/u{i}.rs")), body).unwrap();
    }
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "neighbours"]);
    let setup = composition(&h, store.clone(), "git");
    let artifact_ports = setup.artifacts.clone();
    let app = executor.block_on(boot(setup)).unwrap();
    let ctx = principal(&*store, "user", PrincipalKind::Human);
    base_directory(&store, &ctx, &src);
    let repositories = discovered(&app, &ctx);
    let run = index(&app, &ctx, &repositories[0], "neighbours-index");
    executor.block_on(within("neighbour index publishes", async {
        loop {
            let state = run_state(&store, &run);
            if state.state == RUN_SUCCEEDED {
                break;
            }
            assert!(!run_terminal(&state.state), "{state:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }));
    let repository = id(&repositories[0]);
    let edges = read(&*store, move |s| {
        let published = s.indexing().published(&repository)?.expect("published");
        let view = s.indexing().view(&published.view_id)?.expect("view");
        let (mut edges, mut after) = (0, None::<String>);
        loop {
            let units = s
                .indexing()
                .units(&view.baseline_id, after.as_deref(), 100)?;
            for unit in &units {
                edges += s.indexing().edges(&view.baseline_id, &unit.unit_key)?.len();
            }
            if units.len() < 100 {
                return Ok(edges);
            }
            after = units.last().map(|u| u.unit_key.clone());
        }
    });
    let found = page(
        &app,
        &ctx,
        "code.search",
        json!({"kind":"Search","selection":{"mode":"NodeList","text":"target","repositoryId":repositories[0]}}),
        None,
        None,
    );
    let GraphResult::CodeSearch { value } = &found.result else {
        panic!("{found:?}")
    };
    let target = value
        .items
        .0
        .iter()
        .find_map(|hit| match hit {
            devworks_core::protocol::records::CodeSearchHit::Node { node }
                if node.name.0 == "target" =>
            {
                Some(node.node_id.clone())
            }
            _ => None,
        })
        .unwrap();
    executor.block_on(app.shutdown());
    drop(app);
    drop(store);
    // The current-thread runtime cannot drive pending tasks while wait_released blocks.
    // Cancel those tasks, then let any running blocking work release the store before reopening.
    executor.shutdown_background();
    h.wait_released();
    let counted = h.open_counted();
    let store = counted.store.clone();
    let cases = devworks_core::services::UseCases::new().with_graph(Arc::new(
        devworks_core::services::graph::GraphService::new(
            store.clone(),
            h.clock(),
            h.ids.clone(),
            h.artifact_service(&store, &artifact_ports),
        ),
    ));
    let gateway = devworks_core::gateway::Gateway {
        authority: &Authority,
        store: &*store,
        ids: &*h.ids,
    };
    let ask = |operation: &str, query: &Value| {
        let frame = json!({"protocol":"1.0-draft.1","schemaRevision":3,"queryId":"neighbours","scope":{"kind":"Workspace"},"query":query,"limits":{"maxResults":100,"maxVisited":100000,"deadlineMs":30000},"current":true});
        match cases
            .query(&gateway, &ctx, operation, frame.to_string().as_bytes())
            .expect("addressable")
        {
            DomainQueryReply::Result { result, .. } => {
                let value = serde_json::to_value(result).unwrap();
                serde_json::from_value::<GraphPage>(value["value"].clone()).unwrap()
            }
            other => panic!("{operation}: {other:?}"),
        }
    };
    let mut work = Vec::new();
    for (operation, query) in [
        ("code.node_detail", json!({"kind":"Node","nodeId":target})),
        (
            "code.traverse",
            json!({"kind":"Traverse","startIds":[target],"direction":"Reverse","edgeKinds":["CALLS"],"maxDepth":3}),
        ),
        (
            "code.call_path",
            json!({"kind":"Path","selection":{"target":{"kind":"Node","nodeId":target},"direction":"Inbound","depth":3}}),
        ),
        (
            "code.data_lineage",
            json!({"kind":"DataLineage","selection":{"kind":"Node","nodeId":target}}),
        ),
        (
            "code.impact",
            json!({"kind":"NodeImpact","selection":{"target":{"kind":"Node","nodeId":target},"depth":3}}),
        ),
        (
            "code.file_impact",
            json!({"kind":"FileImpact","selection":{"repositoryId":repositories[0],"path":"src/lib.rs","depth":3}}),
        ),
        (
            "code.consumers",
            json!({"kind":"Consumers","selection":{"kind":"Node","nodeId":target}}),
        ),
        (
            "code.publishers",
            json!({"kind":"Publishers","selection":{"kind":"Node","nodeId":target}}),
        ),
    ] {
        // The first request prepares the statements; the second is measured.
        let first = ask(operation, &query);
        let (answer, measured) = counted.count(|| ask(operation, &query));
        assert_eq!(
            serde_json::to_value(&answer.result).unwrap(),
            serde_json::to_value(&first.result).unwrap(),
            "{operation}"
        );
        if let GraphResult::NodeDetail { value } = &answer.result {
            let calls = value.incoming.0.iter().filter(|e| e.edge_kind.0 == "CALLS");
            assert_eq!(calls.count(), 1, "{value:?}");
        }
        if let GraphResult::CallTrace { value } = &answer.result {
            assert_eq!(value.entries.0.len(), 2, "{value:?}");
        }
        if let GraphResult::Impact { value } = &answer.result
            && operation == "code.impact"
        {
            // caller and, through it, outer depend on target.
            assert!(value.affected.0.len() >= 2, "{value:?}");
        }
        if let GraphResult::Related { value } = &answer.result
            && operation == "code.consumers"
        {
            assert_eq!(value.nodes.0.len(), 1, "{value:?}");
        }
        work.push((operation, measured));
    }
    let _ = std::fs::remove_dir_all(src);
    (work, edges)
}

/// The store work a request is measured with is its own: a reader on another thread that opened
/// its snapshot before the measurement (as a task the runtime's bounded shutdown abandoned can)
/// adds no snapshot, step or page to it.
#[test]
fn counted_work_excludes_a_background_reader_on_the_same_store() {
    let h = Harness::new();
    let counted = h.open_counted();
    let store = counted.store.clone();
    let stats = |s: &dyn ReadSnapshot| s.diagnostics().diagnostic_stats();
    let (_, alone) = counted.count(|| read(&*store, stats));
    let (opened, opened_rx) = std::sync::mpsc::channel();
    let (start, start_rx) = std::sync::mpsc::channel::<()>();
    let (done, done_rx) = std::sync::mpsc::channel();
    let background = {
        let store = store.clone();
        std::thread::spawn(move || {
            read(&*store, move |s| {
                opened.send(()).unwrap();
                start_rx.recv().unwrap();
                for _ in 0..200 {
                    s.diagnostics().diagnostic_stats()?;
                }
                done.send(()).unwrap();
                Ok(())
            })
        })
    };
    opened_rx.recv().unwrap();
    let (_, shared) = counted.count(|| {
        start.send(()).unwrap();
        done_rx.recv().unwrap();
        read(&*store, stats)
    });
    background.join().unwrap();
    assert_eq!(
        (shared.snapshots, shared.read_steps, shared.read_pages),
        (alone.snapshots, alone.read_steps, alone.read_pages),
        "{alone:?} {shared:?}"
    );
}

#[test]
fn node_detail_and_neighbour_walks_read_only_the_edges_of_the_nodes_they_reach() {
    let _case = native_runtime_case();
    let (small, small_edges) = neighbour_work(10, 1);
    let (large, large_edges) = neighbour_work(10, 29);
    eprintln!("stored edges {small_edges} -> {large_edges}");
    assert!(
        large_edges >= 10 * small_edges,
        "{small_edges} -> {large_edges} stored edges"
    );
    for ((operation, small), (_, large)) in small.iter().zip(&large) {
        assert_no_growth(operation, *small, *large);
    }
}

/// File impact starts at every node its file defines, and the edges at those starts are both its
/// first wave and its direct cross-repository links: it reads them once (DW-585). Reading them a
/// second time doubled the endpoint probes of a large file, which took File impact past the
/// desktop's 10 s deadline on a loaded CI runner.
#[test]
fn file_impact_reads_the_edges_at_its_starts_once() {
    let _case = native_runtime_case();
    use devworks_core::protocol::data::Direction;
    use devworks_core::services::graph::indexed_incident;
    use devworks_core::services::indexing::views;
    let h = Harness::new();
    let executor = runtime();
    let store = h.open();
    let src = sources();
    let repo = src.join("file-impact");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let mut body = String::from("pub fn target() {}\npub fn caller(){target();}\n");
    for i in 0..60 {
        body.push_str(&format!("pub fn item_{i}() {{}}\n"));
    }
    std::fs::write(repo.join("src/lib.rs"), body).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "file impact"]);
    let setup = composition(&h, store.clone(), "git");
    let artifact_ports = setup.artifacts.clone();
    let app = executor.block_on(boot(setup)).unwrap();
    let ctx = principal(&*store, "user", PrincipalKind::Human);
    base_directory(&store, &ctx, &src);
    let repositories = discovered(&app, &ctx);
    let run = index(&app, &ctx, &repositories[0], "file-impact-index");
    executor.block_on(within("file impact index publishes", async {
        loop {
            let state = run_state(&store, &run);
            if state.state == RUN_SUCCEEDED {
                break;
            }
            assert!(!run_terminal(&state.state), "{state:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }));
    executor.block_on(app.shutdown());
    drop(app);
    drop(store);
    executor.shutdown_background();
    h.wait_released();
    let counted = h.open_counted();
    let store = counted.store.clone();
    let cases = devworks_core::services::UseCases::new().with_graph(Arc::new(
        devworks_core::services::graph::GraphService::new(
            store.clone(),
            h.clock(),
            h.ids.clone(),
            h.artifact_service(&store, &artifact_ports),
        ),
    ));
    let gateway = devworks_core::gateway::Gateway {
        authority: &Authority,
        store: &*store,
        ids: &*h.ids,
    };
    let frame = json!({"protocol":"1.0-draft.1","schemaRevision":3,"queryId":"file-impact","scope":{"kind":"Workspace"},"query":{"kind":"FileImpact","selection":{"repositoryId":repositories[0],"path":"src/lib.rs","depth":1}},"limits":{"maxResults":100,"maxVisited":100000,"deadlineMs":30000},"current":true});
    let ask = || match cases
        .query(
            &gateway,
            &ctx,
            "code.file_impact",
            frame.to_string().as_bytes(),
        )
        .expect("addressable")
    {
        DomainQueryReply::Result { result, .. } => {
            let value = serde_json::to_value(result).unwrap();
            serde_json::from_value::<GraphPage>(value["value"].clone()).unwrap()
        }
        other => panic!("{other:?}"),
    };
    // The first request prepares the statements; the second is measured.
    let first = ask();
    let (answer, impact) = counted.count(ask);
    assert_eq!(
        serde_json::to_value(&answer.result).unwrap(),
        serde_json::to_value(&first.result).unwrap()
    );
    let GraphResult::Impact { value } = &answer.result else {
        panic!("{answer:?}")
    };
    // Every function of the file is a start; `caller` depends only on `target`, another start.
    assert_eq!(value.changed.0.len(), 62, "{value:?}");
    assert!(value.affected.0.is_empty(), "{value:?}");
    // The edges at every start, each read once through the endpoint indexes as File impact's
    // first wave reads them, in one snapshot.
    let repository = id(&repositories[0]);
    let read_starts = || {
        read(&*store, |s| {
            let failed = |f| StorageError::InvalidRecord(format!("{f:?}"));
            let published = s.indexing().published(&repository)?.expect("published");
            let layers = vec![views::layers(s.indexing(), &published.view_id).map_err(failed)?];
            let scope = GraphScope {
                views: layers
                    .iter()
                    .map(|v| GraphViewBinding {
                        repository_id: v.view.repository_id.clone(),
                        view_id: v.view.view_id.clone(),
                        view_digest: v.view.view_digest.clone(),
                    })
                    .collect(),
            };
            let mut starts = 0;
            for node in views::unit_nodes(s.indexing(), &layers[0], "src/lib.rs")? {
                if node.kind == "File" {
                    continue;
                }
                let node = GraphNodeIdentity {
                    repository_id: repository.clone(),
                    unit_key: "src/lib.rs".into(),
                    node_id: node.node_id,
                };
                indexed_incident(s, &scope, &layers, &node, &Direction::Both)
                    .map_err(failed)?
                    .expect("indexed edges");
                starts += 1;
            }
            Ok(starts)
        })
    };
    read_starts();
    let (starts, edges) = counted.count(read_starts);
    assert_eq!(starts, 62);
    eprintln!("file impact {impact:?}; one read of the start edges {edges:?}");
    // Everything else File impact reads (the starts, the pin, the page) is small beside the
    // endpoint probes; a second read of the start edges doubles them.
    assert!(
        impact.read_steps < edges.read_steps * 3 / 2,
        "file impact {impact:?} read the start edges more than once ({edges:?} each)"
    );
    let _ = std::fs::remove_dir_all(src);
}

#[test]
fn node_detail_and_neighbour_walks_do_not_grow_with_unrelated_files() {
    let _case = native_runtime_case();
    let (small, small_edges) = neighbour_work(10, 1);
    let (large, large_edges) = neighbour_work(100, 1);
    eprintln!("stored edges {small_edges} -> {large_edges}");
    assert!(
        large_edges >= 9 * small_edges,
        "{small_edges} -> {large_edges} stored edges"
    );
    for ((operation, small), (_, large)) in small.iter().zip(&large) {
        assert_no_growth(operation, *small, *large);
    }
}
