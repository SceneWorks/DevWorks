//! Arm64 macOS provider process. The Keychain exception belongs to the signed CLI
//! and its native helper. Model-visible tools execute through DevWorks, outside it.
use super::{ClaudeCodeHost, ClaudeError, ClaudeSessionOptions, PinnedClaudeBinary};
use crate::browser::egress_proxy::EgressProxy;
use crate::process::NativeProcessHost;
use crate::web::resolve::SystemResolver;
use devworks_core::locks::LockExt;
use devworks_core::ports::browser::{ConnectPolicy, RunningProxy};
use devworks_core::ports::process::{Probe, ProcessHost, ProcessSpec};
use devworks_core::ports::web::Resolver;
use devworks_core::services::process::OwnedProcess;
use devworks_core::services::web::egress::{AddressClass, classify};
use std::ffi::{CStr, OsString};
use std::net::IpAddr;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const PROFILE: &str = r#"
(version 1)
(allow default)
(deny network*)
(allow network-outbound (remote ip (param "PROXY")))
(deny file-read*)
(deny file-write*)
(deny process-exec*)
(deny mach-lookup)
(deny lsopen)
(deny appleevent-send)
(deny signal)
(allow signal (target same-sandbox))

; dyld needs the literal root inode. Directory metadata permits path resolution.
(allow file-read* (literal "/"))
(allow file-read-metadata (vnode-type DIRECTORY))
(allow file-read*
  (subpath "/System") (subpath "/usr/lib") (subpath "/private/etc")
  (subpath "/usr/share") (literal "/dev/null") (literal "/dev/urandom")
  (literal "/usr/bin/security") (literal (param "CLI"))
  (literal (param "KEYCHAIN")) (subpath (param "PROFILE"))
  (subpath (param "SCRATCH")) (literal (param "CHECKOUT")))
(allow file-write* (subpath (param "PROFILE")) (subpath (param "SCRATCH")))
(allow process-exec* (literal (param "CLI")) (literal "/usr/bin/security"))
(allow mach-lookup
  (global-name "com.apple.securityd.xpc")
  (global-name "com.apple.SecurityServer")
  (global-name "com.apple.securityd")
  (global-name "com.apple.logd")
  (global-name "com.apple.coreservices.launchservicesd")
  (global-name "com.apple.system.opendirectoryd.libinfo")
  (global-name "com.apple.system.opendirectoryd.membership")
  (global-name "com.apple.bsd.dirhelper"))
"#;

struct AnthropicEgress;

impl ConnectPolicy for AnthropicEgress {
    fn addresses(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
        if port != 443
            || !matches!(
                host,
                "api.anthropic.com" | "claude.ai" | "platform.claude.com"
            )
        {
            return Err("not a first-party Claude HTTPS endpoint".into());
        }
        let addresses = SystemResolver
            .resolve(host, port, Instant::now() + Duration::from_secs(5), &[])
            .map_err(|_| "Claude endpoint resolution failed".to_owned())?;
        if addresses.is_empty()
            || addresses
                .iter()
                .any(|ip| classify(*ip) != AddressClass::Global)
        {
            return Err("Claude endpoint did not resolve only to public addresses".into());
        }
        Ok(addresses)
    }
}

type FundingGuard =
    dyn Fn(&ClaudeSessionOptions, &OwnedProcess, &str) -> Result<(), ClaudeError> + Send + Sync;

/// One launch of the pinned runtime, with a dedicated egress proxy and private scratch.
pub struct MacClaudeProcessHost {
    binary: Arc<PinnedClaudeBinary>,
    home: PathBuf,
    user: String,
    profile: PathBuf,
    keychain: PathBuf,
    scratch: TempDir,
    proxy: Mutex<EgressProxy>,
    prepared: AtomicBool,
    sealed: AtomicBool,
    funding: Box<FundingGuard>,
}

impl MacClaudeProcessHost {
    pub fn new<F>(
        binary: Arc<PinnedClaudeBinary>,
        profile: &Path,
        scratch_parent: &Path,
        funding: F,
    ) -> Result<Self, ClaudeError>
    where
        F: Fn(&ClaudeSessionOptions, &OwnedProcess, &str) -> Result<(), ClaudeError>
            + Send
            + Sync
            + 'static,
    {
        let (uid, user, home) = account()?;
        let profile = canonical(profile)?;
        let private = |path: &Path| match std::fs::metadata(path) {
            Ok(info) => info.is_dir() && info.uid() == uid && info.mode() & 0o077 == 0,
            Err(_) => false,
        };
        if !private(&profile) || !private(scratch_parent) {
            return Err(ClaudeError::LaunchRefused);
        }
        let keychain = canonical(&home.join("Library/Keychains/login.keychain-db"))?;
        if home.starts_with(&profile)
            || keychain.starts_with(&profile)
            || binary.path().starts_with(&profile)
            || [".claude", ".config", "Library/Keychains"]
                .iter()
                .any(|path| profile.starts_with(home.join(path)))
        {
            return Err(ClaudeError::LaunchRefused);
        }
        let info = std::fs::metadata(&keychain).map_err(|_| ClaudeError::Unavailable)?;
        if !info.is_file() || info.uid() != uid || info.mode() & 0o022 != 0 {
            return Err(ClaudeError::LaunchRefused);
        }
        let scratch = tempfile::Builder::new()
            .prefix("claude-provider-")
            .tempdir_in(canonical(scratch_parent)?)
            .map_err(|_| ClaudeError::Unavailable)?;
        let proxy =
            EgressProxy::start(Arc::new(AnthropicEgress)).map_err(|_| ClaudeError::Unavailable)?;
        Ok(Self {
            binary,
            home,
            user,
            profile,
            keychain,
            scratch,
            proxy: Mutex::new(proxy),
            prepared: AtomicBool::new(false),
            sealed: AtomicBool::new(false),
            funding: Box::new(funding),
        })
    }
}

