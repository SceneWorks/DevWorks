//! Scheduled jobs over the real runtime, headless (DW-50): a scheduled inference task is listed on
//! the Scheduled jobs screen with its schedule and state; Run now hands the run to the native
//! scheduled-inference pipeline the desktop installs, and its truthful outcome (no provider route
//! is configured: failed before anything was sent) is shown on Runs; Disable and Enable change it through the same commands an agent submits; Delete asks
//! for confirmation first. The project sidebar on All projects shows the project's job status.
//! The create form refuses incomplete input locally. No inference.
mod common;

use common::*;
use devworks_core::ports::storage::*;
use devworks_core::protocol::records::{ArtifactRecord, JobRecord};
use devworks_core::protocol::{ActorId, Counter, Id};
use devworks_desktop::backend::Backend;
use devworks_desktop::ops;
use devworks_desktop::shell::jobs::{JobForm, form_values, status_line};
use eframe::egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::{Value, json};

fn id(s: &str) -> Id {
    Id::new(s).unwrap()
}

fn seed_prompt(engine: &devworks_desktop::host::Engine) {
    run_write(
        &**engine.host().runtime().store(),
        WriteOptions::fixture(),
        |tx| {
            let digest = "a".repeat(64);
            tx.artifacts()
                .put_blob(&digest, 12, "gen-1", "blobs/aa/prompt")?;
            tx.artifacts().insert_artifact(&StoredArtifact {
                id: id("prompt-1"),
                origin_project_id: None,
                origin_work_id: None,
                title: "Triage new issues".into(),
                revision: 1,
                scope: ArtifactScope::Workspace,
                owner: Some(ActorId(id(devworks_desktop::host::USER_ACTOR))),
                retention: ArtifactRetention::Explicit,
                scope_revision: 1,
                reference_revision: 1,
                current_version_id: None,
                state: ArtifactState::Live,
                created_at_ms: 1,
                provenance: json!({}),
            })?;
            tx.artifacts().insert_version(&StoredVersion {
                id: id("prompt-v1"),
                artifact_id: id("prompt-1"),
                version_no: 1,
                blob_digest: digest,
                byte_count: 12,
                blob_generation: "gen-1".into(),
                media_type: "text/markdown".into(),
                created_at_ms: 1,
                deleted_at_ms: None,
                source: json!({}),
            })
        },
    )
    .unwrap();
}

fn inference() -> Value {
    json!({"kind": "Inference", "prompt": {"artifactId": "prompt-1", "versionId": "prompt-v1",
        "sha256": "a".repeat(64), "byteLength": "12", "mediaType": "text/markdown"},
        "route": {"kind": "Tier", "tier": "High"}, "effort": "Default"})
}

