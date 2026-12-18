//! Manually scoped backup and restore through the real native gateway and SQLite owners.
mod common;
use common::*;
use devworks_adapters::storage::sqlite::migrated_fixture_at_version;
use devworks_core::ports::mcp::{McpEndpoint, McpRemote, McpRemoteFault};
use devworks_core::ports::secrets::{
    Secret, SecretError, SecretKey, SecretRef, SecretResolver, SecretStore, SecretUnavailable,
    SessionSecrets,
};
use devworks_core::ports::storage::{
    ArchiveAction, ArchivePhase, Cancellation, ConfigScope, StoredWorkspaceArchive,
    WorkspaceArchive, read_snapshot,
};
use devworks_core::protocol::records::{ConnectionRecord, McpTransport, SchemaConnection};
use devworks_core::protocol::results::{DomainDecision, OperationCompletion, OperationResult};
use devworks_core::protocol::{CommandReply, Id};
use devworks_core::services::router::connections::AccessError;
use devworks_desktop::backend::Backend;
use devworks_desktop::frame::fixture;
use devworks_desktop::host::Engine;
use devworks_desktop::memory::PendingCommand;
use devworks_desktop::ops;
use devworks_desktop::settings_ops::SettingsSlot;
use eframe::egui::accesskit::Role;
use rusqlite::Connection;
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn storage_title(root: &Root) -> String {
    Connection::open(root.0.join("workspace.sqlite"))
        .unwrap()
        .query_row(
            "SELECT title FROM projects WHERE id='archive-project'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn save_fixture_credential(backend: &dyn Backend) -> SecretRef {
    use devworks_core::settings::catalog::{WEB_SEARCH_CREDENTIAL_KEY, descriptor};

    let key = WEB_SEARCH_CREDENTIAL_KEY;
    let reference = backend
        .stage_setting_secret(Secret::new("archive-test-setting"))
        .unwrap();
    let (revision, _) = ops::settings_entries(
        backend.query("settings.read_effective", &ops::settings_read(backend)),
    )
    .unwrap();
    let body = json!({"scope":{"kind":"Workspace"},"expectedRevision":revision.to_string(),
        "entries":[{"key":key,"value":{"schema":descriptor(key).unwrap().schema_ref(),
            "value":{"secretRef":reference}}}]});
    ops::settings_saved(backend.command(
        "settings.save_revision",
        &fixture::command(backend, "settings.save_revision", body),
    ))
    .unwrap();
    SecretRef::parse(&reference).unwrap()
}

const ARCHIVE_PROVIDER_NAME: &str = "Archive provider fixture";
const ARCHIVE_PROVIDER_ENDPOINT: &str = "https://archive.invalid/v1";

fn archive_provider(backend: &dyn Backend) -> ConnectionRecord {
    ops::connection_records(backend.query(
        "router.connections",
        &ops::router_connections(backend, None),
    ))
    .unwrap()
    .0
    .into_iter()
    .find(|connection| connection.name.0 == ARCHIVE_PROVIDER_NAME)
    .expect("saved archive provider")
}

fn archive_provider_command(
    backend: &dyn Backend,
    existing: Option<&ConnectionRecord>,
    enabled: bool,
) -> Vec<u8> {
    let mut input = json!({"kind":"Connection","name":ARCHIVE_PROVIDER_NAME,
        "profile":"CompatibleChat","endpoint":ARCHIVE_PROVIDER_ENDPOINT,"enabled":enabled});
    if let Some(existing) = existing {
        input["connectionId"] = json!(existing.id);
        input["expectedRevision"] = json!(existing.revision);
    }
    ops::router_configure(backend, serde_json::from_value(input).unwrap())
}

/// Records native MCP and database lookups without allowing an external connection.
#[derive(Default)]
struct RestoreSecrets {
    values: SessionSecrets,
    external_lookups: Mutex<Vec<SecretKey>>,
}
impl SecretStore for RestoreSecrets {
    fn name(&self) -> &'static str {
        self.values.name()
    }
    fn put(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.values.put(key, secret)
    }
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        if SecretRef::parse(key.handle.as_str()).is_some() {
            return self.values.get(key);
        }
        self.external_lookups.lock().unwrap().push(key.clone());
        Err(SecretError::Denied)
    }
    fn delete(&self, key: &SecretKey) -> Result<bool, SecretError> {
        self.values.delete(key)
    }
    fn list(&self, namespace: &str) -> Result<Vec<Id>, SecretError> {
        self.values.list(namespace)
    }
}

fn save_external_credentials(backend: &dyn Backend) -> (McpEndpoint, SchemaConnection) {
    let mcp = backend
        .stage_mcp_api_key(Secret::new("archive-test-mcp"))
        .unwrap();
    let transport: McpTransport = serde_json::from_value(json!({
        "kind":"Http","endpoint":"https://archive.invalid/mcp","credentialRef":mcp,
    }))
    .unwrap();
    let save = |op, body| {
        let wire = fixture::command(backend, op, body);
        let revision = devworks_desktop::frame::latest_revision(op).unwrap();
        ops::command_result(backend.command(op, &fixture::at_revision(wire, revision.into())))
            .unwrap()
    };
    let OperationResult::McpConfigure { value: server } = save(
        "mcp.configure",
        json!({
            "scope":{"kind":"Workspace"},"name":"Archive MCP fixture","transport":transport,
        }),
    ) else {
        panic!("saved MCP configuration")
    };
    let password = backend
        .stage_database_password(Secret::new("archive-test-database"))
        .unwrap();
    let OperationResult::SchemasConfigure { value: schema } = save(
        "schemas.configure",
        json!({
            "scope":{"kind":"Workspace"},"config":{"name":"Archive database fixture",
                "engine":"MySql","endpoint":"mysql://127.0.0.1:9/unused","credentialRef":password,
                "catalogs":[],"schemas":[],"includePatterns":[],"excludePatterns":[],
                "writesEnabled":false,"enabled":true,"projectAccess":[],"workspaceExposed":false,
                "exposureMode":"SchemaOnly","authentication":"Password","username":"metadata_reader",
                "tls":"LoopbackPlaintext"},
        }),
    ) else {
        panic!("saved schema source")
    };
    (
        McpEndpoint {
            server_id: server.id,
            transport,
            scope: ConfigScope::Workspace,
            sampling: false,
        },
        schema,
    )
}

