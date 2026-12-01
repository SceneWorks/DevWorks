//! Disposable profile inputs for DW-487. The app/runtime is not started here.
use devworks_adapters::storage::sqlite::{
    DATABASE_FILE, SqliteConfig, SqliteStore, seed_migrated_store,
};
use devworks_core::ports::storage::{
    NewEvent, NewQueueEntry, StorageError, WriteOptions, run_write,
};
use devworks_core::protocol::{ActorId, EventId, Id, ProjectId, RootId};
use devworks_test_support::{
    FixedClock, T0, TestIds,
    seed::{self, ProjectSeed, WorkSeed},
};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;
use std::{error::Error, path::Path, sync::Arc};

#[path = "validation_workload_profiles/retrieval.rs"]
mod retrieval;
#[path = "validation_workload_profiles/transcript.rs"]
mod transcript;

fn id(value: &str) -> Id {
    Id::new(value).expect("valid workload identifier")
}

fn planning(store: &SqliteStore, full: bool) -> Result<(), StorageError> {
    let (projects, groups, tasks, events) = if full {
        (50, 500, 10_000, 1_000_000)
    } else {
        (2, 20, 100, 1_000)
    };
    let project_name = move |n| format!("w02-project-{}", n % projects);
    let feature = |n| format!("w02-feature-{}", n % groups);
    let task = |n| format!("w02-task-{n}");
    let group_for_task = move |n| (n / 4 * 5 + n % 4) % groups;
    let project_for_group = move |n: i64| project_name(n / (groups / projects));
    let project_rows: Vec<_> = (0..projects)
        .map(|n| ProjectSeed::new(&project_name(n)).created_at(T0))
        .collect();
    let mut work = Vec::new();
    for n in 0..groups {
        let project = project_for_group(n);
        // Four features and one standalone issue in each group of five.
        work.push(
            if n % 5 == 4 {
                WorkSeed::issue(&format!("w02-issue-{n}"), &project)
            } else {
                WorkSeed::feature(&feature(n), &project)
            }
            .created_at(T0),
        );
    }
    for n in 0..tasks {
        let group = group_for_task(n);
        work.push(
            WorkSeed::task(&task(n), &project_for_group(group), &feature(group)).created_at(T0),
        );
    }
    seed::rows(store, &project_rows, &work)?;

    for start in (0..events).step_by(10_000) {
        run_write(store, WriteOptions::fixture(), move |tx| {
            for n in start..(start + 10_000).min(events) {
                let task_index = n % tasks;
                let group = group_for_task(task_index);
                let revision = 1 + n / tasks;
                let task_id = id(&task(task_index));
                let (operation, root_id, subject) = if revision == 1 {
                    ("tasks.create", None, serde_json::Value::Null)
                } else {
                    let mut item = tx.work().work(&task_id)?.ok_or_else(|| {
                        StorageError::InvalidRecord(
                            "workload task disappeared while seeding".into(),
                        )
                    })?;
                    item.revision = revision;
                    item.title = format!("{} revision {revision}", task_id.as_str());
                    item.search_key = item.title.to_lowercase();
                    tx.work().update_work(&item, revision - 1)?;
                    (
                        "tasks.edit",
                        Some(RootId(task_id.clone())),
                        json!({
                            "kind": "root",
                            "id": task_id.as_str(),
                            "dimension": "Work",
                            "revision": revision
                        }),
                    )
                };
                let command_id = format!("w02-command-{n}");
                let actor = tx.store().host_actor.clone();
                tx.history().append(NewEvent {
                    id: EventId(id(&format!("w02-event-{n}"))),
                    actor,
                    project_id: Some(ProjectId(id(&project_for_group(group)))),
                    root_id,
                    operation_id: None,
                    aggregate_kind: "command".into(),
                    aggregate_id: command_id.clone(),
                    aggregate_revision: 1,
                    kind: "CommandDecided".into(),
                    payload: json!({
                        "operation": operation,
                        "contract": devworks_core::protocol::CONTRACT,
                        "schemaRevision": 3,
                        "requestDigest": devworks_core::fingerprint::sha256_hex(command_id.as_bytes()),
                        "decision": "Applied",
                        "subject": subject
                    }),
                })?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn queue(store: &SqliteStore, full: bool) -> Result<(), StorageError> {
    let events = if full { 100_000 } else { 100 };
    for start in (0..events).step_by(1_000) {
        run_write(store, WriteOptions::fixture(), move |tx| {
            for n in start..(start + 1_000).min(events) {
                let event = EventId(id(&format!("w08-event-{n}")));
                // The compact JSON object is exactly 1024 bytes, including its wrapper.
                let payload = json!({"data": format!("{n:08}{}", "x".repeat(1005))});
                let actor = tx.store().host_actor.clone();
                tx.history().append(NewEvent {
                    id: event.clone(),
                    actor,
                    project_id: None,
                    root_id: None,
                    operation_id: None,
                    aggregate_kind: "workload".into(),
                    aggregate_id: "w08".into(),
                    aggregate_revision: n + 1,
                    kind: "WorkloadDelivery".into(),
                    payload: payload.clone(),
                })?;
                for consumer in 0..4 {
                    tx.queue().enqueue(NewQueueEntry {
                        id: id(&format!("w08-{consumer}-{n}")),
                        consumer: format!("w08-fixture-{consumer}"),
                        event_id: event.clone(),
                        root_id: None,
                        operation_id: None,
                        partition: (n % 2 == 0).then(|| format!("partition-{}", (n / 2) % 32)),
                        priority: 0,
                        ready_at_ms: T0,
                        payload: payload.clone(),
                    })?;
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn count(conn: &Connection, query: &str) -> rusqlite::Result<i64> {
    conn.query_row(query, [], |row| row.get(0))
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [case, scale, path] = args.as_slice() else {
        return Err("expected W02|W03|W07|W08 preflight|full NEW_PROFILE_PATH".into());
    };
    if !matches!(case.as_str(), "W02" | "W03" | "W07" | "W08")
        || !matches!(scale.as_str(), "preflight" | "full")
    {
        return Err("expected W02|W03|W07|W08 and preflight|full".into());
    }
    let path = Path::new(path);
    if case == "W07" {
        return retrieval::verify(path, scale == "full");
    }
    std::fs::create_dir(path)?;
    let mut config = SqliteConfig::new(
        path,
        Arc::new(FixedClock),
        Arc::new(TestIds::new()),
        ActorId(id("validation-host")),
    );
    config.app_build = "dw-487-corpus".into();
    config.relax_durability_for_tests();
    let queue_profile = case == "W08";
    if queue_profile {
        // The production enqueue path checks both settled and unsettled rows for order.
        // Bound the cost of constructing this empty-store fixture. The index is absent
        // from the recorded profile after preparation.
        seed_migrated_store(path, "w08-store", T0, &config.app_build);
        let conn = Connection::open(path.join(DATABASE_FILE))?;
        conn.execute_batch(
            "CREATE INDEX w08_prepare_order ON queue_entries(consumer, partition_key, event_seq);",
        )?;
    }
    let store = SqliteStore::open(config)?;
    if case == "W02" {
        planning(&store, scale == "full")?;
    } else if case == "W03" {
        transcript::seed_transcript(&store, path, scale == "full")?;
    } else {
        queue(&store, scale == "full")?;
    }
    drop(store);
    if queue_profile {
        let conn = Connection::open(path.join(DATABASE_FILE))?;
        conn.execute_batch("DROP INDEX w08_prepare_order; VACUUM;")?;
    }

    // Count the persisted inputs from the closed store. All writes went through native ports.
    let conn =
        Connection::open_with_flags(path.join(DATABASE_FILE), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let observed = if case == "W02" {
        json!({
            "projects": count(&conn, "SELECT count(*) FROM projects")?,
            "featuresOrIssues": count(&conn, "SELECT count(*) FROM work_items WHERE parent_feature_id IS NULL")?,
            "tasks": count(&conn, "SELECT count(*) FROM work_items WHERE parent_feature_id IS NOT NULL")?,
            "historyEvents": count(&conn, "SELECT count(*) FROM events WHERE kind = 'CommandDecided' AND aggregate_kind = 'command' AND aggregate_id LIKE 'w02-command-%'")?,
        })
    } else if case == "W03" {
        json!({
            "nativeMessages": count(&conn, "SELECT count(*) FROM transcript_chunks WHERE session_id = 'w03-session'")?,
            "nativeAttachmentReferences": count(&conn, "SELECT count(*) FROM transcript_chunks AS t, json_each(t.payload_json, '$.content') AS c WHERE t.session_id = 'w03-session' AND json_extract(c.value, '$.kind') = 'Attachment'")?,
        })
    } else {
        json!({
            "events": count(&conn, "SELECT count(*) FROM events WHERE aggregate_kind = 'workload' AND length(CAST(payload_json AS BLOB)) = 1024")?,
            "pendingDeliveries": count(&conn, "SELECT count(*) FROM queue_entries WHERE state = 'Ready' AND length(CAST(payload_json AS BLOB)) = 1024")?,
            "consumers": count(&conn, "SELECT count(DISTINCT consumer) FROM queue_entries")?,
            "orderedPartitionsPerConsumer": count(&conn, "SELECT count(DISTINCT partition_key) FROM queue_entries WHERE consumer = 'w08-fixture-0'")?,
            "independentDeliveries": count(&conn, "SELECT count(*) FROM queue_entries WHERE partition_key IS NULL")?,
            "readyAtMs": count(&conn, "SELECT CASE WHEN MIN(ready_at) = MAX(ready_at) THEN MIN(ready_at) ELSE -1 END FROM queue_entries WHERE state = 'Ready'")?,
        })
    };
    println!("{observed}");
    Ok(())
}
