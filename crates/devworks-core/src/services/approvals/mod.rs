//! Exact human decisions over source-owned proposals and closed, currently qualified commands.
//! Settings and feature plans retain their own business rules. Approval never clears pauses,
//! closes readiness findings generically, or supplies authority for an unqualified capability.
mod model;
pub(crate) use model::{generic as generic_approval_view, scope_digest};
pub mod owner_preview;
pub mod requests;
pub(crate) mod review_evidence;

use crate::admission::DecodedRequest;
use crate::context::InvocationContext;
use crate::ports::Preparation;
use crate::ports::storage::{ConfigScope, WriteTransaction};
use crate::protocol::Id;
use crate::services::kernel::Failure;
use serde_json::Value;

/// Actual owner-derived contents and the source-generation fence reviewed by the person.
#[derive(Clone, Debug, PartialEq)]
pub struct OwnerPreview {
    pub scope: ConfigScope,
    pub target_id: Id,
    pub target_revision: i64,
    pub summary: String,
    pub reviewed: Value,
    pub binding: Value,
}

/// Only an actual business owner attests its current target, safety and effective contents.
/// Preparation must not publish/quiesce/install or execute the proposed effect. Validation
/// reuses owner rules inside the deciding transaction; actual dispatch runs them again.
pub trait SavedOperationOwners: Send + Sync {
    fn supports(&self, operation: &str) -> bool;
    /// Whether a refused agent call of `operation` may be held as an approval. A person's own
    /// operation is decided by that person, so its owner says no.
    fn holdable(&self, _operation: &str) -> bool {
        true
    }
    fn decide_source(
        &self,
        _tx: &mut dyn WriteTransaction,
        _human: &InvocationContext,
        _request: &DecodedRequest,
        _preview: &OwnerPreview,
        _approve: bool,
    ) -> Result<(), Failure> {
        Ok(())
    }

    fn prepare(
        &self,
        ctx: &InvocationContext,
        request: &DecodedRequest,
        env: &Preparation<'_>,
    ) -> Result<OwnerPreview, Failure>;
    fn validate(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        request: &DecodedRequest,
        preview: &OwnerPreview,
    ) -> Result<(), Failure>;
}
pub mod disclosure;
pub mod held;
pub mod hosted_permission;
mod replay;
mod review_queue;
mod service;
mod writes;
pub use replay::{ApprovedCommand, ResumePreparation};
pub(crate) use replay::{restore_source_context, save_context, save_source_context};
pub use service::{ApprovalCatalog, ApprovalService, OPERATIONS};
pub(crate) use service::{prepare_authority, validate_authority};

pub(crate) use writes::authority_binding;
pub use writes::stage_saved;
pub(crate) fn prepared_commit_matches(
    prepared: &crate::ports::Prepared,
    manifest: &serde_json::Value,
) -> bool {
    prepared
        .get::<service::PreparedOwner>()
        .is_some_and(|owner| &owner.preview.binding["commitManifest"] == manifest)
}

/// Canonical digest for a source-typed risk proposal; saved operations use requests::decode().fingerprint.
pub fn content_digest(content: &crate::protocol::records::ApprovalContent) -> String {
    model::hash(&serde_json::to_value(content).expect("typed approval content"))
}
