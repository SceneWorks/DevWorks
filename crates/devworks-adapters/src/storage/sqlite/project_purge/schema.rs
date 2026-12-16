//! Reject unreviewed persistent owning shapes before preparing any deletion authority.
use super::super::conn::db;
use devworks_core::fingerprint::sha256_hex;
use devworks_core::ports::storage::StorageError;
use rusqlite::Connection;

type Definitions = Vec<(String, String, String, Option<String>)>;

/// SHA-256 of the persistent schema (every `main.sqlite_schema` row) whose ownership the project
/// purge policy documents under `project_purge/policy/` were reviewed
/// against. A test rebuilds that schema from `MIGRATIONS` and fails when it no longer matches, so
/// any schema change, including a new column on an existing table, needs a deliberate policy
/// review before purge accepts it.
///
/// Review notes for changes without their own policy document: migration 48 rebuilds
/// session_context_epochs to add MembershipHandoff to its reason constraint; it adds no table or
/// ownership edge, and its rows keep their session owner. Migration 50 adds watchers and
/// watcher_events, both owned by their project (schema50 extension); a watcher outside any
/// project is never a candidate. Migration 51 rebuilds watchers to add probe and timer sources;
/// it adds no table or ownership edge. Migration 52 drops thirty tables no build wrote, with
/// their policy rows and purge branches; rebuilds feature_plans and transcript_chunks without the
/// two always-NULL columns that referenced dropped tables, adding no ownership edge; and adds the
/// operations_capability_state index. Planner statistics tables (`sqlite_stat*`, created by the
/// `PRAGMA optimize` that clean shutdown runs) hold no project rows and are not part of the digest.
/// Migration 53 rebuilds watchers (match and file columns) and watcher_events (several events per
/// watcher, match_count); both keep their project owner and add no table or ownership edge, and a
/// project's purge still removes all of their rows. Migration 54 adds read indexes (usage
/// attempts, origins and router requests by time, open attempt balances, live allocation
/// claims, work items by status); four tally columns on knowledge_claims with the triggers that
/// keep them current from knowledge_deliveries, knowledge_lesson_events and
/// knowledge_challenges, which only update the claim those rows already belong to; and moves
/// each outgoing MCP server's catalog into its own configuration_revisions namespace in the same
/// scope. It adds no table or ownership edge: the tallies are columns of their claim, and the
/// catalogs are configuration rows of the scope that already owns the server. Migration 55 adds
/// two partial indexes, owned_process_root_unsettled and owned_containers_root_agent_work; it
/// adds no table, column or ownership edge, and both tables keep their purge policy. Migration 56
/// adds the nullable default_ref column to repository_sources; the row keeps its owner, and the
/// migration adds no table or ownership edge. Migration 57 drops session_usage and
/// job_run_usage, with their policy rows, after copying their items into usage_origins; adds
/// usage_origins.committed_seq, four usage_origins indexes and the recreated update trigger.
/// usage_origins keeps its project owner (`project_id`), so a project's purge removes the copied
/// rows with it, and adds no table or ownership edge. Migration 58 adds graph_view_links and
/// graph_view_link_sets (schema58 extension): derived rows of an overlay index view, preserved
/// with every other repository index row; they hold no project rows and add no ownership edge.
/// Migration 59 adds the partial index graph_edges_target_qualified on graph_edges; it adds no
/// table, column or ownership edge, and graph_edges keeps its purge policy. Migration 60 adds the
/// graph_nodes_by_id index and the partial graph_nodes_project_directory index on graph_nodes; it
/// adds no table, column or ownership edge, and graph_nodes keeps its purge policy. Migration 61
/// adds graph_view_unresolved (schema61 extension), a derived count per one-layer index view,
/// preserved with every other repository index row, and the partial graph_edges_named_repository
/// index; they hold no project rows and add no ownership edge. Migration 62 adds
/// instruction_revision_lessons (schema62 extension), the links from a skill or role revision to
/// the lessons it came from. A link follows both of its ends: it is deleted with a project when
/// the revision is the project's (a project skill, or a draft confined to the project) or the
/// lesson is (a claim of the project), and it is never a candidate otherwise. It adds one
/// foreign key to instruction_revisions and one to knowledge_claims, and no other table changes.
/// Migration 63 adds file scan progress to watchers. The watcher retains its existing project
/// and session ownership. The new column adds no reference to another row.
/// Migration 64 adds one decision policy column on the globally owned model and a workspace
/// cursor. Migration 65 adds an automatic-claim flag and replaces an allocation uniqueness index
/// without changing claim ownership. Migration 66 adds an independent cursor and an automatic
/// routing source linked to its owning session. The linked input artifact follows the ordinary
/// project artifact ownership and the operation journal follows its existing scope.
/// Migration 67 adds analysis_runs and its four indexes. Project runs follow their recorded
/// scope key. Workspace runs and ordinary repository index views keep their independent ownership.
/// Migration 68 adds database_sensitive_policies. Rules follow the workspace or shared schema
/// source. Project purge removes only the project's existing access to that shared source.
/// Migration 69 rebuilds watchers to bind a GitHub source and preserves their existing project
/// and session owners. The source is an observation selector and adds no ownership reference.
/// Migration 70 gives watchers external process and direct child identities. The owning
/// project and session are retained unchanged.
/// Migration 71 adds retrieval preferences and three per-version document index tables. The
/// document lineage propagates from the managed artifact version to its extraction and text.
/// Explicit version tombstones remove derived rows, and project purge classifies each row.
/// Migration 72 adds a published lexical row per extracted block. It is classified through
/// that block's retained version. FTS5 segments follow the projection and are maintained
/// by the virtual table when a canonical lexical row changes.
/// Migrations 73 and 74 add derivative embedding runs, vectors, and vision units and keys.
/// Each follows its exact extraction or version and has a separate ownership entry.
/// Migration 75 indexes existing embedding preparation rows and keeps the publication time on
/// the exact document index version. Both tables retain their existing purge policies, so a
/// retained document keeps its publication time after its previous owner's events are purged.
/// Migration 76 adds scoped Dreaming settings, immutable instruction revisions and run and
/// action records, plus scoped source observations. A project's settings and runs belong to
/// that project; action evidence follows
/// its parent run. Workspace/base records remain independent.
/// Migration 77 adds document transfer proposals. Their custody follows both participating
/// projects and the retained artifact, as recorded in the document-transfers policy. It uses
/// plain foreign keys so the guarded purge deletes every reviewed row explicitly.
/// Migration 78 adds knowledge_claim_vectors (schema78 extension): the rebuildable vector of a
/// claim's text follows its claim (claim_id in ownedClaims), so a project's purge removes the
/// vectors of its claims and keeps every other. It adds one foreign key to knowledge_claims
/// and one to the shared embedding_spaces row, which it does not own; a row without a vector
/// records an unusable provider vector. It also adds the partial expression index
/// artifacts_knowledge_embedding_input on artifacts (no table, column or ownership edge); the
/// Host KnowledgeEmbeddingInput artifacts it finds are deleted with the project's claims
/// (ownedKnowledgeInferenceArtifacts).
/// Migration 79 adds workspace-owned import configurations and run history, and project-owned
/// mappings and retry rows. Purge selects both project-owned tables by their mapped project.
/// Migration 80 adds workspace-owned retention previews, a diagnostics retention generation
/// and lookup indexes. It adds no project ownership edge.
/// Migration 81 adds workspace archive grants, proposals and restore history. The archived
/// effect and receipt evidence has no foreign key to an active project.
/// Migration 82 adds workspace-owned update discovery and approval state.
/// Migration 83 rebuilds instructions to admit the eval suite kind, with the same columns and
/// indexes. A suite is always a workspace item; a project-confined suite draft is owned through
/// the existing confined_project_id like a confined skill draft, so the same purge rule applies.
/// Migration 84 admits workspace package suites and keeps the same instruction item,
/// revision and artifact ownership. A package suite row cannot carry project confinement.
/// Migration 85 adds immutable MCP command reports, which follow their recorded project
/// (schema85 extension). The partial source and completion indexes change no ownership. Report deletion
/// uses the same reviewed project-purge permit as native session reports.
/// Migration 86 stores rubric manifests, votes and human calibration labels, all owned by the
/// recorded project. The calibration index adds no ownership edge.
/// Migration 87 indexes recorded reports and suite execution intents by project, suite and time.
/// Both report tables and the operation journal retain their existing row ownership and purge policy.
/// Migration 88 binds the external agent and its opaque runtime session on the owning project
/// session and gives the binding a unique provider/session index. It adds turn and event rows
/// owned by that session. Purge redacts the binding
/// and removes the per-turn evidence before removing the session.
/// Migration 89 keeps the final native permission disposition in its existing project-owned
/// approval row. No new owner or reference is introduced. Purge removes it with the approval.
/// Migration 90 keeps scope verification and an optional checkout witness on the existing
/// process row. A scoped checkout belongs to the process's recorded project, checked at launch;
/// the process still follows project_id, and the lookup index adds no ownership.
/// Migration 92 adds host-owned local model registrations. They reference no project rows,
/// and project purge preserves them as independent workspace configuration.
/// Migration 93 widens the workspace router's model and connection discriminants. It retains
/// the same columns, references, indexes and embedding triggers. A credential-free local row
/// belongs to workspace configuration, so project purge preserves it.
/// Migration 95 projects workspace snapshots into the existing shared router catalog.
/// A protected route belongs to its session. A spent disclosure follows its approval, and
/// an attempt's publication witness follows that usage attempt. The replacement pin table
/// retains its session selector. No project owns the installed snapshot files.
pub(super) const REVIEWED_SCHEMA_SHA256: &str =
    "3e294a92b53db7c4b9a519d7691b4dcb30d86f4ba0a67f4cb3e7c7546a6c21a1";