/// A typed value from its JSON form.
fn typed<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}
/// What a form built, in its JSON form.
fn wire(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

fn jobs(backend: &dyn Backend) -> Vec<JobRecord> {
    ops::jobs(backend.query("jobs.list", &ops::jobs_list(backend, None)))
        .unwrap()
        .0
}

/// The nightly Dreaming job every new store installs. It sorts after the `Job NNNN` titles.
const NIGHTLY: &str = "Nightly Dreaming";

/// The listed job titled `title`.
fn listed(backend: &dyn Backend, title: &str) -> JobRecord {
    jobs(backend)
        .into_iter()
        .find(|job| job.title.0 == title)
        .unwrap_or_else(|| panic!("{title} is listed"))
}

#[test]
fn a_job_is_run_disabled_enabled_and_deleted_from_the_schedules_screen() {
    let root = Root::new("jobs-screen");
    let engine = start(&root);
    seed_prompt(&engine);
    let backend = engine.backend();
    let created = ops::job_changed(backend.command(
        "jobs.create",
        &ops::job_create(
            &*backend,
            None,
            "Issue triage",
            &typed(json!({"kind": "Calendar", "expression": "0 3 * * *", "timezone": "UTC"})),
            &typed(inference()),
            true,
        ),
    ));
    assert!(matches!(created, Ok(ops::JobChange::Job(_))));
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    click_nav(&mut h, "Scheduled jobs");
    assert!(has_text(&h, "Issue triage"));
    assert!(has_text(&h, "0 3 * * * (UTC)"));
    h.query_all_by_label_contains("Issue triage")
        .next()
        .expect("the job row")
        .click();
    settle(&mut h);
    assert!(has_text(&h, "Next run:"));
    assert!(has_text(&h, "Enabled"));
    // Run now: the desktop's native pipeline takes the run; with no provider route configured it
    // fails before anything is sent and says so.
    click(&mut h, Role::Button, "Run now");
    let job = listed(&*backend, "Issue triage");
    assert!(
        job.last_run_id.is_some(),
        "Run now recorded a run through jobs.run_now"
    );
    let deadline = std::time::Instant::now() + SETTLE_BOUND;
    loop {
        let job = listed(&*backend, "Issue triage");
        if job.active_run_id.is_none() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the run settles");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // The screen shows the settled run once it reloads (as its periodic refresh does).
    click(&mut h, Role::Button, "Refresh");
    click(&mut h, Role::Button, "Runs");
    settle(&mut h);
    assert!(has_text(&h, "Failed"));
    assert!(has_text(&h, "Nothing was sent to a model"));
    // The real pipeline ran it: not the reason of a composition without one.
    assert!(!has_text(&h, "not available in this composition"));
    let run_id = listed(&*backend, "Issue triage").last_run_id.unwrap();
    let run = read_snapshot(
        &**engine.host().runtime().store(),
        &ReadOptions::default(),
        |r| r.jobs().job_run(&run_id),
    )
    .unwrap()
    .unwrap();
    assert_eq!(run.status, "Failed");
    assert!(
        run.agent_actor.is_some(),
        "the pipeline bound the job's agent: {run:?}"
    );
    assert!(
        !run.reason
            .as_deref()
            .unwrap_or_default()
            .contains(devworks_core::services::jobs::runner::NO_PIPELINE),
        "{run:?}"
    );
    click(&mut h, Role::Button, "Schedules");
    click(&mut h, Role::Button, "Disable");
    assert!(!listed(&*backend, "Issue triage").enabled);
    click(&mut h, Role::Button, "Enable");
    assert!(listed(&*backend, "Issue triage").enabled);
    // Delete asks first; Keep leaves it.
    click(&mut h, Role::Button, "Delete…");
    assert!(has_text(&h, "its run history is kept"));
    let titles = |backend: &dyn Backend| -> Vec<String> {
        jobs(backend).into_iter().map(|job| job.title.0).collect()
    };
    click(&mut h, Role::Button, "Keep");
    assert_eq!(titles(&*backend), ["Issue triage", NIGHTLY]);
    click(&mut h, Role::Button, "Delete…");
    click(&mut h, Role::Button, "Delete");
    assert_eq!(titles(&*backend), [NIGHTLY]);
}

#[test]
fn the_form_refuses_incomplete_jobs_locally_and_builds_the_shared_input() {
    let mut form = JobForm::default();
    assert!(form_values(&form, &[], &[]).is_err(), "a title is required");
    form.title = "Scan".into();
    assert!(
        form_values(&form, &[], &[])
            .unwrap_err()
            .contains("saved prompt"),
        "an inference task needs its prompt"
    );
    form.definition_kind = 0;
    assert!(
        form_values(&form, &[], &[])
            .unwrap_err()
            .contains("No maintenance capability"),
        "nothing unqualified is offered"
    );
    form.definition_kind = 1;
    form.schedule_kind = 1;
    form.seconds = "abc".into();
    assert!(form_values(&form, &[], &[]).is_err());
    assert_eq!(status_line(&[], false), "No scheduled jobs.");
}

#[test]
fn the_project_sidebar_shows_its_scheduled_jobs() {
    let root = Root::new("jobs-project");
    let engine = start(&root);
    seed_prompt(&engine);
    let backend = engine.backend();
    let created = ops::project_changed(backend.command(
        "projects.create",
        &ops::project_create(&*backend, "Engine work", "", &[]),
    ))
    .unwrap();
    let p = created.id.0.as_str().to_owned();
    let job = ops::job_changed(backend.command(
        "jobs.create",
        &ops::job_create(
            &*backend,
            Some(&p),
            "Nightly docs",
            &typed(json!({"kind": "Interval", "seconds": "3600"})),
            &typed(inference()),
            false,
        ),
    ));
    // The prompt is a workspace artifact of the user, visible to a project job.
    assert!(
        matches!(job, Ok(ops::JobChange::Job(_))),
        "{:?}",
        job.err().map(|e| e.describe())
    );
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    click_nav(&mut h, "All projects");
    h.query_all_by_label_contains("Engine work")
        .find(|n| {
            n.accesskit_node()
                .label()
                .is_some_and(|l| l.starts_with("Engine work"))
        })
        .expect("the project row")
        .click();
    settle(&mut h);
    click(&mut h, Role::Button, "Refresh");
    assert!(
        has_text(&h, "1 jobs · 0 enabled"),
        "the project's job status"
    );
    click(&mut h, Role::Button, "Open scheduled jobs");
    assert!(has_text(&h, "Nightly docs"));
}

fn record(definition: Value) -> JobRecord {
    serde_json::from_value(
        json!({"id": "job-1", "revision": "3", "title": "Nightly triage",
        "schedule": {"kind": "Calendar", "expression": "0 3 * * *", "timezone": "Europe/Paris"},
        "definition": definition, "enabled": true}),
    )
    .unwrap()
}

/// The prompt as the artifact list now shows it: a newer version than the job pinned.
fn newer_prompt() -> ArtifactRecord {
    serde_json::from_value(
        json!({"artifact": {"artifactId": "prompt-1", "versionId": "prompt-v2",
        "sha256": "b".repeat(64), "byteLength": "20", "mediaType": "text/markdown"},
        "name": "Triage new issues", "createdAtMs": "2", "scope": {"kind": "Workspace"},
        "referenceCount": "1"}),
    )
    .unwrap()
}

#[test]
fn editing_an_inference_job_keeps_every_member_the_user_did_not_change() {
    let mut original = inference();
    original["route"] = json!({"kind": "Model", "modelId": "anthropic-claude-opus"});
    original["effort"] = json!("XHigh");
    original["projectId"] = json!("project-1");
    original["featureId"] = json!("feature-1");
    let job = record(original.clone());
    let artifacts = [newer_prompt()];
    let form = JobForm::edit(&job);
    let (schedule, definition) = form_values(&form, &[], &artifacts).unwrap();
    assert_eq!(
        wire(&definition),
        original,
        "an untouched edit submits the definition unchanged"
    );
    assert_eq!(
        wire(&schedule),
        json!({"kind": "Calendar", "expression": "0 3 * * *", "timezone": "Europe/Paris"})
    );

    for route in [
        json!({"kind": "OpenRouterAuto"}),
        json!({"kind": "Tier", "tier": "Low"}),
    ] {
        let mut o = original.clone();
        o["route"] = route;
        o["effort"] = json!("Minimal");
        let (_, d) = form_values(&JobForm::edit(&record(o.clone())), &[], &artifacts).unwrap();
        assert_eq!(wire(&d), o, "every route and effort round-trips");
    }

    // Changing one member changes only that member.
    let mut changed = JobForm::edit(&job);
    changed.effort = 0;
    let (_, d) = form_values(&changed, &[], &artifacts).unwrap();
    let mut expected = original.clone();
    expected["effort"] = json!("Default");
    assert_eq!(wire(&d), expected);

    // Clearing the target removes it; another prompt is taken at its current version.
    let mut cleared = JobForm::edit(&job);
    cleared.target_project.clear();
    cleared.feature.clear();
    cleared.prompt = Some("prompt-1".into());
    let (_, d) = form_values(&cleared, &[], &artifacts).unwrap();
    let d = wire(&d);
    assert!(d.get("projectId").is_none() && d.get("featureId").is_none());
    assert_eq!(
        d["prompt"]["versionId"], "prompt-v1",
        "the pinned version is kept"
    );
    let mut fresh = JobForm {
        title: "New".into(),
        prompt: Some("prompt-1".into()),
        ..JobForm::default()
    };
    let (_, d) = form_values(&fresh, &[], &artifacts).unwrap();
    let d = wire(&d);
    assert_eq!(
        d["prompt"]["versionId"], "prompt-v2",
        "a new job takes the current version"
    );
    assert_eq!(d["route"], json!({"kind": "Tier", "tier": "High"}));
    fresh.route_kind = 1;
    assert!(
        form_values(&fresh, &[], &artifacts)
            .unwrap_err()
            .contains("model")
    );
}

#[test]
fn editing_a_native_job_keeps_its_capability_when_the_build_no_longer_offers_it() {
    let original = json!({"kind": "Native", "capabilityId": "retired-capability",
        "arguments": {"schema": {"schemaId": "devworks.retired/args", "revision": "2",
            "sha256": "c".repeat(64)}, "value": {"days": 7}}});
    let form = JobForm::edit(&record(original.clone()));
    let (_, d) = form_values(&form, &[], &[]).unwrap();
    assert_eq!(
        wire(&d),
        original,
        "never replaced by another (or the first) capability"
    );
}

/// The Active run section follows the job's `activeRunId`, not its latest occurrence: while an
/// occurrence skipped for the active run is the newest record, the active run and its Cancel stay
/// shown, and Cancel reaches that run.
#[test]
fn the_active_run_stays_shown_when_a_skipped_occurrence_is_the_latest_run() {
    let root = Root::new("jobs-active-run");
    let engine = start(&root);
    seed_prompt(&engine);
    let backend = engine.backend();
    let Ok(ops::JobChange::Job(job)) = ops::job_changed(backend.command(
        "jobs.create",
        &ops::job_create(
            &*backend,
            None,
            "Issue triage",
            &typed(json!({"kind": "Manual"})),
            &typed(inference()),
            true,
        ),
    )) else {
        panic!("created")
    };
    // An active run waiting on an approval, then an occurrence skipped for it (the newest run).
    let jid = job.id.clone();
    let (active, skipped) = run_write(
        &**engine.host().runtime().store(),
        WriteOptions::fixture(),
        move |tx| {
            use devworks_core::services::jobs::runner::{Occurrence, queue_run};
            let stored = tx.jobs().job(&jid)?.expect("job");
            let host = tx.store().host_actor.clone();
            let queued = queue_run(tx, &host, &stored, Occurrence::Manual { at_ms: 1 }, true)?;
            let waiting = tx.jobs().update_run(
                &StoredJobRun {
                    hold: Some("ApprovalWait".into()),
                    ..queued.clone()
                },
                queued.revision,
            )?;
            let skipped = queue_run(tx, &host, &stored, Occurrence::Manual { at_ms: 2 }, true)?;
            Ok((waiting, skipped))
        },
    )
    .unwrap();
    assert_eq!(skipped.status, "Skipped");
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    click_nav(&mut h, "Scheduled jobs");
    h.query_all_by_label_contains("Issue triage")
        .next()
        .expect("the job row")
        .click();
    settle(&mut h);
    assert!(has_text(&h, "Active run"));
    assert!(has_text(&h, "waiting: ApprovalWait"));
    click(&mut h, Role::Button, "Cancel");
    settle(&mut h);
    let id = active.id.clone();
    let after = read_snapshot(
        &**engine.host().runtime().store(),
        &ReadOptions::default(),
        move |s| s.jobs().job_run(&id),
    )
    .unwrap()
    .unwrap();
    assert_eq!(after.status, "Cancelled", "Cancel reached the active run");
}

/// Seeds runs of `job` occurring at `at` (the first held active, every later one skipped for it).
fn seed_runs(engine: &devworks_desktop::host::Engine, job: &Id, at: Vec<i64>) {
    let job = job.clone();
    run_write(
        &**engine.host().runtime().store(),
        WriteOptions::fixture(),
        move |tx| {
            use devworks_core::services::jobs::runner::{Occurrence, queue_run};
            let stored = tx.jobs().job(&job)?.expect("job");
            let host = tx.store().host_actor.clone();
            for at_ms in at {
                let run = queue_run(tx, &host, &stored, Occurrence::Manual { at_ms }, true)?;
                if run.status == "Queued" {
                    tx.jobs().update_run(
                        &StoredJobRun {
                            hold: Some("ApprovalWait".into()),
                            ..run.clone()
                        },
                        run.revision,
                    )?;
                }
            }
            Ok(())
        },
    )
    .unwrap();
}

/// Refreshing the first history page after older pages were loaded leaves no gap: the run that
/// moved past the refreshed first page is still listed, before the older ones.
#[test]
fn a_refreshed_first_history_page_keeps_the_run_at_its_boundary() {
    let root = Root::new("jobs-history-boundary");
    let engine = start(&root);
    seed_prompt(&engine);
    let backend = engine.backend();
    let Ok(ops::JobChange::Job(job)) = ops::job_changed(backend.command(
        "jobs.create",
        &ops::job_create(
            &*backend,
            None,
            "Issue triage",
            &typed(json!({"kind": "Manual"})),
            &typed(inference()),
            true,
        ),
    )) else {
        panic!("created")
    };
    let minute = |n: i64| 1_800_000_000_000 + n * 3_600_000;
    let page = i64::from(ops::RUN_HISTORY_PAGE);
    // One more run than a page: the oldest is on the older page.
    seed_runs(&engine, &job.id, (1..=page + 1).map(minute).collect());
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 6000.0);
    settle(&mut h);
    click_nav(&mut h, "Scheduled jobs");
    h.query_all_by_label_contains("Issue triage")
        .next()
        .expect("the job row")
        .click();
    settle(&mut h);
    click(&mut h, Role::Button, "Runs");
    settle(&mut h);
    let shown = |h: &egui_kittest::Harness<'_, devworks_desktop::shell::Shell>, n: i64| {
        has_text(
            h,
            &devworks_desktop::shell::jobs::local_time(Some(&Counter::new(minute(n)).unwrap())),
        )
    };
    assert!(shown(&h, 2), "the first page ends at run 2");
    click(&mut h, Role::Button, "Older runs");
    settle(&mut h);
    assert!(shown(&h, 1) && shown(&h, 2));
    // A new run moves run 2 off the first page; the refreshed page must not drop it.
    seed_runs(&engine, &job.id, vec![minute(page + 2)]);
    click(&mut h, Role::Button, "Refresh");
    settle(&mut h);
    assert!(shown(&h, page + 2), "the refreshed first page");
    assert!(shown(&h, 2), "the run at the page boundary is still listed");
    assert!(shown(&h, 1));
}

