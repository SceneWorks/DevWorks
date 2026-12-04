//! Host-owned file effects for an authenticated runtime's tool bridge.
//! Pathnames are relative to the checkout recorded by the Git owner.
use devworks_core::authority::reads::{ReadRefusal, ReadRoot};

pub const MAX_CHECKOUT_FILE_BYTES: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum CheckoutError {
    OutsideScope,
    TooLarge,
    Read(ReadRefusal),
    Unavailable,
    /// Publication was attempted and requires reconciliation before retry.
    Uncertain,
}

pub struct HostedCheckout {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    root: ReadRoot,
}

impl HostedCheckout {
    pub fn new(root: ReadRoot) -> Self {
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let _ = root;
        Self {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            root,
        }
    }

    pub fn write(&self, relative: &str, bytes: &[u8]) -> Result<(), CheckoutError> {
        self.write_checked(relative, bytes, || true)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod native;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl HostedCheckout {
    pub fn read(&self, _relative: &str) -> Result<Vec<u8>, CheckoutError> {
        Err(CheckoutError::Unavailable)
    }

    pub fn write_checked(
        &self,
        _relative: &str,
        _bytes: &[u8],
        _before_publish: impl FnOnce() -> bool,
    ) -> Result<(), CheckoutError> {
        Err(CheckoutError::Unavailable)
    }
}
