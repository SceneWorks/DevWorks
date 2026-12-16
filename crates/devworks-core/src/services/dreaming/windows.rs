//! A private cursor authorizes only an already selected window position. It carries no
//! gateway, source or mutation authority, and its signing key never enters a model prompt.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;

use crate::ports::storage::{DreamRunRow, DreamingRead, StorageError};
use crate::protocol::Id;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct WindowPosition {
    pub run: String,
    pub scope: String,
    pub tool: String,
    pub selection: String,
    pub window: String,
    pub offset: usize,
}

pub fn trail_timestamp(text: &str) -> Result<i64, StorageError> {
    text.parse::<jiff::Timestamp>()
        .map(|time| time.as_millisecond())
        .map_err(|_| StorageError::InvalidRecord("invalid work trail timestamp".into()))
}

pub fn cursor_key() -> Result<[u8; 32], StorageError> {
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|err| {
        StorageError::unavailable(
            crate::ports::storage::Unavailable::Io,
            format!("Dreaming cursor entropy: {err}"),
        )
    })?;
    Ok(key)
}

fn mac(key: &[u8; 32], payload: &[u8]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts a fixed key");
    mac.update(b"devworks-dreaming-cursor-v1\0");
    mac.update(payload);
    mac
}

pub fn sign_cursor(key: &[u8; 32], position: &WindowPosition) -> Result<String, StorageError> {
    let payload = serde_json::to_vec(position)
        .map_err(|_| StorageError::InvalidRecord("invalid Dreaming cursor position".into()))?;
    let tag = mac(key, &payload).finalize().into_bytes();
    Ok(format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(payload),
        URL_SAFE_NO_PAD.encode(tag)
    ))
}

pub fn verify_cursor(
    key: &[u8; 32],
    cursor: &str,
    run: &str,
    scope: &str,
    tool: &str,
) -> Result<WindowPosition, StorageError> {
    let position = decoded_cursor(key, cursor)?;
    if position.run != run || position.scope != scope || position.tool != tool {
        return Err(StorageError::CursorExpired);
    }
    Ok(position)
}

/// Restore a signed cursor only along the owner’s surviving continuation lineage.
pub fn verify_owned_cursor(
    repo: &dyn DreamingRead,
    run: &DreamRunRow,
    tool: &str,
    cursor: &str,
) -> Result<WindowPosition, StorageError> {
    let key = run
        .checkpoint
        .as_ref()
        .and_then(|checkpoint| checkpoint.cursor_key.as_ref())
        .ok_or(StorageError::CursorExpired)?;
    let position = decoded_cursor(key, cursor)?;
    if position.scope != run.scope.key() || position.tool != tool {
        return Err(StorageError::CursorExpired);
    }
    if position.run == run.id.as_str() {
        return Ok(position);
    }
    let mut previous = run.continued_from.clone();
    while let Some(id) = previous {
        let parent = repo
            .dream_run(&id)?
            .filter(|parent| parent.scope == run.scope)
            .ok_or(StorageError::CursorExpired)?;
        if parent.id.as_str() == position.run {
            return Ok(position);
        }
        previous = parent.continued_from;
    }
    Err(StorageError::CursorExpired)
}

/// Reuse a provider call's receipt when an observed round resumes on a child run.
pub fn action_in_lineage(
    repo: &dyn DreamingRead,
    run: &DreamRunRow,
    action: &Id,
) -> Result<Option<crate::ports::storage::DreamActionRow>, StorageError> {
    if let Some(receipt) = repo.dream_action(&run.id, action)? {
        return Ok(Some(receipt));
    }
    let mut next = run.continued_from.clone();
    while let Some(id) = next {
        let row = repo
            .dream_run(&id)?
            .filter(|row| row.scope == run.scope)
            .ok_or(StorageError::ViewUnavailable)?;
        if let Some(receipt) = repo.dream_action(&id, action)? {
            return Ok(Some(receipt));
        }
        next = row.continued_from;
    }
    Ok(None)
}