/// A project job's prompt picker offers the project's own prompts besides the workspace's.
#[test]
fn a_project_jobs_prompt_picker_offers_the_projects_prompts() {
    let root = Root::new("jobs-project-prompts");
    let engine = start(&root);
    seed_prompt(&engine);
    let backend = engine.backend();
    let project = ops::project_changed(backend.command(
        "projects.create",
        &ops::project_create(&*backend, "Payments", "work", &[]),
    ))
    .expect("project");
    let pid = project.id.clone();
    run_write(
        &**engine.host().runtime().store(),
        WriteOptions::fixture(),
        move |tx| {
            let digest = "b".repeat(64);
            tx.artifacts()
                .put_blob(&digest, 12, "gen-2", "blobs/bb/prompt")?;
            tx.artifacts().insert_artifact(&StoredArtifact {
                id: id("prompt-p"),
                origin_project_id: Some(pid.clone()),
                origin_work_id: None,
                title: "Payments triage".into(),
                revision: 1,
                scope: ArtifactScope::Project(pid.clone()),
                owner: None,
                retention: ArtifactRetention::Explicit,
                scope_revision: 1,
                reference_revision: 1,
                current_version_id: None,
                state: ArtifactState::Live,
                created_at_ms: 1,
                provenance: json!({}),
            })?;
            tx.artifacts().insert_version(&StoredVersion {
                id: id("prompt-p-v1"),
                artifact_id: id("prompt-p"),
                version_no: 1,
                blob_digest: digest,
                byte_count: 12,
                blob_generation: "gen-2".into(),
                media_type: "text/markdown".into(),
                created_at_ms: 1,
                deleted_at_ms: None,
                source: json!({}),
            })?;
            // Listed once it has a current version.
            let mut a = tx.artifacts().artifact(&id("prompt-p"))?.expect("artifact");
            a.current_version_id = Some(id("prompt-p-v1"));
            tx.artifacts().update_artifact(&a)
        },
    )
    .unwrap();
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    click_nav(&mut h, "Scheduled jobs");
    choose(&mut h, "Scope", "Payments");
    click(&mut h, Role::Button, "New job");
    settle(&mut h);
    h.get_by_role_and_label(Role::ComboBox, "Saved prompt")
        .click();
    h.step();
    h.step();
    assert!(has_text(&h, "Payments triage"), "the project's prompt");
}

