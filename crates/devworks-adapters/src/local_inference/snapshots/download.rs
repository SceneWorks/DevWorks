use std::io::Read;
use std::time::{Duration, Instant};

use devworks_core::kernel::egress::{self, Admission, Outgoing};
use devworks_core::ports::storage::Cancellation;
use devworks_core::ports::web::{HopTransport, Resolver};

use super::{Snapshot, SnapshotError, check_cancel};
use crate::local_inference::catalog::SnapshotFile;
use crate::web::{resolve::SystemResolver, transport::NativeTransport};

pub(super) trait Download: Send + Sync {
    fn open(
        &self,
        snapshot: &Snapshot,
        file: &SnapshotFile,
        cancel: &[Cancellation],
    ) -> Result<Box<dyn Read + Send>, SnapshotError>;
}

#[derive(Default)]
pub(super) struct HubDownload {
    resolver: SystemResolver,
    transport: NativeTransport,
}

impl Download for HubDownload {
    fn open(
        &self,
        snapshot: &Snapshot,
        file: &SnapshotFile,
        cancel: &[Cancellation],
    ) -> Result<Box<dyn Read + Send>, SnapshotError> {
        download(&self.resolver, &self.transport, snapshot, file, cancel)
    }
}

fn hub_host(url: &url::Url) -> bool {
    let Some(host) = url.domain() else {
        return false;
    };
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && (host == "huggingface.co"
            || host.ends_with(".huggingface.co")
            || host.ends_with(".hf.co"))
}

fn download(
    resolver: &dyn Resolver,
    transport: &dyn HopTransport,
    snapshot: &Snapshot,
    file: &SnapshotFile,
    cancel: &[Cancellation],
) -> Result<Box<dyn Read + Send>, SnapshotError> {
    const MAX_REDIRECTS: usize = 6;
    let url = format!(
        "https://huggingface.co/{}/resolve/{}/{}",
        snapshot.artifact.repository, snapshot.artifact.revision, file.repository_path
    );
    let failed = |why| SnapshotError::Download(format!("{} ({why})", file.repository_path));
    let mut url = egress::parse(&url).map_err(|_| failed("invalid pinned URL"))?;
    // Some shards are several GB. Give the complete file one deadline across all its hops.
    let deadline = Instant::now() + Duration::from_secs(8 * 60 * 60);
    let outgoing = Outgoing {
        method: "GET",
        body: &[],
        deadline,
        cancel: cancel.to_vec(),
        user_agent: concat!("DevWorks/", env!("CARGO_PKG_VERSION")),
        accept: "application/octet-stream",
        headers: &[],
    };
    for hop in 0..=MAX_REDIRECTS {
        check_cancel(cancel)?;
        if !hub_host(&url) {
            return Err(failed("download host is outside the Hugging Face network"));
        }
        let Admission::Allowed { addrs, .. } =
            egress::admit_destination(resolver, &url, 443, false, deadline, cancel)
        else {
            check_cancel(cancel)?;
            return Err(failed("download address was refused or unavailable"));
        };
        let response = match egress::send(transport, &url, 443, &addrs, &outgoing, &mut |_, _| {}) {
            Ok(response) => response,
            Err(_) => {
                check_cancel(cancel)?;
                return Err(failed("network transfer could not start"));
            }
        };
        match response.status {
            200 => {
                if response
                    .header("content-length")
                    .is_some_and(|length| length.parse::<u64>() != Ok(file.bytes))
                {
                    return Err(failed("response length does not match the manifest"));
                }
                return Ok(response.body);
            }
            301 | 302 | 303 | 307 | 308 if hop < MAX_REDIRECTS => {
                let target = response
                    .header("location")
                    .ok_or_else(|| failed("missing redirect destination"))?;
                url = egress::join(&url, target)
                    .map_err(|_| failed("invalid redirect destination"))?;
            }
            301 | 302 | 303 | 307 | 308 => return Err(failed("too many redirects")),
            _ => return Err(failed("the server did not return the complete pinned file")),
        }
    }
    Err(failed("too many redirects"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Mutex;

    use devworks_core::ports::web::{HopRequest, HopResponse, NetFault};

    struct Addresses(bool);
    impl Resolver for Addresses {
        fn resolve(
            &self,
            host: &str,
            _: u16,
            _: Instant,
            _: &[Cancellation],
        ) -> Result<Vec<IpAddr>, NetFault> {
            Ok(if host == "cdn-lfs.hf.co" && self.0 {
                vec![Ipv4Addr::LOCALHOST.into()]
            } else {
                vec![Ipv4Addr::new(1, 1, 1, 1).into()]
            })
        }
    }

    struct Hops {
        redirect: &'static str,
        seen: Mutex<Vec<String>>,
    }

    impl HopTransport for Hops {
        fn get(&self, request: &HopRequest<'_>) -> Result<HopResponse, NetFault> {
            assert!(request.headers.is_empty());
            self.seen
                .lock()
                .unwrap()
                .push(format!("{}{}", request.host_header, request.target));
            if request.host_header == "huggingface.co" {
                Ok(HopResponse {
                    status: 302,
                    headers: vec![("location".into(), self.redirect.into())],
                    body: Box::new(Cursor::new(Vec::new())),
                })
            } else {
                Ok(HopResponse {
                    status: 200,
                    headers: vec![("content-length".into(), "2".into())],
                    body: Box::new(Cursor::new(b"{}".to_vec())),
                })
            }
        }
    }

    #[test]
    fn transfers_only_the_selected_pinned_file_with_no_credentials() {
        let snapshot = crate::local_inference::catalog::snapshot_fixture();
        let file = &snapshot.files[0];
        let hops = Hops {
            redirect: "https://cdn-lfs.hf.co/signed/path?signature=fixture",
            seen: Mutex::new(Vec::new()),
        };
        let mut body = download(&Addresses(false), &hops, &snapshot, file, &[]).unwrap();
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"{}");
        assert_eq!(
            hops.seen.into_inner().unwrap(),
            [
                format!(
                    "huggingface.co/{}/resolve/{}/q4/config.json",
                    snapshot.artifact.repository, snapshot.artifact.revision
                ),
                "cdn-lfs.hf.co/signed/path?signature=fixture".to_owned(),
            ],
        );
    }

    #[test]
    fn redirects_refuse_private_addresses_and_unrelated_origins() {
        for (redirect, private) in [
            ("https://cdn-lfs.hf.co/private", true),
            ("https://huggingface.co.example.com/public", false),
            ("http://cdn-lfs.hf.co/public", false),
        ] {
            let snapshot = crate::local_inference::catalog::snapshot_fixture();
            let hops = Hops {
                redirect,
                seen: Mutex::new(Vec::new()),
            };
            assert!(
                download(
                    &Addresses(private),
                    &hops,
                    &snapshot,
                    &snapshot.files[0],
                    &[]
                )
                .is_err()
            );
            assert_eq!(hops.seen.into_inner().unwrap().len(), 1);
        }
    }
}
