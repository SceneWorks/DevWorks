use super::*;

// A bounded provider response may exceed the SQLite row limit after JSON escaping.
const MAX_ENCODED: usize = 8 * 1024 * 1024;
const MAX_CHUNKS: usize = MAX_ENCODED / (64 * 1024 - 3) + 1;

pub(super) fn write_evidence(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    campaign: &Id,
    key: String,
    body: Value,
) -> Result<(), StorageError> {
    let encoded = serde_json::to_string(&body).map_err(|_| invalid("managed evidence encoding"))?;
    if encoded.len() <= 1024 * 1024 {
        return put(tx, project, campaign, key, body);
    }
    if encoded.len() > MAX_ENCODED {
        return Err(invalid("managed evidence exceeds bound"));
    }
    let chunks = evidence_chunks(&encoded);
    let header = json!({"managedChunks":chunks.len(),"sha256":sha256_hex(encoded.as_bytes())});
    for (i, chunk) in chunks.into_iter().enumerate() {
        put(
            tx,
            project,
            campaign,
            format!("{key}/chunk/{i}"),
            Value::String(chunk),
        )?;
    }
    put(tx, project, campaign, key, header)
}

pub(super) fn read_evidence(
    read: &dyn EvalRead,
    project: &ProjectId,
    campaign: &Id,
    key: &str,
) -> Result<Option<Value>, StorageError> {
    let Some(row) = read.eval_evidence(project, campaign, key)? else {
        return Ok(None);
    };
    let Some(n) = row.get("managedChunks") else {
        return Ok(Some(row));
    };
    let count = n
        .as_u64()
        .filter(|n| (1..=MAX_CHUNKS as u64).contains(n))
        .ok_or_else(|| invalid("managed evidence chunk count"))?;
    let mut encoded = String::new();
    for i in 0..count {
        let Some(Value::String(chunk)) =
            read.eval_evidence(project, campaign, &format!("{key}/chunk/{i}"))?
        else {
            return Err(invalid("missing managed evidence chunk"));
        };
        if chunk.len() > 64 * 1024 || encoded.len() + chunk.len() > MAX_ENCODED {
            return Err(invalid("managed evidence chunk size"));
        }
        encoded.push_str(&chunk);
    }
    if row["sha256"] != sha256_hex(encoded.as_bytes()) {
        return Err(invalid("managed evidence digest"));
    }
    serde_json::from_str(&encoded)
        .map(Some)
        .map_err(|_| invalid("managed evidence encoding"))
}