/// Opens the selector `combo` and picks `option`.
fn choose(
    h: &mut egui_kittest::Harness<'_, devworks_desktop::shell::Shell>,
    combo: &str,
    option: &str,
) {
    h.get_by_role_and_label(Role::ComboBox, combo).click();
    h.step();
    h.step();
    h.query_all_by_label(option)
        .find(|n| n.accesskit_node().role() != Role::ComboBox)
        .unwrap_or_else(|| panic!("option {option} in {combo}"))
        .click_accesskit();
    settle(h);
}

/// Creating a job selects it with none of the previously selected job's history: older pages
/// loaded for job A (and their cursor) never show, or page, as the new job B's runs.
#[test]
fn creating_a_job_selects_it_without_the_previous_jobs_history() {
    let root = Root::new("jobs-create-resets-history");
    let engine = start(&root);
    seed_prompt(&engine);
    // Listed (so the form offers it) once it has a current version.
    run_write(
        &**engine.host().runtime().store(),
        WriteOptions::fixture(),
        |tx| {
            let mut a = tx.artifacts().artifact(&id("prompt-1"))?.expect("artifact");
            a.current_version_id = Some(id("prompt-v1"));
            tx.artifacts().update_artifact(&a)
        },
    )
    .unwrap();
    let backend = engine.backend();
    let Ok(ops::JobChange::Job(job)) = ops::job_changed(backend.command(
        "jobs.create",
        &ops::job_create(
            &*backend,
            None,
            "Issue triage",
            &typed(json!({"kind": "Manual"})),
            &typed(inference()),
            true,
        ),
    )) else {
        panic!("created")
    };
    let minute = |n: i64| 1_800_000_000_000 + n * 3_600_000;
    let page = i64::from(ops::RUN_HISTORY_PAGE);
    seed_runs(&engine, &job.id, (1..=page + 1).map(minute).collect());
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 6000.0);
    settle(&mut h);
    click_nav(&mut h, "Scheduled jobs");
    h.query_all_by_label_contains("Issue triage")
        .next()
        .expect("the job row")
        .click();
    settle(&mut h);
    click(&mut h, Role::Button, "Runs");
    settle(&mut h);
    click(&mut h, Role::Button, "Older runs");
    settle(&mut h);
    let shown = |h: &egui_kittest::Harness<'_, devworks_desktop::shell::Shell>, n: i64| {
        has_text(
            h,
            &devworks_desktop::shell::jobs::local_time(Some(&Counter::new(minute(n)).unwrap())),
        )
    };
    assert!(shown(&h, 1), "job A's older page is loaded");
    assert!(!h.state().jobs.older.items.is_empty());
    // Create job B from the form: it becomes the selection.
    click(&mut h, Role::Button, "New job");
    settle(&mut h);
    {
        let form = h.state_mut().jobs.form.as_mut().expect("the form");
        form.title = "Release notes".into();
        form.schedule_kind = 0;
        form.prompt = Some("prompt-1".into());
    }
    click(&mut h, Role::Button, "Save");
    settle(&mut h);
    let b = jobs(&*backend)
        .into_iter()
        .find(|j| j.title.0 == "Release notes")
        .unwrap_or_else(|| panic!("job B: {:?}", h.state().jobs.form_error));
    let state = &h.state().jobs;
    assert_eq!(state.selected.as_deref(), Some(b.id.as_str()));
    assert!(state.older.items.is_empty(), "no run of A in B's history");
    assert!(!state.older.more(), "no cursor of A's history");
    assert_eq!(
        state.inspection.as_ref().map(|i| i.job.id.as_str()),
        Some(b.id.as_str())
    );
    click(&mut h, Role::Button, "Runs");
    settle(&mut h);
    for n in 1..=page + 1 {
        assert!(!shown(&h, n), "run {n} of A is not listed as B's");
    }
}

