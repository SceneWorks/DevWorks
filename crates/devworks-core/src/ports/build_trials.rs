//! Host-only process boundary for native build trials. The child sees a framed stdio
//! protocol, never a profile path, artifact reader, provider connection or grading state.
use crate::ports::storage::Cancellation;
use crate::protocol::provider::Digest;
use std::{future::Future, pin::Pin};

/// The native build identity is fixed at compile time.
pub(crate) const HOST_OS: &str = std::env::consts::OS;
pub(crate) const HOST_ARCH: &str = std::env::consts::ARCH;

pub type BoundaryReply<'a, T> = Pin<Box<dyn Future<Output = Result<T, &'static str>> + Send + 'a>>;

pub trait ConfinedProcess: Send {
    /// Exchange one bounded JSON frame. None reads the initial worker handshake.
    fn exchange(&mut self, frame: Option<Vec<u8>>) -> BoundaryReply<'_, Vec<u8>>;
    /// Deliver the final host frame and require clean exit. Drop must terminate the tree.
    fn finish(self: Box<Self>, frame: Vec<u8>) -> BoundaryReply<'static, ()>;
}
pub struct ConfinedImage {
    pub executable: Digest,
    /// Measurement of the native isolation policy and exact mounted dependencies.
    pub environment: Digest,
    pub process: Box<dyn ConfinedProcess>,
}
pub trait ExecutionBoundary: Send + Sync {
    /// Identity of the host-owned policy implementation, bound before the experiment.
    fn policy(&self) -> Digest;
    /// Qualify the enforced native profile, verify the immutable opened image and execute
    /// only those bytes. Unsupported machines or failed canaries must refuse.
    fn open(&self, bytes: Box<[u8]>, cancel: Cancellation) -> BoundaryReply<'_, ConfinedImage>;
}
