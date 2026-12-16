//! The structured reply offered by the native Home composer.
use crate::protocol::{Revision, provider::SchemaRef};
use serde_json::{Value, json};

pub const SCHEMA_ID: &str = "devworks.chat/reply";

pub fn document() -> Value {
    json!({
        "type": "object",
        "properties": {"reply": {"type": "string"}},
        "required": ["reply"],
        "additionalProperties": false
    })
}

pub fn reference() -> SchemaRef {
    let canonical = crate::jcs::canonicalize(&document()).expect("static reply schema");
    SchemaRef {
        schema_id: SCHEMA_ID
            .to_owned()
            .try_into()
            .expect("static reply schema ID"),
        revision: Revision::new(1).expect("static reply schema revision"),
        sha256: crate::fingerprint::sha256_hex(canonical.as_bytes())
            .try_into()
            .expect("SHA-256 digest"),
    }
}
