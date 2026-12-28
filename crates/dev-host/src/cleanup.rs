//! `dev-host cleanup`: keeps this host's folder bounded (requirements E8 and E9).
//!
//! Several hosts may share one root, and a host cannot see another host's processes, so
//! cleanup deletes only inside this host's own folder `<root>/hosts/<host>/` ([`Host`]). What
//! it may delete there, and nothing else:
//! - build slots `build/<project>/<key>/slot-<n>/` whose stamp file is older than `age_days`;
//! - entries of `t/` and `campaigns/<project>/<id>/work/` folders whose newest file (a deep
//!   scan of every file, not the folder's own mtime) is older than `age_days`;
//! - when `build/` or `t/` is over its budget, the least recently used idle entries of that
//!   folder until it is under budget, warm build slots last. When a large one must go, the
//!   smaller ones that then need not go stay. When the entries in use are over the budget by
//!   themselves, the idle ones may still fill one budget of their own;
//! - when the shared `cache/` plus this host's `cache/` is over the cache budget, idle DevWorks
//!   macOS CI build folders `cache/devworks-ci/<runner>/target-macos`, least recently prepared
//!   first (that runner's `last-prepare` stamp), until it is under budget.
//!
//! The budgets apply to this host's folder. Its `locks/`, everything else in its `cache/`
//! (caches a tool updates in place) and every other folder in it are only measured. At the
//! root, the shared `weights/`, `cache/` and `campaigns/*/*/evidence/` (and any other top-level
//! folder) are only measured; `hosts/` is never entered except for this host's own folder.
//!
//! The CI build folders follow the rules of `tools/ci/mac-build-cache.py`, which every DevWorks
//! macOS job runs before and after it builds. Cleanup holds that helper's lock
//! (`devworks-ci/.lock`) while it removes them, keeps the folder of a runner with a live
//! `Runner.Worker`, and keeps all of them when a live worker cannot be named. A dry run only
//! reads, so it does not take the lock.
//!
//! An entry is never deleted while a cargo `.cargo-lock` in it is held, while a live process
//! has a file in it open (or mapped, or running) or uses it as its working folder, or when the
//! scan could not read all of it. Neither is a build slot given to a CI job that is still
//! running ([`crate::jobs`]), nor a `t/` entry used since the longest running job started: such
//! a job may have nothing open there yet. Build slots are deleted under their registry lock, so
//! `dev-host env` can't hand one out mid-delete.
//!
//! Live-process detection: Linux reads `/proc`; macOS and other Unix run `lsof` once per
//! cleanup; Windows reads the system handle table and each process's image, modules and mapped
//! files (the `windows` submodule). macOS and Windows see only the processes the current user
//! may inspect (run as the runner's user, or as root or an elevated administrator to see
//! everyone). If the scan fails, cleanup removes nothing.
//!
//! On Windows, run cleanup elevated. An unelevated process cannot open elevated ones, and
//! GitHub runner jobs on a Windows host usually run elevated, so an unelevated cleanup can
//! delete a folder such a job is using. Cleanup still runs unelevated (dry runs, hosts without
//! elevated jobs) but prints a warning note. Schedule it with highest privileges, for example
//! `schtasks /Create /TN dev-host-cleanup /SC DAILY /ST 03:00 /RL HIGHEST /TR "powershell
//! -NoProfile -File C:\path\to\cleanup.ps1"`, where the wrapper script runs `dev-host cleanup`.

use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::config::Budgets;
use crate::host::{HOSTS_DIR, Host};
use crate::jobs::Jobs;
use crate::slots::{self, BusyProbe};
use crate::{is_link, resolve};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// The folder in this host's `cache/` that holds one folder per DevWorks macOS CI runner. This
/// name and the three below are shared with `tools/ci/mac-build-cache.py`.
const CI_CACHES: &str = "devworks-ci";
/// The lock in [`CI_CACHES`] that every job's prepare and finish on this Mac take.
const CI_LOCK: &str = ".lock";
/// A runner's Cargo output folder.
const CI_TARGET: &str = "target-macos";
/// The file beside [`CI_TARGET`] whose mtime is the runner's last prepare.
const CI_STAMP: &str = "last-prepare";
/// How long cleanup waits for [`CI_LOCK`]. A prepare that measures and removes caches takes
/// minutes; past this, cleanup keeps the folders until its next run.
const CI_LOCK_WAIT: Duration = Duration::from_secs(10 * 60);

/// Lists the paths live processes use.
pub trait Liveness {
    /// Every path a live process has open, mapped or running, or uses as its working folder.
    fn open_paths(&self) -> Result<Vec<PathBuf>, String>;

    /// The GitHub Actions jobs running on this host.
    fn running_jobs(&self) -> Jobs {
        Jobs::running()
    }

    /// A limitation to print with the report when this platform's check is partial.
    fn limitation(&self) -> Option<&'static str> {
        None
    }
}

/// The real process scan for this platform (see the module docs).
pub struct ProcessLiveness;

#[cfg(target_os = "linux")]
impl Liveness for ProcessLiveness {
    fn open_paths(&self) -> Result<Vec<PathBuf>, String> {
        let procs = std::fs::read_dir("/proc").map_err(|e| format!("cannot read /proc: {e}"))?;
        let mut out = Vec::new();
        for entry in procs.flatten() {
            let pid_dir = entry.path();
            let is_pid = entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()));
            if !is_pid {
                continue;
            }
            for link in ["cwd", "exe", "root"] {
                if let Ok(target) = std::fs::read_link(pid_dir.join(link)) {
                    out.push(target);
                }
            }
            if let Ok(fds) = std::fs::read_dir(pid_dir.join("fd")) {
                out.extend(
                    fds.flatten()
                        .filter_map(|fd| std::fs::read_link(fd.path()).ok()),
                );
            }
            // A mapped file (a loaded library, an mmapped data file) needs no open descriptor.
            if let Ok(maps) = std::fs::read_to_string(pid_dir.join("maps")) {
                let mapped: HashSet<PathBuf> = mapped_paths(&maps).collect();
                out.extend(mapped);
            }
        }
        // `root` is "/" for nearly every process; it would make everything look live.
        out.retain(|p| p.parent().is_some());
        Ok(out)
    }
}

/// The files named in a `/proc/<pid>/maps` listing. Each line is `address perms offset dev
/// inode pathname`; only the pathname contains `/`, and it may contain spaces. A file deleted
/// while mapped carries a ` (deleted)` suffix.
#[cfg(any(target_os = "linux", test))]
fn mapped_paths(maps: &str) -> impl Iterator<Item = PathBuf> + '_ {
    maps.lines().filter_map(|line| {
        let path = &line[line.find('/')?..];
        Some(PathBuf::from(
            path.strip_suffix(" (deleted)").unwrap_or(path),
        ))
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
impl Liveness for ProcessLiveness {
    fn open_paths(&self) -> Result<Vec<PathBuf>, String> {
        use std::process::{Command, Stdio};
        let mut last_err = String::new();
        // launchd jobs may run without /usr/sbin on PATH.
        for lsof in ["lsof", "/usr/sbin/lsof"] {
            let out = match Command::new(lsof)
                .args(["-w", "-n", "-P", "-F", "n"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
            {
                Ok(out) => out,
                Err(e) => {
                    last_err = format!("cannot run {lsof}: {e}");
                    continue;
                }
            };
            let text = String::from_utf8_lossy(&out.stdout);
            let paths: Vec<PathBuf> = text
                .lines()
                .filter_map(|line| line.strip_prefix('n'))
                .filter(|name| name.starts_with('/'))
                .map(PathBuf::from)
                .collect();
            if paths.is_empty() {
                return Err(format!("{lsof} listed no open files ({})", out.status));
            }
            return Ok(paths);
        }
        Err(last_err)
    }
}

#[cfg(windows)]
pub(crate) mod windows;

/// Warning for an unelevated Windows cleanup, which cannot see elevated processes.
#[cfg(any(windows, test))]
const NOT_ELEVATED: &str = "Windows: cleanup is not elevated, so it cannot see elevated processes \
    (GitHub runner jobs usually are); a folder such a job uses may be \
    deleted. Run cleanup elevated (scheduled task with highest privileges).";

/// Warning when the elevation check itself failed.
#[cfg(any(windows, test))]
const ELEVATION_UNKNOWN: &str = "Windows: could not tell whether cleanup is elevated, so it may not see \
    elevated processes (GitHub runner jobs usually are); a folder such a \
    job uses may be deleted. Run cleanup elevated (scheduled task with \
    highest privileges).";

/// The warning for a Windows elevation check result; none when elevated.
#[cfg(any(windows, test))]
fn elevation_limitation(elevated: Result<bool, String>) -> Option<&'static str> {
    match elevated {
        Ok(true) => None,
        Ok(false) => Some(NOT_ELEVATED),
        Err(_) => Some(ELEVATION_UNKNOWN),
    }
}

#[cfg(windows)]
impl Liveness for ProcessLiveness {
    fn limitation(&self) -> Option<&'static str> {
        elevation_limitation(windows::is_elevated())
    }

    fn open_paths(&self) -> Result<Vec<PathBuf>, String> {
        // A name query that never returns would hang cleanup; give up instead, which removes
        // nothing. A stuck scan thread ends with the process.
        const LIMIT: Duration = Duration::from_secs(120);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(windows::open_paths());
        });
        rx.recv_timeout(LIMIT).unwrap_or_else(|_| {
            Err(format!(
                "the process scan did not finish within {} s",
                LIMIT.as_secs()
            ))
        })
    }
}

/// `path` in the form [`held_by_process`] compares. Windows names one file several ways:
/// `\\?\C:\a` (what `canonicalize` and `GetFinalPathNameByHandleW` return) and `C:\a` (what
/// the loader reports), `\\?\UNC\srv\share` and `\\srv\share`, in any letter case. Elsewhere
/// paths are compared as they are.
fn comparable(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(windows_comparable(&path.to_string_lossy()))
    } else {
        path.to_path_buf()
    }
}

/// A Windows path without its `\\?\` prefix, with `\` separators, in lower case.
fn windows_comparable(path: &str) -> String {
    let path = path.replace('/', "\\");
    let path = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        path
    };
    path.to_lowercase()
}

/// The drive-letter (or UNC) form of an NT device path such as `\Device\HarddiskVolume3\a`,
/// given `(drive, device)` pairs such as `("C:", "\Device\HarddiskVolume3")`.
#[cfg(any(windows, test))]
fn dos_path(device_path: &str, drives: &[(String, String)]) -> Option<String> {
    fn strip<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
        let head = s.get(..prefix.len())?;
        head.eq_ignore_ascii_case(prefix)
            .then(|| &s[prefix.len()..])
    }
    if let Some(rest) = strip(device_path, r"\Device\Mup\") {
        return Some(format!(r"\\{rest}"));
    }
    drives.iter().find_map(|(drive, device)| {
        let rest = strip(device_path, device)?;
        rest.starts_with('\\').then(|| format!("{drive}{rest}"))
    })
}

/// Which part of the root an entry belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    Build,
    T,
    CampaignWork,
    CiCache,
}

#[derive(Debug, Clone)]
pub struct Removed {
    pub path: PathBuf,
    pub bytes: u64,
    pub why: String,
}

#[derive(Debug, Clone)]
pub struct Skipped {
    pub path: PathBuf,
    pub why: String,
}