/// Every selection change (Select, a created or deleted job, a scope change, opening a
/// project's jobs) goes through one reset: a different job never keeps the previous one's
/// paging or error, and reselecting the same job keeps its loaded pages.
#[test]
fn a_selection_change_drops_the_previous_jobs_paging() {
    use devworks_desktop::shell::jobs::JobsUi;
    let mut list = devworks_desktop::paged::Paged::default();
    let fetch = list.reload();
    list.apply(
        fetch.generation,
        Ok(devworks_desktop::paged::Page::new(
            Vec::new(),
            Some("list".into()),
        )),
    );
    let older_with = |cursor: &str| {
        let mut older = devworks_desktop::paged::Paged::default();
        let fetch = older.reload();
        older.apply(
            fetch.generation,
            Ok(devworks_desktop::paged::Page::new(
                Vec::new(),
                Some(cursor.into()),
            )),
        );
        older
    };
    let mut jobs = JobsUi {
        selected: Some("a".into()),
        older: older_with("cursor-of-a"),
        inspection_error: Some("a failed".into()),
        list,
        ..JobsUi::default()
    };
    jobs.select(Some("a".into()));
    assert!(
        jobs.older.more(),
        "reselecting the same job keeps its pages"
    );
    jobs.select(Some("b".into()));
    assert_eq!(jobs.selected.as_deref(), Some("b"));
    assert!(!jobs.older.more() && jobs.inspection_error.is_none());
    jobs.older = older_with("cursor-of-b");
    jobs.set_scope(Some("project".into()));
    assert!(jobs.selected.is_none() && !jobs.older.more());
    assert!(!jobs.list.more() && !jobs.list.loaded);
}

/// Creates a disabled manual job titled `title` through `jobs.create`.
fn create_job(backend: &dyn Backend, title: &str) {
    let created = ops::job_changed(backend.command(
        "jobs.create",
        &ops::job_create(
            backend,
            None,
            title,
            &typed(json!({"kind": "Manual"})),
            &typed(inference()),
            false,
        ),
    ));
    assert!(matches!(created, Ok(ops::JobChange::Job(_))), "{title}");
}