impl ClaudeCodeHost for MacClaudeProcessHost {
    fn prepare(
        &self,
        options: &ClaudeSessionOptions,
        runtime_args: &[String],
    ) -> Result<ProcessSpec, ClaudeError> {
        // Native built-in tools would execute in the process that can see the Keychain.
        if !options.tools.is_empty() || self.sealed.load(Ordering::Acquire) {
            return Err(ClaudeError::LaunchRefused);
        }
        let checkout = canonical(&options.worktree)?;
        let scratch = self.scratch.path();
        let binary = self.binary.path();
        if checkout != options.worktree
            || !checkout.is_dir()
            || [binary, scratch, &self.profile, &self.keychain]
                .iter()
                .any(|path| path.starts_with(&checkout) || checkout.starts_with(path))
        {
            return Err(ClaudeError::LaunchRefused);
        }
        let proxy_port = self.proxy.locked().address().port();
        let mut argv = vec!["/usr/bin/sandbox-exec".into()];
        for (key, value) in [
            ("CLI", binary),
            ("PROFILE", self.profile.as_path()),
            ("KEYCHAIN", self.keychain.as_path()),
            ("SCRATCH", scratch),
            ("CHECKOUT", checkout.as_path()),
        ] {
            argv.extend(["-D".into(), format!("{key}={}", path_text(value)?)]);
        }
        argv.extend([
            "-D".into(),
            format!("PROXY=localhost:{proxy_port}"),
            "-p".into(),
            PROFILE.into(),
            path_text(binary)?.into(),
        ]);
        argv.extend_from_slice(runtime_args);
        let proxy = format!("http://127.0.0.1:{proxy_port}");
        let mut spec = ProcessSpec::new(&argv).ok_or(ClaudeError::InvalidOptions)?;
        spec.cwd = Some(checkout);
        spec.clear_env = true;
        spec.env = [
            ("CI", "1".into()),
            ("HOME", path_text(&self.home)?.into()),
            ("USER", self.user.clone()),
            ("PATH", "/usr/bin:/bin".into()),
            ("TMPDIR", path_text(scratch)?.into()),
            ("CLAUDE_CODE_TMPDIR", path_text(scratch)?.into()),
            ("CLAUDE_CONFIG_DIR", path_text(&self.profile)?.into()),
            ("HTTP_PROXY", proxy.clone()),
            ("HTTPS_PROXY", proxy),
            (
                "CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL",
                "1".into(),
            ),
            ("CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK", "1".into()),
            ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1".into()),
            ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1".into()),
            ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1".into()),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value))
        .collect();
        if self.prepared.swap(true, Ordering::AcqRel) {
            return Err(ClaudeError::Busy);
        }
        Ok(spec)
    }

    fn requires_live_usage(&self) -> bool {
        true
    }

    fn admit_turn(
        &self,
        options: &ClaudeSessionOptions,
        process: &OwnedProcess,
        reported_plan: &str,
    ) -> Result<(), ClaudeError> {
        if !self.prepared.load(Ordering::Acquire)
            || self.sealed.load(Ordering::Acquire)
            || process.identity.group != Some(i64::from(process.identity.pid))
            || NativeProcessHost.probe(&process.identity) != Probe::Alive
        {
            return Err(ClaudeError::UnverifiedFunding);
        }
        (self.funding)(options, process, reported_plan)
    }

    fn verify_stop(&self, options: &ClaudeSessionOptions, process: &OwnedProcess) -> bool {
        self.sealed.store(true, Ordering::Release);
        self.proxy.locked().seal();
        // No model-controlled command, child tool process or OS launch service was
        // available. The signed CLI's only helper is the system Keychain executable.
        self.prepared.load(Ordering::Acquire)
            && options.tools.is_empty()
            && process.identity.group == Some(i64::from(process.identity.pid))
            && NativeProcessHost.probe(&process.identity) == Probe::Gone
    }
}

fn path_text(path: &Path) -> Result<&str, ClaudeError> {
    path.to_str().ok_or(ClaudeError::InvalidOptions)
}

fn canonical(path: &Path) -> Result<PathBuf, ClaudeError> {
    let actual = path.canonicalize().map_err(|_| ClaudeError::Unavailable)?;
    if path != actual {
        return Err(ClaudeError::LaunchRefused);
    }
    Ok(actual)
}

fn account() -> Result<(u32, String, PathBuf), ClaudeError> {
    // SAFETY: getuid has no input, memory, or mutation.
    let uid = unsafe { libc::getuid() };
    let mut record = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buffer = [0u8; 16 * 1024];
    // SAFETY: both output pointers and the buffer are writable and stay alive through
    // the call and the subsequent copies from the returned passwd record.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            record.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if status != 0 || result.is_null() {
        return Err(ClaudeError::Unavailable);
    }
    // SAFETY: successful getpwuid_r returned pointers to NUL-terminated strings in
    // buffer, and both fields are copied before the buffer goes out of scope.
    let (user, home) = unsafe {
        let record = &*result;
        (
            CStr::from_ptr(record.pw_name).to_str().map(str::to_owned),
            OsString::from_vec(CStr::from_ptr(record.pw_dir).to_bytes().to_vec()),
        )
    };
    Ok((
        uid,
        user.map_err(|_| ClaudeError::Unavailable)?,
        canonical(Path::new(&home))?,
    ))
}
