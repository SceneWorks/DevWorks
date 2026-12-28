//! Sticky build slots under `build/<project>/<key>/`.
//!
//! Each worktree path gets one slot per build key, recorded in `slots.json` beside the slots
//! and guarded by an exclusive lock on `slots.lock`. The same worktree gets the same slot on
//! every call; a second worktree gets a different one. A new worktree first takes the most
//! recently used idle slot whose worktree folder no longer exists, so it starts from a warm
//! build instead of an empty slot; then an unused slot number; and when all `cap` slots are
//! taken, the least recently used slot whose cargo lock is free. Every assignment rewrites
//! the slot's stamp file, which the cleanup job reads for age. A slot marked `warm` (a CI
//! checkout's deliberately kept build) is reassigned and evicted last.
//!
//! In a CI job the stamp also names the runner. While that job runs, no other job gets the slot
//! and cleanup keeps it, even when nothing in it is locked or open ([`crate::jobs`]).

use std::cell::OnceCell;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::jobs::Jobs;
use crate::refuse_link;

pub const REGISTRY_FILE: &str = "slots.json";
pub const REGISTRY_LOCK: &str = "slots.lock";
/// Touched in the slot on every assignment; its mtime is the slot's last use.
pub const STAMP_FILE: &str = ".dev-host-stamp";
/// Starts the stamp's third line, which names the runner whose job the slot was given to. The
/// first two are the worktree and the time.
const RUNNER_LINE: &str = "runner=";
/// The lock file cargo holds while it builds into a profile folder.
pub const CARGO_LOCK: &str = ".cargo-lock";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Registry {
    slots: Vec<Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    slot: u32,
    worktree: String,
    /// Unix seconds of the last assignment.
    last_used: u64,
    /// Kept warm on purpose (`dev-host env --warm`): reassigned and evicted last.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    warm: bool,
}

/// One registry entry, as cleanup sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotInfo {
    pub slot: u32,
    pub worktree: String,
    pub warm: bool,
}

/// Decides whether a build is running in a slot, and whether a slot's worktree is gone.
pub trait BusyProbe {
    fn is_busy(&self, slot_dir: &Path) -> bool;

    /// True only when the worktree folder certainly no longer exists. An error checking it
    /// (permissions, I/O) counts as present, so the worktree keeps its slot.
    fn worktree_gone(&self, worktree: &str) -> bool {
        matches!(Path::new(worktree).try_exists(), Ok(false))
    }

    /// Whether the job `runner` runs now was given a slot at `given` (Unix seconds).
    fn job_holds(&self, _runner: &str, _given: u64) -> bool {
        false
    }
}

/// A request for a slot.
#[derive(Debug, Clone, Copy)]
pub struct Claim<'a> {
    pub worktree: &'a str,
    /// Mark the slot warm.
    pub warm: bool,
    /// The GitHub Actions runner whose job asks, if one does.
    pub runner: Option<&'a str>,
}

/// The runner a slot was last given to and when (Unix seconds), from its stamp. None when that
/// was not in a CI job.
pub fn given_to_runner(slot_dir: &Path) -> Option<(String, u64)> {
    let stamp = std::fs::read_to_string(slot_dir.join(STAMP_FILE)).ok()?;
    let mut lines = stamp.lines().skip(1);
    let given = lines.next()?.parse().ok()?;
    let runner = lines.next()?.strip_prefix(RUNNER_LINE)?;
    Some((runner.to_owned(), given))
}

/// The probe `dev-host env` uses: cargo's locks, and the CI jobs running on this host (listed
/// once, when first needed).
#[derive(Default)]
pub struct HostProbe(OnceCell<Jobs>);

impl BusyProbe for HostProbe {
    fn is_busy(&self, slot_dir: &Path) -> bool {
        CargoLockProbe.is_busy(slot_dir)
    }

    fn job_holds(&self, runner: &str, given: u64) -> bool {
        let jobs = self.0.get_or_init(|| {
            let jobs = Jobs::running();
            if let Some(why) = jobs.unnamed() {
                eprintln!("dev-host: {why}; only cargo's locks protect that job's build slots");
            }
            jobs
        });
        jobs.holds(runner, given)
    }
}

/// Looks for cargo's `.cargo-lock` files (`<slot>/<profile>/` and `<slot>/<triple>/<profile>/`)
/// and reports the slot busy when any is held, using a non-blocking exclusive lock attempt.
pub struct CargoLockProbe;

