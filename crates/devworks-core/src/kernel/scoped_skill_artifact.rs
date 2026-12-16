//! The synthetic version namespace and history representation for scoped skill text.
use crate::{
    fingerprint::sha256_hex, ports::storage::StorageError, protocol::provider::ArtifactRef,
};

pub(crate) const VERSION_PREFIX: &str = "skopt-";

pub(crate) const UNAVAILABLE: &str =
    "Skill text is unavailable in the current scope. Recorded reply SHA-256: ";

/// Save a historical tool result in the logical head without copying the scoped body.
/// The native result artifact remains immutable. An eligible request restores exactly
/// the recorded range and verifies its hash, including the original result envelope.
pub fn history_text(text: String) -> Result<String, StorageError> {
    if !text.contains(VERSION_PREFIX) {
        return Ok(text);
    }
    let Some(mut reply) = scoped_body_reply(&text) else {
        return Ok(text);
    };
    let hash = sha256_hex(text.as_bytes());
    let Some((_, _, _, body)) = body_fields(&mut reply) else {
        return Ok(text);
    };
    body.0 = format!("{UNAVAILABLE}{hash}");
    serde_json::to_string(&reply).map_err(|_| StorageError::ViewUnavailable)
}

type ReadReply = crate::protocol::results::DomainQueryReply;
pub(crate) fn body_fields(
    reply: &mut ReadReply,
) -> Option<(
    &ArtifactRef,
    usize,
    usize,
    &mut crate::protocol::support::Content,
)> {
    use crate::protocol::{records::ArtifactReadContent, results::OperationResult};
    let ReadReply::Result {
        result:
            OperationResult::ArtifactsRead {
                value:
                    ArtifactReadContent::Text {
                        artifact,
                        first_byte,
                        next_byte,
                        content,
                        ..
                    },
            },
        ..
    } = reply
    else {
        return None;
    };
    artifact
        .version_id
        .as_str()
        .starts_with(VERSION_PREFIX)
        .then_some((
            artifact,
            usize::try_from(first_byte.get()).ok()?,
            usize::try_from(next_byte.get()).ok()?,
            content,
        ))
}
pub(crate) fn scoped_body_reply(text: &str) -> Option<ReadReply> {
    let mut reply = serde_json::from_str(text).ok()?;
    body_fields(&mut reply)?;
    Some(reply)
}
