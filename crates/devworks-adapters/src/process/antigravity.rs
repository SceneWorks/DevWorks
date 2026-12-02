//! Ownership of a scoped Antigravity launch. The CONNECT proxy enforces the
//! requested authority and the resolved peer address. It does not inspect the
//! encrypted destination on a shared provider front end.

use super::stdio::OwnedStdio;
use crate::antigravity::SessionAuthority;
use crate::browser::egress_proxy::EgressProxy;
use devworks_core::kernel::egress::{AddressClass, classify};
use devworks_core::ports::browser::{BrowserFault, ConnectPolicy, RunningProxy};
use devworks_core::ports::process::ProcessError;
use devworks_core::ports::web::Resolver;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

// The official CLI's observed Cloud Code endpoints and Google's OAuth refresh
// endpoint. Do not admit an entire provider domain or an arbitrary API URL.
const PROVIDER_HOSTS: &[&str] = &[
    "cloudcode-pa.googleapis.com",
    "daily-cloudcode-pa.googleapis.com",
    "oauth2.googleapis.com",
];

struct ProviderPolicy {
    resolver: Arc<dyn Resolver>,
}

impl ConnectPolicy for ProviderPolicy {
    fn addresses(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
        if port != 443 || !PROVIDER_HOSTS.contains(&host) {
            return Err("the destination is outside Antigravity's provider scope".into());
        }
        let addrs = self
            .resolver
            .resolve(host, port, Instant::now() + Duration::from_secs(5), &[])
            .map_err(|_| "the provider destination could not be resolved".to_owned())?;
        if addrs.is_empty() || addrs.iter().any(|ip| classify(*ip) != AddressClass::Global) {
            return Err("the provider destination is not entirely public".into());
        }
        Ok(addrs)
    }
}

/// The host-owned CONNECT proxy. Stopping it closes existing tunnels as well
/// as the listener.
pub struct AntigravityEgress(EgressProxy);

impl AntigravityEgress {
    pub fn start(resolver: Arc<dyn Resolver>) -> Result<Self, BrowserFault> {
        EgressProxy::start_connect_only(Arc::new(ProviderPolicy { resolver })).map(Self)
    }

    pub fn address(&self) -> SocketAddr {
        self.0.address()
    }
}

/// Proof that the native owner confined the actual process tree to its
/// worktree, blocked direct traffic, and verified provider destination scope
/// through its mediated network path. CONNECT authority checks alone cannot
/// establish the destination of encrypted requests on shared front ends.
pub struct ScopedAntigravityLaunch {
    stdio: OwnedStdio,
    worktree: PathBuf,
    authority: Arc<dyn SessionAuthority>,
}

impl ScopedAntigravityLaunch {
    /// Fail before dispatch until the host has a qualified launcher that denies
    /// direct network access and settles its entire process tree.
    pub fn native_boundary_unavailable() -> ProcessError {
        ProcessError::EnforcementUnavailable(
            "no qualified Antigravity process and scoped-network boundary is available".into(),
        )
    }

    pub(crate) fn into_parts(self) -> (OwnedStdio, PathBuf, Arc<dyn SessionAuthority>) {
        (self.stdio, self.worktree, self.authority)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn fixture(
        stdio: OwnedStdio,
        worktree: PathBuf,
        authority: Arc<dyn SessionAuthority>,
    ) -> Self {
        Self {
            stdio,
            worktree,
            authority,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_core::ports::storage::Cancellation;
    use devworks_core::ports::web::NetFault;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    struct Answer(Vec<IpAddr>);

    impl Resolver for Answer {
        fn resolve(
            &self,
            _host: &str,
            _port: u16,
            _deadline: Instant,
            _cancel: &[Cancellation],
        ) -> Result<Vec<IpAddr>, NetFault> {
            Ok(self.0.clone())
        }
    }

    fn policy(addresses: &[&str]) -> ProviderPolicy {
        ProviderPolicy {
            resolver: Arc::new(Answer(
                addresses.iter().map(|ip| ip.parse().unwrap()).collect(),
            )),
        }
    }

    #[test]
    fn only_https_for_an_exact_provider_host_and_public_addresses_is_in_scope() {
        let public = policy(&["142.250.72.106"]);
        assert!(
            public
                .addresses("daily-cloudcode-pa.googleapis.com", 443)
                .is_ok()
        );
        assert!(public.addresses("oauth2.googleapis.com", 443).is_ok());
        for (host, port) in [
            ("cloudcode-pa.googleapis.com", 80),
            ("storage.googleapis.com", 443),
            ("cloudcode-pa.googleapis.com.example", 443),
            ("127.0.0.1", 443),
        ] {
            assert!(public.addresses(host, port).is_err());
        }
        for addresses in [
            vec![],
            vec!["142.250.72.106", "127.0.0.1"],
            vec!["169.254.169.254"],
        ] {
            assert!(
                policy(&addresses)
                    .addresses("oauth2.googleapis.com", 443)
                    .is_err()
            );
        }
    }

    #[test]
    fn hosted_proxy_denies_plain_http_and_unrelated_tls_before_dialing() {
        let proxy = AntigravityEgress::start(Arc::new(Answer(Vec::new()))).unwrap();
        assert!(proxy.address().ip().is_loopback());
        for request in [
            "GET http://oauth2.googleapis.com:443/ HTTP/1.1\r\nHost: oauth2.googleapis.com\r\n\r\n",
            "CONNECT storage.googleapis.com:443 HTTP/1.1\r\n\r\n",
        ] {
            let mut socket = TcpStream::connect(proxy.address()).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            socket.write_all(request.as_bytes()).unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 403 "), "{response}");
        }
    }
}
