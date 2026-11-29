use devworks_core::services::knowledge::model::words;
use rusqlite::{Connection, params};
use serde::Deserialize;
use std::{
    error::Error,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

#[derive(Deserialize)]
struct Chunk {
    id: i64,
    project: u8,
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Query {
    project: u8,
    query: String,
    relevant_chunks: Vec<i64>,
}

/// Check that the native lexical tokenizer and FTS5 admit exactly the labels in each scope.
/// The installed app still owns document registration, ranking, citation and measurements.
pub(super) fn verify(case_dir: &Path, full: bool) -> Result<(), Box<dyn Error>> {
    let tiers: &[(&str, usize)] = if full {
        &[("1000", 100_000), ("10000", 250_000)]
    } else {
        &[("40", 400)]
    };
    for &(tier, expected_chunks) in tiers {
        let path = case_dir.join(tier);
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE VIRTUAL TABLE lexical USING fts5(text, tokenize='unicode61 remove_diacritics 2');
             CREATE TABLE scopes (id INTEGER PRIMARY KEY, project INTEGER NOT NULL);",
        )?;
        let chunks = File::open(path.join("chunks.jsonl"))?;
        if chunks.metadata()?.len() > 64 * 1024 * 1024 {
            return Err("retrieval inputs exceed the fixture size bound".into());
        }
        let tx = conn.transaction()?;
        {
            let mut lexical = tx.prepare("INSERT INTO lexical(rowid, text) VALUES (?1, ?2)")?;
            let mut scopes = tx.prepare("INSERT INTO scopes(id, project) VALUES (?1, ?2)")?;
            let mut rows = BufReader::new(chunks).lines();
            for _ in 0..expected_chunks {
                let chunk: Chunk = serde_json::from_str(&rows.next().ok_or("missing chunk")??)?;
                lexical.execute(params![chunk.id, chunk.text])?;
                scopes.execute(params![chunk.id, chunk.project])?;
            }
            if rows.next().is_some() {
                return Err("unexpected chunks beyond the adopted tier count".into());
            }
        }
        tx.commit()?;
        let queries: Vec<Query> = serde_json::from_reader(
            File::open(path.join("queries-and-relevance.json"))?.take(64 * 1024),
        )?;
        if queries.len() != 40 {
            return Err("unexpected number of fixture relevance queries".into());
        }
        let mut hits = conn.prepare(
            "SELECT s.id FROM lexical JOIN scopes s ON s.id = lexical.rowid
             WHERE lexical MATCH ?1 AND s.project = ?2 ORDER BY s.id",
        )?;
        for query in queries {
            let terms = words(&query.query);
            let [term] = terms.as_slice() else {
                return Err(format!(
                    "retrieval fixture query {} did not tokenize as one term",
                    query.query
                )
                .into());
            };
            let found = hits
                .query_map(params![format!("\"{term}\""), query.project], |row| {
                    row.get(0)
                })?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            if found.len() != 10 || found != query.relevant_chunks {
                return Err(format!(
                    "lexical labels disagree at tier {tier}, query {}",
                    query.query
                )
                .into());
            }
        }
    }
    Ok(())
}
