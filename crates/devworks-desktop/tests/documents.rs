//! Drive the native Documents tab over the application's real SQLite and dispatcher.
mod common;

use common::*;
use devworks_core::{
    operations::{
        OperationInput,
        documents::{ImportInput, Input},
    },
    protocol::{
        data::{Citation, DataScope},
        records::DocumentResult,
        results::OperationResult,
    },
};
use devworks_desktop::{
    documents_ops, documents_screen::Change, frame, ops, route::Route, shell::Shell,
};
use eframe::egui::accesskit::Role;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use std::sync::Arc;

fn open_tab(h: &mut Harness<'_, Shell>) {
    h.state_mut().navigate(Route::Knowledge);
    settle(h);
    click(h, Role::Button, "Documents");
    assert!(h.state().knowledge.documents.list.loaded);
}

fn type_search(h: &mut Harness<'_, Shell>, text: &str) {
    h.get_by_role_and_label(Role::TextInput, "Search documents")
        .focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, "Search documents")
        .type_text(text);
    h.step();
    click(h, Role::Button, "Search documents");
}

/// Waits until the selected exact version shows a published index. On failure it names the
/// stage that stalled (DW-566): the runtime's index record and queue delivery for the version,
/// and what the shell last read and still has in flight.
fn wait_for_index(h: &mut Harness<'_, Shell>, root: &Root) {
    let deadline = std::time::Instant::now() + SETTLE_BOUND;
    loop {
        let docs = &h.state().knowledge.documents;
        let activity = docs.detail.as_ref().and_then(|d| d.index_activity.as_ref());
        if activity.is_some_and(|a| a.chunk_count.as_ref().is_some_and(|c| c.get() > 0)) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the exact version has a published index never happened within {SETTLE_BOUND:?}\n\
             shell: detail={} stage={:?} chunks={:?} validating_access={} message={:?} \
             in_flight={:?}\nruntime: {}",
            docs.detail.is_some(),
            activity.map(|a| a.stage.as_str().to_owned()),
            activity.and_then(|a| a.chunk_count.as_ref().map(|c| c.get())),
            docs.validating_access,
            docs.message.as_ref().map(|(_, m)| m),
            h.state().client().map(|c| c
                .activities()
                .into_iter()
                .map(|a| format!("{} ({:?})", a.label, a.elapsed))
                .collect::<Vec<_>>()),
            index_stage(root, docs.selected.as_ref()),
        );
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// The runtime's own record of the version's index and of the queue deliveries that build it.
fn index_stage(
    root: &Root,
    version: Option<&devworks_core::protocol::provider::ArtifactRef>,
) -> String {
    let path = root
        .0
        .join(devworks_adapters::storage::sqlite::DATABASE_FILE);
    let db = match rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) {
        Ok(db) => db,
        Err(e) => return format!("unreadable: {e}"),
    };
    let rows = |sql: &str, params: &[&str]| -> String {
        db.prepare(sql)
            .and_then(|mut q| {
                let names: Vec<String> = q.column_names().map(str::to_owned).collect();
                q.query_map(rusqlite::params_from_iter(params), |row| {
                    Ok((0..names.len())
                        .map(|i| {
                            let v: rusqlite::types::Value = row.get(i)?;
                            Ok(format!("{}={v:?}", names[i]))
                        })
                        .collect::<rusqlite::Result<Vec<_>>>()?
                        .join(" "))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_or_else(|e| format!("query failed: {e}"), |r| r.join("; "))
    };
    let id = version.map_or("", |v| v.version_id.as_str());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    format!(
        "now_ms={now} index=[{}] deliveries=[{}] queue=[{}]",
        rows(
            "SELECT stage, diagnostic, published_revision FROM document_index_versions \
             WHERE version_id=?1",
            &[id]
        ),
        rows(
            "SELECT state, attempt_count, ready_at, lease_until, generation FROM queue_entries \
             WHERE consumer='document_index' AND json_extract(payload_json,'$.source.versionId')=?1",
            &[id]
        ),
        rows(
            "SELECT consumer, state, count(*) AS n FROM queue_entries GROUP BY consumer, state",
            &[]
        ),
    )
}

/// Waits out a background access re-check: while it runs the detail pane's retained content
/// is invisible and its controls are disabled (DW-463).
fn wait_for_access(h: &mut Harness<'_, Shell>) {
    step_until(
        h,
        "the document detail is shown after its access check",
        |shell| {
            let docs = &shell.knowledge.documents;
            !docs.validating_access && docs.detail.is_some()
        },
    );
    h.step();
}

/// What every Documents action changes once it ran: a command's reply, a citation, a
/// selection or an original renews visibility, and a search starts a new generation.
fn generations(shell: &Shell) -> (u64, u64) {
    let docs = &shell.knowledge.documents;
    (docs.visibility_generation, docs.search_generation)
}

/// Clicks a Documents control until its action ran. A background access re-check (a timed
/// or hint-driven refresh) disables the detail controls and hides the results in the frame it
/// starts, and a click handled in that frame does nothing. Under CI load this lost the
/// "Index document" click: no index was ever queued, and `wait_for_index` timed out (DW-566).
fn act(h: &mut Harness<'_, Shell>, role: Role, label: &str) {
    let before = generations(h.state());
    act_until(h, role, label, |shell| generations(shell) != before);
}

/// [`act`] for an action whose effect is `ran`.
fn act_until(h: &mut Harness<'_, Shell>, role: Role, label: &str, ran: impl Fn(&Shell) -> bool) {
    let deadline = std::time::Instant::now() + SETTLE_BOUND;
    loop {
        click(h, role, label);
        if ran(h.state()) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{label} never ran within {SETTLE_BOUND:?}"
        );
    }
}

fn view_original(h: &mut Harness<'_, Shell>, expected: &str) {
    let deadline = std::time::Instant::now() + SETTLE_BOUND;
    loop {
        wait_for_access(h);
        let docs = &h.state().knowledge.documents;
        if !docs.validating_access {
            let generation = docs.visibility_generation;
            h.get_by_role_and_label(Role::Button, "View original text")
                .click_accesskit();
            h.step();
            if h.state().knowledge.documents.visibility_generation != generation {
                break;
            }
        }
        // A refresh can hide the control between observing it and dispatching the action.
        assert!(
            h.state().knowledge.documents.validating_access && std::time::Instant::now() < deadline,
            "the original text control did not admit the native action"
        );
    }
    let deadline = std::time::Instant::now() + SETTLE_BOUND;
    loop {
        let docs = &h.state().knowledge.documents;
        if !docs.validating_access
            && docs
                .original
                .as_deref()
                .is_some_and(|value| value.contains(expected))
            && has_text(h, expected)
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the original text never appeared: {:?}",
            docs.message.as_ref().map(|(_, message)| message)
        );
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

fn resolve(b: &dyn devworks_desktop::backend::Backend, citation: Citation) -> String {
    let request = frame::build(
        b,
        frame::Negotiate::Latest,
        Some(OperationInput::Documents(Input::ResolveCitation(
            devworks_core::operations::documents::ResolveCitationInput { citation },
        ))),
    );
    let (OperationResult::DocumentsResolveCitation { value }, _) =
        ops::query_result(b.query("documents.resolve_citation", &request)).unwrap()
    else {
        panic!("real exact citation result");
    };
    value.text.0
}

#[test]
fn document_dialog_index_search_replace_and_remove_preserve_exact_evidence() {
    let root = Root::new("documents-panel");
    let engine = start(&root);
    let backend = engine.backend();
    let first = root.file(
        "observations.md",
        b"# Greenhouse\n\nThe original botanical register.",
    );
    let updated = root.file("updated.md", b"# Greenhouse\n\nNew inventory observations.");
    let script = Script::default();
    script
        .files
        .lock()
        .unwrap()
        .extend([vec![first], vec![updated]]);
    let mut h = harness(shell(&engine, &root, script), 1440.0, 900.0);
    settle(&mut h);
    open_tab(&mut h);
    assert!(has_text(&h, "No documents in this scope."));
    click(&mut h, Role::Button, "Import document…");
    assert!(has_text(&h, "Document imported."));
    wait_for_text(&mut h, "Original file · observations.md");
    wait_for_text(&mut h, "Vision route · Unavailable");
    let original = h
        .state()
        .knowledge
        .documents
        .selected
        .clone()
        .expect("exact imported version");
    assert_eq!(h.state().knowledge.documents.list.items.len(), 1);
    view_original(&mut h, "The original botanical register.");
    act(&mut h, Role::Button, "Index document");
    wait_for_index(&mut h, &root);
    let activity = h
        .state()
        .knowledge
        .documents
        .detail
        .as_ref()
        .unwrap()
        .index_activity
        .as_ref()
        .unwrap();
    assert!(activity.indexed_at_ms.is_some());
    assert_eq!(activity.chunk_count.as_ref().unwrap().get(), 1);
    assert!(activity.attempts.0.is_empty());

    // The two distributed installers used 10 and 13 for these document shapes.
    // Read the same indexed version through both wire histories.
    for (revision, has_activity) in [(10, false), (25, false), (13, true), (28, true)] {
        let request = frame::fixture::at_revision(
            documents_ops::read(&*backend, original.clone(), None),
            revision,
        );
        let (
            OperationResult::DocumentsRead {
                value: DocumentResult::Current(detail),
            },
            _,
        ) = ops::query_result(backend.query("documents.read", &request)).unwrap()
        else {
            panic!("expected exact document detail at revision {revision}");
        };
        assert_eq!(detail.index_activity.is_some(), has_activity);
        assert_eq!(detail.inspection.is_some(), has_activity);
    }

    type_search(&mut h, "botanical");
    let result = h.state().knowledge.documents.results.as_ref().unwrap();
    assert_eq!(result.passages.len(), 1);
    let passage = result.passages[0].clone();
    let devworks_core::protocol::data::Locator::Text {
        first_line,
        last_line,
    } = &passage.citation.locator
    else {
        panic!("Markdown locator");
    };
    let label = if first_line == last_line {
        format!("Open citation · Line {first_line}")
    } else {
        format!("Open citation · Lines {first_line}–{last_line}")
    };
    act(&mut h, Role::Button, &label);
    wait_for_text(&mut h, "Exact citation");
    assert_eq!(
        h.state()
            .knowledge
            .documents
            .citation
            .as_ref()
            .unwrap()
            .text
            .0,
        passage.text
    );

    act(&mut h, Role::Button, "Replace source…");
    let docs = &h.state().knowledge.documents;
    let replacement = docs.selected.as_ref().unwrap();
    assert_eq!(replacement.artifact_id, original.artifact_id);
    assert_ne!(replacement.version_id, original.version_id);
    let detail = docs.detail.as_ref().unwrap();
    assert_eq!(detail.retained_version_count.get(), 2);
    assert_eq!(resolve(&*backend, passage.citation.clone()), passage.text);

    act(&mut h, Role::Button, "Retry indexing");
    wait_for_index(&mut h, &root);
    act(&mut h, Role::Button, "Disable retrieval");
    assert!(
        !h.state()
            .knowledge
            .documents
            .detail
            .as_ref()
            .unwrap()
            .retrieval_enabled
    );
    act(&mut h, Role::Button, "Remove index");
    assert!(has_text(&h, "Index removed."));
    assert_eq!(resolve(&*backend, passage.citation), passage.text);
    let exact = h.state().knowledge.documents.selected.clone().unwrap();
    assert_eq!(
        ops::read_artifact_bytes(&*backend, &exact).unwrap(),
        b"# Greenhouse\n\nNew inventory observations."
    );
}

#[test]
fn dropped_source_is_shared_and_moved_by_the_real_scope_controls() {
    let root = Root::new("documents-scope");
    let engine = start(&root);
    let backend = engine.backend();
    let project = |name| {
        ops::project_changed(backend.command(
            "projects.create",
            &ops::project_create(&*backend, name, "", &[]),
        ))
        .unwrap()
    };
    let a = project("Archive A");
    let b = project("Archive B");
    let dropped = root.file("audit.txt", b"Retained transfer evidence.");
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    h.state_mut()
        .select_project(Some(a.id.0.as_str().to_owned()));
    open_tab(&mut h);
    h.state_mut().chat.coordinator_open = true;
    h.input_mut().dropped_files.push(Arc::new(Dropped(dropped)));
    settle(&mut h);
    h.state_mut().chat.coordinator_open = false;
    settle(&mut h);
    let exact = h
        .state()
        .knowledge
        .documents
        .selected
        .clone()
        .expect("dropped original");
    act(&mut h, Role::Button, "Index document");
    wait_for_index(&mut h, &root);
    wait_for_access(&mut h);
    assert!(has_text(&h, "Owner · Archive A"));
    wait_for_access(&mut h);
    h.get_by_role_and_label(Role::ComboBox, "Destination project")
        .click();
    h.step();
    h.step();
    h.query_all_by_label("Archive B")
        .find(|n| n.accesskit_node().role() != Role::ComboBox)
        .expect("Archive B in the destination picker")
        .click();
    settle(&mut h);
    act(&mut h, Role::Button, "Share document");
    assert!(has_text(&h, "Document shared."));
    wait_for_text(&mut h, "Shared with Archive B");

    h.state_mut()
        .select_project(Some(b.id.0.as_str().to_owned()));
    settle(&mut h);
    assert_eq!(
        h.state().knowledge.documents.list.items[0].id,
        exact.artifact_id
    );
    assert_eq!(
        h.state().knowledge.documents.list.items[0]
            .current_version
            .as_ref()
            .unwrap()
            .sha256,
        exact.sha256
    );

    h.state_mut()
        .select_project(Some(a.id.0.as_str().to_owned()));
    settle(&mut h);
    h.get_by_label("audit.txt").click();
    settle(&mut h);
    let before_move = h.state().knowledge.documents.detail.clone().unwrap();
    let stale_disable = || {
        documents_ops::change(
            &*backend,
            Change::Disable,
            before_move.clone(),
            exact.clone(),
            None,
        )
    };
    act(&mut h, Role::Button, "Move document");
    assert!(
        ops::command_result(backend.command_in_project(
            &a.id,
            "documents.disable_retrieval",
            &stale_disable(),
        ))
        .is_err()
    );
    assert!(
        ops::command_result(backend.command("documents.disable_retrieval", &stale_disable()))
            .is_err()
    );
    let read = documents_ops::read(&*backend, exact.clone(), None);
    assert!(ops::query_result(backend.query_in_project(&a.id, "documents.read", &read)).is_err());
    assert!(ops::query_result(backend.query_in_project(&b.id, "documents.read", &read)).is_ok());
    assert!(has_text(&h, "Document moved."));
    assert!(h.state().knowledge.documents.list.items.is_empty());
    h.state_mut()
        .select_project(Some(b.id.0.as_str().to_owned()));
    settle(&mut h);
    let moved = &h.state().knowledge.documents.list.items[0];
    assert_eq!(moved.id, exact.artifact_id);
    assert!(
        matches!(&moved.scope, devworks_core::protocol::data::DataScope::Project { project_id } if project_id == &b.id)
    );
    assert_eq!(
        ops::read_artifact_bytes(&*backend, &exact).unwrap(),
        b"Retained transfer evidence."
    );

    let command = documents_ops::read(&*backend, exact, None);
    let (OperationResult::DocumentsRead { value }, _) =
        ops::query_result(backend.query("documents.read", &command)).unwrap()
    else {
        panic!("native document read");
    };
    assert!(
        matches!(value, devworks_core::protocol::records::DocumentResult::Current(value)
        if value.index_activity.as_ref().and_then(|a| a.chunk_count.as_ref()).is_some())
    );
}

/// DW-463: a timed refresh re-checks access to the selected version. The check hides the
/// retained content, but the Destination project picker shows none, so an open picker stays
/// open through the check and still takes a choice.
#[test]
fn a_background_access_check_leaves_the_open_destination_picker_open() {
    let root = Root::new("documents-picker-recheck");
    let engine = start(&root);
    let backend = engine.backend();
    let target = ops::project_changed(backend.command(
        "projects.create",
        &ops::project_create(&*backend, "Picker target", "", &[]),
    ))
    .unwrap();
    let file = root.file("picker.txt", b"Retained picker evidence.");
    let script = Script::default();
    script.files.lock().unwrap().push(vec![file]);
    // Holds the reply of every document read (the detail read and the access check's read)
    // while closed, so frames are drawn with the access check in flight.
    let gate = Gate::holding_replies("documents.read");
    let mut h = harness(
        shell_with(Ok(gate.over(backend.clone())), &root, script, None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    open_tab(&mut h);
    click(&mut h, Role::Button, "Import document…");
    assert!(has_text(&h, "Document imported."));
    wait_for_access(&mut h);
    wait_for_text(&mut h, "Owner · General");
    h.get_by_role_and_label(Role::ComboBox, "Destination project")
        .click();
    h.step();
    h.step();
    let option = |h: &Harness<'_, Shell>| {
        h.query_all_by_label("Picker target")
            .any(|n| n.accesskit_node().role() != Role::ComboBox)
    };
    assert!(option(&h), "the destination picker is open");

    gate.close();
    h.state_mut().refresh_visible();
    assert!(h.state().knowledge.documents.validating_access);
    for _ in 0..3 {
        h.step();
    }
    assert!(h.state().knowledge.documents.validating_access);
    assert!(has_text(&h, "Checking access to retained sources…"));
    assert!(
        !has_text(&h, "Owner · General"),
        "unverified content stays hidden"
    );
    assert!(option(&h), "the access check closed the open picker");
    h.query_all_by_label("Picker target")
        .find(|n| n.accesskit_node().role() != Role::ComboBox)
        .unwrap()
        .click();
    h.step();
    assert_eq!(
        h.state().knowledge.documents.target_project.as_deref(),
        Some(target.id.0.as_str())
    );

    gate.open();
    wait_for_access(&mut h);
    wait_for_text(&mut h, "Owner · General");
    act(&mut h, Role::Button, "Share document");
    assert!(has_text(&h, "Document shared."));
    wait_for_text(&mut h, "Shared with Picker target");
}

#[test]
fn selecting_a_row_during_an_access_check_keeps_cached_results_hidden_until_checked() {
    let root = Root::new("documents-select-recheck");
    let engine = start(&root);
    let backend = engine.backend();
    let script = Script::default();
    let meadow = root.file("meadow.txt", b"Retained meadow evidence.");
    let forest = root.file("forest.txt", b"Retained forest evidence.");
    script.files.lock().unwrap().push(vec![meadow]);
    script.files.lock().unwrap().push(vec![forest]);
    // Holds every document read while closed: the detail read and the access check's read.
    let gate = Gate::holding_replies("documents.read");
    let mut h = harness(
        shell_with(Ok(gate.over(backend.clone())), &root, script, None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    open_tab(&mut h);
    click(&mut h, Role::Button, "Import document…");
    let meadow = h.state().knowledge.documents.selected.clone().unwrap();
    click(&mut h, Role::Button, "Import document…");
    step_until(
        &mut h,
        "the second document is imported and selected",
        |shell| {
            shell
                .knowledge
                .documents
                .selected
                .as_ref()
                .is_some_and(|v| v.artifact_id != meadow.artifact_id)
        },
    );
    wait_for_access(&mut h);
    act(&mut h, Role::Button, "Index document");
    wait_for_index(&mut h, &root);
    // Every document write clears the results, so search after the last one.
    type_search(&mut h, "forest");
    wait_for_access(&mut h);
    wait_for_text(&mut h, "Open citation · Line 1");

    gate.close();
    h.state_mut().refresh_visible();
    for _ in 0..3 {
        h.step();
    }
    assert!(h.state().knowledge.documents.validating_access);
    assert!(!has_text(&h, "Open citation · Line 1"));
    let before = h.state().knowledge.documents.visibility_generation;
    h.get_by_label("meadow.txt").click();
    for _ in 0..3 {
        h.step();
    }
    let docs = &h.state().knowledge.documents;
    assert_eq!(
        docs.selected.as_ref().map(|v| &v.version_id),
        Some(&meadow.version_id),
        "the row click selected the other document"
    );
    assert_ne!(
        docs.visibility_generation, before,
        "the selection voided the check"
    );
    assert!(
        docs.validating_access,
        "the cached results are checked again after the selection voided the check"
    );
    assert!(
        !has_text(&h, "Open citation · Line 1"),
        "cached results stay hidden until a check confirms them"
    );

    gate.open();
    wait_for_access(&mut h);
    wait_for_text(&mut h, "Open citation · Line 1");
    assert_eq!(
        h.state()
            .knowledge
            .documents
            .results
            .as_ref()
            .unwrap()
            .passages
            .len(),
        1
    );
}

/// A stale access-check reply and a search reply applied in one batch: the check that the
/// stale reply starts again must not discard the search results that arrive after it.
#[test]
fn a_search_reply_batched_after_a_stale_access_check_keeps_its_results() {
    let root = Root::new("documents-batched-recheck");
    let engine = start(&root);
    let backend = engine.backend();
    let script = Script::default();
    let meadow = root.file("meadow.txt", b"Retained meadow evidence.");
    let forest = root.file("forest.txt", b"Retained forest evidence.");
    script.files.lock().unwrap().push(vec![meadow]);
    script.files.lock().unwrap().push(vec![forest]);
    let reads = Gate::holding_replies("documents.read");
    let searches = Gate::holding_replies("documents.search");
    let mut h = harness(
        shell_with(
            Ok(searches.over(reads.over(backend.clone()))),
            &root,
            script,
            None,
        ),
        1440.0,
        900.0,
    );
    settle(&mut h);
    open_tab(&mut h);
    click(&mut h, Role::Button, "Import document…");
    let meadow = h.state().knowledge.documents.selected.clone().unwrap();
    click(&mut h, Role::Button, "Import document…");
    step_until(
        &mut h,
        "the second document is imported and selected",
        |shell| {
            shell
                .knowledge
                .documents
                .selected
                .as_ref()
                .is_some_and(|v| v.artifact_id != meadow.artifact_id)
        },
    );
    wait_for_access(&mut h);
    act(&mut h, Role::Button, "Index document");
    wait_for_index(&mut h, &root);
    act_until(&mut h, Role::Button, "meadow.txt", |shell| {
        shell
            .knowledge
            .documents
            .selected
            .as_ref()
            .map(|v| &v.version_id)
            == Some(&meadow.version_id)
    });
    wait_for_access(&mut h);

    // An access check of the selected document is held at the read gate.
    reads.close();
    searches.close();
    h.state_mut().refresh_visible();
    h.step();
    assert!(h.state().knowledge.documents.validating_access);
    // A search voids that check; its reply is held at the search gate.
    h.get_by_role_and_label(Role::TextInput, "Search documents")
        .focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, "Search documents")
        .type_text("forest");
    h.step();
    let search = h.state().knowledge.documents.search_generation;
    h.get_by_role_and_label(Role::Button, "Search documents")
        .click();
    h.step();
    h.step();
    assert_ne!(
        h.state().knowledge.documents.search_generation,
        search,
        "the search was sent"
    );
    // Release the stale check's reply, then the search reply, without drawing a frame, so
    // the next frame applies both in that order.
    let released = |gate: &Gate| {
        assert!(gate.has_waiter(), "the reply is held");
        gate.open();
        let deadline = std::time::Instant::now() + SETTLE_BOUND;
        while gate.has_waiter() {
            assert!(
                std::time::Instant::now() < deadline,
                "the held reply was released"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // The released worker sends its reply right after leaving the gate.
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    released(&reads);
    released(&searches);
    h.step();
    step_until(&mut h, "the search results are checked", |shell| {
        let docs = &shell.knowledge.documents;
        !docs.validating_access && docs.results.is_some()
    });
    let passages = &h
        .state()
        .knowledge
        .documents
        .results
        .as_ref()
        .unwrap()
        .passages;
    assert_eq!(passages.len(), 1, "the checked search result is kept");
    wait_for_text(&mut h, "Open citation · Line 1");
}

#[test]
fn refresh_discards_cached_content_moved_out_of_general() {
    let root = Root::new("documents-cached-scope");
    let engine = start(&root);
    let backend = engine.backend();
    let target = ops::project_changed(backend.command(
        "projects.create",
        &ops::project_create(&*backend, "Project custody", "", &[]),
    ))
    .unwrap();
    let script = Script::default();
    let file = root.file("workspace.txt", b"Workspace-retained forest evidence.");
    script.files.lock().unwrap().push(vec![file]);
    let mut h = harness(shell(&engine, &root, script), 1440.0, 900.0);
    settle(&mut h);
    open_tab(&mut h);
    click(&mut h, Role::Button, "Import document…");
    act(&mut h, Role::Button, "Index document");
    wait_for_index(&mut h, &root);
    let docs = &h.state().knowledge.documents;
    let detail = docs.detail.clone().unwrap();
    let exact = docs.selected.clone().unwrap();
    type_search(&mut h, "forest");
    act(&mut h, Role::Button, "Open citation · Line 1");
    view_original(&mut h, "Workspace-retained forest evidence.");
    assert!(h.state().knowledge.documents.citation.is_some());
    assert!(h.state().knowledge.documents.original.is_some());

    let change = documents_ops::change(&*backend, Change::Move, detail, exact, Some(target.id));
    ops::command_result(backend.command("documents.move", &change)).unwrap();
    h.state_mut().refresh_visible();
    settle(&mut h);
    let docs = &h.state().knowledge.documents;
    assert!(docs.list.items.is_empty());
    assert!(docs.selected.is_none() && docs.citation.is_none() && docs.original.is_none());
    assert!(docs.results.as_ref().unwrap().passages.is_empty());
    assert!(!has_text(&h, "Workspace-retained forest evidence."));
}

#[test]
fn refresh_keeps_retained_versions_loaded_beyond_the_first_page() {
    let root = Root::new("documents-version-pages");
    let engine = start(&root);
    let backend = engine.backend();
    let script = Script::default();
    let file = root.file("versions.txt", b"Exact retained version history.");
    script.files.lock().unwrap().push(vec![file]);
    let mut h = harness(shell(&engine, &root, script), 1440.0, 1550.0);
    settle(&mut h);
    open_tab(&mut h);
    click(&mut h, Role::Button, "Import document…");
    let mut detail = h.state().knowledge.documents.detail.clone().unwrap();
    let source = detail.selected_version.clone().unwrap();
    for _ in 0..20 {
        let frame = frame::build(
            &*backend,
            frame::Negotiate::Latest,
            Some(OperationInput::Documents(Input::Import(ImportInput {
                scope: DataScope::Workspace,
                title: detail.title,
                source: source.clone(),
                replace_document_id: Some(detail.id),
                expected_revision: Some(detail.revision),
            }))),
        );
        let OperationResult::DocumentsImport {
            value: DocumentResult::Current(next),
        } = ops::command_result(backend.command("documents.import", &frame)).unwrap()
        else {
            panic!("replacement must return the retained document");
        };
        detail = next;
    }
    h.state_mut().refresh_visible();
    settle(&mut h);
    let page = |shell: &Shell| {
        let detail = shell.knowledge.documents.detail.as_ref().unwrap();
        (
            detail.retained_versions.0.len(),
            detail.next_version_cursor.is_some(),
        )
    };
    assert_eq!(page(h.state()), (20, true));
    // The read of the next page has run once no further page is offered.
    act_until(&mut h, Role::Button, "More versions", |shell| {
        !page(shell).1
    });
    assert_eq!(page(h.state()), (21, false));
    h.state_mut().refresh_visible();
    settle(&mut h);
    assert_eq!(page(h.state()), (21, false));
}

#[test]
fn a_lost_document_source_acknowledgement_is_confirmed_on_restart() {
    let root = Root::new("documents-source-receipt");
    let engine = start(&root);
    let real = engine.backend();
    let lossy = LoseAcks::over(real.clone(), "artifacts.save", 4);
    let file = root.file("receipt.txt", b"One exact imported copy.");
    let script = Script::default();
    script.files.lock().unwrap().push(vec![file]);
    let mut h = harness(
        shell_with(Ok(lossy.clone()), &root, script, None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    open_tab(&mut h);
    click(&mut h, Role::Button, "Import document…");
    assert!(has_text(
        &h,
        "The source save is not confirmed. Use Confirm outcomes."
    ));
    assert!(h.state().knowledge.documents.list.items.is_empty());
    let original_keys = lossy.request_keys();
    assert_eq!(original_keys.len(), 4);
    h.state_mut().on_exit();
    let pending = std::fs::read(root.memory()).unwrap();
    drop(h);

    let mut h = harness(
        shell_with(Ok(lossy.clone()), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    h.state_mut().navigate(Route::Knowledge);
    settle(&mut h);
    if h.state().route_memory(Route::Knowledge).tab != devworks_desktop::documents_screen::TAB {
        click(&mut h, Role::Button, "Documents");
    }
    assert_eq!(h.state().knowledge.documents.list.items.len(), 1);
    let actual = &h.state().knowledge.documents.list.items[0];
    assert_eq!(actual.retained_version_count.get(), 1);
    let source = actual.current_version.as_ref().unwrap();
    assert_eq!(
        ops::read_artifact_bytes(&*real, source).unwrap(),
        b"One exact imported copy."
    );
    let imported = actual.id.clone();
    h.state_mut().on_exit();
    drop(h);
    // The import committed, but a crash can leave the earlier source-save frame on disk.
    std::fs::write(root.memory(), pending).unwrap();
    let mut h = harness(
        shell_with(Ok(lossy.clone()), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    h.state_mut().navigate(Route::Knowledge);
    settle(&mut h);
    let documents = &h.state().knowledge.documents;
    assert_eq!(documents.list.items.len(), 1);
    assert_eq!(documents.list.items[0].id, imported);
    assert_eq!(documents.list.items[0].retained_version_count.get(), 1);
    let replay = lossy.request_keys();
    assert!(replay.len() > original_keys.len() + 1);
    assert!(replay.iter().all(|key| key == &original_keys[0]));
}
