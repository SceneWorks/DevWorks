//! Upgrade profiles from installers that assigned different versions to the same SQL.
use super::{
    MIGRATIONS, Meta, Migration, ledger, matches_catalogue, read_meta, user_version,
    verify_reconciled_schema,
};
use crate::storage::sqlite::conn::db;
use devworks_core::ports::storage::{AppliedMigration, StorageError};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};

const APPLICATION_AND_DOCUMENTS: [usize; 10] = [79, 80, 81, 82, 71, 72, 73, 74, 75, 76];
pub(super) const TRANSITION_TARGET: usize = 82;

#[derive(PartialEq, Eq)]
pub(super) struct Lineage {
    prefix: usize,
    destinations: Vec<usize>,
}

impl Lineage {
    /// The actual catalogue of the source profile. Archive attestation replays this SQL
    /// independently so the digest still describes the source, before any upgrade.
    pub(super) fn catalogue(&self) -> Vec<Migration> {
        let mut catalogue = MIGRATIONS[..self.prefix].to_vec();
        catalogue.extend(
            self.destinations
                .iter()
                .enumerate()
                .map(|(index, &target)| {
                    let version = (self.prefix + index + 1) as i64;
                    let minimum_reader = match target {
                        69 | 70 => version,
                        79 => 66,
                        _ => 68,
                    };
                    Migration {
                        version,
                        minimum_reader,
                        minimum_writer: version,
                        ..MIGRATIONS[target - 1]
                    }
                }),
        );
        catalogue
    }

    fn missing<'a>(
        &'a self,
        target: &'a [Migration],
    ) -> impl Iterator<Item = &'a Migration> + Clone {
        target[self.prefix..TRANSITION_TARGET]
            .iter()
            .enumerate()
            .filter_map(|(offset, migration)| {
                let version = self.prefix + offset + 1;
                (!self.destinations.contains(&version)).then_some(migration)
            })
    }
}

pub(super) fn identify(
    migrations: &[Migration],
    meta: &Meta,
    applied: &[AppliedMigration],
    sqlite_version: i64,
) -> Option<Lineage> {
    if migrations.get(TRANSITION_TARGET - 1)?.version != TRANSITION_TARGET as i64
        || (meta.schema_version, meta.minimum_writer) != (sqlite_version, sqlite_version)
    {
        return None;
    }
    let version = usize::try_from(sqlite_version).ok()?;
    let identify_source = |prefix, destinations: Vec<usize>| {
        let lineage = Lineage {
            prefix,
            destinations,
        };
        let source = lineage.catalogue();
        (source.last()?.minimum_reader == meta.minimum_reader
            && matches_catalogue(applied.get(prefix..)?, &source[prefix..])
            && matches_catalogue(&applied[..prefix], &source[..prefix]))
        .then_some(lineage)
    };
    match version {
        // DW-62 committed transfers and analysis separately. An interrupted upgrade
        // can therefore have transfers at 77 without analysis at 78.
        77 | 78 => {
            let mut versions = APPLICATION_AND_DOCUMENTS.to_vec();
            versions.extend([77, 67].into_iter().take(version - 76));
            if let Some(signed) = identify_source(66, versions) {
                return Some(signed);
            }
        }
        // The combined test installer used the F12 prefix, then added both watcher migrations.
        // Also admit its exact one-watcher prefix after an interrupted install.
        79 | 80 => {
            let mut versions = APPLICATION_AND_DOCUMENTS.to_vec();
            versions.extend([69, 70].into_iter().take(version - 78));
            if let Some(combined) = identify_source(68, versions) {
                return Some(combined);
            }
        }
        _ => {}
    }
    if (69..=79).contains(&version) {
        // The current F12 branch uses the same app entries at 69–72, documents at 73–78,
        // and transfers at 79. Its prefixes and the combined installer's first 78 agree.
        let versions = APPLICATION_AND_DOCUMENTS
            .into_iter()
            .chain([77])
            .take(version - 68)
            .collect();
        if let Some(feature) = identify_source(68, versions) {
            return Some(feature);
        }
    }
    if (67..=76).contains(&version) {
        // Earlier signed app candidates can contain any complete prefix of this suffix.
        return identify_source(66, APPLICATION_AND_DOCUMENTS[..version - 66].to_vec());
    }
    None
}

pub(super) fn reconcile(
    conn: &Connection,
    migrations: &[Migration],
    lineage: Lineage,
    now_ms: i64,
    app_build: &str,
) -> Result<i64, StorageError> {
    let rebuilds_tables = lineage.missing(migrations).any(|m| m.rebuilds_tables);
    if rebuilds_tables {
        // SQLite ignores this PRAGMA inside the write transaction.
        db(conn.pragma_update(None, "foreign_keys", false))?;
    }
    let outcome = (|| {
        let tx = db(Transaction::new_unchecked(
            conn,
            TransactionBehavior::Immediate,
        ))?;
        let meta = read_meta(&tx)?.ok_or_else(lineage_changed)?;
        if identify(migrations, &meta, &ledger(&tx)?, user_version(&tx)?).as_ref() != Some(&lineage)
        {
            return Err(lineage_changed());
        }
        // Old and new ordinals overlap, and some move down. Temporarily shift the exact
        // recognized suffix above both catalogues, leaving its timestamps and builds intact.
        const PARKED: i64 = 1_000_000;
        db(tx.execute(
            "UPDATE schema_migrations SET version=version+?1 WHERE version>?2",
            params![PARKED, lineage.prefix as i64],
        ))?;
        for (source, &version) in lineage.catalogue()[lineage.prefix..]
            .iter()
            .zip(&lineage.destinations)
        {
            let target = &migrations[version - 1];
            let checksum = source.checksum();
            if target.version != version as i64 || target.checksum() != checksum {
                return Err(lineage_changed());
            }
            let moved = db(tx.execute(
                "UPDATE schema_migrations SET version=?1 WHERE version=?2 AND checksum=?3",
                params![target.version, source.version + PARKED, checksum],
            ))?;
            if moved != 1 {
                return Err(lineage_changed());
            }
        }
        for migration in lineage.missing(migrations) {
            db(tx.execute_batch(migration.sql))?;
            db(tx.execute(
                "INSERT INTO schema_migrations(version,checksum,applied_at,app_build)
                 VALUES(?1,?2,?3,?4)",
                params![migration.version, migration.checksum(), now_ms, app_build],
            ))?;
        }
        let target = &migrations[..TRANSITION_TARGET];
        let latest = &target[TRANSITION_TARGET - 1];
        db(tx.execute(
            "UPDATE store_meta SET schema_version=?1,minimum_reader=?2,minimum_writer=?3
             WHERE singleton=1",
            params![latest.version, latest.minimum_reader, latest.minimum_writer],
        ))?;
        db(tx.pragma_update(None, "user_version", latest.version))?;
        if !matches_catalogue(&ledger(&tx)?, target) {
            return Err(lineage_changed());
        }
        verify_reconciled_schema(&tx, target)?;
        db(tx.commit())?;
        Ok(latest.version)
    })();
    if rebuilds_tables {
        let restored = db(conn.pragma_update(None, "foreign_keys", true));
        let version = outcome?;
        restored?;
        return Ok(version);
    }
    outcome
}

fn lineage_changed() -> StorageError {
    StorageError::IncompatibleSchema(
        "installer migration ledger changed before reconciliation".into(),
    )
}