/// An automatic refresh (a runtime change hint) of a list expanded with More jobs re-reads every
/// shown page: the list keeps its later pages, the job pushed off the first page by a new one
/// stays listed, and nothing collapses to the first page.
#[test]
fn an_automatic_refresh_keeps_the_expanded_jobs_list() {
    let root = Root::new("jobs-list-refresh-pages");
    let engine = start(&root);
    seed_prompt(&engine);
    let backend = engine.backend();
    let page = usize::from(ops::PAGE_LIMIT);
    let title = |n: usize| format!("Job {n:04}");
    for n in 1..=page + 5 {
        create_job(&*backend, &title(n));
    }
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 9000.0);
    settle(&mut h);
    click_nav(&mut h, "Scheduled jobs");
    settle(&mut h);
    assert_eq!(h.state().jobs.list.items.len(), page);
    click(&mut h, Role::Button, "Load more");
    settle(&mut h);
    assert_eq!(h.state().jobs.list.items.len(), page + 6);
    // A job created elsewhere sorts first: its change hint refreshes the screen.
    create_job(&*backend, &title(0));
    step_until(&mut h, "the hint-driven refresh", |s| {
        s.jobs.list.items.iter().any(|j| j.title.0 == title(0))
    });
    settle(&mut h);
    let titles: Vec<String> = h
        .state()
        .jobs
        .list
        .items
        .iter()
        .map(|j| j.title.0.clone())
        .collect();
    let expected: Vec<String> = (0..=page + 5).map(title).chain([NIGHTLY.into()]).collect();
    assert_eq!(titles, expected);
    assert!(!h.state().jobs.list.more() && h.state().jobs.list.pages() == 2);
    assert!(
        has_text(&h, &title(page)),
        "the boundary job is still shown"
    );
    assert!(
        has_text(&h, &title(page + 5)),
        "the later page is still shown"
    );
}

#[test]
fn a_refresh_while_more_jobs_is_pending_keeps_the_requested_page() {
    let root = Root::new("jobs-more-during-refresh");
    let engine = start(&root);
    seed_prompt(&engine);
    let backend = engine.backend();
    let page = usize::from(ops::PAGE_LIMIT);
    let title = |n: usize| format!("Job {n:04}");
    for n in 1..=page + 5 {
        create_job(&*backend, &title(n));
    }
    let gate = Gate::new("jobs.list")
        .with_frame_field("/body/page/cursor")
        .missing_hints();
    let mut h = harness(
        shell_with(Ok(gate.over(backend)), &root, Script::default(), None),
        1440.0,
        9000.0,
    );
    struct Release(Gate);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.open();
        }
    }
    let _release = Release(gate.clone());
    settle(&mut h);
    click_nav(&mut h, "Scheduled jobs");
    assert_eq!(h.state().jobs.list.items.len(), page);
    let generation = h.state().jobs.list.generation();
    gate.close();
    h.get_by_role_and_label(Role::Button, "Load more").click();
    step_until(&mut h, "the pending More jobs request", |s| {
        s.client().is_some_and(|c| {
            c.activities()
                .iter()
                .any(|a| a.label == "Loading more jobs")
        })
    });
    // Refresh's first page wins the race; later pages stay held until it is applied.
    h.state_mut().load_jobs();
    // The first page was applied once the refresh asked for its second.
    step_until(&mut h, "the refreshed first page", |s| {
        s.jobs.list.generation() >= generation + 2
    });
    gate.open();
    settle(&mut h);
    assert_eq!(h.state().jobs.list.items.len(), page + 6);
    let titles: Vec<String> = h
        .state()
        .jobs
        .list
        .items
        .iter()
        .map(|j| j.title.0.clone())
        .collect();
    let expected: Vec<String> = (1..=page + 5).map(title).chain([NIGHTLY.into()]).collect();
    assert_eq!(titles, expected);
    assert_eq!(h.state().jobs.list.pages(), 2);
    assert!(!h.state().jobs.list.more() && !h.state().jobs.list.loading());
}

#[test]
fn scheduled_route_editor_offers_all_latest_aliases_and_keeps_saved_legacy_input() {
    let root = Root::new("jobs-latest-selector");
    let engine = start(&root);
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 1600.0);
    settle(&mut h);
    click_nav(&mut h, "Scheduled jobs");
    click(&mut h, Role::Button, "New job");
    choose(&mut h, "Routing", "Named model");
    h.get_by_role_and_label(Role::ComboBox, "Model")
        .click_accesskit();
    h.step();
    h.step();
    for (_, label) in devworks_desktop::routing::LATEST_FAMILIES {
        assert!(
            h.query_all_by_label(label).next().is_some(),
            "{label} offered in job form: {:?}",
            labels(&h, Role::Button)
        );
    }
    h.key_press(eframe::egui::Key::Escape);
    settle(&mut h);
    choose(&mut h, "Model", "Sonnet Latest");
    assert_eq!(h.state().jobs.form.as_ref().unwrap().model, "sonnet-latest");
    let form = h.state_mut().jobs.form.as_mut().unwrap();
    form.model = "saved-legacy-version".into();
    form.effort = 4;
    settle(&mut h);
    assert_eq!(
        h.state().jobs.form.as_ref().unwrap().model,
        "saved-legacy-version"
    );
    assert_eq!(h.state().jobs.form.as_ref().unwrap().effort, 4);
    assert!(has_text(&h, "The saved effort is retained"));
}