impl BusyProbe for CargoLockProbe {
    fn is_busy(&self, slot_dir: &Path) -> bool {
        lock_files(slot_dir, 3).iter().any(|path| {
            let Ok(file) = File::open(path) else {
                return false;
            };
            matches!(file.try_lock(), Err(TryLockError::WouldBlock))
        })
    }
}

fn lock_files(dir: &Path, depth: u32) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_file() && entry.file_name() == CARGO_LOCK {
            out.push(path);
        } else if kind.is_dir() && depth > 1 {
            out.extend(lock_files(&path, depth - 1));
        }
    }
    out
}

pub fn slot_dir(key_dir: &Path, slot: u32) -> PathBuf {
    key_dir.join(format!("slot-{slot}"))
}

/// The registry of `key_dir`, held under its exclusive lock until dropped.
struct Locked {
    _lock: File,
    path: PathBuf,
    registry: Registry,
}

fn io_err(what: &str, path: &Path, e: std::io::Error) -> String {
    format!("{what} {}: {e}", path.display())
}

fn lock_registry(key_dir: &Path) -> Result<Locked, String> {
    let lock_path = key_dir.join(REGISTRY_LOCK);
    refuse_link(&lock_path)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| io_err("cannot open", &lock_path, e))?;
    lock.lock()
        .map_err(|e| io_err("cannot lock", &lock_path, e))?;
    let path = key_dir.join(REGISTRY_FILE);
    refuse_link(&path)?;
    let registry = read_registry(&path)?;
    Ok(Locked {
        _lock: lock,
        path,
        registry,
    })
}

fn read_registry(path: &Path) -> Result<Registry, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| {
            format!(
                "{} is not a valid slot registry ({e}); remove it to reset assignments",
                path.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Registry::default()),
        Err(e) => Err(io_err("cannot read", path, e)),
    }
}

impl Locked {
    fn save(&self) -> Result<(), String> {
        let tmp = self.path.with_extension("json.tmp");
        refuse_link(&tmp)?;
        let text = serde_json::to_string_pretty(&self.registry).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| io_err("cannot write", &tmp, e))?;
        std::fs::rename(&tmp, &self.path).map_err(|e| io_err("cannot replace", &self.path, e))
    }
}

/// Assigns the claim's worktree its slot under `key_dir` (created if needed) and returns the slot
/// folder. `warm` marks the slot warm; an existing warm mark is kept while the worktree keeps the slot.
///
/// The caller confines `key_dir` to the root ([`crate::confine`]); this refuses a symlinked
/// slot folder, registry, lock or stamp inside it.
pub fn assign_to(
    key_dir: &Path,
    claim: &Claim,
    cap: u32,
    now: u64,
    busy: &dyn BusyProbe,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(key_dir).map_err(|e| io_err("cannot create", key_dir, e))?;
    let mut locked = lock_registry(key_dir)?;
    let slot = choose(&mut locked.registry, key_dir, claim, cap, now, busy)?;
    locked.save()?;

    let dir = slot_dir(key_dir, slot);
    refuse_link(&dir)?;
    std::fs::create_dir_all(&dir).map_err(|e| io_err("cannot create", &dir, e))?;
    let stamp = dir.join(STAMP_FILE);
    refuse_link(&stamp)?;
    let mut text = format!("{}\n{now}\n", claim.worktree);
    if let Some(runner) = claim.runner {
        text.push_str(&format!("{RUNNER_LINE}{runner}\n"));
    }
    std::fs::write(&stamp, text).map_err(|e| io_err("cannot write", &stamp, e))?;
    drop(locked);
    Ok(dir)
}

/// [`assign_to`] outside a CI job.
#[cfg(test)]
pub fn assign(
    key_dir: &Path,
    worktree: &str,
    cap: u32,
    now: u64,
    warm: bool,
    busy: &dyn BusyProbe,
) -> Result<PathBuf, String> {
    let claim = Claim {
        worktree,
        warm,
        runner: None,
    };
    assign_to(key_dir, &claim, cap, now, busy)
}

/// The registry entries of `key_dir`, read without the lock (a snapshot for planning).
pub fn entries(key_dir: &Path) -> Result<Vec<SlotInfo>, String> {
    Ok(read_registry(&key_dir.join(REGISTRY_FILE))?
        .slots
        .into_iter()
        .map(|e| SlotInfo {
            slot: e.slot,
            worktree: e.worktree,
            warm: e.warm,
        })
        .collect())
}

