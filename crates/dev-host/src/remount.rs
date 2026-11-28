//! One bounded remount of a hung or missing SMB volume, for `dev-host check` on macOS.
//!
//! The Macs keep their root (`/Volumes/Work/dev-host`) and their `required_mount`s
//! (`/Volumes/Models`) on NAS shares, and a share that drops on sleep, an idle disconnect or a
//! network change used to fail every CI job in the runner's job-started hook. When the check
//! fails with a [`Fault`] (a probe under `/Volumes/<name>` hung, or the volume is not mounted),
//! [`recover`] tries, once per volume and within [`RECOVERY_TIMEOUT`] in all:
//!
//! 1. Read the mount table and say what it shows: the entry, the account that mounted it, and
//!    the user and launchd session this check runs in. A volume that is still listed is given
//!    time to answer before anything counts as hung: the very path that timed out gets
//!    [`WAKE_GRACE`] (an idle NAS can take longer than the check's 8 s to wake its disks), a
//!    listed volume that failed to stat gets [`LIVENESS_TIMEOUT`]. If it answers, nothing is
//!    unmounted (a slow NAS is not a dead one, and another job may be using the share): the
//!    time it took is reported and the check simply runs again.
//! 2. A listed volume that does not answer is force-unmounted (`diskutil unmount force`,
//!    falling back to `umount -f`), but only when no other process has a file open on it
//!    (`lsof`): a share in use is never pulled out from under a build. If that cannot be
//!    established, nothing is unmounted and the check fails.
//! 3. The share is mounted again with this host's own account (E15: never as guest), from the
//!    source named in [`SOURCES_FILE`] or, failing that, the source the mount table showed.
//!    The mount is a Finder-style NetFS mount (`osascript ... mount volume`), so the password
//!    comes from the login keychain exactly as for a Finder mount; no credential is ever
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
//!
//! Set-up (each Mac's own NAS account, keychain, `remount.conf`) and the rollout drill are in
//! `crates/dev-host/docs/macos-shares.md`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::check::{CHECK_TIMEOUT, Failure, Fault, MARKER};

/// The most time a recovery may take after the first check failed, the re-run check included.
pub const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a volume still in the mount table, which failed to stat, gets to answer before it
/// counts as dead.
pub const LIVENESS_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the path that timed out gets to answer a second time before the volume counts as
/// hung: the second, longer try at a share that may only be waking up. It is generous because
/// a force-unmount breaks every other job using the share.
pub const WAKE_GRACE: Duration = Duration::from_secs(25);

/// How long reading the mount table may take.
const TABLE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long finding who still uses a share (`lsof`) may take.
const USERS_TIMEOUT: Duration = Duration::from_secs(10);

/// The part of the budget a mount never gets, so a wrong mount (a guest one) can always be
/// taken down again within the budget.
const UNDO_RESERVE: Duration = Duration::from_secs(10);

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

    /// `//account@server/share`, the mount table's spelling.
    pub fn spec(&self) -> String {
        format!("//{}@{}/{}", self.account, self.server, self.share)
    }

    /// `smb://account@server/share`, for a Finder-style (NetFS) mount.
    pub fn url(&self) -> String {
        format!("smb://{}@{}/{}", self.account, self.server, self.share)
    }

    /// Whether `other` names the same share, whatever the account. The server is not compared:
    /// one NAS shows up as `Tower`, `Tower.local` or `Tower._smb._tcp.local` depending on how
    /// it was reached. Percent escapes are decoded first (`My%20Models` is `My Models`).
    fn same_share(&self, other: &Self) -> bool {
        percent_decode(&self.share).eq_ignore_ascii_case(&percent_decode(&other.share))
    }

    /// The share's own folder name, decoded: what NetFS names its mount point after.
    fn folder_name(&self) -> String {
        percent_decode(self.share.rsplit('/').next().unwrap_or_default())
    }
}

/// Decodes `%XX` escapes the way an SMB URL's share is decoded; anything malformed stays as
/// written.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((high * 16 + low) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One line of the mount table: `<source> on <mount point> (<type>, <options>)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    pub source: String,
    pub mount_point: PathBuf,
    pub fs_type: String,
    /// The account that mounted it (`mounted by <user>`), when the table says.
    pub owner: Option<String>,
}

/// Whether two mount points name the same folder. `/Volumes` is on a case-insensitive APFS
/// volume, so `/Volumes/work` is `/Volumes/Work`.
pub fn same_mount_point(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .trim_end_matches('/')
        .eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches('/'))
}

