//! Serialize through the same typed results and revision checks as the native gateway.
use devworks_core::{
    protocol::{
        CommandId, CorrelationId, Counter, Id, Protocol, QueryId, ReadStamp, Receipt, RetryAdvice,
        Revision, StoreId,
        results::{
            DomainCommandReply, DomainDecision, DomainQueryReply, OperationResult,
            validate_command_reply,
        },
        support::{BoundedList, BoundedText, Check, DomainErrorCode, DomainFault, Revisioned},
    },
    registry::{Mode, SchemaRevision},
};
use serde_json::{Value, json};

pub(super) struct Reply<'a> {
    pub operation: &'a str,
    pub mode: Mode,
    pub revision: SchemaRevision,
    pub id: &'a str,
    pub digest: &'a str,
    pub sequence: u16,
    pub time: i64,
}
impl Reply<'_> {
    pub fn project(self, value: Result<Value, &str>, no_change: bool) -> Result<Value, String> {
        let id = Id::new(self.id)?;
        let protocol = Protocol::Draft1;
        let result = match value {
            Ok(value) => {
                let mut result: OperationResult =
                    serde_json::from_value(json!({"kind":self.operation,"value":value}))
                        .map_err(|e| e.to_string())?;
                result.check()?;
                result.retain_revision(self.revision.0);
                result.check_revision(self.revision.0)?;
                Ok(result)
            }
            Err(reason) => Err(DomainFault {
                code: match reason {
                    "read-only trial" | "tool scope denied" | "resource unavailable" => {
                        DomainErrorCode::PermissionDenied
                    }
                    "unknown process" | "file unavailable" | "artifact unavailable" => {
                        DomainErrorCode::NotFound
                    }
                    "invalid lease" | "invalid idempotency key" | "invalid artifact cursor" => {
                        DomainErrorCode::InvalidArgument
                    }
                    "unknown page cursor" => DomainErrorCode::CursorExpired,
                    _ => DomainErrorCode::Conflict,
                },
                retry: RetryAdvice::RefreshAndNewRequest,
                correlation_id: CorrelationId(id.clone()),
                target_kind: Some(BoundedText(reason.into())),
                target_id: None,
                revision_dimension: None,
                expected_revision: None,
                current_revision: None,
                blocker_ids: BoundedList(vec![]),
                diagnostic_id: None,
            }),
        };
        let reply = if self.mode == Mode::Query {
            let query_id = QueryId(id);
            let reply = match result {
                Ok(result) => DomainQueryReply::Result {
                    protocol,
                    query_id,
                    stamp: ReadStamp {
                        store_id: StoreId(Id::new("trial")?),
                        restore_epoch: Counter::new(0)?,
                        sequence: Counter::new(self.sequence.into())?,
                        policy_revision: Revision::new(1)?,
                        scope_revision: Revision::new(1)?,
                    },
                    result,
                },
                Err(fault) => DomainQueryReply::Rejected {
                    protocol,
                    query_id,
                    fault,
                },
            };
            reply.validate()?;
            serde_json::to_value(reply)
        } else {
            let decision = match result {
                Ok(result) if no_change => DomainDecision::NoChange { result },
                Ok(result) => DomainDecision::Applied { result },
                Err(fault) => DomainDecision::Refused { fault },
            };
            let reply = DomainCommandReply::Recorded {
                protocol,
                replayed: false,
                receipt: Receipt {
                    command_id: CommandId(id),
                    committed_sequence: Revision::new(self.sequence.into())?,
                    accepted_at_ms: Counter::new(self.time)?,
                    request_digest: self.digest.into(),
                    operation_id: None,
                    decision,
                },
            };
            validate_command_reply(&reply)?;
            serde_json::to_value(reply)
        };
        reply.map_err(|e| e.to_string())
    }
}