/// Removes slot `slot` under the registry lock, so `assign` can't hand it out meanwhile.
/// `decide` sees the slot folder with the lock held and returns `Ok(true)` to delete it,
/// `Ok(false)` to keep it, or an error. Returns whether the slot was removed.
pub fn remove_slot(
    key_dir: &Path,
    slot: u32,
    decide: &mut dyn FnMut(&Path) -> Result<bool, String>,
) -> Result<bool, String> {
    let mut locked = lock_registry(key_dir)?;
    let dir = slot_dir(key_dir, slot);
    if !decide(&dir)? {
        return Ok(false);
    }
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_err("cannot remove", &dir, e)),
    }
    let before = locked.registry.slots.len();
    locked.registry.slots.retain(|e| e.slot != slot);
    if locked.registry.slots.len() != before {
        locked.save()?;
    }
    Ok(true)
}

fn choose(
    registry: &mut Registry,
    key_dir: &Path,
    claim: &Claim,
    cap: u32,
    now: u64,
    busy: &dyn BusyProbe,
) -> Result<u32, String> {
    let Claim {
        worktree,
        warm,
        runner,
    } = *claim;
    // A runner runs one job at a time, so a slot its running job holds is the asking job's own.
    let taken = |slot: u32| {
        let dir = slot_dir(key_dir, slot);
        busy.is_busy(&dir)
            || given_to_runner(&dir)
                .is_some_and(|(r, given)| Some(r.as_str()) != runner && busy.job_holds(&r, given))
    };
    // A lowered cap applies to existing assignments too: slots at or above it are dropped from
    // the registry, so they are neither kept nor handed out. Their folders age out in cleanup.
    registry.slots.retain(|e| e.slot < cap);
    if let Some(entry) = registry.slots.iter_mut().find(|e| e.worktree == worktree) {
        entry.last_used = now;
        entry.warm |= warm;
        return Ok(entry.slot);
    }
    // A slot whose worktree is gone holds a build nobody comes back to. Reusing it gives the new
    // worktree warm dependencies where an unused slot number would start empty. The most
    // recently used one is the closest to current code. A warm slot is kept for its CI checkout,
    // whose folder may be wiped between jobs, so it is left to the least-recently-used pass.
    let mut gone: Vec<&mut Entry> = registry
        .slots
        .iter_mut()
        .filter(|e| !e.warm && busy.worktree_gone(&e.worktree))
        .collect();
    gone.sort_by_key(|e| std::cmp::Reverse((e.last_used, e.slot)));
    for entry in gone {
        if !taken(entry.slot) {
            entry.worktree = worktree.to_owned();
            entry.last_used = now;
            entry.warm = warm;
            return Ok(entry.slot);
        }
    }
    if let Some(free) = (0..cap).find(|n| registry.slots.iter().all(|e| e.slot != *n)) {
        registry.slots.push(Entry {
            slot: free,
            worktree: worktree.to_owned(),
            last_used: now,
            warm,
        });
        return Ok(free);
    }
    let mut by_age: Vec<&mut Entry> = registry.slots.iter_mut().collect();
    by_age.sort_by_key(|e| (e.warm, e.last_used, e.slot));
    for entry in by_age {
        if !taken(entry.slot) {
            entry.worktree = worktree.to_owned();
            entry.last_used = now;
            entry.warm = warm;
            return Ok(entry.slot);
        }
    }
    Err(format!(
        "all {cap} build slots under {} are building right now or belong to running CI jobs; \
         wait for one to finish or raise slots_per_key",
        key_dir.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Scratch;

    struct Busy(Vec<u32>);
    impl BusyProbe for Busy {
        fn is_busy(&self, slot_dir: &Path) -> bool {
            self.0
                .iter()
                .any(|n| slot_dir.ends_with(format!("slot-{n}")))
        }
        fn worktree_gone(&self, _: &str) -> bool {
            false
        }
    }

    /// Busy slots by number, gone worktrees by path.
    struct Gone(Vec<u32>, Vec<&'static str>);
    impl BusyProbe for Gone {
        fn is_busy(&self, slot_dir: &Path) -> bool {
            Busy(self.0.clone()).is_busy(slot_dir)
        }
        fn worktree_gone(&self, worktree: &str) -> bool {
            self.1.contains(&worktree)
        }
    }

    #[test]
    fn gone_worktrees_slot_is_reused_before_an_unused_number() {
        let scratch = Scratch::new("gone");
        let key = scratch.path().join("key");
        let a = assign(&key, "/w/a", 8, 10, false, &Busy(vec![])).unwrap();
        let b = assign(&key, "/w/b", 8, 20, false, &Busy(vec![])).unwrap();
        assign(&key, "/w/c", 8, 30, true, &Busy(vec![])).unwrap();
        // a and b are gone; b's build is the more recent, so d takes it, not slot-3.
        let d = assign(
            &key,
            "/w/d",
            8,
            40,
            false,
            &Gone(vec![], vec!["/w/a", "/w/b"]),
        )
        .unwrap();
        assert_eq!(d, b);
        let e = assign(&key, "/w/e", 8, 50, false, &Gone(vec![], vec!["/w/a"])).unwrap();
        assert_eq!(e, a);
        let listed = entries(&key).unwrap();
        assert_eq!(listed.len(), 3);
        assert!(
            listed
                .iter()
                .all(|s| s.worktree != "/w/a" && s.worktree != "/w/b")
        );
        // A present worktree is never displaced: f gets an unused number.
        let f = assign(&key, "/w/f", 8, 60, false, &Gone(vec![], vec![])).unwrap();
        assert_eq!(f, slot_dir(&key, 3));
    }

    #[test]
    fn warm_slot_of_a_gone_worktree_is_not_reused_early() {
        let scratch = Scratch::new("gone-warm");
        let key = scratch.path().join("key");
        let ci = assign(&key, "/ci/checkout", 8, 50, true, &Busy(vec![])).unwrap();
        let a = assign(&key, "/w/a", 8, 10, false, &Busy(vec![])).unwrap();
        let gone = vec!["/ci/checkout", "/w/a"];
        // The CI checkout is gone and more recent, but warm: b takes a's slot instead.
        let b = assign(&key, "/w/b", 8, 60, false, &Gone(vec![], gone.clone())).unwrap();
        assert_eq!(b, a);
        // With no other gone slot, c takes an unused number and the warm slot stays.
        let c = assign(&key, "/w/c", 8, 70, false, &Gone(vec![], gone)).unwrap();
        assert_eq!(c, slot_dir(&key, 2));
        assert!(entries(&key).unwrap().iter().any(|e| e.slot == 0 && e.warm));
        assert_eq!(ci, slot_dir(&key, 0));
    }

    #[test]
    fn busy_slot_of_a_gone_worktree_is_left_alone() {
        let scratch = Scratch::new("gone-busy");
        let key = scratch.path().join("key");
        let a = assign(&key, "/w/a", 8, 10, false, &Busy(vec![])).unwrap();
        assign(&key, "/w/b", 8, 20, false, &Busy(vec![])).unwrap();
        let gone = vec!["/w/a", "/w/b"];
        // b's slot is building: c takes a's, the older gone one.
        let c = assign(&key, "/w/c", 8, 30, false, &Gone(vec![1], gone.clone())).unwrap();
        assert_eq!(c, a);
        // Both gone slots building (c is present, so slot-0 is not a candidate either way).
        let d = assign(&key, "/w/d", 8, 40, false, &Gone(vec![0, 1], gone)).unwrap();
        assert_eq!(d, slot_dir(&key, 2));
    }

    #[test]
    fn worktree_gone_by_default_only_when_certainly_missing() {
        let scratch = Scratch::new("gone-default");
        let present = scratch.path().join("present");
        std::fs::create_dir_all(&present).unwrap();
        assert!(!CargoLockProbe.worktree_gone(&present.to_string_lossy()));
        let missing = scratch.path().join("missing");
        assert!(CargoLockProbe.worktree_gone(&missing.to_string_lossy()));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_worktree_counts_as_present() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new("gone-unreadable");
        let locked = scratch.path().join("locked");
        std::fs::create_dir_all(locked.join("wt")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let inside = locked.join("wt");
        // Root reads through any mode; only an unprivileged run can observe the error.
        let errors = inside.try_exists().is_err();
        let gone = CargoLockProbe.worktree_gone(&inside.to_string_lossy());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if errors {
            assert!(!gone);
        }
    }

    #[test]
    fn same_worktree_is_sticky_and_others_differ() {
        let scratch = Scratch::new("sticky");
        let key = scratch.path().join("key");
        let a1 = assign(&key, "/w/a", 8, 10, false, &Busy(vec![])).unwrap();
        let a2 = assign(&key, "/w/a", 8, 20, false, &Busy(vec![])).unwrap();
        let b = assign(&key, "/w/b", 8, 30, false, &Busy(vec![])).unwrap();
        assert_eq!(a1, a2);
        assert_ne!(a1, b);
        assert!(a1.join(STAMP_FILE).is_file());
        assert!(b.join(STAMP_FILE).is_file());
    }

    #[test]
    fn full_cap_reassigns_least_recently_used_idle_slot() {
        let scratch = Scratch::new("lru");
        let key = scratch.path().join("key");
        let a = assign(&key, "/w/a", 2, 10, false, &Busy(vec![])).unwrap();
        let b = assign(&key, "/w/b", 2, 20, false, &Busy(vec![])).unwrap();
        // a is oldest and idle: c takes it.
        let c = assign(&key, "/w/c", 2, 30, false, &Busy(vec![])).unwrap();
        assert_eq!(c, a);
        // b is now oldest but busy, c is busy too: nothing to take.
        let err = assign(&key, "/w/d", 2, 40, false, &Busy(vec![0, 1])).unwrap_err();
        assert!(err.contains("building right now"), "{err}");
        // b is oldest; a busy c leaves b to d.
        let d = assign(&key, "/w/d", 2, 50, false, &Busy(vec![0])).unwrap();
        assert_eq!(d, b);
        // a lost its slot and gets a reassigned one next time.
        let a_again = assign(&key, "/w/a", 2, 60, false, &Busy(vec![])).unwrap();
        assert_eq!(a_again, c);
    }

    #[test]
    fn a_running_ci_jobs_slot_goes_to_no_other_job() {
        /// Runner mac-a's job started at 15; `.0` is a worktree that is gone.
        struct MacA(&'static str);
        impl BusyProbe for MacA {
            fn is_busy(&self, _: &Path) -> bool {
                false
            }
            fn worktree_gone(&self, worktree: &str) -> bool {
                worktree == self.0
            }
            fn job_holds(&self, runner: &str, given: u64) -> bool {
                runner == "mac-a" && given >= 15
            }
        }
        let scratch = Scratch::new("job-slot");
        let key = scratch.path().join("key");
        let take = |worktree, runner, now, gone| {
            let claim = Claim {
                worktree,
                warm: false,
                runner,
            };
            assign_to(&key, &claim, 2, now, &MacA(gone))
        };
        let held = take("/w/1", Some("mac-a"), 20, "").unwrap();
        assert_eq!(given_to_runner(&held), Some(("mac-a".to_owned(), 20)));
        let other = take("/w/2", Some("mac-b"), 30, "").unwrap();
        // /w/1 is the least recently used, and even gone, but its job runs.
        assert_eq!(take("/w/3", Some("mac-b"), 40, "").unwrap(), other);
        assert_eq!(take("/w/4", None, 50, "/w/1").unwrap(), other);
        assert_eq!(given_to_runner(&other), None);
        // The running job itself may reuse it for another worktree.
        assert_eq!(take("/w/5", Some("mac-a"), 60, "").unwrap(), held);
        assert_eq!(take("/w/6", Some("mac-a"), 70, "").unwrap(), other);
        let err = take("/w/7", Some("mac-b"), 80, "").unwrap_err();
        assert!(err.contains("running CI jobs"), "{err}");
    }

    #[test]
    fn the_host_probe_goes_by_the_running_jobs() {
        let start = std::time::UNIX_EPOCH + std::time::Duration::from_secs(15);
        let probe = HostProbe(OnceCell::from(Jobs::of(&[("mac-a", start)])));
        assert!(probe.job_holds("mac-a", 20));
        assert!(!probe.job_holds("mac-a", 10) && !probe.job_holds("mac-b", 20));
    }

    #[test]
    fn lowered_cap_applies_to_existing_assignments() {
        let scratch = Scratch::new("lowered");
        let key = scratch.path().join("key");
        for (n, wt) in ["/w/0", "/w/1", "/w/2", "/w/3"].iter().enumerate() {
            let dir = assign(&key, wt, 4, 10 + n as u64, false, &Busy(vec![])).unwrap();
            assert_eq!(dir, slot_dir(&key, n as u32));
        }
        // With the cap lowered to 2, the worktree holding slot-3 moves into range: slot-3 is
        // neither kept sticky nor counted for reassignment, so the oldest idle slot-0 is taken.
        let moved = assign(&key, "/w/3", 2, 20, false, &Busy(vec![])).unwrap();
        assert_eq!(moved, slot_dir(&key, 0));
        // slot-2 and slot-3 are no longer handed out, even as the least recently used.
        let next = assign(&key, "/w/4", 2, 30, false, &Busy(vec![])).unwrap();
        assert_eq!(next, slot_dir(&key, 1));
        let again = assign(&key, "/w/2", 2, 40, false, &Busy(vec![])).unwrap();
        assert_eq!(again, slot_dir(&key, 0));
    }

    #[test]
    fn warm_slots_are_reassigned_last_and_removal_updates_the_registry() {
        let scratch = Scratch::new("warm");
        let key = scratch.path().join("key");
        let a = assign(&key, "/w/a", 2, 10, true, &Busy(vec![])).unwrap();
        let b = assign(&key, "/w/b", 2, 20, false, &Busy(vec![])).unwrap();
        // a is older but warm: c takes b.
        let c = assign(&key, "/w/c", 2, 30, false, &Busy(vec![])).unwrap();
        assert_eq!(c, b);
        assert_ne!(c, a);
        let listed = entries(&key).unwrap();
        assert!(listed.iter().any(|e| e.worktree == "/w/a" && e.warm));
        assert!(listed.iter().any(|e| e.worktree == "/w/c" && !e.warm));

        assert!(!remove_slot(&key, 0, &mut |_| Ok(false)).unwrap());
        assert!(a.is_dir());
        assert!(remove_slot(&key, 0, &mut |_| Ok(true)).unwrap());
        assert!(!a.exists());
        assert!(entries(&key).unwrap().iter().all(|e| e.slot != 0));
    }

    #[test]
    fn registry_without_warm_field_still_reads() {
        let scratch = Scratch::new("oldreg");
        let key = scratch.path().join("key");
        std::fs::create_dir_all(&key).unwrap();
        std::fs::write(
            key.join(REGISTRY_FILE),
            r#"{"slots":[{"slot":0,"worktree":"/w/a","last_used":5}]}"#,
        )
        .unwrap();
        let a = assign(&key, "/w/a", 2, 10, false, &Busy(vec![])).unwrap();
        assert!(a.ends_with("slot-0"));
        assert!(!entries(&key).unwrap()[0].warm);
    }

    #[test]
    fn cargo_lock_probe_sees_a_held_build_lock() {
        let scratch = Scratch::new("cargolock");
        let slot = scratch.path().join("slot-0");
        let profile = slot.join("aarch64-apple-darwin").join("debug");
        std::fs::create_dir_all(&profile).unwrap();
        let lock_path = profile.join(CARGO_LOCK);
        std::fs::write(&lock_path, "").unwrap();
        assert!(!CargoLockProbe.is_busy(&slot));
        let held = OpenOptions::new().write(true).open(&lock_path).unwrap();
        held.lock().unwrap();
        assert!(CargoLockProbe.is_busy(&slot));
        drop(held);
        // Other tests spawn processes; a child between fork and exec briefly shares the lock's
        // open file description, so allow a moment for the release to become visible.
        let released = (0..50).any(|_| {
            let idle = !CargoLockProbe.is_busy(&slot);
            if !idle {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            idle
        });
        assert!(released);
    }

    #[test]
    fn corrupt_registry_is_reported() {
        let scratch = Scratch::new("corrupt");
        let key = scratch.path().join("key");
        std::fs::create_dir_all(&key).unwrap();
        std::fs::write(key.join(REGISTRY_FILE), "not json").unwrap();
        let err = assign(&key, "/w/a", 2, 1, false, &Busy(vec![])).unwrap_err();
        assert!(err.contains("not a valid slot registry"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_slot_or_registry_is_refused() {
        for name in ["slot-0", REGISTRY_FILE, REGISTRY_LOCK] {
            let scratch = Scratch::new("slot-link");
            let key = scratch.path().join("key");
            let outside = scratch.path().join("outside");
            std::fs::create_dir_all(&key).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(outside.join("x"), key.join(name)).unwrap();
            let err = assign(&key, "/w/a", 2, 1, false, &Busy(vec![])).unwrap_err();
            assert!(err.contains("is a symlink"), "{name}: {err}");
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "{name}");
        }
    }
}