/// One line of the size report.
#[derive(Debug, Clone)]
pub struct Size {
    pub name: String,
    pub bytes: u64,
    pub budget: Option<u64>,
}

#[derive(Debug, Default)]
pub struct Report {
    pub dry_run: bool,
    pub removed: Vec<Removed>,
    pub skipped: Vec<Skipped>,
    /// Sizes after this run's deletions (projected on a dry run).
    pub sizes: Vec<Size>,
    pub over_budget: Vec<String>,
    pub errors: Vec<String>,
    pub notes: Vec<String>,
}

impl Report {
    pub fn render(&self) -> String {
        let verb = if self.dry_run {
            "would remove"
        } else {
            "removed"
        };
        let mut out = String::new();
        for r in &self.removed {
            out.push_str(&format!(
                "{verb} {} ({}, {})\n",
                r.path.display(),
                gb(r.bytes),
                r.why
            ));
        }
        if self.removed.is_empty() {
            out.push_str(&format!("{verb} nothing\n"));
        }
        for s in &self.skipped {
            out.push_str(&format!("kept {} ({})\n", s.path.display(), s.why));
        }
        if !self.sizes.is_empty() {
            out.push_str("sizes:\n");
            for s in &self.sizes {
                let budget = s
                    .budget
                    .map(|b| format!(" of {} budget", gb(b)))
                    .unwrap_or_default();
                out.push_str(&format!("  {:<32} {}{budget}\n", s.name, gb(s.bytes)));
            }
        }
        for o in &self.over_budget {
            out.push_str(&format!("over budget: {o}\n"));
        }
        for n in &self.notes {
            out.push_str(&format!("note: {n}\n"));
        }
        for e in &self.errors {
            out.push_str(&format!("error: {e}\n"));
        }
        out
    }
}

/// Bytes as GB (10^9) with two decimals.
pub fn gb(bytes: u64) -> String {
    format!("{:.2} GB", bytes as f64 / 1e9)
}

/// Bytes on disk and the newest file mtime under a path, without following symlinks.
#[derive(Debug, Clone, Copy)]
struct Usage {
    bytes: u64,
    newest_file: Option<SystemTime>,
    /// False when some part of the tree could not be read.
    complete: bool,
}

fn usage(path: &Path) -> Usage {
    let mut u = Usage {
        bytes: 0,
        newest_file: None,
        complete: true,
    };
    let mut seen = HashSet::new();
    add_usage(path, &mut u, &mut seen);
    u
}

fn add_usage(path: &Path, u: &mut Usage, seen: &mut HashSet<(u64, u64)>) {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            u.complete = false;
            return;
        }
    };
    u.bytes += disk_bytes(&meta, seen);
    if meta.is_dir() {
        match std::fs::read_dir(path) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => add_usage(&entry.path(), u, seen),
                        Err(_) => u.complete = false,
                    }
                }
            }
            Err(_) => u.complete = false,
        }
    } else if let Ok(modified) = meta.modified() {
        u.newest_file = Some(u.newest_file.map_or(modified, |n| n.max(modified)));
    }
}

/// Allocated bytes, counting each hard-linked file once per scan (cargo hard-links outputs).
#[cfg(unix)]
fn disk_bytes(meta: &std::fs::Metadata, seen: &mut HashSet<(u64, u64)>) -> u64 {
    use std::os::unix::fs::MetadataExt;
    if meta.nlink() > 1 && !meta.is_dir() && !seen.insert((meta.dev(), meta.ino())) {
        return 0;
    }
    meta.blocks() * 512
}

#[cfg(not(unix))]
fn disk_bytes(meta: &std::fs::Metadata, _seen: &mut HashSet<(u64, u64)>) -> u64 {
    if meta.is_dir() { 0 } else { meta.len() }
}

fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::symlink_metadata(path).ok()?.modified().ok()
}

fn idle_for(last_used: SystemTime, now: SystemTime) -> Duration {
    now.duration_since(last_used).unwrap_or(Duration::ZERO)
}

#[derive(Debug, Clone)]
struct Candidate {
    path: PathBuf,
    area: Area,
    /// `(key folder, slot number)` for build slots.
    slot: Option<(PathBuf, u32)>,
    bytes: u64,
    last_used: SystemTime,
    warm: bool,
    complete: bool,
    /// Set once removed or kept, so the budget pass doesn't retry it.
    settled: bool,
    /// Removed (or, on a dry run, would be).
    gone: bool,
}

fn children(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    out.sort();
    out
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Whether `path` itself lies strictly inside `root` (canonical): its parent, with every link
/// resolved, is `root` or below it. The last component is not resolved, since deleting a
/// symlink removes the link, not its target.
fn inside(path: &Path, root: &Path) -> bool {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => parent
            .canonicalize()
            .is_ok_and(|p| p.join(name).starts_with(root) && p.join(name) != root),
        _ => false,
    }
}

fn plain_candidate(path: PathBuf, area: Area) -> Candidate {
    let u = usage(&path);
    let last_used = u
        .newest_file
        .or_else(|| mtime(&path))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    Candidate {
        path,
        area,
        slot: None,
        bytes: u.bytes,
        last_used,
        warm: false,
        complete: u.complete,
        settled: false,
        gone: false,
    }
}

/// Removes a file or folder (a symlink is removed, never followed). A folder that holds
/// folders its owner cannot write (some tests leave them read-only) is made writable first.
fn remove_path(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path).or_else(|e| {
            if e.kind() != std::io::ErrorKind::PermissionDenied {
                return Err(e);
            }
            make_folders_writable(path)?;
            std::fs::remove_dir_all(path)
        }),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Gives the owner read, write and search permission on `dir` and every folder below it,
/// without following symlinks.
#[cfg(unix)]
fn make_folders_writable(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Ok(());
    }
    let mode = meta.permissions().mode();
    if mode & 0o700 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700))?;
    }
    for entry in std::fs::read_dir(dir)? {
        make_folders_writable(&entry?.path())?;
    }
    Ok(())
}

/// Elsewhere a folder's permissions do not stop deleting what it holds.
#[cfg(not(unix))]
fn make_folders_writable(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Whether every folder in `dir`, itself included, is on the volume with device number `device`.
#[cfg(unix)]
fn on_volume(dir: &Path, device: u64) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    if std::fs::symlink_metadata(dir)?.dev() != device {
        return Ok(false);
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && !on_volume(&entry.path(), device)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether nothing is mounted at `dir` or below it, seen from `own`'s volume.
#[cfg(unix)]
fn holds_no_mount(dir: &Path, own: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    on_volume(dir, std::fs::symlink_metadata(own)?.dev())
}

/// Elsewhere the CI build folders do not exist: their job runs only on macOS.
#[cfg(not(unix))]
fn holds_no_mount(_dir: &Path, _own: &Path) -> std::io::Result<bool> {
    Ok(true)
}

/// Whether `name` is a runner name `tools/ci/mac-build-cache.py` gives a cache folder.
fn is_runner_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Takes the CI helper's lock in `caches`, waiting at most `wait`; dropping the file releases
/// it. A lock file created here belongs to the folder's owner, so that a cleanup run as root
/// does not lock the runners out.
fn lock_ci_caches(caches: &Path, wait: Duration) -> Result<File, String> {
    let path = caches.join(CI_LOCK);
    if is_link(&path) {
        return Err(format!("{} is a symlink", path.display()));
    }
    let fail = |e: std::io::Error| format!("cannot lock {}: {e}", path.display());
    let mut options = OpenOptions::new();
    options.write(true);
    let file = match options.open(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            // Another job may create it first; both then lock the same file.
            let file = options
                .create(true)
                .truncate(false)
                .open(&path)
                .map_err(fail)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let owner = std::fs::symlink_metadata(caches).map_err(fail)?.uid();
                std::os::unix::fs::fchown(&file, Some(owner), None).map_err(fail)?;
            }
            file
        }
        other => other.map_err(fail)?,
    };
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::Error(e)) => return Err(fail(e)),
            Err(TryLockError::WouldBlock) if start.elapsed() >= wait => {
                return Err(format!(
                    "{} stayed held for {} s",
                    path.display(),
                    wait.as_secs()
                ));
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

/// Whether a path in `open` (already passed through [`comparable`]) is `path` or inside it.
fn held_by_process(path: &Path, open: &[PathBuf]) -> bool {
    let path = comparable(path);
    open.iter().any(|p| p.starts_with(&path))
}

/// The live processes' paths, in [`comparable`] form, or the error that stops cleanup.
fn live_paths(live: &dyn Liveness) -> Result<Vec<PathBuf>, String> {
    let mut open: Vec<PathBuf> = live
        .open_paths()
        .map_err(|e| {
            format!("cannot tell which folders live processes use ({e}); nothing was removed")
        })?
        .iter()
        .map(|p| comparable(p))
        .collect();
    open.sort();
    open.dedup();
    Ok(open)
}

struct Run<'a> {
    budgets: &'a Budgets,
    /// The canonical root every deleted path must lie inside, when cleaning a root.
    confine: Option<PathBuf>,
    now: SystemTime,
    open: Vec<PathBuf>,
    busy: &'a dyn BusyProbe,
    /// The CI jobs running after the scan.
    jobs: Jobs,
    report: Report,
}

