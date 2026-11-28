//! One bounded remount of a hung or missing SMB volume, for `dev-host check` on macOS.
//!
//! The Macs keep their root (`/Volumes/Work/dev-host`) and their `required_mount`s
//! (`/Volumes/Models`) on NAS shares, and a share that drops on sleep, an idle disconnect or a
//! network change used to fail every CI job in the runner's job-started hook. When the check
//! fails with a [`Fault`] (a probe under `/Volumes/<name>` hung, or the volume is not mounted),
//! [`recover`] tries, once per volume and within [`RECOVERY_TIMEOUT`] in all:
//!
//! 1. Read the mount table. A volume that is still listed gets [`LIVENESS_TIMEOUT`] to answer;
//!    if it does, nothing is unmounted (a slow NAS is not a dead one, and another job may be
//!    using the share) and the check simply runs again.
//! 2. A listed volume that does not answer is force-unmounted (`diskutil unmount force`).
//! 3. The share is mounted again with this host's own account (E15: never as guest), from the
//!    source named in [`SOURCES_FILE`] or, failing that, the source the mount table showed.
//!    The password comes from the login keychain, as for a Finder mount; no credential is ever
//!    passed or stored by dev-host, and a source that names no account, the guest account or a
//!    password is refused.
//! 4. The new mount must be in the mount table at the same mount point, authenticated. For the
//!    root's volume, dev-host then waits for the `.dev-host-root` marker.
//! 5. The full check runs again. Only its pass counts: the marker, the "device differs from the
//!    system volume" check, `hosts/<host>/` and every `required_mount`.
//!
//! A failure after that reads as the check's own message followed by what the remount tried
//! and why it failed. Recoveries on one Mac are serialized by a lock file next to
//! [`SOURCES_FILE`], so two runners never remount the same share at once.
//!
//! The decisions ([`plan`], [`choose_source`], [`verify_mounted`], [`recover`]) are pure over
//! the [`MountSystem`] trait; [`SystemMounts`] is the real macOS implementation.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::check::{CHECK_TIMEOUT, Failure, Fault, MARKER};

/// The most time a recovery may take after the first check failed, the re-run check included.
pub const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a volume still in the mount table gets to answer before it counts as hung.
pub const LIVENESS_TIMEOUT: Duration = Duration::from_secs(5);

/// How long reading the mount table may take.
const TABLE_TIMEOUT: Duration = Duration::from_secs(5);

/// The optional per-host file naming each volume's SMB source, one
/// `<mount point> = smb://<account>@<server>/<share>` per line (`#` starts a comment). It lives
/// on the local disk, in `$HOME/.local/share/dev-host/`, because the root's own `dev-host.conf`
/// is on the share that has dropped. It never holds a password.
pub const SOURCES_FILE: &str = "remount.conf";

/// An SMB share and the account that mounts it, as `//<account>@<server>/<share>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmbSource {
    account: String,
    server: String,
    share: String,
}

impl SmbSource {
    /// Reads `smb://account@server/share` or `//account@server/share` (the mount table's
    /// spelling). Refuses a source with no account or the guest account (E15), and one that
    /// carries a password: the password belongs in the login keychain. Errors never repeat the
    /// text, so a password typed into the file never reaches a log.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let rest = text
            .strip_prefix("smb://")
            .or_else(|| text.strip_prefix("//"))
            .ok_or("it is not an SMB source (expected smb://<account>@<server>/<share>)")?;
        let (authority, share) = rest
            .split_once('/')
            .ok_or("it names no share (expected smb://<account>@<server>/<share>)")?;
        let share = share.trim_end_matches('/');
        let Some((user, server)) = authority.rsplit_once('@') else {
            return Err(
                "it names no account, so it would mount as guest, which E15 forbids".to_owned(),
            );
        };
        let (account, password) = match user.split_once(':') {
            Some((account, password)) => (account, password),
            None => (user, ""),
        };
        if account.is_empty() || account.eq_ignore_ascii_case("guest") {
            return Err("it is a guest mount, which E15 forbids".to_owned());
        }
        if !password.is_empty() {
            return Err(
                "it carries a password; keep the password in the login keychain instead".to_owned(),
            );
        }
        if server.is_empty() || share.is_empty() {
            return Err("it names no server or no share".to_owned());
        }
        let plain = |part: &str| {
            !part
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '\\')
        };
        if ![account, server, share].into_iter().all(plain) {
            return Err("it holds a space, quote, backslash or control character".to_owned());
        }
        Ok(Self {
            account: account.to_owned(),
            server: server.to_owned(),
            share: share.to_owned(),
        })
    }

    /// `//account@server/share`, for `mount_smbfs`.
    pub fn spec(&self) -> String {
        format!("//{}@{}/{}", self.account, self.server, self.share)
    }

    /// `smb://account@server/share`, for a Finder-style (NetFS) mount.
    pub fn url(&self) -> String {
        format!("smb://{}@{}/{}", self.account, self.server, self.share)
    }

    /// Whether `other` names the same share, whatever the account. The server is not compared:
    /// one NAS shows up as `Tower`, `Tower.local` or `Tower._smb._tcp.local` depending on how
    /// it was reached.
    fn same_share(&self, other: &Self) -> bool {
        self.share.eq_ignore_ascii_case(&other.share)
    }
}

/// One line of the mount table: `<source> on <mount point> (<type>, <options>)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    pub source: String,
    pub mount_point: PathBuf,
    pub fs_type: String,
}