fn check_external_credentials(
    root: &Root,
    app: &Engine,
    saved: &(McpEndpoint, SchemaConnection),
    secrets: &RestoreSecrets,
    available: bool,
) {
    let runtime = app.host().runtime();
    let (endpoint, schema) = saved;
    let McpTransport::Http {
        credential_ref: Some(mcp),
        ..
    } = &endpoint.transport
    else {
        panic!("saved mcp credential")
    };
    let rows = read_snapshot(runtime.store().as_ref(), &Default::default(), |read| {
        Ok((
            devworks_core::services::mcp::credential_references(read)?,
            read.schemas()
                .schema_source(&schema.id)?
                .expect("saved schema"),
        ))
    })
    .unwrap();
    assert!(rows.0.contains(mcp.as_str()));
    let source = rows.1.connection;
    let password = source.credential_ref.expect("saved schema credential");
    secrets.external_lookups.lock().unwrap().clear();
    assert_eq!(
        app.host()
            .mcp_clients()
            .unwrap()
            .connect(app.host().user(), endpoint),
        Err(McpRemoteFault::MissingCredential)
    );
    let backend = app.backend();
    let body = json!({"scope":{"kind":"Workspace"},"connectionId":source.id,
        "expectedRevision":source.revision,"testOnly":true});
    let op = "schemas.refresh";
    let wire = fixture::command(backend.as_ref(), op, body);
    let revision = devworks_desktop::frame::latest_revision(op).unwrap();
    ops::accepted_decision(backend.command(op, &fixture::at_revision(wire, revision.into())))
        .unwrap();
    let actual = wait_progressing(root, "native credential lookup", || {
        let observations = secrets.external_lookups.lock().unwrap();
        if observations.iter().any(|key| key.handle == password) {
            Ok(observations.clone())
        } else {
            Err("waiting for the schema reader's credential lookup".into())
        }
    });
    let namespace = runtime.store().info().secret_namespace();
    for key in [
        SecretKey::new(&namespace, mcp.clone()),
        SecretKey::new(format!("{namespace}:schema-sources"), password),
    ] {
        assert!(actual.iter().any(|seen| seen == &key));
        assert_eq!(secrets.values.get(&key).unwrap().is_some(), available);
    }
}

fn active_checkpoint(app: &Engine) -> i64 {
    app.host()
        .runtime()
        .workspace_archives()
        .unwrap()
        .shipped_schema()
        .unwrap()
}

fn published_backup(b: &dyn Backend, root: &Root) -> StoredWorkspaceArchive {
    wait_progressing(root, "workspace backup publication", || {
        let archive = b
            .workspace_archive_status()
            .unwrap()
            .current
            .ok_or("backup not visible")?;
        match archive.phase {
            ArchivePhase::Published => Ok(archive),
            ArchivePhase::Queued => Err("copying the checkpoint and its managed files".to_owned()),
            phase => panic!("backup stopped in {phase:?}: {:?}", archive.detail),
        }
    })
}

fn make_backup(b: &dyn Backend, destination: &Path) -> Vec<u8> {
    let (grant, sequence) = b
        .workspace_backup_folder(destination, b.control_epoch())
        .unwrap();
    fixture::command(
        b,
        "workspace.backup",
        json!({
            "destinationGrantId": grant, "expectedStoreSequence": sequence.to_string()
        }),
    )
}

fn archive_command(
    b: &dyn Backend,
    operation: &str,
    input: &[u8],
) -> devworks_core::gateway::CommandOutcome {
    b.workspace_archive_command(operation, input, b.control_epoch())
}

fn wait_for_backup_reply(root: &Root, b: &dyn Backend, frame: &[u8]) {
    let command: serde_json::Value = serde_json::from_slice(frame).unwrap();
    let query = json!({
        "protocol": ops::PROTOCOL,
        "queryId": b.token("workspace-backup-reply"),
        "query": {"kind": "history.command_receipt", "requestKey": command["requestKey"]},
    })
    .to_string();
    wait_progressing(
        root,
        "publishing the backup command reply",
        || match ops::query_result(b.query("history.command_receipt", query.as_bytes())) {
            Ok(_) => Ok(()),
            Err(ops::Failure::Refused(fault))
                if fault
                    .target_kind
                    .as_ref()
                    .is_some_and(|kind| kind.0 == "receipt_reply_artifact") =>
            {
                Err("backup command reply is still queued".to_owned())
            }
            other => panic!("could not read the backup command reply: {other:?}"),
        },
    );
}