impl Run<'_> {
    fn age_limit(&self) -> Duration {
        DAY * u32::try_from(self.budgets.age_days).unwrap_or(u32::MAX)
    }

    /// Whether `path` is a symlink, reported as kept: a link on the way to a candidate could
    /// lead outside the root.
    fn skip_link(&mut self, path: &Path) -> bool {
        let link = is_link(path);
        if link {
            self.report.skipped.push(Skipped {
                path: path.to_path_buf(),
                why: "a symlink; cleanup does not follow links".to_owned(),
            });
        }
        link
    }

    /// The entries of `dir`, or none when `dir` is a symlink.
    fn unlinked_children(&mut self, dir: &Path) -> Vec<PathBuf> {
        if self.skip_link(dir) {
            return Vec::new();
        }
        children(dir)
    }

    fn keep(&mut self, c: &mut Candidate, why: &str) {
        c.settled = true;
        self.report.skipped.push(Skipped {
            path: c.path.clone(),
            why: why.to_owned(),
        });
    }

    /// Why a CI job that is still running keeps `c`, if one does. A job may hold no file open in
    /// what it was given (while it checks model files, say), so this goes by when it was given:
    /// a build slot's stamp names the runner; a `t/` entry names none, so any entry used since
    /// the longest running job started is kept. A job whose runner cannot be named keeps what
    /// it may have been given too, up to the age limit.
    fn held_by_job(&self, c: &Candidate) -> Option<&'static str> {
        let (used, held) = match c.area {
            Area::Build => {
                let (runner, given) = slots::given_to_runner(&c.path)?;
                let at = SystemTime::UNIX_EPOCH + Duration::from_secs(given);
                (at, self.jobs.holds(&runner, given))
            }
            Area::T => {
                let used = mtime(&c.path).map_or(c.last_used, |m| m.max(c.last_used));
                (used, self.jobs.any_since(used, true))
            }
            Area::CampaignWork | Area::CiCache => return None,
        };
        if held {
            return Some(match c.area {
                Area::Build => "given to a CI job that is still running",
                _ => "used since a CI job that is still running started",
            });
        }
        (self.jobs.any_since(used, false) && idle_for(used, self.now) <= self.age_limit())
            .then_some("may belong to a running CI job whose runner has no name")
    }

    /// Why `c` cannot be removed now, if so.
    fn in_use(&self, c: &Candidate) -> Option<&'static str> {
        if !c.complete {
            Some("could not read all of it")
        } else if held_by_process(&c.path, &self.open) {
            Some("in use by a live process")
        } else {
            self.held_by_job(c)
        }
    }

    /// Deletes `c` (or records that it would) unless a liveness rule keeps it. A build slot
    /// whose stamp is newer than the scan saw (handed out since) is kept; with `recheck_age`,
    /// so is one whose stamp is now within the age limit.
    fn try_remove(&mut self, c: &mut Candidate, why: String, recheck_age: bool) -> bool {
        if let Some(root) = &self.confine
            && !inside(&c.path, root)
        {
            c.settled = true;
            self.report.errors.push(format!(
                "refusing {}: it resolves outside the dev-host root {}",
                c.path.display(),
                root.display()
            ));
            return false;
        }
        if let Some(why) = self.in_use(c) {
            self.keep(c, why);
            return false;
        }
        let dry_run = self.report.dry_run;
        let outcome: Result<Option<&str>, String> = match &c.slot {
            Some(_) if dry_run => Ok(self
                .busy
                .is_busy(&c.path)
                .then_some("its cargo lock is held")),
            Some((key_dir, slot)) => {
                let busy = self.busy;
                let (now, limit, scanned) = (self.now, self.age_limit(), c.last_used);
                let mut kept = None;
                slots::remove_slot(key_dir, *slot, &mut |dir| {
                    if busy.is_busy(dir) {
                        kept = Some("its cargo lock is held");
                        return Ok(false);
                    }
                    // `dev-host env` rewrites the stamp on every assignment, so a stamp newer
                    // than the scan means the slot was handed out since: budget eviction too.
                    let stamp = mtime(&dir.join(slots::STAMP_FILE));
                    if stamp.is_some_and(|s| s > scanned)
                        || (recheck_age && stamp.is_some_and(|s| idle_for(s, now) <= limit))
                    {
                        kept = Some("reassigned since the scan");
                        return Ok(false);
                    }
                    Ok(true)
                })
                .map(|_| kept)
            }
            None if self.busy.is_busy(&c.path) => Ok(Some("its cargo lock is held")),
            None if dry_run => Ok(None),
            None => remove_path(&c.path)
                .map(|()| None)
                .map_err(|e| format!("cannot remove {}: {e}", c.path.display())),
        };
        match outcome {
            Ok(None) => {
                c.settled = true;
                c.gone = true;
                self.report.removed.push(Removed {
                    path: c.path.clone(),
                    bytes: c.bytes,
                    why,
                });
                true
            }
            Ok(Some(reason)) => {
                self.keep(c, reason);
                false
            }
            Err(e) => {
                c.settled = true;
                self.report.errors.push(e);
                false
            }
        }
    }

    /// Removes idle runners' CI build folders in `own`'s `cache/`, least recently prepared
    /// first, until that `cache/` plus `shared` bytes is at most `budget`. Returns the bytes
    /// removed (or, on a dry run, that would be) and the bytes this measured in `cache/` before
    /// removing any, or none when it stopped before measuring.
    fn evict_ci_caches(
        &mut self,
        own: &Path,
        shared: u64,
        budget: u64,
        live: &dyn Liveness,
    ) -> Option<(u64, u64)> {
        let cache = own.join("cache");
        if self.skip_link(&cache) {
            return None;
        }
        let caches = cache.join(CI_CACHES);
        let mut targets = Vec::new();
        for runner in self.unlinked_children(&caches) {
            let name = file_name(&runner);
            let target = runner.join(CI_TARGET);
            if !is_runner_name(&name) || !is_real_dir(&runner) || self.skip_link(&target) {
                continue;
            }
            if is_real_dir(&target) {
                targets.push((name, runner, target));
            }
        }
        if targets.is_empty() {
            return None;
        }
        let _lock = if self.report.dry_run {
            None
        } else {
            match lock_ci_caches(&caches, CI_LOCK_WAIT) {
                Ok(lock) => Some(lock),
                Err(e) => {
                    self.report
                        .errors
                        .push(format!("{e}; kept every runner's CI build folder"));
                    return None;
                }
            }
        };
        // Checked under the lock: a job that starts later waits for the lock in its prepare
        // step, before it uses its folder.
        let busy = live.running_jobs();
        if let Some(why) = busy.unnamed() {
            self.report.notes.push(format!(
                "cannot tell which runners are running jobs ({why}); kept every runner's CI \
                 build folder"
            ));
            return None;
        }
        // A job may have removed folders while cleanup waited for the lock.
        targets.retain(|(_, _, target)| is_real_dir(target));
        let total = shared + usage(&cache).bytes;
        // A folder without a stamp sorts first, as in the CI helper.
        targets.sort_by_key(|(_, runner, _)| {
            mtime(&runner.join(CI_STAMP)).unwrap_or(SystemTime::UNIX_EPOCH)
        });
        let mut removed = 0;
        for (name, _, target) in targets {
            if total.saturating_sub(removed) <= budget {
                break;
            }
            let kept = if busy.is_running(&name) {
                Some("its runner is running a job".to_owned())
            } else {
                match holds_no_mount(&target, own) {
                    Ok(true) => None,
                    Ok(false) => Some("a volume is mounted in it".to_owned()),
                    Err(e) => Some(format!("could not read all of it: {e}")),
                }
            };
            if let Some(why) = kept {
                self.report.skipped.push(Skipped { path: target, why });
                continue;
            }
            let mut c = plain_candidate(target, Area::CiCache);
            let why = "over budget, least recently prepared CI build folder".to_owned();
            let gone = self.try_remove(&mut c, why, false);
            // A removal that failed partway still freed something.
            let left = match self.report.dry_run {
                true if gone => 0,
                true => c.bytes,
                false => usage(&c.path).bytes,
            };
            removed += c.bytes.saturating_sub(left);
        }
        Some((removed, total - shared))
    }
}

/// Which entries to evict to free `excess` bytes: the first ones of `sizes` (listed least
/// valuable first) that free it, without those that turn out not to be needed. When one large
/// entry must go, the small ones before it stay. All of them when even that is too little.
fn to_evict(sizes: &[u64], excess: u64) -> Vec<usize> {
    let mut freed = 0u64;
    let mut chosen = Vec::new();
    for (i, size) in sizes.iter().enumerate() {
        if freed >= excess {
            break;
        }
        freed += size;
        chosen.push(i);
    }
    for n in (0..chosen.len()).rev() {
        let size = sizes[chosen[n]];
        if freed - size.min(freed) >= excess {
            freed -= size;
            chosen.remove(n);
        }
    }
    chosen
}

/// Runs cleanup on this host's folder of `host`'s root. `now` is the reference time for ages.
pub fn run(
    host: &Host,
    budgets: &Budgets,
    dry_run: bool,
    now: SystemTime,
    live: &dyn Liveness,
    busy: &dyn BusyProbe,
) -> Result<Report, String> {
    let root = host
        .root()
        .canonicalize()
        .map_err(|e| format!("cannot resolve {}: {e}", host.root().display()))?;
    // A linked `hosts/` or host folder could lead into another host's folder or off the root.
    let own = crate::confine(&root.join(HOSTS_DIR).join(host.name()), &root, &root)?;
    let open = live_paths(live)?;
    let mut run = Run {
        budgets,
        confine: Some(own.clone()),
        now,
        open,
        busy,
        jobs: Jobs::default(),
        report: Report {
            dry_run,
            ..Report::default()
        },
    };
    if let Some(note) = live.limitation() {
        run.report.notes.push(note.to_owned());
    }

    // Scan. A symlinked folder on the way to a candidate could lead outside the host's folder,
    // so no level is followed through a link: the areas, projects and campaigns included.
    let mut candidates = Vec::new();
    let mut build_other = 0u64;
    for project in run.unlinked_children(&own.join("build")) {
        if !is_real_dir(&project) {
            build_other += usage(&project).bytes;
            continue;
        }
        for key_dir in children(&project) {
            if !is_real_dir(&key_dir) {
                build_other += usage(&key_dir).bytes;
                continue;
            }
            let entries = match slots::entries(&key_dir) {
                Ok(entries) => entries,
                Err(e) => {
                    run.report.errors.push(e);
                    continue;
                }
            };
            for path in children(&key_dir) {
                let slot = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_prefix("slot-"))
                    .and_then(|n| n.parse::<u32>().ok());
                match slot {
                    Some(slot) if is_real_dir(&path) => {
                        let mut c = plain_candidate(path, Area::Build);
                        if let Some(stamp) = mtime(&c.path.join(slots::STAMP_FILE)) {
                            c.last_used = stamp;
                        }
                        c.warm = entries.iter().any(|e| e.slot == slot && e.warm);
                        c.slot = Some((key_dir.clone(), slot));
                        candidates.push(c);
                    }
                    _ => build_other += usage(&path).bytes,
                }
            }
        }
    }
    for path in run.unlinked_children(&own.join("t")) {
        candidates.push(plain_candidate(path, Area::T));
    }
    for project in run.unlinked_children(&own.join("campaigns")) {
        for campaign in run.unlinked_children(&project) {
            if run.skip_link(&campaign) {
                continue;
            }
            let work = campaign.join("work");
            if is_real_dir(&work) {
                candidates.push(plain_candidate(work, Area::CampaignWork));
            }
        }
    }
    let campaigns_total = usage(&own.join("campaigns")).bytes;

    // Listed after the scan: a job that starts later stamps its slot later than the scan saw,
    // which `try_remove` checks.
    run.jobs = live.running_jobs();
    if let Some(why) = run.jobs.unnamed() {
        run.report.notes.push(format!(
            "{why}; kept the build slots and t/ entries its job may use"
        ));
    }

    // E8: age.
    let limit = run.age_limit();
    for c in candidates.iter_mut() {
        let idle = idle_for(c.last_used, now);
        if idle > limit {
            let why = format!("idle {} days", idle.as_secs() / DAY.as_secs());
            run.try_remove(c, why, true);
        }
    }

    // E9: budgets for this host's build/ and t/.
    for (area, budget, other) in [
        (Area::Build, budgets.build, build_other),
        (Area::T, budgets.t, 0),
    ] {
        let Some(budget) = budget else { continue };
        let mut total = bytes_in(&candidates, area, false) + other;
        if total <= budget {
            continue;
        }
        // Settle what must stay first, so the choice is among what can go.
        for c in candidates
            .iter_mut()
            .filter(|c| c.area == area && !c.settled)
        {
            let why = run
                .in_use(c)
                .or_else(|| busy.is_busy(&c.path).then_some("its cargo lock is held"));
            if let Some(why) = why {
                run.keep(c, why);
            }
        }
        // More than one pass only when something came into use meanwhile.
        loop {
            let kept = other
                + candidates
                    .iter()
                    .filter(|c| c.area == area && c.settled && !c.gone)
                    .map(|c| c.bytes)
                    .sum::<u64>();
            // When what must stay is over the budget by itself, removing the rest cannot get
            // the folder under it; then only the rest is held to the budget.
            let goal = if kept > budget { kept + budget } else { budget };
            if total <= goal {
                break;
            }
            let mut order: Vec<usize> = (0..candidates.len())
                .filter(|&i| candidates[i].area == area && !candidates[i].settled)
                .collect();
            order.sort_by_key(|&i| (candidates[i].warm, candidates[i].last_used));
            let sizes: Vec<u64> = order.iter().map(|&i| candidates[i].bytes).collect();
            let chosen = to_evict(&sizes, total - goal);
            if chosen.is_empty() {
                break;
            }
            for i in chosen.into_iter().map(|n| order[n]) {
                let c = &mut candidates[i];
                let why = if c.warm {
                    "over budget, warm slot".to_owned()
                } else {
                    "over budget, least recently used".to_owned()
                };
                if run.try_remove(c, why, false) {
                    total = total.saturating_sub(c.bytes);
                }
            }
        }
    }

    // The cache budget covers the shared cache/ and this host's; only idle CI build folders in
    // this host's are removed.
    let cache_bytes = |dir: PathBuf| {
        if is_real_dir(&dir) {
            usage(&dir).bytes
        } else {
            0
        }
    };
    let shared_cache = cache_bytes(root.join("cache"));
    let mut own_cache = cache_bytes(own.join("cache"));
    if let Some(budget) = budgets.cache
        && shared_cache + own_cache > budget
        && let Some((removed, measured)) = run.evict_ci_caches(&own, shared_cache, budget, live)
    {
        own_cache = measured.saturating_sub(removed);
    }
    let cache_total = shared_cache + own_cache;

    // Report sizes after deletions: this host's folder, then the shared top level.
    let prefix = format!("{HOSTS_DIR}/{}/", host.name());
    let work_total = bytes_in(&candidates, Area::CampaignWork, false);
    let mut sizes = Vec::new();
    let mut loose = 0u64;
    for path in children(&own) {
        let name = file_name(&path);
        if !is_real_dir(&path) {
            loose += usage(&path).bytes;
            continue;
        }
        let (bytes, budget) = match name.as_str() {
            "build" => (
                bytes_in(&candidates, Area::Build, false) + build_other,
                budgets.build,
            ),
            "t" => (bytes_in(&candidates, Area::T, false), budgets.t),
            "campaigns" => (
                campaigns_total.saturating_sub(bytes_in(&candidates, Area::CampaignWork, true)),
                None,
            ),
            "docker" => (usage(&path).bytes, budgets.docker),
            "cache" => (own_cache, None),
            _ => (usage(&path).bytes, None),
        };
        sizes.push(Size {
            name: format!("{prefix}{name}/"),
            bytes,
            budget,
        });
        if name == "campaigns" {
            sizes.push(Size {
                name: format!("{prefix}campaigns/*/*/work"),
                bytes: work_total,
                budget: budgets.campaigns_work,
            });
        }
    }
    if loose > 0 {
        sizes.push(Size {
            name: format!("(files in {prefix})"),
            bytes: loose,
            budget: None,
        });
    }
    let mut loose = 0u64;
    for path in children(&root) {
        let name = file_name(&path);
        if name == HOSTS_DIR {
            // Other hosts' folders are theirs to measure.
            continue;
        }
        if !is_real_dir(&path) {
            loose += usage(&path).bytes;
            continue;
        }
        let bytes = if name == "cache" {
            shared_cache
        } else {
            usage(&path).bytes
        };
        sizes.push(Size {
            name: format!("{name}/"),
            bytes,
            budget: None,
        });
    }
    if budgets.cache.is_some() || cache_total > 0 {
        sizes.push(Size {
            name: format!("cache/ + {prefix}cache/"),
            bytes: cache_total,
            budget: budgets.cache,
        });
    }
    if loose > 0 {
        sizes.push(Size {
            name: "(files at root)".to_owned(),
            bytes: loose,
            budget: None,
        });
    }
    for s in &sizes {
        if let Some(budget) = s.budget
            && s.bytes > budget
        {
            run.report.over_budget.push(format!(
                "{} is {} against a {} budget",
                s.name,
                gb(s.bytes),
                gb(budget)
            ));
        }
    }
    run.report.sizes = sizes;
    Ok(run.report)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Total bytes of `area`'s candidates that are gone (`gone`) or still there (`!gone`).