/// Parses `mount` output. Lines that do not fit the format are skipped.
pub fn parse_mount_table(text: &str) -> Vec<MountEntry> {
    text.lines()
        .filter_map(|line| {
            let (head, options) = line.trim_end().rsplit_once(" (")?;
            let (source, mount_point) = head.split_once(" on ")?;
            let fs_type = options.trim_end_matches(')').split(',').next()?.trim();
            Some(MountEntry {
                source: source.to_owned(),
                mount_point: PathBuf::from(mount_point),
                fs_type: fs_type.to_owned(),
            })
        })
        .collect()
}

/// Parses [`SOURCES_FILE`]: `<mount point> = <source>` lines, blank lines and `#` comments.
/// The sources are checked when used, so one bad line only stops its own volume's remount.
pub fn parse_sources(text: &str) -> Result<Vec<(PathBuf, String)>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((mount_point, source)) = line.split_once('=') else {
            return Err(format!(
                "line {}: expected <mount point> = smb://<account>@<server>/<share>",
                n + 1
            ));
        };
        let mount_point = PathBuf::from(mount_point.trim());
        // `has_root`, not `is_absolute`: these are macOS paths, also when parsed in tests on
        // Windows.
        if !mount_point.has_root() {
            return Err(format!("line {}: the mount point is not absolute", n + 1));
        }
        out.push((mount_point, source.trim().to_owned()));
    }
    Ok(out)
}

/// What the mount table and a short probe say about a volume that failed the check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Live {
    /// Not in the mount table: the share dropped.
    Absent,
    /// In the mount table and answering now: it was only slow.
    Responsive,
    /// In the mount table but not answering: the mount is hung or dead.
    Unresponsive,
}

/// One step of a recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// `diskutil unmount force <volume>`.
    ForceUnmount,
    /// Mount the share at the volume's mount point.
    Mount(SmbSource),
}

/// The steps for a volume: nothing when it answers again, a remount when it is gone, and a
/// force-unmount first when it is listed but dead. A source is needed only for a remount.
pub fn plan(live: Live, source: Result<SmbSource, String>) -> Result<Vec<Step>, String> {
    Ok(match live {
        Live::Responsive => Vec::new(),
        Live::Absent => vec![Step::Mount(source?)],
        Live::Unresponsive => vec![Step::ForceUnmount, Step::Mount(source?)],
    })
}

/// The source to remount `volume` from: the one [`SOURCES_FILE`] names, else the one the mount
/// table showed for it. Either must name this host's own account (E15).
pub fn choose_source(
    volume: &Path,
    configured: Option<&str>,
    live: Option<&MountEntry>,
    sources_file: &Path,
) -> Result<SmbSource, String> {
    if let Some(configured) = configured {
        return SmbSource::parse(configured).map_err(|e| {
            format!(
                "the source for {} in {} is unusable: {e}",
                volume.display(),
                sources_file.display()
            )
        });
    }
    let how_to = format!(
        "add `{} = smb://<account>@<server>/<share>` to {}",
        volume.display(),
        sources_file.display()
    );
    match live {
        Some(entry) if entry.fs_type != "smbfs" => Err(format!(
            "{} is a {} mount, and dev-host remounts only SMB shares",
            volume.display(),
            entry.fs_type
        )),
        Some(entry) => SmbSource::parse(&entry.source).map_err(|e| {
            format!("its current mount cannot be reused ({e}); {how_to} with this host's account")
        }),
        None => Err(format!(
            "no source is known for {}; {how_to}",
            volume.display()
        )),
    }
}

/// Checks the mount table after a mount: `volume` must hold `source`'s share as an
/// authenticated SMB mount. `Err((reason, unmount))` asks for the wrong mount at `volume` to be
/// taken down again (a guest mount must not stay, E15).
pub fn verify_mounted(
    volume: &Path,
    source: &SmbSource,
    table: &[MountEntry],
) -> Result<(), (String, bool)> {
    let Some(entry) = table.iter().find(|e| e.mount_point == volume) else {
        let elsewhere = table.iter().find(|e| {
            e.fs_type == "smbfs"
                && SmbSource::parse(&e.source).is_ok_and(|found| found.same_share(source))
        });
        return Err(match elsewhere {
            Some(e) => (
                format!(
                    "the share mounted at {} instead of {}; unmount it and remove the folder \
                     {} if it is left over",
                    e.mount_point.display(),
                    volume.display(),
                    volume.display()
                ),
                false,
            ),
            None => (
                format!("{} is still not in the mount table", volume.display()),
                false,
            ),
        });
    };
    if entry.fs_type != "smbfs" {
        return Err((
            format!(
                "{} is now a {} mount, not the SMB share",
                volume.display(),
                entry.fs_type
            ),
            false,
        ));
    }
    match SmbSource::parse(&entry.source) {
        Err(e) => Err((format!("{} came back but {e}", volume.display()), true)),
        Ok(found) if !found.same_share(source) => Err((
            format!(
                "{} now holds another share ({})",
                volume.display(),
                found.spec()
            ),
            false,
        )),
        Ok(_) => Ok(()),
    }
}

/// Held while a recovery runs, so recoveries on one machine never overlap.
pub struct Lock {
    /// Keeps the lock file (and its lock) open; `None` in fakes.
    _file: Option<std::fs::File>,
    /// Whether another check held the lock first, so the volume may already be back.
    pub waited: bool,
}

impl Lock {
    /// A lock with no file behind it, for fakes.
    pub fn unheld(waited: bool) -> Self {
        Self {
            _file: None,
            waited,
        }
    }
}