/// Verify the prerequisite of a resumed native call against the original decision.
pub fn guarded_action_matches(
    repo: &dyn DreamingRead,
    run: &DreamRunRow,
    action: &Id,
    request: &Id,
    full_read: Option<&Value>,
) -> Result<bool, StorageError> {
    Ok(
        action_in_lineage(repo, run, action)?.is_some_and(|receipt| {
            let action = receipt.action;
            action["guardedDecision"]["request"].as_str() == Some(request.as_str())
                && action["result"].get("error").is_none()
                && full_read.is_none_or(|args| trail_matches(&action, args))
        }),
    )
}
fn trail_matches(action: &Value, args: &Value) -> bool {
    action["tool"] == "dream_work_trail"
        && args["detail"] == "full"
        && args["expected_hash"]
            .as_str()
            .is_some_and(|s| s.len() == 64)
        && args["id"].is_string()
        && args["kind"].is_string()
        && args.get("cursor").is_none()
        && action["result"]["items"].as_array().is_some_and(|items| {
            items.iter().any(|i| {
                i["kind"] == args["kind"]
                    && i["id"] == args["id"]
                    && i["content_hash"] == args["expected_hash"]
            })
        })
}
pub fn prior_action(
    repo: &dyn DreamingRead,
    run: &DreamRunRow,
    index: i64,
) -> Result<crate::ports::storage::DreamActionRow, StorageError> {
    let mut next: Option<Id> = Some(run.id.clone());
    while let Some(id) = next {
        let row = repo
            .dream_run(&id)?
            .filter(|row| row.scope == run.scope)
            .ok_or(StorageError::ViewUnavailable)?;
        if let Some(action) = repo
            .dream_actions(&id, index.checked_add(1), 1)?
            .into_iter()
            .find(|action| action.position == index)
        {
            return Ok(action);
        }
        next = row.continued_from;
    }
    Err(StorageError::ViewUnavailable)
}

/// Project, repository and published view that authorized a retained graph result.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DreamGraphView {
    pub project: crate::protocol::ProjectId,
    pub repository: Id,
    pub view: Id,
}

impl DreamGraphView {
    pub(crate) fn member(
        &self,
        read: &dyn crate::ports::storage::ProjectRead,
    ) -> Result<bool, StorageError> {
        Ok(read
            .repository_projects(&self.repository)?
            .contains(&self.project)
            && read
                .repository(&self.repository)?
                .is_some_and(|r| r.lifecycle == "Active"))
    }
    pub(crate) fn published(
        &self,
        read: &dyn crate::ports::storage::IndexRead,
    ) -> Result<bool, StorageError> {
        Ok(read
            .published(&self.repository)?
            .is_some_and(|p| p.view_id == self.view))
    }
}
pub fn graph_views_current(
    tx: &mut dyn crate::ports::storage::WriteTransaction,
    views: &std::collections::HashSet<DreamGraphView>,
) -> Result<bool, StorageError> {
    for view in views {
        if !view.member(tx.projects())? || !view.published(tx.indexing())? {
            return Ok(false);
        }
    }
    Ok(true)
}
/// A historical fragment can refer to another fragment. Follow the immutable action
/// chain to the original result before authorizing its bytes.
pub fn receipt_graph_views(
    repo: &dyn DreamingRead,
    row: &DreamRunRow,
    receipt: &crate::ports::storage::DreamActionRow,
) -> Result<std::collections::HashSet<DreamGraphView>, StorageError> {
    let mut owned;
    let mut current = receipt;
    let mut seen = std::collections::BTreeSet::new();
    while current.action["tool"] == "dream_read_prior"
        && current.action["result"].get("error").is_none()
    {
        let index = current.action["arguments"]["action_index"]
            .as_i64()
            .ok_or(StorageError::ViewUnavailable)?;
        if !seen.insert(index) {
            return Err(StorageError::ViewUnavailable);
        }
        owned = prior_action(repo, row, index)?;
        current = &owned;
    }
    let mut views = std::collections::HashSet::new();
    let data = &current.action["result"];
    if data.get("error").is_some() {
        return Ok(views);
    }
    let mut add =
        |repository: &serde_json::Value, view: &serde_json::Value| -> Result<(), StorageError> {
            views.insert(DreamGraphView {
                project: row
                    .scope
                    .project()
                    .cloned()
                    .ok_or(StorageError::ScopeDenied)?,
                repository: serde_json::from_value(repository.clone())
                    .map_err(|_| StorageError::ViewUnavailable)?,
                view: serde_json::from_value(view.clone())
                    .map_err(|_| StorageError::ViewUnavailable)?,
            });
            Ok(())
        };
    match current.action["tool"].as_str() {
        Some("dream_read_source") => add(
            &data["view"]["snapshot"]["repositoryId"],
            &data["view"]["viewId"],
        )?,
        Some("dream_search_graph") => {
            for node in data["items"]
                .as_array()
                .ok_or(StorageError::ViewUnavailable)?
            {
                add(&node["repositoryId"], &node["viewId"])?;
            }
        }
        _ => {}
    }
    Ok(views)
}