fn bytes_in(candidates: &[Candidate], area: Area, gone: bool) -> u64 {
    candidates
        .iter()
        .filter(|c| c.area == area && c.gone == gone)
        .map(|c| c.bytes)
        .sum()
}

/// `cleanup --migrate`: deletes an old copy outside the root under the same liveness rules.
///
/// Refuses a symlink, a filesystem root, `home` or anything containing it, the root itself,
/// anything containing the root, and anything inside the root (cleanup manages that).
pub fn migrate(
    root: &Path,
    target: &Path,
    home: Option<&Path>,
    cwd: &Path,
    dry_run: bool,
    live: &dyn Liveness,
    busy: &dyn BusyProbe,
) -> Result<Report, String> {
    let absolute = if target.is_absolute() {
        target.to_path_buf()
    } else {
        cwd.join(target)
    };
    let shown = target.display();
    match std::fs::symlink_metadata(&absolute) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "{shown} is a symlink; remove the link itself, or name the folder it points to"
            ));
        }
        Ok(_) => {}
        Err(e) => return Err(format!("{shown}: {e}")),
    }
    // The target exists, so resolve it as the OS will open it: `a/link/../b` is the `b` beside
    // the link's target, not `a/b`.
    let path = absolute
        .canonicalize()
        .map_err(|e| format!("cannot resolve {shown}: {e}"))?;
    let root = resolve(root, cwd);
    if path.parent().is_none() {
        return Err(format!("refusing {shown}: it is a filesystem root"));
    }
    if path == root || root.starts_with(&path) {
        return Err(format!(
            "refusing {shown}: it is or contains the dev-host root {}",
            root.display()
        ));
    }
    if path.starts_with(&root) {
        return Err(format!(
            "refusing {shown}: it is inside the dev-host root; `dev-host cleanup` manages that"
        ));
    }
    if let Some(home) = home {
        let home = resolve(home, cwd);
        if home.starts_with(&path) {
            return Err(format!(
                "refusing {shown}: it is or contains the home folder {}",
                home.display()
            ));
        }
    }
    let open = live_paths(live)?;
    let mut run = Run {
        budgets: &Budgets::default(),
        confine: None,
        now: SystemTime::now(),
        open,
        busy,
        jobs: Jobs::default(),
        report: Report {
            dry_run,
            ..Report::default()
        },
    };
    if let Some(note) = live.limitation() {
        run.report.notes.push(note.to_owned());
    }
    let mut c = plain_candidate(path, Area::T);
    run.try_remove(&mut c, "migrated copy".to_owned(), false);
    Ok(run.report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slots::{CARGO_LOCK, CargoLockProbe};
    use crate::testutil::Scratch;

    #[test]
    fn elevation_warning_is_chosen_by_token_state() {
        assert_eq!(elevation_limitation(Ok(true)), None);
        let off = elevation_limitation(Ok(false)).unwrap();
        assert!(off.contains("not elevated") && off.contains("highest privileges"));
        let unknown = elevation_limitation(Err("denied".into())).unwrap();
        assert!(unknown.contains("could not tell"));
    }

    struct NoProcesses;
    impl Liveness for NoProcesses {
        fn running_jobs(&self) -> Jobs {
            Jobs::default()
        }
        fn open_paths(&self) -> Result<Vec<PathBuf>, String> {
            Ok(Vec::new())
        }
    }

    struct Listed(Vec<PathBuf>);
    impl Liveness for Listed {
        fn running_jobs(&self) -> Jobs {
            Jobs::default()
        }
        fn open_paths(&self) -> Result<Vec<PathBuf>, String> {
            Ok(self.0.clone())
        }
    }

    /// The real process scan without the CI jobs running on this host: these tests run in one.
    struct RealScan;
    impl Liveness for RealScan {
        fn open_paths(&self) -> Result<Vec<PathBuf>, String> {
            ProcessLiveness.open_paths()
        }
        fn running_jobs(&self) -> Jobs {
            Jobs::default()
        }
    }

    struct Broken;
    impl Liveness for Broken {
        fn open_paths(&self) -> Result<Vec<PathBuf>, String> {
            Err("no lsof".into())
        }
    }

    fn days_ago(days: u64) -> SystemTime {
        SystemTime::now() - DAY * u32::try_from(days).unwrap()
    }

    fn write_aged(path: &Path, bytes: usize, at: SystemTime) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![7u8; bytes]).unwrap();
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    fn set_mtime(path: &Path, at: SystemTime) {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    /// The cargo lock probe, with every (made-up) worktree present so each gets its own slot.
    struct Present;
    impl slots::BusyProbe for Present {
        fn is_busy(&self, slot_dir: &Path) -> bool {
            slots::BusyProbe::is_busy(&CargoLockProbe, slot_dir)
        }
        fn worktree_gone(&self, _: &str) -> bool {
            false
        }
    }

    /// A slot under `<own>/build/demo/key/` with a payload file, stamped `stamp_age` days ago.
    fn slot(own: &Path, worktree: &str, warm: bool, stamp_age: u64, bytes: usize) -> PathBuf {
        let key = own.join("build/demo/key");
        let dir = slots::assign(&key, worktree, 8, 0, warm, &Present).unwrap();
        write_aged(&dir.join("debug/payload"), bytes, days_ago(stamp_age));
        set_mtime(&dir.join(slots::STAMP_FILE), days_ago(stamp_age));
        dir
    }

    fn budgets(f: impl FnOnce(&mut Budgets)) -> Budgets {
        let mut b = Budgets::from_config(&Default::default()).unwrap();
        f(&mut b);
        b
    }

    /// A host named `name` on the scratch root, and its folder (created). Everything cleanup
    /// may delete lives in that folder.
    fn host_named(scratch: &Scratch, name: &str) -> (Host, PathBuf) {
        let host = Host::new(scratch.path().join("root"), name).unwrap();
        std::fs::create_dir_all(host.dir()).unwrap();
        let own = host.dir();
        (host, own)
    }

    fn host(scratch: &Scratch) -> (Host, PathBuf) {
        host_named(scratch, "mac-a")
    }

    #[test]
    fn age_rule_removes_stale_entries_and_keeps_protected_folders() {
        let scratch = Scratch::new("cleanup-age");
        let (host, own) = host(&scratch);
        let stale_slot = slot(&own, "/w/old", false, 8, 10);
        let fresh_slot = slot(&own, "/w/new", false, 1, 10);
        // Directory mtime is fresh, but the newest file is 8 days old: deep scan wins.
        write_aged(&own.join("t/oldtmp01/a/b/f"), 10, days_ago(8));
        write_aged(&own.join("t/newtmp01/a/f"), 10, days_ago(8));
        write_aged(&own.join("t/newtmp01/g"), 10, days_ago(2));
        write_aged(&own.join("campaigns/p/c1/work/x"), 10, days_ago(9));
        write_aged(&own.join("locks/apple-metal.lock"), 0, days_ago(90));
        // Shared folders at the root: measured, never cleaned, however old.
        let root = host.root();
        write_aged(&root.join("campaigns/p/c1/evidence/x"), 10, days_ago(90));
        write_aged(&root.join("weights/p/w.bin"), 10, days_ago(90));
        write_aged(&root.join("cache/p/c.bin"), 10, days_ago(90));

        let report = run(
            &host,
            &budgets(|_| {}),
            false,
            SystemTime::now(),
            &NoProcesses,
            &CargoLockProbe,
        )
        .unwrap();
        assert!(!stale_slot.exists());
        assert!(fresh_slot.exists());
        assert!(!own.join("t/oldtmp01").exists());
        assert!(own.join("t/newtmp01").exists());
        assert!(!own.join("campaigns/p/c1/work").exists());
        assert!(root.join("campaigns/p/c1/evidence/x").exists());
        assert!(root.join("weights/p/w.bin").exists());
        assert!(root.join("cache/p/c.bin").exists());
        assert!(own.join("locks/apple-metal.lock").exists());
        assert_eq!(report.removed.len(), 3, "{}", report.render());
        assert!(report.errors.is_empty(), "{}", report.render());
        let entries = slots::entries(&own.join("build/demo/key")).unwrap();
        assert_eq!(entries.len(), 1, "the removed slot leaves the registry");
        let text = report.render();
        for name in [
            "hosts/mac-a/build/",
            "hosts/mac-a/t/",
            "hosts/mac-a/campaigns/",
            "hosts/mac-a/campaigns/*/*/work",
            "hosts/mac-a/locks/",
            "  campaigns/",
            "  weights/",
            "  cache/",
        ] {
            assert!(text.contains(name), "size line for {name}: {text}");
        }
    }

    #[test]
    fn cleanup_never_touches_another_hosts_folder_or_shared_folders() {
        let scratch = Scratch::new("cleanup-hosts");
        let (host_a, own_a) = host_named(&scratch, "mac-a");
        let (_host_b, own_b) = host_named(&scratch, "mac-b");
        let root = host_a.root().to_path_buf();
        // Both hosts hold the same stale entries; only mac-a runs cleanup, with zero budgets.
        for own in [&own_a, &own_b] {
            slot(own, "/w/same-path", false, 30, 10);
            write_aged(&own.join("t/old00001/f"), 10, days_ago(30));
            write_aged(&own.join("campaigns/p/c1/work/x"), 10, days_ago(30));
        }
        write_aged(&root.join("campaigns/p/c1/evidence/x"), 10, days_ago(90));
        write_aged(&root.join("weights/p/w.bin"), 10, days_ago(90));
        write_aged(&root.join("cache/p/c.bin"), 10, days_ago(90));
        write_aged(&own_a.join("cache/p/DerivedData/x"), 10, days_ago(90));
        let zero = budgets(|b| {
            b.build = Some(0);
            b.t = Some(0);
            b.cache = Some(0);
            b.campaigns_work = Some(0);
        });
        let report = run(
            &host_a,
            &zero,
            false,
            SystemTime::now(),
            &NoProcesses,
            &CargoLockProbe,
        )
        .unwrap();
        let text = report.render();
        assert_eq!(report.removed.len(), 3, "{text}");
        for r in &report.removed {
            assert!(r.path.starts_with(&own_a), "{}: {text}", r.path.display());
        }
        assert!(!own_a.join("t/old00001").exists());
        for kept in [
            own_b.join("build/demo/key/slot-0/debug/payload"),
            own_b.join("t/old00001/f"),
            own_b.join("campaigns/p/c1/work/x"),
            root.join("campaigns/p/c1/evidence/x"),
            root.join("weights/p/w.bin"),
            root.join("cache/p/c.bin"),
            own_a.join("cache/p/DerivedData/x"),
        ] {
            assert!(kept.exists(), "{} was deleted: {text}", kept.display());
        }
        assert_eq!(
            slots::entries(&own_b.join("build/demo/key")).unwrap().len(),
            1
        );
        // The other host is never measured either; the shared cache is reported over budget.
        assert!(!text.contains("mac-b"), "{text}");
        assert!(text.contains("hosts/mac-a/cache/"), "{text}");
        let cache = report
            .sizes
            .iter()
            .find(|s| s.name == "cache/ + hosts/mac-a/cache/")
            .expect("combined cache line");
        let parts: u64 = report
            .sizes
            .iter()
            .filter(|s| s.name == "cache/" || s.name == "hosts/mac-a/cache/")
            .map(|s| s.bytes)
            .sum();
        assert_eq!(cache.bytes, parts, "{text}");
        assert!(
            report
                .over_budget
                .iter()
                .any(|o| o.starts_with("cache/ + ")),
            "{text}"
        );
    }

    #[test]
    fn dry_run_deletes_nothing() {
        let scratch = Scratch::new("cleanup-dry");
        let (host, own) = host(&scratch);
        let stale_slot = slot(&own, "/w/old", false, 8, 10);
        write_aged(&own.join("t/oldtmp01/f"), 10, days_ago(8));
        let report = run(
            &host,
            &budgets(|_| {}),
            true,
            SystemTime::now(),
            &NoProcesses,
            &CargoLockProbe,
        )
        .unwrap();
        assert_eq!(report.removed.len(), 2);
        assert!(stale_slot.exists());
        assert!(own.join("t/oldtmp01/f").exists());
        assert!(report.render().contains("would remove"));
    }

    #[test]
    fn held_cargo_lock_and_listed_processes_keep_stale_entries() {
        let scratch = Scratch::new("cleanup-live");
        let (host, own) = host(&scratch);
        let locked_slot = slot(&own, "/w/locked", false, 8, 10);
        let lock_path = locked_slot.join("debug").join(CARGO_LOCK);
        std::fs::write(&lock_path, "").unwrap();
        let held = OpenOptions::new().write(true).open(&lock_path).unwrap();
        held.lock().unwrap();
        write_aged(&own.join("t/inuse001/f"), 10, days_ago(8));
        let report = run(
            &host,
            &budgets(|_| {}),
            false,
            SystemTime::now() + DAY,
            &Listed(vec![own.join("t/inuse001/f")]),
            &CargoLockProbe,
        )
        .unwrap();
        assert!(locked_slot.exists());
        assert!(own.join("t/inuse001/f").exists());
        assert!(report.removed.is_empty(), "{}", report.render());
        let text = report.render();
        assert!(text.contains("cargo lock is held"), "{text}");
        assert!(text.contains("live process"), "{text}");
        drop(held);
    }

    #[cfg(unix)]
    #[test]
    fn stale_entries_holding_read_only_folders_are_removed() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new("cleanup-readonly");
        let (host, own) = host(&scratch);
        write_aged(&own.join("t/rdonly01/bundle/model/f"), 10, days_ago(8));
        let outside = scratch.path().join("outside");
        write_aged(&outside.join("f"), 10, days_ago(8));
        std::os::unix::fs::symlink(&outside, own.join("t/rdonly01/bundle/link")).unwrap();
        for dir in ["t/rdonly01/bundle/model", "t/rdonly01/bundle"] {
            std::fs::set_permissions(own.join(dir), std::fs::Permissions::from_mode(0o555))
                .unwrap();
        }
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o555)).unwrap();
        // The link's own time is now, so judge ages from 8 days ahead.
        let report = run(
            &host,
            &budgets(|_| {}),
            false,
            SystemTime::now() + 8 * DAY,
            &NoProcesses,
            &CargoLockProbe,
        )
        .unwrap();
        let text = report.render();
        assert!(!own.join("t/rdonly01").exists(), "{text}");
        assert!(report.errors.is_empty(), "{text}");
        // The linked folder outside the entry is neither followed nor changed.
        let mode = std::fs::metadata(&outside).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o555);
        assert!(outside.join("f").exists());
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn real_process_scan_sees_an_open_file_and_a_working_folder() {
        let scratch = Scratch::new("cleanup-proc");
        let (host, own) = host(&scratch);
        write_aged(&own.join("t/openfile/f"), 10, days_ago(8));
        write_aged(&own.join("t/cwdhere1/f"), 10, days_ago(8));
        write_aged(&own.join("t/idle0001/f"), 10, days_ago(8));
        let _open = File::open(own.join("t/openfile/f")).unwrap();
        // The child reads its stdin until the test closes it, so it outlives both scans
        // however long a loaded machine makes them. A child with a fixed lifetime (it was
        // `sleep 60`) could exit mid-scan, and cleanup then rightly removed its old folder.
        #[cfg(unix)]
        let reader = "cat";
        #[cfg(windows)]
        let reader = "findstr";
        let mut child = std::process::Command::new(reader)
            .args(cfg!(windows).then_some("x"))
            .current_dir(own.join("t/cwdhere1"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // A Windows child opens its working folder while it starts, after `spawn` returns.
        let started = poll(Duration::from_secs(10), || {
            held_by_process(&own.join("t/cwdhere1"), &live_paths(&RealScan).unwrap())
        });
        let report = run(
            &host,
            &budgets(|_| {}),
            false,
            SystemTime::now(),
            &RealScan,
            &CargoLockProbe,
        );
        let alive = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(started, "the child's working folder was never listed");
        assert!(alive, "the child exited before cleanup finished its scan");
        let report = report.unwrap();
        assert!(!own.join("t/idle0001").exists(), "{}", report.render());
        assert!(own.join("t/openfile/f").exists(), "{}", report.render());
        assert!(own.join("t/cwdhere1").exists(), "{}", report.render());
    }

    /// Whether `check` holds within `limit`, tried every 50 ms.
    fn poll(limit: Duration, mut check: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + limit;
        loop {
            if check() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn windows_paths_compare_without_prefix_or_case() {
        assert_eq!(
            windows_comparable(r"\\?\C:\Data\Root\t\A"),
            r"c:\data\root\t\a"
        );
        assert_eq!(windows_comparable(r"C:/Data/Root"), r"c:\data\root");
        assert_eq!(windows_comparable(r"\\?\UNC\Srv\Share\x"), r"\\srv\share\x");
        assert_eq!(windows_comparable(r"\\srv\share\x"), r"\\srv\share\x");
    }

    #[test]
    fn mapped_device_paths_become_drive_letter_paths() {
        let drives = vec![
            ("C:".to_owned(), r"\Device\HarddiskVolume3".to_owned()),
            ("D:".to_owned(), r"\Device\HarddiskVolume30".to_owned()),
        ];
        let dos = |p: &str| dos_path(p, &drives);
        assert_eq!(
            dos(r"\Device\HarddiskVolume3\Root\t\x.bin").as_deref(),
            Some(r"C:\Root\t\x.bin")
        );
        assert_eq!(dos(r"\device\harddiskvolume30\a").as_deref(), Some(r"D:\a"));
        assert_eq!(
            dos(r"\Device\Mup\srv\share\f").as_deref(),
            Some(r"\\srv\share\f")
        );
        assert_eq!(dos(r"\Device\HarddiskVolume9\a"), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_spellings_of_one_folder_match() {
        let open: Vec<PathBuf> = [r"C:\Data\Root\t\abc\f", r"\\?\UNC\srv\share\t\x\g"]
            .iter()
            .map(|p| comparable(Path::new(p)))
            .collect();
        assert!(held_by_process(Path::new(r"\\?\c:\data\ROOT\t\abc"), &open));
        assert!(held_by_process(Path::new(r"\\SRV\Share\t\x"), &open));
        assert!(!held_by_process(Path::new(r"\\?\C:\Data\Root\t\ab"), &open));
    }

    /// Run as a child by the Windows scan tests: holds `DEV_HOST_TEST_HOLD` open for 2 minutes.
    #[test]
    #[ignore = "a helper process for the Windows scan tests"]
    fn liveness_holder() {
        let Some(path) = std::env::var_os("DEV_HOST_TEST_HOLD") else {
            return;
        };
        let _held = File::open(path).unwrap();
        std::thread::sleep(Duration::from_secs(120));
    }

    /// Starts a copy of this test program, placed in `exe_dir`, working in `cwd`, holding
    /// `hold` open (the `liveness_holder` helper).
    #[cfg(windows)]
    fn spawn_holder(exe_dir: &Path, cwd: &Path, hold: &Path) -> std::process::Child {
        use std::process::{Command, Stdio};
        let exe = exe_dir.join("holder.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        set_mtime(&exe, days_ago(8));
        Command::new(&exe)
            .args(["--ignored", "--exact", "cleanup::tests::liveness_holder"])
            .env("DEV_HOST_TEST_HOLD", hold)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// Which of `dirs` the real scan says a live process uses.
    #[cfg(windows)]
    fn held(dirs: &[PathBuf]) -> Vec<bool> {
        let open = live_paths(&RealScan).unwrap();
        dirs.iter().map(|d| held_by_process(d, &open)).collect()
    }

    #[cfg(windows)]
    #[test]
    fn windows_scan_sees_an_open_file_a_working_folder_and_a_running_program() {
        let scratch = Scratch::new("cleanup-win-scan");
        let dirs: Vec<PathBuf> = ["held", "cwd", "exe"]
            .iter()
            .map(|d| scratch.path().join(d))
            .collect();
        for d in &dirs {
            std::fs::create_dir_all(d).unwrap();
        }
        let hold = dirs[0].join("f");
        std::fs::write(&hold, "x").unwrap();
        assert_eq!(held(&dirs), [false; 3], "nothing runs there yet");
        let mut child = spawn_holder(&dirs[2], &dirs[1], &hold);
        let seen = poll(Duration::from_secs(30), || held(&dirs) == [true; 3]);
        let last = held(&dirs);
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            seen,
            "held file, working folder, program folder listed: {last:?}"
        );
        let released = poll(Duration::from_secs(10), || held(&dirs) == [false; 3]);
        assert!(
            released,
            "still listed after the child exited: {:?}",
            held(&dirs)
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_cleanup_keeps_entries_a_live_process_uses_until_it_exits() {
        let scratch = Scratch::new("cleanup-win-run");
        let (host, own) = host(&scratch);
        let hold = own.join("t/held0001/f");
        write_aged(&hold, 10, days_ago(8));
        write_aged(&own.join("t/cwd00001/f"), 10, days_ago(8));
        write_aged(&own.join("t/idle0001/f"), 10, days_ago(8));
        std::fs::create_dir_all(own.join("t/exe00001")).unwrap();
        let mut child = spawn_holder(&own.join("t/exe00001"), &own.join("t/cwd00001"), &hold);
        let used: Vec<PathBuf> = ["held0001", "cwd00001", "exe00001"]
            .iter()
            .map(|d| own.join("t").join(d))
            .collect();
        let started = poll(Duration::from_secs(30), || held(&used) == [true; 3]);
        let cleanup = || {
            run(
                &host,
                &budgets(|_| {}),
                false,
                SystemTime::now(),
                &RealScan,
                &CargoLockProbe,
            )
            .unwrap()
        };
        let report = cleanup();
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            started,
            "the child's folders were never listed: {:?}",
            held(&used)
        );
        let text = report.render();
        assert!(!own.join("t/idle0001").exists(), "{text}");
        for dir in &used {
            assert!(dir.exists(), "{} was removed: {text}", dir.display());
        }
        assert_eq!(
            report
                .skipped
                .iter()
                .filter(|s| s.why == "in use by a live process")
                .count(),
            3,
            "{text}"
        );
        assert!(report.errors.is_empty(), "{text}");

        assert!(
            poll(Duration::from_secs(10), || held(&used) == [false; 3]),
            "still listed after the child exited"
        );
        let report = cleanup();
        let text = report.render();
        for dir in &used {
            assert!(!dir.exists(), "{} was kept: {text}", dir.display());
        }
        assert!(report.errors.is_empty(), "{text}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_process_scan_sees_a_mapped_file() {
        // A copy of a shared library this test binary uses, preloaded into a child: the loader
        // maps it and closes its descriptor, so only /proc/<pid>/maps shows it.
        let scratch = Scratch::new("cleanup-maps");
        let (_, own) = host(&scratch);
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let Some(lib) = mapped_paths(&maps).find(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            name.contains(".so") && !name.starts_with("libc.") && !name.starts_with("ld-")
        }) else {
            eprintln!("no shared library other than libc is mapped; nothing to preload");
            return;
        };
        let copy = own.join("t/mapped01/lib.so");
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::fs::copy(&lib, &copy).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .env("LD_PRELOAD", &copy)
            .current_dir(scratch.path())
            .spawn()
            .unwrap();
        let seen = (0..100).any(|_| {
            let found = ProcessLiveness.open_paths().unwrap().contains(&copy);
            if !found {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            found
        });
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            seen,
            "{} mapped by the child was not listed",
            copy.display()
        );
    }

    #[test]
    fn mapped_paths_read_proc_maps_lines() {
        let maps = "\
55d0a000-55d0b000 r--p 00000000 08:01 1234                       /usr/bin/sleep
7f00-7f01 r-xp 00001000 08:01 99   /data/root/t/ab cd/lib.so
7f01-7f02 rw-p 00000000 00:00 0 
7f02-7f03 rw-s 00000000 00:05 7    /data/root/t/gone/f (deleted)
7ffd-7ffe rw-p 00000000 00:00 0                          [stack]
";
        let paths: Vec<PathBuf> = mapped_paths(maps).collect();
        assert_eq!(
            paths,
            [
                PathBuf::from("/usr/bin/sleep"),
                PathBuf::from("/data/root/t/ab cd/lib.so"),
                PathBuf::from("/data/root/t/gone/f"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_folders_are_never_followed() {
        let scratch = Scratch::new("cleanup-links");
        let (host, own) = host(&scratch);
        let outside = scratch.path().join("outside");
        let link = |target: &Path, at: &Path| {
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, at).unwrap();
        };
        // build/ itself, with a stale slot behind it.
        let slot_dir = outside.join("build/demo/key/slot-0");
        write_aged(&slot_dir.join("debug/payload"), 10, days_ago(9));
        write_aged(&slot_dir.join(slots::STAMP_FILE), 1, days_ago(9));
        link(&outside.join("build"), &own.join("build"));
        // t/ itself.
        write_aged(&outside.join("t/old00001/f"), 10, days_ago(9));
        link(&outside.join("t"), &own.join("t"));
        // A campaign project, and a campaign.
        write_aged(&outside.join("project/c1/work/x"), 10, days_ago(9));
        link(&outside.join("project"), &own.join("campaigns/p1"));
        write_aged(&outside.join("campaign/work/x"), 10, days_ago(9));
        link(&outside.join("campaign"), &own.join("campaigns/p2/c2"));

        let report = run(
            &host,
            &budgets(|b| {
                b.build = Some(0);
                b.t = Some(0);
            }),
            false,
            SystemTime::now(),
            &NoProcesses,
            &CargoLockProbe,
        )
        .unwrap();
        assert!(report.removed.is_empty(), "{}", report.render());
        for kept in [
            slot_dir.join("debug/payload"),
            outside.join("t/old00001/f"),
            outside.join("project/c1/work/x"),
            outside.join("campaign/work/x"),
        ] {
            assert!(kept.exists(), "{} was deleted", kept.display());
        }
        for linked in ["build", "t", "campaigns/p1", "campaigns/p2/c2"] {
            assert!(
                report.skipped.iter().any(|s| s.path == own.join(linked)),
                "{linked}: {}",
                report.render()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn deletion_is_confined_to_paths_whose_parent_resolves_inside_the_root() {
        let scratch = Scratch::new("cleanup-inside");
        let (_, own) = host(&scratch);
        let outside = scratch.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(own.join("t")).unwrap();
        std::os::unix::fs::symlink(&outside, own.join("t/link")).unwrap();
        assert!(inside(&own.join("t/a"), &own));
        // The link itself is inside (removing it removes the link); what is behind it is not.
        assert!(inside(&own.join("t/link"), &own));
        assert!(!inside(&own.join("t/link/a"), &own));
        assert!(!inside(&own, &own));
        assert!(!inside(&outside.join("a"), &own));
    }

    #[test]
    fn failed_process_scan_removes_nothing() {
        let scratch = Scratch::new("cleanup-broken");
        let (host, own) = host(&scratch);
        write_aged(&own.join("t/old00001/f"), 10, days_ago(8));
        let err = run(
            &host,
            &budgets(|_| {}),
            false,
            SystemTime::now(),
            &Broken,
            &CargoLockProbe,
        )
        .unwrap_err();
        assert!(err.contains("nothing was removed"), "{err}");
        assert!(own.join("t/old00001/f").exists());
    }

    #[test]
    fn over_budget_build_evicts_least_recent_idle_slots_warm_last() {
        let scratch = Scratch::new("cleanup-budget");
        let (host, own) = host(&scratch);
        let mb = 1_000_000;
        let warm = slot(&own, "/w/warm", true, 3, mb);
        let older = slot(&own, "/w/older", false, 2, mb);
        let newer = slot(&own, "/w/newer", false, 1, mb);
        let busy = slot(&own, "/w/busy", false, 4, mb);
        let lock_path = busy.join("debug").join(CARGO_LOCK);
        std::fs::write(&lock_path, "").unwrap();
        let held = OpenOptions::new().write(true).open(&lock_path).unwrap();
        held.lock().unwrap();
        // Room for about two slots: the busy one stays, so one more may stay: the warm one.
        let report = run(
            &host,
            &budgets(|b| b.build = Some(2_500_000)),
            false,
            SystemTime::now(),
            &NoProcesses,
            &CargoLockProbe,
        )
        .unwrap();
        drop(held);
        let text = report.render();
        assert!(busy.exists(), "{text}");
        assert!(!older.exists(), "{text}");
        assert!(!newer.exists(), "{text}");
        assert!(warm.exists(), "warm goes last: {text}");
        let order: Vec<_> = report.removed.iter().map(|r| r.path.clone()).collect();
        assert_eq!(order, vec![older, newer], "{text}");
        assert!(text.contains("GB budget"), "{text}");
    }

    /// No open files; the named runners are running jobs, or (`None`) a live one has no name.
    struct Busy(Option<&'static [&'static str]>);
    impl Liveness for Busy {
        fn open_paths(&self) -> Result<Vec<PathBuf>, String> {
            Ok(Vec::new())
        }
        fn running_jobs(&self) -> Jobs {
            let start = SystemTime::now();
            match self.0 {
                Some(names) => Jobs::of(&names.iter().map(|n| (*n, start)).collect::<Vec<_>>()),
                None => Jobs::unknown("unnamed worker".to_owned()),
            }
        }
    }

    /// A runner's CI build folder holding `CI_BYTES`, last prepared `days` days ago.
    fn ci_target(own: &Path, runner: &str, days: u64) -> PathBuf {
        let dir = own.join("cache/devworks-ci").join(runner);
        write_aged(&dir.join("target-macos/debug/lib"), CI_BYTES, days_ago(1));
        write_aged(&dir.join("last-prepare"), 0, days_ago(days));
        dir.join("target-macos")
    }

    const CI_BYTES: usize = 1 << 20;

    /// Room for `n` CI build folders and the folders' own overhead.
    fn cache_budget(n: u64) -> Budgets {
        budgets(|b| b.cache = Some(n * CI_BYTES as u64 + (CI_BYTES / 2) as u64))
    }

    fn clean(host: &Host, budgets: &Budgets, dry_run: bool, live: &dyn Liveness) -> Report {
        run(
            host,
            budgets,
            dry_run,
            SystemTime::now(),
            live,
            &CargoLockProbe,
        )
        .unwrap()
    }

    #[test]
    fn over_budget_cache_removes_least_recently_prepared_ci_folders_only() {
        let scratch = Scratch::new("cleanup-ci-over");
        let (host, own) = host(&scratch);
        // Neither path order nor file age gives the prepare order.
        let newest = ci_target(&own, "mac-a", 1);
        let oldest = ci_target(&own, "mac-b", 9);
        let middle = ci_target(&own, "mac-c", 5);
        let other = [
            own.join("cache/sceneworks/venv/x"),
            own.join("cache/devworks-ci/mac-b/other/x"),
            own.join("cache/devworks-ci/not a runner/target-macos/x"),
            own.join("cache/other-ci/mac-d/target-macos/x"),
            host.root().join("cache/devworks-ci/mac-e/target-macos/x"),
        ];
        for path in &other {
            write_aged(path, 10, days_ago(90));
        }

        let budgets = cache_budget(1);
        let planned = clean(&host, &budgets, true, &Busy(Some(&[])));
        assert!(oldest.exists() && middle.exists() && newest.exists());
        assert!(
            !own.join("cache/devworks-ci/.lock").exists(),
            "a dry run writes nothing"
        );
        let report = clean(&host, &budgets, false, &Busy(Some(&[])));
        for report in [&planned, &report] {
            let text = report.render();
            assert_eq!(report.removed.len(), 2, "{text}");
            assert!(
                report.removed[0].path.ends_with("mac-b/target-macos"),
                "{text}"
            );
            assert!(
                report.removed[1].path.ends_with("mac-c/target-macos"),
                "{text}"
            );
            assert!(report.over_budget.is_empty(), "{}", report.render());
            assert!(report.errors.is_empty(), "{}", report.render());
        }
        assert!(planned.render().contains("would remove "));
        assert!(!oldest.exists() && !middle.exists() && newest.exists());
        assert!(own.join("cache/devworks-ci/mac-b/last-prepare").exists());
        for path in &other {
            assert!(path.exists(), "{} must be kept", path.display());
        }
        let size = |r: &Report| {
            r.sizes
                .iter()
                .find(|s| s.name.starts_with("cache/ + "))
                .unwrap()
                .bytes
        };
        assert!(size(&report) < 2 * CI_BYTES as u64, "{}", report.render());
    }

    #[test]
    fn ci_folders_stay_under_budget_and_without_a_budget() {
        let scratch = Scratch::new("cleanup-ci-under");
        let (host, own) = host(&scratch);
        let a = ci_target(&own, "mac-a", 90);
        let b = ci_target(&own, "mac-b", 80);
        for budgets in [cache_budget(2), budgets(|_| {})] {
            let report = clean(&host, &budgets, false, &Busy(Some(&[])));
            assert!(report.removed.is_empty(), "{}", report.render());
            assert!(a.exists() && b.exists());
        }
    }

    #[test]
    fn busy_runners_and_held_cargo_locks_keep_ci_folders() {
        let scratch = Scratch::new("cleanup-ci-busy");
        let (host, own) = host(&scratch);
        let busy = ci_target(&own, "mac-a", 9);
        let locked = ci_target(&own, "mac-b", 8);
        let idle = ci_target(&own, "mac-c", 7);
        let lock_path = locked.join("debug").join(CARGO_LOCK);
        std::fs::write(&lock_path, "").unwrap();
        let held = OpenOptions::new().write(true).open(&lock_path).unwrap();
        held.lock().unwrap();

        // A live worker without a name could belong to any runner.
        let unnamed = clean(&host, &cache_budget(0), false, &Busy(None));
        assert!(unnamed.removed.is_empty(), "{}", unnamed.render());
        assert!(unnamed.render().contains("unnamed worker"));
        assert!(idle.exists());

        for dry_run in [true, false] {
            let report = clean(&host, &cache_budget(0), dry_run, &Busy(Some(&["mac-a"])));
            let text = report.render();
            assert_eq!(report.removed.len(), 1, "{text}");
            assert!(
                report.removed[0].path.ends_with("mac-c/target-macos"),
                "{text}"
            );
            assert!(text.contains("its runner is running a job"), "{text}");
            assert!(text.contains("its cargo lock is held"), "{text}");
            assert_eq!(report.over_budget.len(), 1, "{text}");
        }
        assert!(busy.exists() && locked.exists() && !idle.exists());
    }

    #[test]
    fn ci_lock_is_taken_and_a_held_one_is_reported() {
        let scratch = Scratch::new("cleanup-ci-lock");
        let caches = scratch.path().join("devworks-ci");
        std::fs::create_dir_all(&caches).unwrap();
        let held = lock_ci_caches(&caches, Duration::ZERO).unwrap();
        let err = lock_ci_caches(&caches, Duration::ZERO).unwrap_err();
        assert!(err.contains("stayed held"), "{err}");
        drop(held);
        // Another test's child process may briefly share the released lock (see slots.rs).
        lock_ci_caches(&caches, Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn ci_folders_are_removed_only_while_the_ci_lock_is_held() {
        /// Checks, when asked for the busy runners, that cleanup holds the lock.
        struct ChecksLock(PathBuf, std::cell::Cell<bool>);
        impl Liveness for ChecksLock {
            fn open_paths(&self) -> Result<Vec<PathBuf>, String> {
                Ok(Vec::new())
            }
            fn running_jobs(&self) -> Jobs {
                // The first call, for build slots, comes before cleanup takes the lock.
                if self.1.replace(true) {
                    lock_ci_caches(&self.0, Duration::ZERO).expect_err("cleanup holds the lock");
                }
                Jobs::default()
            }
        }
        let scratch = Scratch::new("cleanup-ci-locked");
        let (host, own) = host(&scratch);
        let target = ci_target(&own, "mac-a", 9);
        let live = ChecksLock(own.join("cache/devworks-ci"), Default::default());
        let report = clean(&host, &cache_budget(0), false, &live);
        assert_eq!(report.removed.len(), 1, "{}", report.render());
        assert!(!target.exists());
    }

    #[test]
    fn a_ci_folder_freed_while_cleanup_waits_for_the_lock_spares_the_next() {
        let scratch = Scratch::new("cleanup-ci-wait");
        let (host, own) = host(&scratch);
        let oldest = ci_target(&own, "mac-a", 9);
        let next = ci_target(&own, "mac-b", 5);
        let lock = lock_ci_caches(&own.join("cache/devworks-ci"), Duration::ZERO).unwrap();
        let report = std::thread::scope(|scope| {
            let budgets = cache_budget(1);
            let host = &host;
            let cleanup = scope.spawn(move || clean(host, &budgets, false, &Busy(Some(&[]))));
            // Long enough for cleanup to measure two folders and start waiting.
            std::thread::sleep(Duration::from_secs(1));
            assert!(!cleanup.is_finished(), "cleanup waits for the lock");
            std::fs::remove_dir_all(&oldest).unwrap();
            drop(lock);
            cleanup.join().unwrap()
        });
        assert!(report.removed.is_empty(), "{}", report.render());
        assert!(report.skipped.is_empty(), "{}", report.render());
        assert!(report.over_budget.is_empty(), "{}", report.render());
        assert!(next.exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_partly_failed_ci_removal_counts_what_it_freed() {
        let scratch = Scratch::new("cleanup-ci-partial");
        let (host, own) = host(&scratch);
        let target = ci_target(&own, "mac-a", 9);
        for n in 0..20 {
            write_aged(&target.join(format!("f{n}")), 100_000, days_ago(1));
        }
        let stuck = target.join("stuck");
        write_aged(&stuck, 10, days_ago(1));
        let flag = |flag: &str| {
            let done = std::process::Command::new("/usr/bin/chflags")
                .arg(flag)
                .arg(&stuck)
                .status()
                .unwrap();
            assert!(done.success());
        };
        flag("uchg");
        let budgets = budgets(|b| b.cache = Some(0));
        let report = clean(&host, &budgets, false, &Busy(Some(&[])));
        flag("nouchg");
        assert_eq!(report.errors.len(), 1, "{}", report.render());
        let cache = report
            .sizes
            .iter()
            .find(|s| s.name == "hosts/mac-a/cache/")
            .unwrap();
        assert_eq!(cache.bytes, usage(&own.join("cache")).bytes);
    }

    #[cfg(unix)]
    #[test]
    fn linked_ci_folders_are_kept_and_links_inside_are_not_followed() {
        use std::os::unix::fs::symlink;
        let scratch = Scratch::new("cleanup-ci-links");
        let (host, own) = host(&scratch);
        let outside = scratch.path().join("outside");
        write_aged(&outside.join("target-macos/x"), 10, days_ago(90));
        // The CI job links <target>/tmp to its RAM disk.
        let target = ci_target(&own, "mac-a", 9);
        symlink(&outside, target.join("tmp")).unwrap();
        let caches = own.join("cache/devworks-ci");
        symlink(&outside, caches.join("mac-b")).unwrap();
        std::fs::create_dir_all(caches.join("mac-c")).unwrap();
        symlink(
            outside.join("target-macos"),
            caches.join("mac-c/target-macos"),
        )
        .unwrap();

        let report = clean(
            &host,
            &budgets(|b| b.cache = Some(0)),
            false,
            &Busy(Some(&[])),
        );
        assert_eq!(report.removed.len(), 1, "{}", report.render());
        assert!(!target.exists());
        assert!(caches.join("mac-c/target-macos").exists());
        assert!(outside.join("target-macos/x").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_on_another_volume_is_noticed() {
        use std::os::unix::fs::MetadataExt;
        let scratch = Scratch::new("cleanup-volume");
        std::fs::create_dir_all(scratch.path().join("a/b")).unwrap();
        let device = std::fs::symlink_metadata(scratch.path()).unwrap().dev();
        assert!(on_volume(scratch.path(), device).unwrap());
        assert!(!on_volume(scratch.path(), device + 1).unwrap());
    }

    /// A build slot given to `runner` `hours` ago, as `dev-host env` in a CI job leaves it.
    fn ci_slot(own: &Path, worktree: &str, runner: &str, hours: u64, bytes: usize) -> PathBuf {
        let at = SystemTime::now() - Duration::from_secs(hours * 3600);
        let secs = at.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        let claim = slots::Claim {
            worktree,
            warm: false,
            runner: Some(runner),
        };
        let dir = slots::assign_to(&own.join("build/demo/key"), &claim, 8, secs, &Present).unwrap();
        write_aged(&dir.join("debug/payload"), bytes, at);
        set_mtime(&dir.join(slots::STAMP_FILE), at);
        dir
    }

    /// No open files; each named runner has run its job for that many hours, or (`None`) a
    /// live worker has no name.
    struct JobsFor(Option<Vec<(&'static str, u64)>>);
    impl Liveness for JobsFor {
        fn open_paths(&self) -> Result<Vec<PathBuf>, String> {
            Ok(Vec::new())
        }
        fn running_jobs(&self) -> Jobs {
            let start = |hours: u64| SystemTime::now() - Duration::from_secs(hours * 3600);
            match &self.0 {
                Some(jobs) => Jobs::of(
                    &jobs
                        .iter()
                        .map(|(n, h)| (*n, start(*h)))
                        .collect::<Vec<_>>(),
                ),
                None => Jobs::unknown("unnamed worker".to_owned()),
            }
        }
    }

    #[test]
    fn over_budget_build_keeps_the_slot_of_a_running_ci_job() {
        let mb = 1_000_000;
        for dry_run in [true, false] {
            let scratch = Scratch::new("cleanup-job-slot");
            let (host, own) = host(&scratch);
            // Nothing holds a cargo lock or an open file in any of these.
            let earlier = ci_slot(&own, "/w/run-1", "mac-a", 5, mb);
            let running = ci_slot(&own, "/w/run-2", "mac-a", 2, mb);
            let idle = ci_slot(&own, "/w/run-3", "mac-b", 1, mb);
            let jobs = JobsFor(Some(vec![("mac-a", 3)]));
            let report = clean(&host, &budgets(|b| b.build = Some(0)), dry_run, &jobs);
            let text = report.render();
            let removed: Vec<_> = report.removed.iter().map(|r| r.path.clone()).collect();
            assert_eq!(removed, vec![earlier, idle], "{text}");
            assert!(running.exists(), "{text}");
            assert!(
                text.contains("given to a CI job that is still running"),
                "{text}"
            );
        }
    }

    #[test]
    fn ci_slots_are_kept_when_running_jobs_cannot_be_told() {
        let scratch = Scratch::new("cleanup-job-unknown");
        let (host, own) = host(&scratch);
        let ci = ci_slot(&own, "/w/run-1", "mac-a", 5, 1_000);
        let local = slot(&own, "/w/local", false, 1, 1_000);
        let stale = ci_slot(&own, "/w/run-0", "mac-a", 8 * 24, 1_000);
        let report = clean(
            &host,
            &budgets(|b| b.build = Some(0)),
            false,
            &JobsFor(None),
        );
        let text = report.render();
        assert!(ci.exists() && !local.exists(), "{text}");
        assert!(!stale.exists(), "the age limit still applies: {text}");
        assert!(text.contains("unnamed worker"), "{text}");
    }

    #[test]
    fn over_budget_t_keeps_entries_used_since_a_running_job_started() {
        let scratch = Scratch::new("cleanup-job-t");
        let (host, own) = host(&scratch);
        write_aged(&own.join("t/old00001/f"), 1_000, days_ago(3));
        write_aged(&own.join("t/new00001/f"), 1_000, days_ago(1));
        // Unpacked during the job: the file is old, the folder is not.
        write_aged(&own.join("t/new00002/f"), 1_000, days_ago(4));
        File::open(own.join("t/old00001"))
            .unwrap()
            .set_modified(days_ago(3))
            .unwrap();
        let jobs = JobsFor(Some(vec![("mac-a", 48)]));
        let report = clean(&host, &budgets(|b| b.t = Some(0)), false, &jobs);
        let text = report.render();
        assert!(!own.join("t/old00001").exists(), "{text}");
        assert!(own.join("t/new00001").exists(), "{text}");
        assert!(own.join("t/new00002").exists(), "{text}");
    }

    #[test]
    fn a_warm_slot_over_the_budget_alone_spares_the_small_ones() {
        let scratch = Scratch::new("cleanup-large-warm");
        let (host, own) = host(&scratch);
        let small: Vec<_> = (1..=4)
            .map(|n| slot(&own, &format!("/w/{n}"), false, n, 100_000))
            .collect();
        let large = slot(&own, "/w/large", true, 0, 3_000_000);
        let report = clean(
            &host,
            &budgets(|b| b.build = Some(2_000_000)),
            false,
            &NoProcesses,
        );
        let text = report.render();
        assert!(!large.exists(), "{text}");
        assert!(small.iter().all(|s| s.exists()), "{text}");
    }

    #[test]
    fn a_large_slot_in_use_spares_small_ones_but_not_a_second_budget_of_them() {
        for (each, spared) in [(100_000, true), (900_000, false)] {
            let scratch = Scratch::new("cleanup-large-busy");
            let (host, own) = host(&scratch);
            let small: Vec<_> = (1..=4)
                .map(|n| slot(&own, &format!("/w/{n}"), false, n, each))
                .collect();
            let large = ci_slot(&own, "/w/large", "mac-a", 1, 3_000_000);
            let jobs = JobsFor(Some(vec![("mac-a", 2)]));
            let report = clean(&host, &budgets(|b| b.build = Some(2_000_000)), false, &jobs);
            let text = report.render();
            assert!(large.exists(), "{text}");
            assert_eq!(small.iter().all(|s| s.exists()), spared, "{text}");
            assert!(small[0].exists() && small[1].exists(), "{text}");
        }
    }

    #[test]
    fn eviction_takes_the_least_valuable_that_free_enough() {
        assert_eq!(to_evict(&[1, 1, 1], 2), vec![0, 1]);
        assert_eq!(to_evict(&[1, 1, 100], 50), vec![2]);
        assert_eq!(to_evict(&[1, 5, 100], 104), vec![1, 2]);
        assert_eq!(to_evict(&[1, 1], 5), vec![0, 1], "too little: all of them");
        assert_eq!(to_evict(&[], 5), Vec::<usize>::new());
    }

    #[test]
    fn budget_eviction_keeps_a_slot_handed_out_after_the_scan() {
        let scratch = Scratch::new("cleanup-rescan");
        let (_, own) = host(&scratch);
        let dir = slot(&own, "/w/old", false, 30, 1000);
        let stamp = dir.join(slots::STAMP_FILE);
        let scanned = || {
            let mut c = plain_candidate(dir.clone(), Area::Build);
            c.last_used = mtime(&stamp).unwrap();
            c.slot = Some((own.join("build/demo/key"), 0));
            c
        };
        let b = budgets(|_| {});
        let mut run = Run {
            budgets: &b,
            confine: None,
            now: SystemTime::now(),
            open: Vec::new(),
            busy: &CargoLockProbe,
            jobs: Jobs::default(),
            report: Report::default(),
        };
        // `dev-host env` hands the slot out between the scan and the budget pass.
        let mut c = scanned();
        set_mtime(&stamp, SystemTime::now());
        assert!(!run.try_remove(&mut c, "over budget".into(), false));
        assert!(dir.exists());
        assert!(run.report.render().contains("reassigned since the scan"));
        // Untouched since the scan: the budget pass removes it.
        let mut c = scanned();
        assert!(run.try_remove(&mut c, "over budget".into(), false));
        assert!(!dir.exists());
    }

    #[test]
    fn over_budget_t_evicts_oldest_first_and_reports_when_still_over() {
        let scratch = Scratch::new("cleanup-tbudget");
        let (host, own) = host(&scratch);
        let mb = 1_000_000;
        write_aged(&own.join("t/aaaa0001/f"), mb, days_ago(3));
        write_aged(&own.join("t/bbbb0002/f"), mb, days_ago(1));
        write_aged(&own.join("t/cccc0003/f"), mb, days_ago(2));
        let report = run(
            &host,
            &budgets(|b| b.t = Some(1_500_000)),
            false,
            SystemTime::now(),
            &NoProcesses,
            &CargoLockProbe,
        )
        .unwrap();
        assert!(!own.join("t/aaaa0001").exists());
        assert!(!own.join("t/cccc0003").exists());
        assert!(own.join("t/bbbb0002").exists());
        assert!(report.over_budget.is_empty(), "{}", report.render());

        write_aged(&own.join("t/dddd0004/f"), 3 * mb, days_ago(1));
        let _open = File::open(own.join("t/dddd0004/f")).unwrap();
        let report = run(
            &host,
            &budgets(|b| b.t = Some(1_500_000)),
            false,
            SystemTime::now(),
            &Listed(vec![own.join("t/dddd0004/f")]),
            &CargoLockProbe,
        )
        .unwrap();
        assert!(own.join("t/dddd0004").exists());
        assert_eq!(report.over_budget.len(), 1, "{}", report.render());
    }

    #[test]
    fn migrate_deletes_an_old_copy_and_refuses_dangerous_paths() {
        let scratch = Scratch::new("cleanup-migrate");
        let (host, own) = host(&scratch);
        let home = scratch.path().join("home");
        let old = home.join("old-target");
        write_aged(&old.join("debug/x"), 10, days_ago(1));
        let m = |p: &Path, dry| {
            migrate(
                host.root(),
                p,
                Some(&home),
                scratch.path(),
                dry,
                &NoProcesses,
                &CargoLockProbe,
            )
        };
        assert_eq!(m(&old, true).unwrap().removed.len(), 1);
        assert!(old.exists());
        for bad in [
            PathBuf::from("/"),
            home.clone(),
            scratch.path().to_path_buf(),
            host.root().to_path_buf(),
            own.clone(),
            own.join("t"),
            scratch.path().join("missing"),
        ] {
            assert!(m(&bad, false).is_err(), "{} must be refused", bad.display());
        }
        #[cfg(unix)]
        {
            let link = scratch.path().join("link");
            std::os::unix::fs::symlink(&old, &link).unwrap();
            assert!(m(&link, false).unwrap_err().contains("symlink"));
        }
        #[cfg(unix)]
        {
            // `left/link/../victim` is the victim beside the link's target, not `left/victim`.
            let left = scratch.path().join("left");
            let right = scratch.path().join("right");
            write_aged(&left.join("victim/f"), 10, days_ago(1));
            write_aged(&right.join("victim/f"), 10, days_ago(1));
            std::fs::create_dir_all(right.join("sub")).unwrap();
            std::os::unix::fs::symlink(right.join("sub"), left.join("link")).unwrap();
            let report = m(&left.join("link/../victim"), false).unwrap();
            assert_eq!(report.removed.len(), 1, "{}", report.render());
            assert_eq!(report.removed[0].path, right.join("victim"));
            assert!(!right.join("victim").exists());
            assert!(left.join("victim/f").exists());
        }
        let held = old.join("debug").join(CARGO_LOCK);
        std::fs::write(&held, "").unwrap();
        let lock = OpenOptions::new().write(true).open(&held).unwrap();
        lock.lock().unwrap();
        let report = m(&old, false).unwrap();
        assert!(report.removed.is_empty());
        assert!(old.exists());
        drop(lock);
        // A process another test forks can briefly share the lock's open file; wait it out.
        assert!((0..50).any(|_| {
            let idle = !CargoLockProbe.is_busy(&old);
            if !idle {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            idle
        }));
        let report = migrate(
            host.root(),
            &old,
            Some(&home),
            scratch.path(),
            false,
            &Listed(vec![old.join("debug")]),
            &CargoLockProbe,
        )
        .unwrap();
        assert!(report.removed.is_empty());
        let report = m(&old, false).unwrap();
        assert_eq!(report.removed.len(), 1, "{}", report.render());
        assert!(!old.exists());
    }
}