/// The system calls a recovery makes, so tests never touch a real mount.
pub trait MountSystem {
    /// The mount table.
    fn mount_table(&self, timeout: Duration) -> Result<Vec<MountEntry>, String>;
    /// The source [`SOURCES_FILE`] names for `volume`, if any.
    fn configured_source(&self, volume: &Path) -> Result<Option<String>, String>;
    /// Where [`SOURCES_FILE`] lives, for messages.
    fn sources_file(&self) -> PathBuf;
    /// Whether `volume` answers a stat and a directory read within `timeout`.
    fn responds(&self, volume: &Path, timeout: Duration) -> bool;
    /// `diskutil unmount force <volume>`.
    fn force_unmount(&self, volume: &Path, timeout: Duration) -> Result<(), String>;
    /// Mounts `source` at `volume` with this host's account and the keychain's password.
    fn mount(&self, source: &SmbSource, volume: &Path, timeout: Duration) -> Result<(), String>;
    /// Waits up to `timeout` for the file `path` to exist.
    fn wait_for(&self, path: &Path, timeout: Duration) -> bool;
    /// Takes this machine's recovery lock, waiting up to `timeout`.
    fn lock(&self, timeout: Duration) -> Result<Lock, String>;
    /// Reports a step (stderr, plus a `::notice` in GitHub Actions).
    fn notice(&self, message: &str);
}

/// Why a check still fails after [`recover`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryError {
    /// No remount could fix the failure (a missing variable or marker on a mounted volume, a
    /// Windows root, ...): the check's own message, unchanged.
    NotRecoverable(String),
    /// A remount step failed: the check's message, the volume, and what went wrong.
    Remount {
        original: String,
        volume: PathBuf,
        error: String,
    },
    /// The remount worked but the check fails again: its new message.
    StillFailing { volume: PathBuf, message: String },
}

impl std::fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRecoverable(message) => f.write_str(message),
            Self::Remount {
                original,
                volume,
                error,
            } => write!(
                f,
                "{original}; tried to remount {}, which failed: {error}",
                volume.display()
            ),
            Self::StillFailing { volume, message } => write!(
                f,
                "{message} (still failing after dev-host tried to recover {})",
                volume.display()
            ),
        }
    }
}

/// Tries to bring back the volume behind `first` and re-runs the check with `recheck` (given
/// its time limit). Each volume is recovered at most once, all within `budget`; a check that
/// then fails on another volume (the root came back, a `required_mount` is still down) gets
/// that volume recovered too. `root` is `DEV_HOST_ROOT`, whose marker must appear before the
/// check re-runs when its volume was remounted. Passes only when `recheck` passes.
pub fn recover<T>(
    first: Failure,
    system: &dyn MountSystem,
    root: Option<&Path>,
    mut recheck: impl FnMut(Duration) -> Result<T, Failure>,
    budget: Duration,
) -> Result<T, RecoveryError> {
    if first.fault.is_none() {
        return Err(RecoveryError::NotRecoverable(first.message));
    }
    let deadline = Instant::now() + budget;
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut failure = first;
    let mut tried: Vec<PathBuf> = Vec::new();
    let mut lock: Option<Lock> = None;
    loop {
        let Some(fault) = failure.fault.clone() else {
            return Err(still_failing(&tried, failure));
        };
        let volume = fault.volume().to_path_buf();
        if tried.contains(&volume) {
            return Err(still_failing(&tried, failure));
        }
        let original = failure.message.clone();
        let fail = |error: String| RecoveryError::Remount {
            original: original.clone(),
            volume: volume.clone(),
            error,
        };
        if left().is_zero() {
            return Err(fail(format!(
                "the {}s recovery budget ran out",
                budget.as_secs()
            )));
        }
        if lock.is_none() {
            let taken = system.lock(left()).map_err(&fail)?;
            let waited = taken.waited;
            lock = Some(taken);
            if waited {
                system.notice("another dev-host check was recovering a volume; checking again");
                match recheck(left().min(CHECK_TIMEOUT)) {
                    Ok(passed) => return Ok(passed),
                    Err(next) => {
                        failure = next;
                        continue;
                    }
                }
            }
        }
        tried.push(volume.clone());
        let state = match fault {
            Fault::Hung(_) => "is hung",
            Fault::Missing(_) => "is not mounted",
        };
        system.notice(&format!(
            "{} {state}; trying one remount (at most {}s)",
            volume.display(),
            budget.as_secs()
        ));
        let table = system
            .mount_table(left().min(TABLE_TIMEOUT))
            .map_err(&fail)?;
        let entry = table.iter().find(|e| e.mount_point == volume);
        let live = match entry {
            None => Live::Absent,
            Some(_) if system.responds(&volume, left().min(LIVENESS_TIMEOUT)) => Live::Responsive,
            Some(_) => Live::Unresponsive,
        };
        let configured = system.configured_source(&volume).map_err(&fail)?;
        let source = choose_source(
            &volume,
            configured.as_deref(),
            entry,
            &system.sources_file(),
        );
        let steps = plan(live, source).map_err(&fail)?;
        if steps.is_empty() {
            system.notice(&format!(
                "{} answers now, so it stays mounted; checking again",
                volume.display()
            ));
        }
        for step in &steps {
            if left().is_zero() {
                return Err(fail(format!(
                    "the {}s recovery budget ran out",
                    budget.as_secs()
                )));
            }
            match step {
                Step::ForceUnmount => {
                    system.notice(&format!("force-unmounting {}", volume.display()));
                    system
                        .force_unmount(&volume, left())
                        .map_err(|e| fail(format!("diskutil unmount force failed: {e}")))?;
                }
                Step::Mount(source) => {
                    system.notice(&format!(
                        "mounting {} at {} with this host's account",
                        source.url(),
                        volume.display()
                    ));
                    system
                        .mount(source, &volume, left())
                        .map_err(|e| fail(format!("mounting {} failed: {e}", source.url())))?;
                    let table = system
                        .mount_table(left().min(TABLE_TIMEOUT))
                        .map_err(&fail)?;
                    if let Err((reason, unmount)) = verify_mounted(&volume, source, &table) {
                        if unmount {
                            let _ = system.force_unmount(&volume, left());
                            return Err(fail(format!("{reason}; unmounted it again")));
                        }
                        return Err(fail(reason));
                    }
                }
            }
        }
        if !steps.is_empty()
            && let Some(root) = root.filter(|root| root.starts_with(&volume))
        {
            let marker = root.join(MARKER);
            if !system.wait_for(&marker, left()) {
                return Err(fail(format!(
                    "the share mounted, but {} did not appear",
                    marker.display()
                )));
            }
        }
        if left().is_zero() {
            return Err(fail(format!(
                "the {}s recovery budget ran out before the check could run again",
                budget.as_secs()
            )));
        }
        match recheck(left().min(CHECK_TIMEOUT)) {
            Ok(passed) => {
                system.notice(&format!(
                    "{} is back and the check passes",
                    volume.display()
                ));
                return Ok(passed);
            }
            Err(next) => failure = next,
        }
    }
}