#[test]
fn prompt_picker_loads_and_selects_beyond_the_first_page_in_each_scope() {
    for project_scope in [false, true] {
        let root = Root::new(if project_scope {
            "jobs-project-prompt-pages"
        } else {
            "jobs-workspace-prompt-pages"
        });
        let engine = start(&root);
        let backend = engine.backend();
        let project = if project_scope {
            Some(
                ops::project_changed(backend.command(
                    "projects.create",
                    &ops::project_create(&*backend, "Paged prompts", "", &[]),
                ))
                .unwrap()
                .id,
            )
        } else {
            None
        };
        let scope = project.clone();
        run_write(
            &**engine.host().runtime().store(),
            WriteOptions::fixture(),
            move |tx| {
                let digest = "c".repeat(64);
                tx.artifacts()
                    .put_blob(&digest, 12, "paged-generation", "blobs/cc/prompt")?;
                for index in 0..210 {
                    let artifact = id(&format!("paged-prompt-{index:03}"));
                    let version = id(&format!("paged-version-{index:03}"));
                    tx.artifacts().insert_artifact(&StoredArtifact {
                        id: artifact.clone(),
                        origin_project_id: scope.clone(),
                        origin_work_id: None,
                        title: if index == 0 {
                            "Beyond the first prompt page".into()
                        } else {
                            format!("Other prompt {index:03}")
                        },
                        revision: 1,
                        scope: scope
                            .clone()
                            .map_or(ArtifactScope::Workspace, ArtifactScope::Project),
                        owner: scope
                            .is_none()
                            .then(|| ActorId(id(devworks_desktop::host::USER_ACTOR))),
                        retention: ArtifactRetention::Explicit,
                        scope_revision: 1,
                        reference_revision: 1,
                        current_version_id: None,
                        state: ArtifactState::Live,
                        created_at_ms: index + 1,
                        provenance: json!({}),
                    })?;
                    tx.artifacts().insert_version(&StoredVersion {
                        id: version.clone(),
                        artifact_id: artifact.clone(),
                        version_no: 1,
                        blob_digest: digest.clone(),
                        byte_count: 12,
                        blob_generation: "paged-generation".into(),
                        media_type: "text/markdown".into(),
                        created_at_ms: index + 1,
                        deleted_at_ms: None,
                        source: json!({}),
                    })?;
                    let mut record = tx.artifacts().artifact(&artifact)?.unwrap();
                    record.current_version_id = Some(version);
                    tx.artifacts().update_artifact(&record)?;
                }
                Ok(())
            },
        )
        .unwrap();
        let first = ops::artifacts(backend.query(
            "artifacts.list",
            &ops::prompt_artifacts(&*backend, project.as_ref().map(|p| p.0.as_str()), None),
        ))
        .unwrap();
        assert_eq!(first.items.len(), 200);
        assert!(first.next.is_some());
        assert!(
            !first
                .items
                .iter()
                .any(|a| a.artifact.artifact_id.as_str() == "paged-prompt-000")
        );
        let mut harness = harness(shell(&engine, &root, Script::default()), 1440.0, 6000.0);
        settle(&mut harness);
        click_nav(&mut harness, "Scheduled jobs");
        if project_scope {
            choose(&mut harness, "Scope", "Paged prompts");
        }
        click(&mut harness, Role::Button, "New job");
        settle(&mut harness);
        let label = if project_scope {
            "Load more project prompts"
        } else {
            "Load more workspace prompts"
        };
        click(&mut harness, Role::Button, label);
        settle(&mut harness);
        assert!(
            harness
                .query_by_role_and_label(Role::Button, label)
                .is_none(),
            "all 210 prompts loaded"
        );
        choose(&mut harness, "Saved prompt", "Beyond the first prompt page");
        assert_eq!(
            harness
                .state()
                .jobs
                .form
                .as_ref()
                .unwrap()
                .prompt
                .as_deref(),
            Some("paged-prompt-000")
        );
        {
            let form = harness.state_mut().jobs.form.as_mut().unwrap();
            form.title = "Selected after continuation".into();
            form.schedule_kind = 0;
            form.enabled = false;
        }
        click(&mut harness, Role::Button, "Save");
        settle(&mut harness);
        let records = ops::jobs(backend.query(
            "jobs.list",
            &ops::jobs_list(&*backend, project.as_ref().map(|p| p.0.as_str())),
        ))
        .unwrap()
        .0;
        let selected = records
            .iter()
            .find(|job| job.title.0 == "Selected after continuation")
            .unwrap();
        let definition = serde_json::to_value(&selected.definition).unwrap();
        assert_eq!(definition["prompt"]["artifactId"], "paged-prompt-000");
        assert_eq!(definition["prompt"]["versionId"], "paged-version-000");
        assert!(!selected.enabled);
    }
}

/// A consumer the runtime does not dispatch, so only the test and the screen move its delivery.
const SEEDED_CONSUMER: &str = "seeded-consumer";

/// Claims the seeded consumer's ready delivery and fails it terminally with `cause`.
fn fail_seeded(engine: &devworks_desktop::host::Engine, cause: &'static str) {
    run_write(
        &**engine.host().runtime().store(),
        WriteOptions::fixture(),
        move |tx| {
            let owner = tx.new_id(devworks_core::ports::IdKind::QueueEntry);
            let claimed = tx.queue().claim_ready(&ClaimRequest {
                consumer: SEEDED_CONSUMER.into(),
                owner: owner.clone(),
                lease_ms: 600_000,
                limit: 1,
            })?;
            let entry = claimed.into_iter().next().expect("the ready delivery");
            tx.queue().fail(
                &entry.id,
                &QueueFence {
                    owner,
                    generation: entry.generation,
                },
                cause,
                FailureDisposition::Terminal,
            )?;
            Ok(())
        },
    )
    .unwrap();
}