fn definitions(conn: &Connection) -> Result<Definitions, StorageError> {
    let mut statement = db(conn.prepare(
        "SELECT type,name,tbl_name,sql FROM main.sqlite_schema WHERE name NOT LIKE 'sqlite_stat%' \
         ORDER BY type,name,tbl_name",
    ))?;
    db(statement.query_map([], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    }))?
    .map(db)
    .collect()
}

fn schema_digest(conn: &Connection) -> Result<String, StorageError> {
    let encoded = serde_json::to_string(&definitions(conn)?)
        .map_err(|_| StorageError::IncompatibleSchema("cannot encode the store schema".into()))?;
    Ok(sha256_hex(encoded.as_bytes()))
}

pub(super) fn verify(conn: &Connection) -> Result<(), StorageError> {
    // A later build must extend the ownership policy deliberately, rather than blessing a newly
    // migrated owning table or column merely because it is in MIGRATIONS.
    if schema_digest(conn)? != REVIEWED_SCHEMA_SHA256 {
        return Err(StorageError::IncompatibleSchema(
            "project purge requires the exact reviewed persistent schema".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::super::migrations::MIGRATIONS;
    use super::*;

    #[test]
    fn reviewed_schema_digest_matches_the_migrated_reference_schema() {
        // An empty reference, never a user store. Rebuild migrations can drop their empty parent
        // tables; the live purge keeps foreign keys on.
        let reference = Connection::open_in_memory().unwrap();
        super::super::guard::register(&reference, false).unwrap();
        for migration in MIGRATIONS {
            reference.execute_batch(migration.sql).unwrap();
        }
        let actual = schema_digest(&reference).unwrap();
        assert_eq!(
            actual, REVIEWED_SCHEMA_SHA256,
            "the schema built from MIGRATIONS changed, so project purge refuses every store. \
             Review each new or changed table, column, index and trigger against the purge \
             ownership policy (project_purge/policy/ and the policy \
             documents loaded in project_purge/classification.rs), add a policy document for any \
             new owning shape, then set REVIEWED_SCHEMA_SHA256 in \
             crates/devworks-adapters/src/storage/sqlite/project_purge/schema.rs to {actual}."
        );
    }

    #[test]
    fn schema_baseline_lists_only_tables_columns_foreign_keys_and_triggers_the_migrated_schema_has()
    {
        // schema-baseline.json is the frozen schema 35 inventory that every later policy
        // document extends. Later migrations add to the schema, so the baseline may list fewer
        // entries than the migrated schema, but it must not list a table, column, foreign key or
        // trigger a migration dropped.
        let reference = Connection::open_in_memory().unwrap();
        super::super::guard::register(&reference, false).unwrap();
        for migration in MIGRATIONS {
            reference.execute_batch(migration.sql).unwrap();
        }
        let baseline: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/storage/sqlite/project_purge/policy/schema-baseline.json"
        )))
        .unwrap();
        let mut stale = Vec::new();
        for table in baseline["tables"].as_array().unwrap() {
            let name = table["name"].as_str().unwrap();
            let live: std::collections::BTreeSet<String> = reference
                .prepare(&format!("SELECT name FROM pragma_table_xinfo('{name}')"))
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            if live.is_empty() {
                stale.push(format!("table {name}"));
                continue;
            }
            for column in table["columns"].as_array().unwrap() {
                let column = column.as_str().unwrap();
                if !live.contains(column) {
                    stale.push(format!("column {name}.{column}"));
                }
            }
            for key in table["foreignKeys"].as_array().unwrap() {
                let from = key["from"].as_str().unwrap();
                let target = key["target"].as_str().unwrap();
                let target_exists: i64 = reference
                    .query_row(
                        "SELECT count(*) FROM main.sqlite_schema WHERE type='table' AND name=?1",
                        [target],
                        |row| row.get(0),
                    )
                    .unwrap();
                if target_exists == 0 || !live.contains(from) {
                    stale.push(format!("foreign key {name}.{from} -> {target}"));
                }
            }
        }
        for trigger in baseline["triggers"].as_array().unwrap() {
            let name = trigger["name"].as_str().unwrap();
            let exists: i64 = reference
                .query_row(
                    "SELECT count(*) FROM main.sqlite_schema WHERE type='trigger' AND name=?1",
                    [name],
                    |row| row.get(0),
                )
                .unwrap();
            if exists == 0 {
                stale.push(format!("trigger {name}"));
            }
        }
        assert!(
            stale.is_empty(),
            "schema-baseline.json lists schema objects the migrations dropped; remove them from \
             crates/devworks-adapters/src/storage/sqlite/project_purge/policy/schema-baseline.json: {stale:#?}"
        );
    }
}