fn still_failing(tried: &[PathBuf], failure: Failure) -> RecoveryError {
    match tried.last() {
        Some(volume) => RecoveryError::StillFailing {
            volume: volume.clone(),
            message: failure.message,
        },
        None => RecoveryError::NotRecoverable(failure.message),
    }
}

/// The program and arguments that mount `source` at `volume`. An existing (empty) mount point
/// takes `mount_smbfs -N`, which mounts exactly there; a missing one is created by a
/// Finder-style NetFS mount (`osascript ... mount volume`), since only root may create folders
/// in `/Volumes`. Both read the password from the login keychain and never prompt for it.
pub fn mount_command(
    source: &SmbSource,
    volume: &Path,
    mount_point_exists: bool,
) -> (&'static str, Vec<String>) {
    if mount_point_exists {
        (
            "/sbin/mount_smbfs",
            vec!["-N".to_owned(), source.spec(), volume.display().to_string()],
        )
    } else {
        // `SmbSource::parse` refuses quotes and backslashes, so the URL is a safe AppleScript
        // string literal.
        (
            "/usr/bin/osascript",
            vec![
                "-e".to_owned(),
                format!("mount volume \"{}\"", source.url()),
            ],
        )
    }
}

/// Escapes a GitHub Actions workflow-command message.
#[cfg(any(unix, test))]
fn escape_notice(message: &str) -> String {
    message
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

#[cfg(unix)]
pub use system::SystemMounts;

#[cfg(unix)]
mod system {
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::{Lock, MountEntry, MountSystem, SOURCES_FILE, SmbSource};
    use crate::Vars;

    /// The real macOS mount calls: `mount`, `diskutil`, `mount_smbfs` and `osascript`, each
    /// killed when its time runs out.
    pub struct SystemMounts {
        /// `$HOME/.local/share/dev-host`, when `HOME` is set.
        dir: Option<PathBuf>,
        github_actions: bool,
    }

    impl SystemMounts {
        pub fn new(vars: &Vars) -> Self {
            Self {
                dir: vars.get("HOME").map(|home| {
                    Path::new(home)
                        .join(".local")
                        .join("share")
                        .join("dev-host")
                }),
                github_actions: vars.get("GITHUB_ACTIONS") == Some("true"),
            }
        }
    }

    /// Runs `program` with no input, killing it after `timeout`. Returns its stdout.
    fn run_bounded(program: &str, args: &[String], timeout: Duration) -> Result<String, String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run {program}: {e}"))?;
        let collect = |pipe: Option<Box<dyn Read + Send>>| {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut text = String::new();
                if let Some(mut pipe) = pipe {
                    let _ = pipe.read_to_string(&mut text);
                }
                let _ = tx.send(text);
            });
            rx
        };
        let stdout = collect(child.stdout.take().map(|p| Box::new(p) as _));
        let stderr = collect(child.stderr.take().map(|p| Box::new(p) as _));
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(e) => return Err(format!("cannot wait for {program}: {e}")),
            }
            if Instant::now() >= deadline {
                // A process stuck on a hung share may not die at once; never wait for it.
                let _ = child.kill();
                return Err(format!(
                    "{program} did not finish within {}s",
                    timeout.as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let read = |rx: mpsc::Receiver<String>| {
            rx.recv_timeout(Duration::from_secs(1)).unwrap_or_default()
        };
        let (out, err) = (read(stdout), read(stderr));
        if status.success() {
            Ok(out)
        } else {
            let said = if err.trim().is_empty() { out } else { err };
            Err(format!("{program} exited with {status}: {}", said.trim()))
        }
    }

    /// Runs `probe` on a worker thread; `false` when it fails or does not finish in time.
    fn within(timeout: Duration, probe: impl FnOnce() -> bool + Send + 'static) -> bool {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(probe());
        });
        rx.recv_timeout(timeout).unwrap_or(false)
    }

    impl MountSystem for SystemMounts {
        fn mount_table(&self, timeout: Duration) -> Result<Vec<MountEntry>, String> {
            // `mount` without arguments reads the kernel's table without touching any share.
            run_bounded("/sbin/mount", &[], timeout).map(|text| super::parse_mount_table(&text))
        }

        fn configured_source(&self, volume: &Path) -> Result<Option<String>, String> {
            let file = self.sources_file();
            let text = match std::fs::read_to_string(&file) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(format!("cannot read {}: {e}", file.display())),
            };
            let sources =
                super::parse_sources(&text).map_err(|e| format!("{}: {e}", file.display()))?;
            Ok(sources
                .into_iter()
                .rev()
                .find(|(mount_point, _)| mount_point == volume)
                .map(|(_, source)| source))
        }

        fn sources_file(&self) -> PathBuf {
            match &self.dir {
                Some(dir) => dir.join(SOURCES_FILE),
                None => PathBuf::from("$HOME/.local/share/dev-host").join(SOURCES_FILE),
            }
        }

        fn responds(&self, volume: &Path, timeout: Duration) -> bool {
            let volume = volume.to_path_buf();
            within(timeout, move || {
                std::fs::metadata(&volume).is_ok_and(|m| m.is_dir())
                    && std::fs::read_dir(&volume)
                        .is_ok_and(|mut entries| entries.next().is_none_or(|entry| entry.is_ok()))
            })
        }

        fn force_unmount(&self, volume: &Path, timeout: Duration) -> Result<(), String> {
            let args = [
                "unmount".to_owned(),
                "force".to_owned(),
                volume.display().to_string(),
            ];
            run_bounded("/usr/sbin/diskutil", &args, timeout).map(|_| ())
        }

        fn mount(
            &self,
            source: &SmbSource,
            volume: &Path,
            timeout: Duration,
        ) -> Result<(), String> {
            let exists = {
                let volume = volume.to_path_buf();
                within(timeout.min(Duration::from_secs(5)), move || volume.is_dir())
            };
            let (program, args) = super::mount_command(source, volume, exists);
            run_bounded(program, &args, timeout).map(|_| ()).map_err(|e| {
                if e.contains("did not finish") {
                    format!(
                        "{e} (a password or keychain-access dialog may be waiting on this                          Mac's screen: connect to {} once in Finder with this account, tick                          \"Remember this password in my keychain\", and allow access)",
                        source.url()
                    )
                } else {
                    e
                }
            })
        }

        fn wait_for(&self, path: &Path, timeout: Duration) -> bool {
            let path = path.to_path_buf();
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = Arc::clone(&stop);
            let found = within(timeout, move || {
                while !stopped.load(Ordering::Relaxed) {
                    if path.is_file() {
                        return true;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
                false
            });
            stop.store(true, Ordering::Relaxed);
            found
        }

        fn lock(&self, timeout: Duration) -> Result<Lock, String> {
            let Some(dir) = &self.dir else {
                return Err("HOME is not set, so there is no recovery lock file".to_owned());
            };
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
            let path = dir.join("remount.lock");
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
            let deadline = Instant::now() + timeout;
            let mut waited = false;
            loop {
                match file.try_lock() {
                    Ok(()) => {
                        return Ok(Lock {
                            _file: Some(file),
                            waited,
                        });
                    }
                    Err(std::fs::TryLockError::WouldBlock) => {}
                    Err(std::fs::TryLockError::Error(e)) => {
                        return Err(format!("cannot lock {}: {e}", path.display()));
                    }
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "another dev-host check held {} for the whole recovery budget",
                        path.display()
                    ));
                }
                waited = true;
                std::thread::sleep(Duration::from_millis(200));
            }
        }

        fn notice(&self, message: &str) {
            eprintln!("dev-host: {message}");
            if self.github_actions {
                println!(
                    "::notice title=dev-host remount::{}",
                    super::escape_notice(message)
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const WORK: &str = "/Volumes/Work";
    const MODELS: &str = "/Volumes/Models";
    const ROOT: &str = "/Volumes/Work/dev-host";

    fn src(text: &str) -> SmbSource {
        SmbSource::parse(text).unwrap()
    }

    fn smb_entry(source: &str, at: &str) -> MountEntry {
        MountEntry {
            source: source.to_owned(),
            mount_point: PathBuf::from(at),
            fs_type: "smbfs".to_owned(),
        }
    }

    /// A scripted machine: a mount table that steps apply to, and a log of every call.
    #[derive(Default)]
    struct Fake {
        table: RefCell<Vec<MountEntry>>,
        configured: Vec<(PathBuf, String)>,
        responsive: bool,
        /// The source a mount puts in the table (defaults to the requested one).
        mounts_as: Option<String>,
        mount_error: Option<String>,
        unmount_error: Option<String>,
        marker_appears: bool,
        lock_waited: bool,
        calls: RefCell<Vec<String>>,
    }

    impl Fake {
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }

        fn log(&self, call: String) {
            self.calls.borrow_mut().push(call);
        }
    }

    impl MountSystem for Fake {
        fn mount_table(&self, _timeout: Duration) -> Result<Vec<MountEntry>, String> {
            Ok(self.table.borrow().clone())
        }

        fn configured_source(&self, volume: &Path) -> Result<Option<String>, String> {
            Ok(self
                .configured
                .iter()
                .find(|(at, _)| at == volume)
                .map(|(_, source)| source.clone()))
        }

        fn sources_file(&self) -> PathBuf {
            PathBuf::from("/h/.local/share/dev-host/remount.conf")
        }

        fn responds(&self, volume: &Path, _timeout: Duration) -> bool {
            self.log(format!("probe {}", volume.display()));
            self.responsive
        }

        fn force_unmount(&self, volume: &Path, _timeout: Duration) -> Result<(), String> {
            self.log(format!("unmount {}", volume.display()));
            if let Some(e) = &self.unmount_error {
                return Err(e.clone());
            }
            self.table.borrow_mut().retain(|e| e.mount_point != volume);
            Ok(())
        }

        fn mount(
            &self,
            source: &SmbSource,
            volume: &Path,
            _timeout: Duration,
        ) -> Result<(), String> {
            self.log(format!("mount {} {}", source.spec(), volume.display()));
            if let Some(e) = &self.mount_error {
                return Err(e.clone());
            }
            let shown = self.mounts_as.clone().unwrap_or_else(|| source.spec());
            self.table
                .borrow_mut()
                .push(smb_entry(&shown, &volume.display().to_string()));
            Ok(())
        }

        fn wait_for(&self, path: &Path, _timeout: Duration) -> bool {
            self.log(format!("wait {}", path.display()));
            self.marker_appears
        }

        fn lock(&self, _timeout: Duration) -> Result<Lock, String> {
            Ok(Lock::unheld(self.lock_waited))
        }

        fn notice(&self, _message: &str) {}
    }

    fn hung(volume: &str) -> Failure {
        Failure {
            message: format!("{ROOT} did not respond within 8s: its volume is hung"),
            fault: Some(Fault::Hung(PathBuf::from(volume))),
        }
    }

    fn missing(volume: &str) -> Failure {
        Failure {
            message: format!("{volume} is not mounted"),
            fault: Some(Fault::Missing(PathBuf::from(volume))),
        }
    }

    /// A re-check that returns the scripted results in order.
    fn rechecks(
        results: Vec<Result<&'static str, Failure>>,
    ) -> impl FnMut(Duration) -> Result<&'static str, Failure> {
        let mut results = results.into_iter();
        move |_| results.next().expect("no more scripted checks")
    }

    fn run(
        fake: &Fake,
        first: Failure,
        results: Vec<Result<&'static str, Failure>>,
    ) -> Result<&'static str, RecoveryError> {
        let recheck = rechecks(results);
        recover(
            first,
            fake,
            Some(Path::new(ROOT)),
            recheck,
            RECOVERY_TIMEOUT,
        )
    }

    #[test]
    fn hung_mount_is_force_unmounted_then_remounted_with_its_own_account() {
        let fake = Fake {
            table: RefCell::new(vec![smb_entry("//michael@tower/Work", WORK)]),
            marker_appears: true,
            ..Fake::default()
        };
        assert_eq!(run(&fake, hung(WORK), vec![Ok("passed")]), Ok("passed"));
        assert_eq!(
            fake.calls(),
            vec![
                format!("probe {WORK}"),
                format!("unmount {WORK}"),
                format!("mount //michael@tower/Work {WORK}"),
                format!("wait {}", Path::new(ROOT).join(MARKER).display()),
            ]
        );
    }

    #[test]
    fn missing_mount_is_remounted_from_the_configured_source() {
        let fake = Fake {
            configured: vec![(PathBuf::from(WORK), "smb://michael@tower/Work".to_owned())],
            marker_appears: true,
            ..Fake::default()
        };
        assert_eq!(run(&fake, missing(WORK), vec![Ok("passed")]), Ok("passed"));
        assert_eq!(
            fake.calls(),
            vec![
                format!("mount //michael@tower/Work {WORK}"),
                format!("wait {}", Path::new(ROOT).join(MARKER).display()),
            ]
        );
    }

    #[test]
    fn a_required_mount_is_remounted_without_waiting_for_the_root_marker() {
        let fake = Fake {
            configured: vec![(
                PathBuf::from(MODELS),
                "smb://michael@tower/Models".to_owned(),
            )],
            ..Fake::default()
        };
        assert_eq!(
            run(&fake, missing(MODELS), vec![Ok("passed")]),
            Ok("passed")
        );
        assert_eq!(
            fake.calls(),
            vec![format!("mount //michael@tower/Models {MODELS}")]
        );
    }

    #[test]
    fn a_slow_but_live_mount_is_left_alone_and_rechecked() {
        let fake = Fake {
            table: RefCell::new(vec![smb_entry("//michael@tower/Work", WORK)]),
            responsive: true,
            ..Fake::default()
        };
        assert_eq!(run(&fake, hung(WORK), vec![Ok("passed")]), Ok("passed"));
        assert_eq!(fake.calls(), vec![format!("probe {WORK}")]);
    }

    #[test]
    fn the_root_and_then_a_required_mount_are_each_recovered_once() {
        let fake = Fake {
            table: RefCell::new(vec![smb_entry("//michael@tower/Work", WORK)]),
            configured: vec![(
                PathBuf::from(MODELS),
                "smb://michael@tower/Models".to_owned(),
            )],
            marker_appears: true,
            ..Fake::default()
        };
        let result = run(&fake, hung(WORK), vec![Err(missing(MODELS)), Ok("passed")]);
        assert_eq!(result, Ok("passed"));
        let calls = fake.calls();
        assert!(calls.contains(&format!("mount //michael@tower/Work {WORK}")));
        assert!(calls.contains(&format!("mount //michael@tower/Models {MODELS}")));
    }

    #[test]
    fn still_bad_after_the_remount_is_a_typed_failure_and_never_retried() {
        let fake = Fake {
            table: RefCell::new(vec![smb_entry("//michael@tower/Work", WORK)]),
            marker_appears: true,
            ..Fake::default()
        };
        let err = run(&fake, hung(WORK), vec![Err(hung(WORK))]).unwrap_err();
        assert!(
            matches!(&err, RecoveryError::StillFailing { volume, .. } if volume == Path::new(WORK)),
            "{err:?}"
        );
        assert!(err.to_string().contains("did not respond"), "{err}");
        // One unmount and one mount: the volume was not tried a second time.
        let mounts = fake
            .calls()
            .iter()
            .filter(|c| c.starts_with("mount"))
            .count();
        assert_eq!(mounts, 1);

        // A re-check failing for a reason no remount fixes is a failure too.
        let fake = Fake {
            configured: vec![(PathBuf::from(WORK), "smb://michael@tower/Work".to_owned())],
            marker_appears: true,
            ..Fake::default()
        };
        let no_host = Failure::from("this host's folder is missing".to_owned());
        let err = run(&fake, missing(WORK), vec![Err(no_host)]).unwrap_err();
        assert!(matches!(err, RecoveryError::StillFailing { .. }), "{err:?}");
    }

    #[test]
    fn a_failure_no_remount_fixes_is_returned_unchanged_without_touching_mounts() {
        let fake = Fake::default();
        let first = Failure::from("DEV_HOST_ROOT is not set".to_owned());
        assert_eq!(
            run(&fake, first, vec![]),
            Err(RecoveryError::NotRecoverable(
                "DEV_HOST_ROOT is not set".to_owned()
            ))
        );
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn a_failed_mount_names_the_volume_and_the_mount_error() {
        let fake = Fake {
            configured: vec![(PathBuf::from(WORK), "smb://michael@tower/Work".to_owned())],
            mount_error: Some("Authentication error".to_owned()),
            ..Fake::default()
        };
        let err = run(&fake, missing(WORK), vec![]).unwrap_err();
        let RecoveryError::Remount {
            original,
            volume,
            error,
        } = &err
        else {
            panic!("{err:?}");
        };
        assert_eq!(original, &format!("{WORK} is not mounted"));
        assert_eq!(volume, Path::new(WORK));
        assert!(error.contains("Authentication error"), "{error}");
        let shown = err.to_string();
        assert!(
            shown.starts_with(&format!("{WORK} is not mounted; tried to remount {WORK}")),
            "{shown}"
        );
    }

    #[test]
    fn a_failed_force_unmount_stops_before_mounting() {
        let fake = Fake {
            table: RefCell::new(vec![smb_entry("//michael@tower/Work", WORK)]),
            unmount_error: Some("Unmount failed".to_owned()),
            ..Fake::default()
        };
        let err = run(&fake, hung(WORK), vec![]).unwrap_err();
        assert!(
            err.to_string().contains("diskutil unmount force failed"),
            "{err}"
        );
        assert!(!fake.calls().iter().any(|c| c.starts_with("mount")));
    }

    #[test]
    fn a_guest_mount_is_never_reused_or_kept() {
        // The live mount is a guest mount and nothing is configured: refuse, touch nothing.
        let fake = Fake {
            table: RefCell::new(vec![smb_entry("//GUEST:@tower/Work", WORK)]),
            ..Fake::default()
        };
        let err = run(&fake, hung(WORK), vec![]).unwrap_err();
        assert!(err.to_string().contains("guest"), "{err}");
        assert!(err.to_string().contains("remount.conf"), "{err}");
        assert_eq!(fake.calls(), vec![format!("probe {WORK}")]);

        // A remount that comes back as guest is unmounted again and fails.
        let fake = Fake {
            configured: vec![(PathBuf::from(WORK), "smb://michael@tower/Work".to_owned())],
            mounts_as: Some("//GUEST:@tower/Work".to_owned()),
            marker_appears: true,
            ..Fake::default()
        };
        let err = run(&fake, missing(WORK), vec![]).unwrap_err();
        assert!(err.to_string().contains("guest"), "{err}");
        assert_eq!(fake.calls().last(), Some(&format!("unmount {WORK}")));
        assert!(fake.table.borrow().is_empty());
    }

    #[test]
    fn a_missing_volume_with_no_known_source_says_how_to_configure_one() {
        let fake = Fake::default();
        let err = run(&fake, missing(WORK), vec![]).unwrap_err();
        let shown = err.to_string();
        assert!(
            shown.contains("no source is known for /Volumes/Work"),
            "{shown}"
        );
        assert!(
            shown.contains("/Volumes/Work = smb://<account>@<server>/<share>"),
            "{shown}"
        );
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn a_marker_that_never_appears_fails_the_recovery() {
        let fake = Fake {
            configured: vec![(PathBuf::from(WORK), "smb://michael@tower/Work".to_owned())],
            marker_appears: false,
            ..Fake::default()
        };
        let err = run(&fake, missing(WORK), vec![]).unwrap_err();
        assert!(err.to_string().contains(MARKER), "{err}");
    }

    #[test]
    fn a_check_that_waited_for_another_recovery_rechecks_first() {
        let fake = Fake {
            lock_waited: true,
            ..Fake::default()
        };
        assert_eq!(run(&fake, hung(WORK), vec![Ok("passed")]), Ok("passed"));
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn a_spent_budget_fails_before_any_step() {
        let fake = Fake {
            configured: vec![(PathBuf::from(WORK), "smb://michael@tower/Work".to_owned())],
            ..Fake::default()
        };
        let recheck = rechecks(vec![]);
        let err = recover(
            missing(WORK),
            &fake,
            Some(Path::new(ROOT)),
            recheck,
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(err.to_string().contains("budget ran out"), "{err}");
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn plan_matches_the_volume_state() {
        let source = || Ok(src("smb://michael@tower/Work"));
        assert_eq!(plan(Live::Responsive, Err("unused".into())), Ok(vec![]));
        assert_eq!(
            plan(Live::Absent, source()),
            Ok(vec![Step::Mount(src("smb://michael@tower/Work"))])
        );
        assert_eq!(
            plan(Live::Unresponsive, source()),
            Ok(vec![
                Step::ForceUnmount,
                Step::Mount(src("smb://michael@tower/Work"))
            ])
        );
        assert_eq!(
            plan(Live::Absent, Err("no source".into())),
            Err("no source".into())
        );
    }

    #[test]
    fn sources_refuse_guest_accounts_and_passwords() {
        assert_eq!(
            src("//michael@Tower._smb._tcp.local/Work").spec(),
            "//michael@Tower._smb._tcp.local/Work"
        );
        assert_eq!(
            src("smb://michael@tower/Work/").url(),
            "smb://michael@tower/Work"
        );
        // An empty password (`user:@`) is no password.
        assert_eq!(src("//michael:@tower/Work").spec(), "//michael@tower/Work");
        for guest in [
            "//GUEST:@tower/Work",
            "smb://guest@tower/Work",
            "//tower/Work",
        ] {
            let err = SmbSource::parse(guest).unwrap_err();
            assert!(err.contains("guest"), "{guest}: {err}");
        }
        let err = SmbSource::parse("smb://michael:hunter2@tower/Work").unwrap_err();
        assert!(err.contains("keychain"), "{err}");
        assert!(!err.contains("hunter2"), "{err}");
        for bad in [
            "afp://michael@tower/Work",
            "//michael@tower",
            "//michael@/Work",
        ] {
            assert!(SmbSource::parse(bad).is_err(), "{bad}");
        }
        assert!(SmbSource::parse("//michael@tower/Work\"; do shell script \"x").is_err());
    }

    #[test]
    fn mount_table_lines_parse_including_spaces_in_mount_points() {
        let table = parse_mount_table(
            "/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)\n\
             //michael@Tower._smb._tcp.local/Work on /Volumes/Work (smbfs, nodev, nosuid, mounted by michael)\n\
             //GUEST:@tower/Models on /Volumes/My Models (smbfs, nodev, nosuid, mounted by michael)\n\
             map auto_home on /System/Volumes/Data/home (autofs, automounted, nobrowse)\n\
             garbage line\n",
        );
        assert_eq!(table.len(), 4);
        assert_eq!(
            table[1],
            smb_entry("//michael@Tower._smb._tcp.local/Work", WORK)
        );
        assert_eq!(table[2].mount_point, Path::new("/Volumes/My Models"));
        assert_eq!(table[3].fs_type, "autofs");
    }

    #[test]
    fn sources_file_parses_and_rejects_malformed_lines() {
        let sources = parse_sources(
            "# this Mac's shares\n\n/Volumes/Work = smb://michael@tower/Work\n\
             /Volumes/Models=smb://michael@tower/Models\n",
        )
        .unwrap();
        assert_eq!(
            sources,
            vec![
                (PathBuf::from(WORK), "smb://michael@tower/Work".to_owned()),
                (
                    PathBuf::from(MODELS),
                    "smb://michael@tower/Models".to_owned()
                ),
            ]
        );
        assert!(parse_sources("/Volumes/Work smb://x@y/z\n").is_err());
        assert!(parse_sources("Volumes/Work = smb://x@y/z\n").is_err());
    }

    #[test]
    fn choose_source_prefers_the_configured_source_and_explains_refusals() {
        let file = Path::new("/h/remount.conf");
        let volume = Path::new(WORK);
        let live = smb_entry("//GUEST:@tower/Work", WORK);
        // The configured source wins, so a guest mount can be replaced by an authenticated one.
        assert_eq!(
            choose_source(volume, Some("smb://michael@tower/Work"), Some(&live), file),
            Ok(src("//michael@tower/Work"))
        );
        let err = choose_source(volume, Some("smb://guest@tower/Work"), None, file).unwrap_err();
        assert!(
            err.contains("/h/remount.conf") && err.contains("guest"),
            "{err}"
        );
        let afp = MountEntry {
            fs_type: "afpfs".to_owned(),
            ..smb_entry("//michael@tower/Work", WORK)
        };
        let err = choose_source(volume, None, Some(&afp), file).unwrap_err();
        assert!(err.contains("afpfs"), "{err}");
        assert_eq!(
            choose_source(
                volume,
                None,
                Some(&smb_entry("//michael@tower/Work", WORK)),
                file
            ),
            Ok(src("//michael@tower/Work"))
        );
    }

    #[test]
    fn verify_mounted_catches_a_mount_that_landed_elsewhere() {
        let source = src("//michael@tower/Work");
        let table = vec![smb_entry("//michael@tower/Work", "/Volumes/Work-1")];
        let (reason, unmount) = verify_mounted(Path::new(WORK), &source, &table).unwrap_err();
        assert!(reason.contains("/Volumes/Work-1"), "{reason}");
        assert!(!unmount);
        let table = vec![smb_entry("//michael@tower/Other", WORK)];
        assert!(verify_mounted(Path::new(WORK), &source, &table).is_err());
        let table = vec![smb_entry("//michael@Tower._smb._tcp.local/work", WORK)];
        assert_eq!(verify_mounted(Path::new(WORK), &source, &table), Ok(()));
    }

    #[test]
    fn mount_command_uses_mount_smbfs_only_on_an_existing_mount_point() {
        let source = src("//michael@tower/Work");
        let (program, args) = mount_command(&source, Path::new(WORK), true);
        assert_eq!(program, "/sbin/mount_smbfs");
        assert_eq!(args, vec!["-N", "//michael@tower/Work", WORK]);
        let (program, args) = mount_command(&source, Path::new(WORK), false);
        assert_eq!(program, "/usr/bin/osascript");
        assert_eq!(
            args,
            vec!["-e", "mount volume \"smb://michael@tower/Work\""]
        );
    }

    #[test]
    fn notices_escape_workflow_command_characters() {
        assert_eq!(escape_notice("50%\nnext\r"), "50%25%0Anext%0D");
    }
}
