//! Capture only the exact patch bytes entitled by the parent's native local review binding.
use devworks_core::{
    context::InvocationContext,
    ports::storage::{ApplicationStore, StorageError},
    protocol::provider::ArtifactRef,
    services::{artifacts::ArtifactService, reviews::FrozenLocalReview},
};
use serde_json::Value;

pub(crate) fn capture(
    store: &dyn ApplicationStore,
    artifacts: &ArtifactService,
    agent: &InvocationContext,
    input: &FrozenLocalReview,
) -> Result<Vec<(ArtifactRef, Vec<u8>, Value)>, StorageError> {
    crate::code_review::read_bound_patches(store, artifacts, agent, input)
}