fn accepted_backup(
    root: &Root,
    b: &dyn Backend,
    destination: &Path,
) -> (devworks_core::protocol::OperationId, Vec<u8>) {
    let mut remaining = 4;
    loop {
        let frame = make_backup(b, destination);
        let outcome = archive_command(b, "workspace.backup", &frame);
        let observed = format!("{outcome:?}");
        match ops::accepted_decision(outcome) {
            Ok(id) => return (id, frame),
            Err(ops::Failure::Refused(fault))
                if remaining > 0
                    && fault.code == devworks_core::protocol::DomainErrorCode::SourceChanged =>
            {
                // Receipt publication can advance the workspace sequence after this refusal.
                // Let that write settle before selecting the next exact checkpoint.
                wait_for_backup_reply(root, b, &frame);
                remaining -= 1;
            }
            Err(error) => panic!("{error:?}: {observed}"),
        }
    }
}

fn read_manifest(bundle: &Path) -> WorkspaceArchive {
    serde_json::from_slice(&std::fs::read(bundle.join("manifest.json")).unwrap()).unwrap()
}

fn refresh_manifest(bundle: &Path, archive: &mut WorkspaceArchive) {
    let path = bundle.join("workspace.sqlite");
    {
        let db = Connection::open(&path).unwrap();
        let mut query = db.prepare(
            "SELECT type,name,tbl_name,sql FROM main.sqlite_schema
             WHERE NOT (type='table' AND name=tbl_name AND (
                  (name='sqlite_stat1' AND COALESCE(sql,'')='CREATE TABLE sqlite_stat1(tbl,idx,stat)')
                  OR (name='sqlite_stat4' AND COALESCE(sql,'')='CREATE TABLE sqlite_stat4(tbl,idx,neq,nlt,ndlt,sample)')
             )) ORDER BY type,name,tbl_name"
        ).unwrap();
        let rows = query
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        archive.checkpoint.schema_digest =
            devworks_core::fingerprint::sha256_hex(&serde_json::to_vec(&rows).unwrap());
    }
    let bytes = std::fs::read(path).unwrap();
    archive.database.bytes = bytes.len() as u64;
    archive.database.sha256 = devworks_core::fingerprint::sha256_hex(&bytes);
    std::fs::write(
        bundle.join("manifest.json"),
        serde_json::to_vec(archive).unwrap(),
    )
    .unwrap();
}