/// Parses `mount` output. Lines that do not fit the format are skipped.
pub fn parse_mount_table(text: &str) -> Vec<MountEntry> {
    text.lines()
        .filter_map(|line| {
            let (head, options) = line.trim_end().rsplit_once(" (")?;
            let (source, mount_point) = head.split_once(" on ")?;
            let mut options = options.trim_end_matches(')').split(',').map(str::trim);
            let fs_type = options.next()?;
            let owner = options
                .find_map(|option| option.strip_prefix("mounted by "))
                .map(str::to_owned);
            Some(MountEntry {
                source: source.to_owned(),
                mount_point: PathBuf::from(mount_point),
                fs_type: fs_type.to_owned(),
                owner,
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
///
/// The remount is validated for `volume` ([`mount_command`]) before any step is returned, so a
/// share that could not be mounted back at `volume` is never force-unmounted first.
pub fn plan(
    live: Live,
    volume: &Path,
    source: Result<SmbSource, String>,
) -> Result<Vec<Step>, String> {
    if live == Live::Responsive {
        return Ok(Vec::new());
    }
    let source = source?;
    mount_command(&source, volume)?;
    Ok(match live {
        Live::Responsive => Vec::new(),
        Live::Absent => vec![Step::Mount(source)],
        Live::Unresponsive => vec![Step::ForceUnmount, Step::Mount(source)],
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
    // A configured source picks the account to remount with; it never makes another kind of
    // volume at this mount point (an APFS disk, say) something dev-host may unmount.
    if let Some(entry) = live.filter(|e| e.fs_type != "smbfs") {
        return Err(format!(
            "{} is a {} mount, and dev-host remounts only SMB shares",
            volume.display(),
            entry.fs_type
        ));
    }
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
    let Some(entry) = table
        .iter()
        .find(|e| same_mount_point(&e.mount_point, volume))
    else {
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

/// The other processes `lsof -F pc` lists, as `pid <n> (<command>)`, leaving out `own_pid`
/// (this check's own probe threads may still be waiting on the share).
pub fn parse_lsof(text: &str, own_pid: u32) -> Vec<String> {
    let mut out = Vec::new();
    let mut pid: Option<u32> = None;
    for line in text.lines() {
        if let Some(n) = line.strip_prefix('p') {
            pid = n.trim().parse().ok().filter(|&n| n != own_pid);
            if let Some(n) = pid {
                out.push(format!("pid {n}"));
            }
        } else if let (Some(command), Some(_)) = (line.strip_prefix('c'), pid)
            && let Some(last) = out.last_mut()
        {
            last.push_str(&format!(" ({command})"));
        }
    }
    out
}

/// What an `lsof -F pc` run says about a share's users. lsof exits 1 both when it finds nothing
/// and when it hit an error, so 1 counts as idle only with nothing at all on stdout or stderr;
/// anything else means the share's users are unknown, and an unknown share is never
/// force-unmounted.
pub fn lsof_users(
    code: Option<i32>,
    stdout: &str,
    stderr: &str,
    own_pid: u32,
) -> Result<Vec<String>, String> {
    let said = stderr.trim();
    match code {
        Some(0) if said.is_empty() => Ok(parse_lsof(stdout, own_pid)),
        Some(1) if stdout.trim().is_empty() && said.is_empty() => Ok(Vec::new()),
        _ => Err(format!(
            "lsof exited with {} and could not inspect every open file{}",
            code.map_or_else(|| "a signal".to_owned(), |c| c.to_string()),
            if said.is_empty() {
                String::new()
            } else {
                format!(": {said}")
            }
        )),
    }
}

/// The folder whose fresh-name lookup shows that the share answers, given what a stat of
/// `path` returned (`Ok(is_dir)` or the error kind). A path that is gone (an optional
/// `dev-host.conf`, a folder removed meanwhile) is a valid answer too, so its parent is asked
/// instead; any other error means no answer.
pub fn probe_dir(path: &Path, stat: Result<bool, std::io::ErrorKind>) -> Option<PathBuf> {
    match stat {
        Ok(true) => Some(path.to_path_buf()),
        Ok(false) | Err(std::io::ErrorKind::NotFound) => path.parent().map(Path::to_path_buf),
        Err(_) => None,
    }
}

/// Who this check runs as: the context an SMB mount must be reachable from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Context {
    /// The user name (`id -un`).
    pub user: Option<String>,
    /// The launchd session type (`launchctl managername`: `Aqua` for a logged-in desktop
    /// session, `Background`, `System`, ...).
    pub session: Option<String>,
}

/// What the mount table and the check's own context say about `volume`, for the failure
/// message and the log: the entry, the account that mounted it and the user and session this
/// check runs in, with a note when the mount belongs to another account.
pub fn diagnose(volume: &Path, entry: Option<&MountEntry>, context: &Context) -> String {
    let unknown = || "unknown".to_owned();
    let user = context.user.clone().unwrap_or_else(unknown);
    let session = context.session.clone().unwrap_or_else(unknown);
    let seen = match entry {
        None => format!("{} is not in the mount table", volume.display()),
        Some(e) => format!(
            "mount table: {} on {} ({}, mounted by {})",
            e.source,
            e.mount_point.display(),
            e.fs_type,
            e.owner.clone().unwrap_or_else(unknown)
        ),
    };
    let mut out = format!("{seen}; this check runs as {user} in launchd session {session}");
    if let (Some(owner), Some(user)) = (entry.and_then(|e| e.owner.as_deref()), &context.user)
        && owner != user
    {
        out.push_str(&format!(
            "; the mount belongs to {owner}, not to {user}, and macOS SMB mounts serve the \
             account that mounted them"
        ));
    }
    out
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
    /// How long `path` took to answer a stat (and, for a folder, a directory read), or `None`
    /// when it failed or did not answer within `timeout`.
    fn responds(&self, path: &Path, timeout: Duration) -> Option<Duration>;
    /// The user and launchd session this check runs in.
    fn context(&self) -> Context;
    /// The other processes with a file open on `volume` (`lsof`), as `pid <n> (<command>)`;
    /// `Err` when that cannot be established in time.
    fn users_of(&self, volume: &Path, timeout: Duration) -> Result<Vec<String>, String>;
    /// `diskutil unmount force <volume>`, falling back to `umount -f`.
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
    if first.faults.is_empty() {
        return Err(RecoveryError::NotRecoverable(first.message));
    }
    let deadline = Instant::now() + budget;
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut failure = first;
    let mut tried: Vec<PathBuf> = Vec::new();
    let mut lock: Option<Lock> = None;
    loop {
        // The first fault on a volume not yet tried: each volume gets one recovery.
        let Some(fault) = failure
            .faults
            .iter()
            .find(|f| !tried.iter().any(|t| same_mount_point(t, f.volume())))
            .cloned()
        else {
            return Err(still_failing(&tried, failure));
        };
        let volume = fault.volume().to_path_buf();
        let mut original = failure.message.clone();
        let fail = |original: &str, error: String| RecoveryError::Remount {
            original: original.to_owned(),
            volume: volume.clone(),
            error,
        };
        if left().is_zero() {
            return Err(fail(
                &original,
                format!("the {}s recovery budget ran out", budget.as_secs()),
            ));
        }
        if lock.is_none() {
            let taken = system.lock(left()).map_err(|e| fail(&original, e))?;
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
        let (state, probe, wait) = match &fault {
            Fault::Hung { path, .. } => ("did not answer in time", path.clone(), WAKE_GRACE),
            Fault::Missing(_) => ("is not mounted", volume.clone(), LIVENESS_TIMEOUT),
        };
        let table = system
            .mount_table(left().min(TABLE_TIMEOUT))
            .map_err(|e| fail(&original, e))?;
        let entry = table
            .iter()
            .find(|e| same_mount_point(&e.mount_point, &volume));
        let seen = diagnose(&volume, entry, &system.context());
        original = format!("{original} [{seen}]");
        system.notice(&format!(
            "{} {state}; {seen}; trying to recover it (at most {}s)",
            volume.display(),
            budget.as_secs()
        ));
        let live = match entry {
            None => Live::Absent,
            Some(_) => {
                if matches!(fault, Fault::Hung { .. }) {
                    system.notice(&format!(
                        "giving {} up to {}s more to answer before treating it as hung",
                        probe.display(),
                        wait.min(left()).as_secs()
                    ));
                }
                match system.responds(&probe, left().min(wait)) {
                    Some(took) => {
                        system.notice(&format!(
                            "{} answered after {:.1}s on the second try, so the share is slow \
                             (a NAS waking up?), not hung; it stays mounted",
                            probe.display(),
                            took.as_secs_f64()
                        ));
                        Live::Responsive
                    }
                    None => Live::Unresponsive,
                }
            }
        };
        let fail = |error: String| fail(&original, error);
        // A share that answers again needs no remount, so nothing about remount sources (an
        // unreadable or malformed remount.conf) may stop its re-check.
        let steps = if live == Live::Responsive {
            Vec::new()
        } else {
            let configured = system.configured_source(&volume).map_err(&fail)?;
            let source = choose_source(
                &volume,
                configured.as_deref(),
                entry,
                &system.sources_file(),
            );
            plan(live, &volume, source).map_err(&fail)?
        };
        if steps.is_empty() {
            system.notice("checking again");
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
                    let users = system
                        .users_of(&volume, left().min(USERS_TIMEOUT))
                        .map_err(|e| {
                            fail(format!(
                                "it does not answer, but it could not be shown to be idle \
                                 ({e}), so it was not force-unmounted"
                            ))
                        })?;
                    if !users.is_empty() {
                        return Err(fail(format!(
                            "it does not answer, but other processes still use it ({}), so \
                             it was not force-unmounted; retry when they finish",
                            users.join(", ")
                        )));
                    }
                    system.notice(&format!(
                        "{} is idle and does not answer; force-unmounting it",
                        volume.display()
                    ));
                    system
                        .force_unmount(&volume, left())
                        .map_err(|e| fail(format!("the force-unmount failed: {e}")))?;
                }
                Step::Mount(source) => {
                    system.notice(&format!(
                        "mounting {} at {} with this host's account",
                        source.url(),
                        volume.display()
                    ));
                    system
                        .mount(source, &volume, left().saturating_sub(UNDO_RESERVE))
                        .map_err(|e| fail(format!("mounting {} failed: {e}", source.url())))?;
                    let table = system
                        .mount_table(left().min(TABLE_TIMEOUT))
                        .map_err(&fail)?;
                    if let Err((reason, unmount)) = verify_mounted(&volume, source, &table) {
                        if unmount {
                            return Err(fail(match system.force_unmount(&volume, left()) {
                                Ok(()) => format!("{reason}; unmounted it again"),
                                Err(e) => format!(
                                    "{reason}, and unmounting it again failed ({e}): unmount \
                                     {} by hand",
                                    volume.display()
                                ),
                            }));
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

/// The program and arguments that mount `source` at `volume`: a Finder-style NetFS mount
/// (`osascript -e 'mount volume "smb://..."'`), the path that reads the password Finder saved in
/// the login keychain. (`mount_smbfs -N` does not: it reads only `nsmb.conf`.) NetFS creates
/// the mount point itself, named after the share, so the volume's folder name must be the
/// share's; the caller first clears a leftover empty folder at `volume`, or NetFS would mount
/// beside it at `<volume>-1`.
pub fn mount_command(
    source: &SmbSource,
    volume: &Path,
) -> Result<(&'static str, Vec<String>), String> {
    let share = source.folder_name();
    let folder = volume
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !share.eq_ignore_ascii_case(&folder) {
        return Err(format!(
            "a Finder-style mount of {} lands at /Volumes/{share}, not at {}; mount it once by \
             hand there",
            source.url(),
            volume.display()
        ));
    }
    // `SmbSource::parse` refuses quotes and backslashes, so the URL is a safe AppleScript
    // string literal; it stays percent-encoded, as NetFS expects.
    Ok((
        "/usr/bin/osascript",
        vec![
            "-e".to_owned(),
            format!("mount volume \"{}\"", source.url()),
        ],
    ))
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

    use super::{Context, Lock, MountEntry, MountSystem, SOURCES_FILE, SmbSource};
    use crate::Vars;

    /// The real macOS mount calls: `mount`, `lsof`, `diskutil`, `umount` and `osascript`, each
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
        let (status, out, err) = run_status(program, args, timeout)?;
        if status.success() {
            Ok(out)
        } else {
            let said = if err.trim().is_empty() { out } else { err };
            Err(format!("{program} exited with {status}: {}", said.trim()))
        }
    }

    /// Runs `program` with no input, killing it after `timeout`. Returns its exit status,
    /// stdout and stderr.
    fn run_status(
        program: &str,
        args: &[String],
        timeout: Duration,
    ) -> Result<(std::process::ExitStatus, String, String), String> {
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
        Ok((status, read(stdout), read(stderr)))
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
                .find(|(mount_point, _)| super::same_mount_point(mount_point, volume))
                .map(|(_, source)| source))
        }

        fn sources_file(&self) -> PathBuf {
            match &self.dir {
                Some(dir) => dir.join(SOURCES_FILE),
                None => PathBuf::from("$HOME/.local/share/dev-host").join(SOURCES_FILE),
            }
        }

        fn responds(&self, path: &Path, timeout: Duration) -> Option<Duration> {
            let path = path.to_path_buf();
            let started = Instant::now();
            within(timeout, move || {
                let stat = std::fs::metadata(&path)
                    .map(|meta| meta.is_dir())
                    .map_err(|e| e.kind());
                let Some(dir) = super::probe_dir(&path, stat) else {
                    return false;
                };
                // smbfs caches attributes and listings, so a dead mount can still answer for
                // a path it has seen. A name never looked up before must go to the server,
                // and a live server answers that it does not exist.
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default();
                let fresh = dir.join(format!(".dev-host-probe-{}-{nanos}", std::process::id()));
                matches!(
                    std::fs::symlink_metadata(&fresh),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound
                )
            })
            .then(|| started.elapsed())
        }

        fn users_of(&self, volume: &Path, timeout: Duration) -> Result<Vec<String>, String> {
            // -b: never call stat/readlink, which would block on the hung share itself;
            // +f --: the argument is a file system, so this lists every open file on it.
            let args = [
                "-b".to_owned(),
                "-w".to_owned(),
                "-F".to_owned(),
                "pc".to_owned(),
                "+f".to_owned(),
                "--".to_owned(),
                volume.display().to_string(),
            ];
            let (status, out, err) = run_status("/usr/sbin/lsof", &args, timeout)?;
            super::lsof_users(status.code(), &out, &err, std::process::id())
        }

        fn context(&self) -> Context {
            let ask = |program: &str, args: &[String]| {
                run_bounded(program, args, Duration::from_secs(2))
                    .ok()
                    .map(|out| out.trim().to_owned())
                    .filter(|out| !out.is_empty())
            };
            Context {
                user: ask("/usr/bin/id", &["-un".to_owned()]),
                session: ask("/bin/launchctl", &["managername".to_owned()]),
            }
        }

        fn force_unmount(&self, volume: &Path, timeout: Duration) -> Result<(), String> {
            let deadline = Instant::now() + timeout;
            let shown = volume.display().to_string();
            let args = ["unmount".to_owned(), "force".to_owned(), shown.clone()];
            let Err(first) = run_bounded("/usr/sbin/diskutil", &args, timeout) else {
                return Ok(());
            };
            // diskutil goes through diskarbitrationd, which can refuse a wedged SMB mount that
            // the kernel's own forced unmount still takes down.
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(first);
            }
            run_bounded("/sbin/umount", &["-f".to_owned(), shown], left)
                .map(|_| ())
                .map_err(|second| format!("{first}; then {second}"))
        }

        fn mount(
            &self,
            source: &SmbSource,
            volume: &Path,
            timeout: Duration,
        ) -> Result<(), String> {
            let deadline = Instant::now() + timeout;
            let (program, args) = super::mount_command(source, volume)?;
            let short = timeout.min(Duration::from_secs(5));
            let exists = {
                let volume = volume.to_path_buf();
                within(short, move || volume.is_dir())
            };
            if exists {
                // A leftover empty mount point would send NetFS beside it (`Work-1`).
                let leftover = volume.to_path_buf();
                if !within(short, move || std::fs::remove_dir(&leftover).is_ok()) {
                    return Err(format!(
                        "{} is a leftover folder, not a mount, and a Finder-style mount would \
                         land beside it; remove it (sudo rmdir {}) and run dev-host check again",
                        volume.display(),
                        volume.display()
                    ));
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            run_bounded(program, &args, left).map(|_| ()).map_err(|e| {
                if e.contains("did not finish") {
                    format!(
                        "{e} (a password or keychain-access dialog may be waiting on this \
                         Mac's screen: connect to {} once in Finder with this account, tick \
                         \"Remember this password in my keychain\", and allow access)",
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
            owner: None,
        }
    }

    /// A scripted machine: a mount table that steps apply to, and a log of every call.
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
        /// Other processes using the share, or why that could not be found out.
        users: Result<Vec<String>, String>,
        /// Why reading remount.conf fails, if it does.
        configured_error: Option<String>,
        /// The time limit each mount and unmount was given.
        limits: RefCell<Vec<(String, Duration)>>,
        calls: RefCell<Vec<String>>,
    }

    impl Default for Fake {
        fn default() -> Self {
            Self {
                table: RefCell::default(),
                configured: Vec::new(),
                responsive: false,
                mounts_as: None,
                mount_error: None,
                unmount_error: None,
                marker_appears: false,
                lock_waited: false,
                users: Ok(Vec::new()),
                configured_error: None,
                limits: RefCell::default(),
                calls: RefCell::default(),
            }
        }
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
            if let Some(e) = &self.configured_error {
                return Err(e.clone());
            }
            Ok(self
                .configured
                .iter()
                .find(|(at, _)| at == volume)
                .map(|(_, source)| source.clone()))
        }

        fn sources_file(&self) -> PathBuf {
            PathBuf::from("/h/.local/share/dev-host/remount.conf")
        }

        fn responds(&self, path: &Path, timeout: Duration) -> Option<Duration> {
            self.log(format!("probe {} {}s", path.display(), timeout.as_secs()));
            self.responsive.then_some(Duration::from_millis(1500))
        }

        fn context(&self) -> Context {
            Context {
                user: Some("michael".to_owned()),
                session: Some("Background".to_owned()),
            }
        }

        fn users_of(&self, volume: &Path, _timeout: Duration) -> Result<Vec<String>, String> {
            self.log(format!("users {}", volume.display()));
            self.users.clone()
        }

        fn force_unmount(&self, volume: &Path, timeout: Duration) -> Result<(), String> {
            self.log(format!("unmount {}", volume.display()));
            self.limits
                .borrow_mut()
                .push(("unmount".to_owned(), timeout));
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
            timeout: Duration,
        ) -> Result<(), String> {
            self.log(format!("mount {} {}", source.spec(), volume.display()));
            self.limits.borrow_mut().push(("mount".to_owned(), timeout));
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
            faults: vec![Fault::Hung {
                volume: PathBuf::from(volume),
                path: Path::new(ROOT).join(MARKER),
            }],
        }
    }

    fn missing(volume: &str) -> Failure {
        Failure {
            message: format!("{volume} is not mounted"),
            faults: vec![Fault::Missing(PathBuf::from(volume))],
        }
    }

    /// What the fake logs for the second, longer probe of the path that hung.
    fn grace_probe() -> String {
        format!(
            "probe {} {}s",
            Path::new(ROOT).join(MARKER).display(),
            WAKE_GRACE.as_secs()
        )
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
                grace_probe(),
                format!("users {WORK}"),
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
        assert_eq!(fake.calls(), vec![grace_probe()]);
    }

    #[test]
    fn a_slow_guest_mount_recovers_without_any_remount_or_source() {
        // The Macs today: both shares are guest mounts and there is no remount.conf. A share
        // that only stalled must still pass on the second try; nothing is unmounted, and no
        // source is needed because nothing is mounted.
        let mut work = smb_entry("//GUEST:@Tower._smb._tcp.local/Work", WORK);
        work.owner = Some("michael".to_owned());
        let fake = Fake {
            table: RefCell::new(vec![work]),
            responsive: true,
            ..Fake::default()
        };
        assert_eq!(run(&fake, hung(WORK), vec![Ok("passed")]), Ok("passed"));
        assert_eq!(fake.calls(), vec![grace_probe()]);
        // The mount table spellings of a guest source on these Macs are both refused as
        // sources, so a dead guest mount is never remounted as guest.
        for guest in [
            "//GUEST:@Tower._smb._tcp.local/Work",
            "//GUEST@Tower._smb._tcp.local/Models",
        ] {
            assert!(
                SmbSource::parse(guest).unwrap_err().contains("guest"),
                "{guest}"
            );
        }
        let table = parse_mount_table(
            "//GUEST@Tower._smb._tcp.local/Models on /Volumes/Models (smbfs, nodev, nosuid, noowners, mounted by michael)
",
        );
        assert_eq!(table[0].fs_type, "smbfs");
        assert_eq!(table[0].owner.as_deref(), Some("michael"));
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
        // The check's own message, then what the mount table and context showed.
        assert!(
            original.starts_with(&format!("{WORK} is not mounted [")),
            "{original}"
        );
        assert!(original.contains("is not in the mount table"), "{original}");
        assert_eq!(volume, Path::new(WORK));
        assert!(error.contains("Authentication error"), "{error}");
        let shown = err.to_string();
        assert!(
            shown.contains(&format!("]; tried to remount {WORK}")),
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
            err.to_string()
                .contains("the force-unmount failed: Unmount failed"),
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
        assert_eq!(fake.calls(), vec![grace_probe()]);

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
        let work = Path::new(WORK);
        assert_eq!(
            plan(Live::Responsive, work, Err("unused".into())),
            Ok(vec![])
        );
        assert_eq!(
            plan(Live::Absent, work, source()),
            Ok(vec![Step::Mount(src("smb://michael@tower/Work"))])
        );
        assert_eq!(
            plan(Live::Unresponsive, work, source()),
            Ok(vec![
                Step::ForceUnmount,
                Step::Mount(src("smb://michael@tower/Work"))
            ])
        );
        assert_eq!(
            plan(Live::Absent, work, Err("no source".into())),
            Err("no source".into())
        );
        // A share NetFS could not mount back at this mount point is refused up front.
        let mismatched = plan(
            Live::Unresponsive,
            work,
            Ok(src("//michael@tower/devshare")),
        );
        assert!(mismatched.unwrap_err().contains("/Volumes/devshare"));
    }

    #[test]
    fn a_share_that_cannot_be_remounted_here_is_never_force_unmounted() {
        let fake = Fake {
            table: RefCell::new(vec![smb_entry("//michael@tower/devshare", WORK)]),
            ..Fake::default()
        };
        let err = run(&fake, hung(WORK), vec![]).unwrap_err();
        assert!(err.to_string().contains("/Volumes/devshare"), "{err}");
        assert!(!fake.calls().iter().any(|c| c.starts_with("unmount")));
        assert!(!fake.calls().iter().any(|c| c.starts_with("users")));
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
            MountEntry {
                owner: Some("michael".to_owned()),
                ..smb_entry("//michael@Tower._smb._tcp.local/Work", WORK)
            }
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
    fn mount_command_is_a_keychain_aware_netfs_mount() {
        let source = src("//michael@tower/Work");
        let (program, args) = mount_command(&source, Path::new(WORK)).unwrap();
        assert_eq!(program, "/usr/bin/osascript");
        assert_eq!(
            args,
            vec!["-e", "mount volume \"smb://michael@tower/Work\""]
        );
        // A share with a space: compared decoded, passed encoded.
        let spaced = src("smb://michael@tower/My%20Models");
        let (_, args) = mount_command(&spaced, Path::new("/Volumes/My Models")).unwrap();
        assert_eq!(args[1], "mount volume \"smb://michael@tower/My%20Models\"");
        assert!(mount_command(&spaced, Path::new("/Volumes/Models")).is_err());
        assert_eq!(percent_decode("My%20Models%zz%4"), "My Models%zz%4");
    }

    #[test]
    fn a_responsive_share_rechecks_even_when_remount_conf_is_unreadable() {
        let fake = Fake {
            table: RefCell::new(vec![smb_entry("//michael@tower/Work", WORK)]),
            responsive: true,
            configured_error: Some("remount.conf: line 3: expected <mount point> = ...".to_owned()),
            ..Fake::default()
        };
        assert_eq!(run(&fake, hung(WORK), vec![Ok("passed")]), Ok("passed"));
        assert_eq!(fake.calls(), vec![grace_probe()]);
    }

    #[test]
    fn a_non_smb_volume_is_never_unmounted_even_with_a_configured_source() {
        let apfs = MountEntry {
            fs_type: "apfs".to_owned(),
            ..smb_entry("/dev/disk5s1", WORK)
        };
        let fake = Fake {
            table: RefCell::new(vec![apfs.clone()]),
            configured: vec![(PathBuf::from(WORK), "smb://michael@tower/Work".to_owned())],
            ..Fake::default()
        };
        let err = run(&fake, hung(WORK), vec![]).unwrap_err();
        assert!(err.to_string().contains("apfs mount"), "{err}");
        assert!(!fake.calls().iter().any(|c| c.starts_with("unmount")));
        assert!(
            choose_source(
                Path::new(WORK),
                Some("smb://michael@tower/Work"),
                Some(&apfs),
                Path::new("/h/remount.conf")
            )
            .is_err()
        );
    }

    #[test]
    fn lsof_errors_mean_unknown_users_never_idle() {
        assert_eq!(lsof_users(Some(1), "", "", 7), Ok(vec![]));
        assert_eq!(
            lsof_users(Some(0), "p9\ncrustc\n", "", 7),
            Ok(vec!["pid 9 (rustc)".to_owned()])
        );
        // Status 1 with an inspection error is not "no users".
        let err = lsof_users(
            Some(1),
            "",
            "lsof: can't stat() smbfs file system /Volumes/Work",
            7,
        )
        .unwrap_err();
        assert!(
            err.contains("could not inspect") && err.contains("can't stat()"),
            "{err}"
        );
        assert!(lsof_users(Some(0), "p9\n", "lsof: WARNING", 7).is_err());
        assert!(lsof_users(None, "", "", 7).is_err());
        assert!(lsof_users(Some(2), "", "", 7).is_err());
        // And recovery then refuses to unmount (as for any users_of error).
        let fake = Fake {
            table: RefCell::new(vec![smb_entry("//michael@tower/Work", WORK)]),
            users: lsof_users(Some(1), "", "lsof: status error", 7),
            ..Fake::default()
        };
        assert!(run(&fake, hung(WORK), vec![]).is_err());
        assert!(!fake.calls().iter().any(|c| c.starts_with("unmount")));
    }

    #[test]
    fn a_gone_path_is_probed_through_its_parent() {
        let conf = Path::new("/Volumes/Work/dev-host/dev-host.conf");
        let root = Path::new("/Volumes/Work/dev-host");
        assert_eq!(probe_dir(root, Ok(true)), Some(root.to_path_buf()));
        assert_eq!(probe_dir(conf, Ok(false)), Some(root.to_path_buf()));
        // An absent optional dev-host.conf on a share that woke up is an answer, not a hang.
        assert_eq!(
            probe_dir(conf, Err(std::io::ErrorKind::NotFound)),
            Some(root.to_path_buf())
        );
        assert_eq!(probe_dir(conf, Err(std::io::ErrorKind::TimedOut)), None);
    }

    #[test]
    fn a_hung_share_in_use_is_never_force_unmounted() {
        // Builds still have files open on it: report them and touch nothing.
        let fake = Fake {
            table: RefCell::new(vec![smb_entry("//michael@tower/Work", WORK)]),
            users: Ok(vec!["pid 412 (rustc)".to_owned()]),
            ..Fake::default()
        };
        let err = run(&fake, hung(WORK), vec![]).unwrap_err();
        assert!(err.to_string().contains("pid 412 (rustc)"), "{err}");
        assert!(err.to_string().contains("not force-unmounted"), "{err}");
        assert_eq!(fake.calls(), vec![grace_probe(), format!("users {WORK}")]);

        // Not knowing whether it is idle is not idle either.
        let fake = Fake {
            table: RefCell::new(vec![smb_entry("//michael@tower/Work", WORK)]),
            users: Err("/usr/sbin/lsof did not finish within 10s".to_owned()),
            ..Fake::default()
        };
        let err = run(&fake, hung(WORK), vec![]).unwrap_err();
        assert!(
            err.to_string().contains("could not be shown to be idle"),
            "{err}"
        );
        assert!(!fake.calls().iter().any(|c| c.starts_with("unmount")));
    }

    #[test]
    fn the_failure_says_what_the_mount_table_and_context_showed() {
        let mut entry = smb_entry("//GUEST:@tower/Work", WORK);
        entry.owner = Some("admin".to_owned());
        let fake = Fake {
            table: RefCell::new(vec![entry.clone()]),
            ..Fake::default()
        };
        let shown = run(&fake, hung(WORK), vec![]).unwrap_err().to_string();
        assert!(
            shown.contains(
                "mount table: //GUEST:@tower/Work on /Volumes/Work (smbfs, mounted by admin)"
            ),
            "{shown}"
        );
        assert!(
            shown.contains("this check runs as michael in launchd session Background"),
            "{shown}"
        );
        assert!(
            shown.contains("the mount belongs to admin, not to michael"),
            "{shown}"
        );
        let none = diagnose(Path::new(WORK), None, &Context::default());
        assert_eq!(
            none,
            "/Volumes/Work is not in the mount table; this check runs as unknown in launchd \
             session unknown"
        );
    }

    #[test]
    fn a_mount_always_leaves_time_to_undo_a_guest_result() {
        let fake = Fake {
            configured: vec![(PathBuf::from(WORK), "smb://michael@tower/Work".to_owned())],
            mounts_as: Some("//GUEST:@tower/Work".to_owned()),
            ..Fake::default()
        };
        let err = run(&fake, missing(WORK), vec![]).unwrap_err();
        assert!(err.to_string().contains("unmounted it again"), "{err}");
        let limits = fake.limits.borrow().clone();
        let mount = limits.iter().find(|(what, _)| what == "mount").unwrap().1;
        let unmount = limits.iter().find(|(what, _)| what == "unmount").unwrap().1;
        assert!(mount <= RECOVERY_TIMEOUT - UNDO_RESERVE, "{mount:?}");
        assert!(
            unmount >= UNDO_RESERVE - Duration::from_secs(1),
            "{unmount:?}"
        );

        // A guest result that cannot be unmounted again says so instead of claiming it was.
        let fake = Fake {
            configured: vec![(PathBuf::from(WORK), "smb://michael@tower/Work".to_owned())],
            mounts_as: Some("//GUEST:@tower/Work".to_owned()),
            unmount_error: Some("Resource busy".to_owned()),
            ..Fake::default()
        };
        let err = run(&fake, missing(WORK), vec![]).unwrap_err().to_string();
        assert!(
            err.contains("unmounting it again failed (Resource busy)"),
            "{err}"
        );
        assert!(err.contains("by hand"), "{err}");
    }

    #[test]
    fn a_second_fault_is_tried_when_the_first_volume_was_already_tried() {
        const EXTRA: &str = "/Volumes/Extra";
        let fake = Fake {
            configured: vec![
                (
                    PathBuf::from(MODELS),
                    "smb://michael@tower/Models".to_owned(),
                ),
                (PathBuf::from(EXTRA), "smb://michael@tower/Extra".to_owned()),
            ],
            ..Fake::default()
        };
        let both = Failure {
            message: "both down".to_owned(),
            faults: vec![
                Fault::Missing(PathBuf::from(MODELS)),
                Fault::Missing(PathBuf::from(EXTRA)),
            ],
        };
        let err = run(
            &fake,
            missing(MODELS),
            vec![Err(both), Err(missing(MODELS))],
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::StillFailing { .. }), "{err:?}");
        assert!(
            fake.calls()
                .contains(&format!("mount //michael@tower/Extra {EXTRA}"))
        );
        let models = fake
            .calls()
            .iter()
            .filter(|c| c.starts_with("mount //michael@tower/Models"))
            .count();
        assert_eq!(models, 1);
    }

    #[test]
    fn mount_points_compare_without_case_and_netfs_needs_a_matching_share_name() {
        assert!(same_mount_point(
            Path::new("/Volumes/work"),
            Path::new(WORK)
        ));
        assert!(!same_mount_point(
            Path::new("/Volumes/Work-1"),
            Path::new(WORK)
        ));
        let table = vec![smb_entry("//michael@tower/Work", "/Volumes/work")];
        assert_eq!(
            verify_mounted(Path::new(WORK), &src("//michael@tower/Work"), &table),
            Ok(())
        );
        let err = mount_command(&src("//michael@tower/devshare"), Path::new(WORK)).unwrap_err();
        assert!(err.contains("/Volumes/devshare"), "{err}");
        // The share name compares without case, as the mount point does.
        assert!(mount_command(&src("//michael@tower/work"), Path::new(WORK)).is_ok());
    }

    #[test]
    fn lsof_output_lists_other_processes_only() {
        let text = "p100\ncdev-host\np412\ncrustc\nf12\np9\n";
        assert_eq!(
            parse_lsof(text, 100),
            vec!["pid 412 (rustc)".to_owned(), "pid 9".to_owned()]
        );
        assert!(parse_lsof("", 1).is_empty());
    }

    #[test]
    fn mount_table_reads_the_mounting_account() {
        let table = parse_mount_table(
            "//michael@tower/Work on /Volumes/Work (smbfs, nodev, nosuid, mounted by michael)\n\
             /dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)\n",
        );
        assert_eq!(table[0].owner.as_deref(), Some("michael"));
        assert_eq!(table[1].owner, None);
    }

    #[test]
    fn notices_escape_workflow_command_characters() {
        assert_eq!(escape_notice("50%\nnext\r"), "50%25%0Anext%0D");
    }
}