fn decoded_cursor(key: &[u8; 32], cursor: &str) -> Result<WindowPosition, StorageError> {
    if cursor.len() > 4096 {
        return Err(StorageError::CursorExpired);
    }
    let (payload, tag) = cursor.split_once('.').ok_or(StorageError::CursorExpired)?;
    let payload = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| StorageError::CursorExpired)?;
    let tag = URL_SAFE_NO_PAD
        .decode(tag)
        .map_err(|_| StorageError::CursorExpired)?;
    mac(key, &payload)
        .verify_slice(&tag)
        .map_err(|_| StorageError::CursorExpired)?;
    let position: WindowPosition =
        serde_json::from_slice(&payload).map_err(|_| StorageError::CursorExpired)?;
    Ok(position)
}

/// Read a bounded exact JSON substring, using the recorded UTF-16 offset convention.
/// The byte limit applies to the escaped JSON string so multibyte and control text stay bounded.
pub fn json_fragment(
    raw: &str,
    offset: usize,
    limit: usize,
) -> Result<(String, Option<usize>), StorageError> {
    let mut chars = raw.char_indices().peekable();
    let mut position = 0;
    while position < offset {
        let (_, ch) = chars.next().ok_or(StorageError::CursorExpired)?;
        position += ch.len_utf16();
    }
    if position != offset || limit < 6 {
        return Err(StorageError::CursorExpired);
    }
    let start = chars.peek().map_or(raw.len(), |(index, _)| *index);
    let mut next = offset;
    let mut used: usize = 0;
    let mut end = start;
    while let Some(&(index, ch)) = chars.peek() {
        let encoded_byte_count = match ch {
            '\\' | '"' | '\n' | '\r' | '\t' | '\u{0008}' | '\u{000c}' => 2,
            '\u{0000}'..='\u{001f}' => 6,
            _ => ch.len_utf8(),
        };
        used += encoded_byte_count;
        if used > limit {
            break;
        }
        chars.next();
        end = index + ch.len_utf8();
        next += ch.len_utf16();
    }
    Ok((
        raw[start..end].to_owned(),
        (end < raw.len()).then_some(next),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_requires_the_exact_run_scope_tool_and_authentication_tag() {
        let point = WindowPosition {
            run: "run-a".into(),
            scope: "project:a".into(),
            tool: "dream_read".into(),
            selection: "active".into(),
            window: "frozen-1".into(),
            offset: 17,
        };
        let key = [12; 32];
        let token = sign_cursor(&key, &point).unwrap();
        assert_eq!(
            verify_cursor(&key, &token, &point.run, &point.scope, &point.tool).unwrap(),
            point
        );
        assert!(verify_cursor(&key, &token, "run-b", &point.scope, &point.tool).is_err());
        assert!(verify_cursor(&key, &token, &point.run, "project:b", &point.tool).is_err());
        assert!(
            verify_cursor(&key, &token, &point.run, &point.scope, "dream_review_queue").is_err()
        );
        assert!(verify_cursor(&[13; 32], &token, &point.run, &point.scope, &point.tool).is_err());
    }

    #[test]
    fn fragments_round_trip_exact_multibyte_json() {
        let data = r#"{"description":"繁🦀é🌿"}"#;
        let mut result = String::new();
        let mut offset = Some(0);
        while let Some(next) = offset {
            let (text, following) = json_fragment(data, next, 7).unwrap();
            result.push_str(&text);
            offset = following;
        }
        assert!(json_fragment("a🦀z", 2, 12).is_err());
        assert_eq!(json_fragment("a🦀z", 3, 12).unwrap(), ("z".into(), None));
        assert_eq!(result, data);
    }
}

#[cfg(test)]
mod guarded_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn guarded_trail_requires_exact_kind_id_and_hash() {
        let hash = "a".repeat(64);
        let item = json!({"tool":"dream_work_trail","result":{"items":[{"kind":"item","id":"a","content_hash":hash}]}});
        let mut args = json!({"kind":"item","id":"a","expected_hash":hash,"detail":"full"});
        assert!(trail_matches(&item, &args));
        args["id"] = json!("b");
        assert!(!trail_matches(&item, &args));
    }
}