#[test]
fn native_backup_restore_keeps_snapshot_and_prior_profile_with_real_managed_bytes() {
    let _case = native_runtime_case();
    let root = Root::new("workspace-archive-roundtrip");
    let secrets = Arc::new(RestoreSecrets::default());
    let boot = || {
        let mut config = config(&root.0);
        config.secrets = Some(secrets.clone());
        config.connection_tick = None;
        Engine::start(config).unwrap()
    };
    let app = boot();
    let backend = app.backend();
    let b = backend.as_ref();
    let origin = app.host().runtime().store().info();
    assert_eq!(origin.secret_namespace(), origin.store_id.0.as_str());
    let old_setting = save_fixture_credential(b);
    assert!(
        app.host()
            .runtime()
            .connections()
            .unwrap()
            .resolve(&old_setting)
            .is_ok()
    );
    let old_external = save_external_credentials(b);
    check_external_credentials(&root, &app, &old_external, &secrets, true);
    let enable = archive_provider_command(b, None, true);
    assert!(ops::configured(b.command("router.configure", &enable)).unwrap());
    let provider = archive_provider(b);
    assert!(
        app.host()
            .runtime()
            .connections()
            .unwrap()
            .access(&provider.id, None)
            .is_ok()
    );
    let connection = Connection::open(root.0.join("workspace.sqlite")).unwrap();
    connection.busy_timeout(Duration::from_secs(5)).unwrap();
    connection
        .execute_batch(
            "INSERT INTO projects(id,title,lifecycle,revision,scope_revision,created_at)
         VALUES('archive-project','Checkpoint authorship','Active',1,1,1700000000000)",
        )
        .unwrap();
    let input = root.file("original.txt", b"These are the saved bytes.");
    let ticket = b.mint_workspace_upload(&input).unwrap();
    let bytes = b"These are the saved bytes.";
    let save = ops::save_workspace_artifact(
        b,
        ticket.as_str(),
        "Checkpoint file",
        "text/plain",
        &devworks_core::fingerprint::sha256_hex(bytes),
        bytes.len() as u64,
        &[],
    );
    let saved = ops::saved_artifact(b.command("artifacts.save", &save)).expect("save real file");
    wait_for_screen_help(&app, &root, "code-exploration", "code-exploration");
    let destination = root.dir("export");

    let stale = make_backup(b, &destination);
    let unconfirmed = make_backup(b, &destination);
    assert!(matches!(
        b.command("workspace.backup", &unconfirmed),
        Ok(CommandReply::Recorded { receipt, .. }) if matches!(receipt.decision, DomainDecision::Refused{..})
    ));
    wait_for_backup_reply(&root, b, &unconfirmed);

    // The refusal and its durable reply advanced the sequence after the first folder selection.
    let stale_outcome = archive_command(b, "workspace.backup", &stale);
    assert!(matches!(
        stale_outcome,
        Ok(CommandReply::Recorded { receipt, .. }) if matches!(
            &receipt.decision,
            DomainDecision::Refused { fault }
                if fault.code == devworks_core::protocol::DomainErrorCode::SourceChanged
                    && fault.target_kind.as_ref().is_some_and(|kind| kind.0 == "workspace-checkpoint")
        )
    ));
    wait_for_backup_reply(&root, b, &stale);

    let (op, backup) = accepted_backup(&root, b, &destination);
    let record = published_backup(b, &root);
    assert!(record.manifest.is_some());
    assert!(matches!(
        b.command("workspace.backup", &backup),
        Ok(CommandReply::Recorded { replayed: true, .. })
    ));
    let published = destination.join(format!("devworks-backup-{}", op.0.as_str()));
    assert!(published.join("manifest.json").is_file());
    let disable = archive_provider_command(b, Some(&provider), false);
    assert!(ops::configured(b.command("router.configure", &disable)).unwrap());
    let after_backup = archive_provider(b);
    let mut memory = shell(&app, &root, Script::default()).memory();
    memory.pending.commands.push(PendingCommand {
        slot: SettingsSlot::Configure(1).into(),
        label: "Turn on provider".into(),
        operation: "router.configure".into(),
        frame: archive_provider_command(b, Some(&after_backup), true),
        dispatch: Default::default(),
    });
    memory.save(&root.memory()).unwrap();
    let bundle = root.dir("transferred-bundle");
    for child in std::fs::read_dir(&published).unwrap() {
        let child = child.unwrap();
        std::fs::copy(child.path(), bundle.join(child.file_name())).unwrap();
    }
    let mut metadata = read_manifest(&bundle);
    {
        let external = Connection::open(bundle.join("workspace.sqlite")).unwrap();
        external
            .execute_batch("CREATE VIEW unexpected_archive_view AS SELECT 1;")
            .unwrap();
    }
    refresh_manifest(&bundle, &mut metadata);
    let rejected = b
        .workspace_restore_plan(&bundle, b.control_epoch(), &Cancellation::default())
        .unwrap_err();
    assert!(rejected.contains("schema"), "{rejected}");

    // Retain the captured project, artifacts and archive state at the canonical predecessor.
    // Restore must obtain separate approval to add the app update state.
    let predecessor = migrated_fixture_at_version(81);
    let current_schema = metadata.checkpoint.schema_version;
    {
        let mut external = Connection::open(bundle.join("workspace.sqlite")).unwrap();
        external.pragma_update(None, "foreign_keys", false).unwrap();
        let tx = external.transaction().unwrap();
        let eval_rows: i64 = tx
            .query_row(
                "SELECT (SELECT count(*) FROM mcp_eval_runs) + (SELECT count(*) FROM eval_evidence)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            eval_rows, 0,
            "the pre-update fixture has no later eval data"
        );
        let hosted_rows: i64 = tx
            .query_row(
                "SELECT (SELECT count(*) FROM hosted_agent_events)
                      + (SELECT count(*) FROM hosted_agent_turns)
                      + (SELECT count(*) FROM sessions
                           WHERE hosted_agent_json IS NOT NULL OR hosted_native_session_json IS NOT NULL)
                      + (SELECT count(*) FROM decision_approvals
                           WHERE hosted_permission_closed IS NOT NULL)
                      + (SELECT count(*) FROM owned_processes
                           WHERE scope_verification_required = 1 OR scope_worktree_id IS NOT NULL)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            hosted_rows, 0,
            "the pre-update fixture has no hosted-agent data"
        );
        let local_rows: i64 = tx
            .query_row(
                "SELECT (SELECT count(*) FROM local_snapshots)
                      + (SELECT count(*) FROM protected_model_routes)
                      + (SELECT count(*) FROM protected_route_dispatches)
                      + (SELECT count(*) FROM protected_attempt_routes)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(local_rows, 0, "the predecessor fixture has no local routes");
        tx.execute_batch(
            "DROP VIEW unexpected_archive_view;
             DROP TRIGGER protect_initial_local_pin;
             DROP TRIGGER protect_replaced_local_pin;
             DROP TABLE protected_attempt_routes;
             DROP TABLE protected_route_dispatches;
             DROP TABLE protected_model_routes;
             DROP TABLE local_snapshots;
             DROP INDEX assignment_session_parent;
             DROP TABLE hosted_agent_events;
             DROP TABLE hosted_agent_turns;
             DROP INDEX sessions_hosted_native_session;
             DROP INDEX process_scope_worktree;
             ALTER TABLE owned_processes DROP COLUMN scope_worktree_id;
             ALTER TABLE owned_processes DROP COLUMN scope_verification_required;
             ALTER TABLE sessions DROP COLUMN hosted_native_session_json;
             ALTER TABLE sessions DROP COLUMN hosted_agent_json;
             ALTER TABLE decision_approvals DROP COLUMN hosted_permission_closed;
             DROP TABLE app_update_state;
             DROP TABLE mcp_eval_runs;
             DROP TABLE eval_evidence;
             DROP INDEX event_external_eval_candidates;
             DROP INDEX eval_runs_suite;
             DROP INDEX operations_suite_run_history;
             DELETE FROM provider_connection_identities WHERE id IN (
                 SELECT id FROM router_connections
                 WHERE profile='EmbeddedLocal' AND state_reason='RegisteredLocalSnapshots'
             );
             DELETE FROM router_connections
             WHERE profile='EmbeddedLocal' AND state_reason='RegisteredLocalSnapshots';",
        )
        .unwrap();
        // Later migrations rebuilt these tables. Use the shipped definitions and keep their rows.
        let mut definitions = predecessor
            .prepare(
                "SELECT sql FROM sqlite_schema WHERE tbl_name=?1 AND sql IS NOT NULL
                 ORDER BY type != 'table', name",
            )
            .unwrap();
        for table in [
            "instructions",
            "router_connections",
            "router_models",
            "router_pins",
        ] {
            tx.execute_batch(&format!(
                "CREATE TEMP TABLE archived_rows AS SELECT * FROM {table};
                 DROP TABLE {table};"
            ))
            .unwrap();
            let mut schema = definitions
                .query_map([table], |row| row.get::<_, String>(0))
                .unwrap();
            tx.execute_batch(&schema.next().unwrap().unwrap()).unwrap();
            tx.execute_batch(&format!(
                "INSERT INTO {table} SELECT * FROM archived_rows;
                 DROP TABLE archived_rows;"
            ))
            .unwrap();
            for definition in schema {
                tx.execute_batch(&definition.unwrap()).unwrap();
            }
        }
        assert_eq!(
            metadata.checkpoint.migrations.last().unwrap().version,
            current_schema
        );
        let first_pending = metadata
            .checkpoint
            .migrations
            .iter()
            .position(|m| m.version == 82)
            .expect("canonical app update state migration");
        let removed = metadata.checkpoint.migrations.split_off(first_pending);
        let previous = metadata.checkpoint.migrations.last().unwrap();
        assert_eq!(previous.version, 81);
        assert_eq!(
            tx.execute(
                "DELETE FROM schema_migrations WHERE version>?1",
                [previous.version],
            )
            .unwrap(),
            removed.len()
        );
        tx.pragma_update(None, "user_version", previous.version)
            .unwrap();
        metadata.checkpoint.schema_version = previous.version;
        metadata.checkpoint.minimum_reader = previous.minimum_reader;
        metadata.checkpoint.minimum_writer = previous.minimum_writer;
        tx.execute(
            "UPDATE store_meta SET schema_version=?1,minimum_reader=?2,minimum_writer=?3",
            rusqlite::params![
                previous.version,
                previous.minimum_reader,
                previous.minimum_writer
            ],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    refresh_manifest(&bundle, &mut metadata);
    connection
        .execute(
            "UPDATE projects SET title='Edit after backup' WHERE id='archive-project'",
            [],
        )
        .unwrap();
    // Lost settlement after publication leaves a real, exact export on disk.
    connection
        .execute(
            "UPDATE operations SET state='OutcomeUnknown' WHERE id=?1",
            [op.0.as_str()],
        )
        .unwrap();
    drop(connection);
    let proposal = b
        .workspace_restore_plan(&bundle, b.control_epoch(), &Cancellation::default())
        .unwrap();
    let ArchiveAction::Restore { archive, .. } = &proposal.action else {
        panic!("not a restore")
    };
    assert!(
        archive
            .checkpoint
            .blobs
            .iter()
            .any(|entry| entry.content.bytes == 26)
    );
    let migration_manifest = proposal.migration_manifest.as_ref().unwrap();
    let migrate = fixture::command(
        b,
        "workspace.migrate",
        json!({
            "migrationManifest": migration_manifest,
            "expectedSchemaRevision": (archive.checkpoint.schema_version).to_string(),
            "proposalId": proposal.id,
        }),
    );
    let no_migration = fixture::command(
        b,
        "workspace.restore",
        json!({
            "backup":proposal.manifest,"expectedStoreId":proposal.store,
            "expectedRestoreEpoch":proposal.epoch.to_string(),"proposalId":proposal.id,
        }),
    );
    assert!(
        ops::accepted_decision(archive_command(b, "workspace.restore", &no_migration)).is_err()
    );
    let applied = ops::command_result(archive_command(b, "workspace.migrate", &migrate)).unwrap();
    assert!(matches!(applied, OperationResult::WorkspaceMigrate{value} if value.changed));
    assert!(matches!(
        b.command("workspace.migrate", &migrate),
        Ok(CommandReply::Recorded { replayed: true, .. })
    ));
    let decline = fixture::command(
        b,
        "workspace.restore",
        json!({
            "backup":proposal.manifest,"expectedStoreId":proposal.store,
            "expectedRestoreEpoch":(proposal.epoch + 1).to_string(),"proposalId":proposal.id,
        }),
    );
    assert!(ops::accepted_decision(archive_command(b, "workspace.restore", &decline)).is_err());
    let confirm = fixture::command(
        b,
        "workspace.restore",
        json!({
            "backup":proposal.manifest,"expectedStoreId":proposal.store,
            "expectedRestoreEpoch":proposal.epoch.to_string(),"proposalId":proposal.id,
        }),
    );
    ops::accepted_decision(archive_command(b, "workspace.restore", &confirm))
        .expect("restore accepted");
    assert_eq!(storage_title(&root), "Edit after backup");
    b.request_workspace_restore_shutdown(&proposal.id, b.control_epoch())
        .unwrap();
    drop(backend);
    assert!(app.shutdown().is_some());
    assert!(
        root.0.join("restore-pending.json").exists(),
        "successful close arms restore"
    );
    let reopened = boot();
    let backend = reopened.backend();
    let status = backend.workspace_archive_status().unwrap();
    assert!(matches!(
        backend.command("workspace.restore", &confirm),
        Ok(CommandReply::Recorded { replayed: true, .. })
    ));
    let (export, effect) = status
        .unresolved
        .iter()
        .find(|(_, effect)| effect.operation == op)
        .expect("the prior destination export remains unresolved");
    assert_eq!(effect.timeline, "destination");
    let wrong = root.dir("wrong-export");
    assert!(
        backend
            .observe_archived_workspace_export(*export, &wrong, backend.control_epoch())
            .is_err()
    );
    assert!(
        backend
            .workspace_archive_status()
            .unwrap()
            .unresolved
            .iter()
            .any(|(_, effect)| effect.operation == op)
    );
    let restored = status
        .restored
        .expect("verify restored workspace in Settings");
    assert_eq!(restored.epoch, proposal.epoch + 1);
    let restored_store = reopened.host().runtime().store().info();
    assert_eq!(restored_store.store_id, origin.store_id);
    assert_ne!(restored_store.secret_namespace(), origin.secret_namespace());
    let connections = reopened.host().runtime().connections().unwrap();
    assert!(matches!(
        connections.resolve(&old_setting),
        Err(SecretUnavailable::NotFound)
    ));
    let restored_provider = archive_provider(backend.as_ref());
    assert_eq!(restored_provider.id, provider.id);
    assert_eq!(restored_provider.revision, after_backup.revision);
    assert_eq!(
        restored_provider
            .endpoint
            .as_ref()
            .map(|url| url.0.as_str()),
        Some(ARCHIVE_PROVIDER_ENDPOINT)
    );
    assert!(matches!(
        connections.access(&provider.id, None),
        Err(AccessError::Disabled)
    ));
    let mut restored_shell = harness(shell(&reopened, &root, Script::default()), 1440.0, 900.0);
    settle(&mut restored_shell);
    assert_eq!(restored_shell.state().unconfirmed_count(), 0);
    assert_eq!(
        restored_shell.state().memory().pending.restore_epoch,
        Some(restored.epoch)
    );
    assert!(matches!(
        connections.access(&provider.id, None),
        Err(AccessError::Disabled)
    ));
    drop(restored_shell);
    let enable = archive_provider_command(backend.as_ref(), Some(&restored_provider), true);
    assert!(ops::configured(backend.command("router.configure", &enable)).unwrap());
    assert!(connections.access(&provider.id, None).is_ok());
    let new_setting = save_fixture_credential(backend.as_ref());
    assert!(connections.resolve(&new_setting).is_ok());
    check_external_credentials(&root, &reopened, &old_external, &secrets, false);
    let new_external = save_external_credentials(backend.as_ref());
    check_external_credentials(&root, &reopened, &new_external, &secrets, true);
    let completion = restored
        .completion
        .as_ref()
        .expect("qualified native restore result");
    assert!(matches!(completion, OperationCompletion::Succeeded {
        result: OperationResult::WorkspaceRestore { value }, ..
    } if value.schema_version.get() == current_schema && value.id == proposal.id));
    assert_eq!(storage_title(&root), "Checkpoint authorship");
    let prior = root
        .0
        .join("workspace-archives")
        .join(restored.prior.operation_id.as_str())
        .join("workspace.sqlite");
    let prior_title: String = Connection::open(prior)
        .unwrap()
        .query_row(
            "SELECT title FROM projects WHERE id='archive-project'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(prior_title, "Edit after backup");
    let native = reopened.host().runtime();
    let (bytes, _) = native
        .artifacts()
        .read_exact(
            native.store().as_ref(),
            reopened.host().user(),
            &saved.artifact,
            128,
        )
        .unwrap();
    assert_eq!(bytes, b"These are the saved bytes.");
    drop(backend);
    drop(reopened);
    let again = boot();
    check_external_credentials(&root, &again, &new_external, &secrets, true);
    assert!(
        again
            .host()
            .runtime()
            .connections()
            .unwrap()
            .resolve(&new_setting)
            .is_ok()
    );
    let backend = again.backend();
    let status = backend.workspace_archive_status().unwrap();
    assert!(
        status
            .unresolved
            .iter()
            .any(|(_, effect)| effect.operation == op)
    );
    let next = backend
        .workspace_restore_plan(
            &published,
            backend.control_epoch(),
            &Cancellation::default(),
        )
        .unwrap();
    let second = fixture::command(
        backend.as_ref(),
        "workspace.restore",
        json!({
            "backup":next.manifest,"expectedStoreId":next.store,
            "expectedRestoreEpoch":next.epoch.to_string(),"proposalId":next.id,
        }),
    );
    ops::accepted_decision(archive_command(
        backend.as_ref(),
        "workspace.restore",
        &second,
    ))
    .unwrap();
    backend
        .request_workspace_restore_shutdown(&next.id, backend.control_epoch())
        .unwrap();
    drop(backend);
    assert!(again.shutdown().is_some());

    let second_app = boot();
    let backend = second_app.backend();
    let status = backend.workspace_archive_status().unwrap();
    assert_eq!(status.restored.unwrap().epoch, restored.epoch + 1);
    let connections = second_app.host().runtime().connections().unwrap();
    assert!(matches!(
        connections.access(&provider.id, None),
        Err(AccessError::Disabled)
    ));
    assert!(matches!(
        connections.resolve(&old_setting),
        Err(SecretUnavailable::NotFound)
    ));
    assert!(matches!(
        connections.resolve(&new_setting),
        Err(SecretUnavailable::NotFound)
    ));
    assert!(matches!(
        backend.command("workspace.restore", &confirm),
        Ok(CommandReply::Recorded { replayed: true, .. })
    ));
    let (export, effect) = status
        .unresolved
        .iter()
        .find(|(_, effect)| effect.operation == op)
        .expect("a second restore from the older bundle retained the original unresolved effect");
    assert_eq!(effect.origin_epoch, proposal.epoch);
    assert!(
        backend
            .observe_archived_workspace_export(*export, &destination, backend.control_epoch())
            .unwrap()
    );
    assert!(
        !backend
            .workspace_archive_status()
            .unwrap()
            .unresolved
            .iter()
            .any(|(_, effect)| effect.operation == op)
    );
}

#[test]
fn active_migration_has_an_exact_no_change_receipt_and_native_settings_entry() {
    let _case = native_runtime_case();
    let root = Root::new("workspace-schema-check");
    let app = start(&root);
    let backend = app.backend();
    let b = backend.as_ref();
    let plan = b.workspace_migration_plan(b.control_epoch()).unwrap();
    let schema = active_checkpoint(&app);
    let migration = |version: i64| {
        fixture::command(
            b,
            "workspace.migrate",
            json!({
                "migrationManifest": plan.migration_manifest,"expectedSchemaRevision":version.to_string(),
            }),
        )
    };
    let wrong = migration(schema - 1);
    assert!(ops::command_result(archive_command(b, "workspace.migrate", &wrong)).is_err());
    let exact = migration(schema);
    let outcome = ops::command_result(archive_command(b, "workspace.migrate", &exact)).unwrap();
    assert!(matches!(outcome, OperationResult::WorkspaceMigrate{value} if !value.changed));
    assert!(matches!(
        b.command("workspace.migrate", &exact),
        Ok(CommandReply::Recorded { replayed: true, .. })
    ));

    let mut h = harness(shell(&app, &root, Script::default()), 1320.0, 1050.0);
    settle(&mut h);
    open_settings(&mut h, Page::Storage);
    click(&mut h, Role::Button, "Open Workspace backup and restore");
    assert!(has_text(&h, "Verify current migration ledger"));
    assert!(has_text(&h, "Choose backup to restore"));
}

#[test]
fn cross_profile_restore_installs_graph_capture_without_an_artifact_version() {
    use devworks_adapters::fs::artifacts::NativeArtifactFiles;
    use devworks_core::ports::files::ArtifactFiles;

    let _case = native_runtime_case();
    let source = Root::new("workspace-archive-graph-source");
    let app = start(&source);
    let bytes = b"graph-owned source bytes";
    let digest = devworks_core::fingerprint::sha256_hex(bytes);
    let generation = "graph-fixture-generation";
    let files = NativeArtifactFiles::new(&source.0, source.0.join("cache"));
    let stored = files
        .publish(
            "graph-fixture-staging",
            &mut bytes.as_slice(),
            &digest,
            bytes.len() as u64,
            None,
            generation,
        )
        .unwrap();
    let db = Connection::open(source.0.join("workspace.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute(
        "INSERT INTO repositories(id,canonical_location,revision)
        VALUES('archive-graph-repo','fixture://isolated/archive-graph',1)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO blobs(digest,relative_path,byte_count,state,generation)
         VALUES(?1,?2,?3,'Present',?4)",
        rusqlite::params![digest, stored.relative_path, bytes.len() as i64, generation],
    )
    .unwrap();
    db.execute(
        "INSERT INTO graph_source_captures(id,repository_id,unit_key,source_digest,blob_digest,blob_generation,byte_count,created_at)
         VALUES('archive-only-capture','archive-graph-repo','file.rs',?1,?1,?2,?3,1)",
        rusqlite::params![digest,generation,bytes.len() as i64],
    ).unwrap();
    drop(db);
    wait_for_screen_help(&app, &source, "code-exploration", "code-exploration");
    let export = source.dir("export");
    let backend = app.backend();
    let (op, _) = accepted_backup(&source, backend.as_ref(), &export);
    let bundle = export.join(format!("devworks-backup-{}", op.0.as_str()));
    published_backup(backend.as_ref(), &source);
    assert!(
        read_manifest(&bundle)
            .checkpoint
            .blobs
            .iter()
            .any(|blob| blob.content.sha256 == digest && blob.generation.as_str() == generation)
    );
    drop(backend);
    drop(app);

    let target = Root::new("workspace-archive-graph-target");
    let app = start(&target);
    let backend = app.backend();
    let restore = backend
        .workspace_restore_plan(&bundle, backend.control_epoch(), &Cancellation::default())
        .unwrap();
    let confirm = fixture::command(
        backend.as_ref(),
        "workspace.restore",
        json!({
            "backup":restore.manifest,"expectedStoreId":restore.store,
            "expectedRestoreEpoch":restore.epoch.to_string(),"proposalId":restore.id,
        }),
    );
    ops::accepted_decision(archive_command(
        backend.as_ref(),
        "workspace.restore",
        &confirm,
    ))
    .unwrap();
    backend
        .request_workspace_restore_shutdown(&restore.id, backend.control_epoch())
        .unwrap();
    drop(backend);
    assert!(app.shutdown().is_some());

    let reopened = start(&target);
    let store = reopened.host().runtime().store();
    let capture =
        devworks_core::ports::storage::read_snapshot(store.as_ref(), &Default::default(), |db| {
            db.graph().graph_source_capture(
                &devworks_core::protocol::Id::new("archive-only-capture").unwrap(),
            )
        })
        .unwrap()
        .expect("restored graph capture");
    assert_eq!(capture.blob_digest, digest);
    let files = NativeArtifactFiles::new(&target.0, target.0.join("cache"));
    let mut reader = files
        .open_controlled(&digest, generation, bytes.len() as u64, &mut || false)
        .unwrap();
    let mut actual = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut actual).unwrap();
    assert_eq!(actual, bytes);
}

fn stage_members(root: &Root, stage: &Id) -> Vec<String> {
    let mut names = std::fs::read_dir(root.0.join("workspace-archives").join(stage.as_str()))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn reclaimed(root: &Root, stage: &Id) {
    wait_progressing(
        root,
        "reclaiming the settled backup stage",
        || match stage_members(root, stage).as_slice() {
            [] => Ok(()),
            [only] if only == "manifest.json" => Ok(()),
            members => Err(format!("stage still holds {members:?}")),
        },
    );
}

fn settled_backup(b: &dyn Backend, root: &Root, id: &Id) -> StoredWorkspaceArchive {
    wait_progressing(root, "settling the workspace backup", || {
        let archive = b
            .workspace_archive_status()
            .unwrap()
            .current
            .filter(|archive| archive.id == *id)
            .ok_or("backup not visible")?;
        match archive.phase {
            ArchivePhase::Published | ArchivePhase::Cancelled | ArchivePhase::Failed => Ok(archive),
            phase => Err(format!("backup is {phase:?}")),
        }
    })
}

#[test]
fn settled_backups_reclaim_their_private_stages_and_keep_recovery_evidence() {
    use devworks_adapters::fs::artifacts::NativeArtifactFiles;
    use devworks_adapters::fs::workspace_archive::NativeWorkspaceArchives;
    use devworks_adapters::packages::NativePackageFiles;
    use devworks_core::ports::workspace_archive::WorkspaceArchiveFiles;

    let _case = native_runtime_case();
    let root = Root::new("workspace-archive-reclaim");
    let app = start(&root);
    let backend = app.backend();
    let b = backend.as_ref();
    let destination = root.dir("export");
    let files = NativeWorkspaceArchives::new(
        root.0.clone(),
        Arc::new(NativeArtifactFiles::new(&root.0, root.0.join("cache"))),
        Arc::new(NativePackageFiles::new(root.0.join("packages"))),
    );

    // Repeated completed backups each keep only the sealed manifest of their private copy.
    let mut published = Vec::new();
    for _ in 0..2 {
        let (op, _) = accepted_backup(&root, b, &destination);
        let record = published_backup(b, &root);
        assert_eq!(record.id, op.0);
        assert_eq!(record.stage_id, op.0);
        reclaimed(&root, &op.0);
        assert_eq!(stage_members(&root, &op.0), ["manifest.json"]);
        let export = destination.join(format!("devworks-backup-{}", op.0.as_str()));
        assert_eq!(
            read_manifest(&export),
            read_manifest(&root.0.join("workspace-archives").join(op.0.as_str()))
        );
        assert!(export.join("workspace.sqlite").is_file());
        // Restore reconciliation observes the original export from this manifest alone.
        let ArchiveAction::Backup {
            destination: folder,
            ..
        } = &record.action
        else {
            panic!("{record:?}")
        };
        let manifest = files.read_stage(&op.0).unwrap();
        assert!(
            files
                .observe_publication(folder, &op.0, &manifest, &Cancellation::default())
                .unwrap()
        );
        published.push(op.0);
    }

    // A cancellation confirmed before or during the copy settles the backup and reclaims it.
    // The cancellation can lose the race to publication; either settlement reclaims the stage.
    let (cancelled, _) = accepted_backup(&root, b, &destination);
    let _ = b.cancel_workspace_archive(&cancelled.0, 1, b.control_epoch());
    settled_backup(b, &root, &cancelled.0);
    reclaimed(&root, &cancelled.0);

    // A prepared restore keeps its complete candidate.
    let bundle = destination.join(format!("devworks-backup-{}", published[1].as_str()));
    let restore = b
        .workspace_restore_plan(&bundle, b.control_epoch(), &Cancellation::default())
        .unwrap();
    assert_eq!(restore.phase, ArchivePhase::Prepared);
    drop(backend);
    drop(app);

    // Simulate an exit after settlement but before cleanup, an export whose outcome is not
    // known, and a stage still being prepared without a record.
    let stages = root.0.join("workspace-archives");
    for stage in &published {
        std::fs::write(
            stages.join(stage.as_str()).join("workspace.sqlite"),
            b"copy",
        )
        .unwrap();
    }
    std::fs::write(
        stages.join(published[0].as_str()).join("stage-1.pending"),
        b"x",
    )
    .unwrap();
    let preparing = stages.join("preparing-stage");
    std::fs::create_dir(&preparing).unwrap();
    std::fs::write(preparing.join("workspace.sqlite"), b"copy").unwrap();
    Connection::open(root.0.join("workspace.sqlite"))
        .unwrap()
        .execute(
            "UPDATE workspace_archive_runs SET phase='Unknown',
             record_json=json_set(record_json,'$.phase','Unknown') WHERE id=?1",
            [published[1].as_str()],
        )
        .unwrap();

    let app = start(&root);
    assert_eq!(stage_members(&root, &published[0]), ["manifest.json"]);
    assert_eq!(
        stage_members(&root, &published[1]),
        ["manifest.json", "workspace.sqlite"]
    );
    assert_eq!(
        stage_members(&root, &Id::new("preparing-stage").unwrap()),
        ["workspace.sqlite"]
    );
    let candidate = stage_members(&root, &restore.stage_id);
    assert!(
        candidate.contains(&"workspace.sqlite".to_owned()),
        "{candidate:?}"
    );
    assert!(
        candidate.contains(&"manifest.json".to_owned()),
        "{candidate:?}"
    );
    drop(app);
}