fn seeded_entry(engine: &devworks_desktop::host::Engine, delivery: &Id) -> QueueEntry {
    let id = delivery.clone();
    read_snapshot(
        &**engine.host().runtime().store(),
        &ReadOptions::default(),
        move |s| s.queue().entry(&id),
    )
    .unwrap()
    .expect("the delivery")
}

#[test]
fn a_failed_delivery_is_listed_retried_and_dismissed_from_the_deliveries_view() {
    let root = Root::new("jobs-deliveries");
    let engine = start(&root);
    let delivery = run_write(
        &**engine.host().runtime().store(),
        WriteOptions::fixture(),
        |tx| {
            let event =
                devworks_core::protocol::EventId(tx.new_id(devworks_core::ports::IdKind::Event));
            let actor = tx.store().host_actor.clone();
            tx.history().append(NewEvent {
                id: event.clone(),
                actor,
                project_id: None,
                root_id: None,
                operation_id: None,
                aggregate_kind: "fixture".into(),
                aggregate_id: "seeded".into(),
                aggregate_revision: 1,
                kind: "Changed".into(),
                payload: json!({}),
            })?;
            let id = tx.new_id(devworks_core::ports::IdKind::QueueEntry);
            tx.queue().enqueue(NewQueueEntry {
                id,
                consumer: SEEDED_CONSUMER.into(),
                event_id: event,
                root_id: None,
                operation_id: None,
                partition: None,
                priority: 0,
                ready_at_ms: 0,
                payload: json!({}),
            })
        },
    )
    .unwrap()
    .id;
    fail_seeded(&engine, "payload schema is not supported");
    assert_eq!(seeded_entry(&engine, &delivery).state, QueueState::Failed);

    // The reads of the list can be held, to look at the rows between a resolution's reply and
    // the list's next page.
    let gate = Gate::new("queue.inspect");
    struct Release(Gate);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.open();
        }
    }
    let _release = Release(gate.clone());
    let mut h = harness(
        shell_with(
            Ok(gate.over(engine.backend())),
            &root,
            Script::default(),
            None,
        ),
        1440.0,
        900.0,
    );
    settle(&mut h);
    click_nav(&mut h, "Scheduled jobs");
    click(&mut h, Role::Button, "Deliveries");
    settle(&mut h);
    // queue.inspect lists it with its consumer, state, attempt and last error.
    assert!(has_text(&h, SEEDED_CONSUMER));
    assert!(has_text(&h, "Failed"));
    assert!(has_text(&h, "attempt 1"));
    assert!(has_text(&h, "Last error: payload schema is not supported"));

    // Retry (queue.retry) makes it ready again with a fresh budget. Until the list is read
    // again its row still shows the failure, and its actions stay disabled.
    gate.close();
    h.get_by_role_and_label(Role::Button, "Retry").click();
    step_until(&mut h, "the retry's reply and the held re-read", |s| {
        s.jobs.delivery_notice.is_some() && gate.has_waiter()
    });
    h.step();
    assert!(has_text(&h, "Last error: payload schema is not supported"));
    for button in ["Retry", "Dismiss…"] {
        assert!(
            h.get_by_role_and_label(Role::Button, button)
                .accesskit_node()
                .is_disabled(),
            "{button} is disabled before the list is read again"
        );
    }
    gate.open();
    settle(&mut h);
    assert!(h.state().jobs.resolved_deliveries.is_empty());
    let retried = seeded_entry(&engine, &delivery);
    assert_eq!(retried.state, QueueState::Ready);
    assert_eq!(retried.attempt_count, 0);
    assert!(has_text(&h, "Queued"), "the list was read again");

    // Its next attempt fails again; Dismiss (queue.resolve) asks first, then settles it.
    fail_seeded(&engine, "payload schema is still not supported");
    assert!(has_text(&h, "The seeded-consumer delivery is now queued."));
    // A manual reload clears the last resolution's outcome.
    click(&mut h, Role::Button, "Refresh");
    settle(&mut h);
    assert!(h.state().jobs.delivery_notice.is_none());
    assert!(has_text(
        &h,
        "Last error: payload schema is still not supported"
    ));
    click(&mut h, Role::Button, "Dismiss…");
    assert!(has_text(&h, "It is never delivered again"));
    click(&mut h, Role::Button, "Keep");
    assert!(!has_text(&h, "It is never delivered again"));
    assert_eq!(seeded_entry(&engine, &delivery).state, QueueState::Failed);

    // Use the row's accessibility action to reopen the dialog without
    // relying on pointer hit testing.
    let dismiss = h.get_by_role_and_label(Role::Button, "Dismiss…");
    assert!(!dismiss.accesskit_node().is_disabled());
    dismiss.click_accesskit();
    settle(&mut h);
    h.get_by_role_and_label(Role::TextInput, "Reason").focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, "Reason")
        .type_text("the producer no longer exists");
    h.step();
    click(&mut h, Role::Button, "Dismiss");
    settle(&mut h);
    assert_eq!(
        seeded_entry(&engine, &delivery).state,
        QueueState::Dismissed
    );
    assert!(has_text(&h, "The seeded-consumer delivery was dismissed."));
    // A dismissed delivery is no longer listed.
    assert!(!has_text(&h, &format!("Delivery {}", delivery.as_str())));
    // Leaving the subview clears the outcome too.
    click(&mut h, Role::Button, "Runs");
    assert!(h.state().jobs.delivery_notice.is_none());
}
