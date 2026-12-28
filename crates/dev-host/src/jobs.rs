//! The GitHub Actions jobs running on this host.
//!
//! A runner starts one `Runner.Worker` process per job and that process ends with the job, so
//! a runner's live worker tells that it runs a job, and the worker's start time tells since
//! when. `dev-host env` records the runner in a build slot's stamp ([`crate::slots`]); a slot
//! stamped by a runner since its live worker started belongs to the running job, whether or
//! not the job has a file open in it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The runners that are running a job, by name, and when each job started (at the latest).
pub type Jobs = HashMap<String, SystemTime>;

/// Process ages are listed in whole seconds; this much earlier is surely before the job's
/// first step.
#[cfg_attr(windows, allow(dead_code))]
const START_MARGIN: Duration = Duration::from_secs(2);

/// Whether the job that `runner` runs now was given something at `given` (Unix seconds).
pub fn holds(jobs: &Jobs, runner: &str, given: u64) -> bool {
    jobs.get(runner)
        .is_some_and(|start| UNIX_EPOCH + Duration::from_secs(given) >= whole_seconds(*start))
}

/// `at` without its fraction of a second, since stamps have none.
fn whole_seconds(at: SystemTime) -> SystemTime {
    let secs = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    UNIX_EPOCH + Duration::from_secs(secs)
}

/// The jobs running on this host, or an error when a live worker cannot be named or its start
/// time read.
pub fn running() -> Result<Jobs, String> {
    named(workers()?)
}

/// Names the runner of each worker: the runner folder above the worker's `bin` folder names it
/// in `.runner`.
fn named(workers: Vec<(PathBuf, SystemTime)>) -> Result<Jobs, String> {
    let mut jobs = Jobs::new();
    for (worker, start) in workers {
        let name = runner_name(&worker)
            .ok_or_else(|| format!("cannot name the runner of {}", worker.display()))?;
        let known = jobs.entry(name).or_insert(start);
        *known = start.min(*known);
    }
    Ok(jobs)
}

fn runner_name(worker: &Path) -> Option<String> {
    if !worker.is_absolute() {
        return None;
    }
    let settings = worker.parent()?.parent()?.join(".runner");
    let text = std::fs::read_to_string(settings).ok()?;
    // The runner writes this file with a byte order mark.
    let settings: serde_json::Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    Some(settings.get("agentName")?.as_str()?.to_owned())
}

/// Every live `Runner.Worker`: its executable and when it started.
#[cfg(all(unix, not(target_os = "linux")))]
fn workers() -> Result<Vec<(PathBuf, SystemTime)>, String> {
    listed_workers(&ps(&["-axo", "etime=,comm="])?, SystemTime::now())
}

/// Every live `Runner.Worker`: its executable and when it started. Linux `ps` shortens command
/// names, so the executables come from `/proc`.
#[cfg(target_os = "linux")]
fn workers() -> Result<Vec<(PathBuf, SystemTime)>, String> {
    let procs = std::fs::read_dir("/proc").map_err(|e| format!("cannot read /proc: {e}"))?;
    let mut listing = String::new();
    for entry in procs.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().filter(|n| n.parse::<u32>().is_ok()) else {
            continue;
        };
        let Ok(exe) = std::fs::read_link(entry.path().join("exe")) else {
            continue;
        };
        if !is_worker(&exe) {
            continue;
        }
        match ps(&["-o", "etime=", "-p", pid]) {
            Ok(age) => listing.push_str(&format!("{} {}\n", age.trim(), exe.display())),
            // It ended since it was listed.
            Err(_) if !entry.path().exists() => {}
            Err(e) => return Err(e),
        }
    }
    listed_workers(&listing, SystemTime::now())
}

#[cfg(windows)]
fn workers() -> Result<Vec<(PathBuf, SystemTime)>, String> {
    crate::cleanup::windows::processes_named("Runner.Worker.exe")
}

#[cfg(unix)]
fn ps(args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("/bin/ps")
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("cannot run ps: {e}"))?;
    if !out.status.success() {
        return Err(format!("ps failed ({})", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(unix)]
fn is_worker(exe: &Path) -> bool {
    exe.file_name().is_some_and(|n| n == "Runner.Worker")
}

/// The workers in a `ps` listing of `<age> <executable>` lines read at `now`.
#[cfg(unix)]
fn listed_workers(listing: &str, now: SystemTime) -> Result<Vec<(PathBuf, SystemTime)>, String> {
    let mut out = Vec::new();
    for line in listing.lines() {
        let Some((age, exe)) = line.trim().split_once(char::is_whitespace) else {
            continue;
        };
        let exe = Path::new(exe.trim());
        if !is_worker(exe) {
            continue;
        }
        let start = elapsed(age)
            .and_then(|age| now.checked_sub(age + START_MARGIN))
            .ok_or_else(|| format!("cannot tell when {} started ({age})", exe.display()))?;
        out.push((exe.to_path_buf(), start));
    }
    Ok(out)
}

/// A process age as `ps` prints it: `[[days-]hours:]minutes:seconds`.
#[cfg(unix)]
fn elapsed(text: &str) -> Option<Duration> {
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, text),
    };
    let parts: Vec<u64> = clock
        .split(':')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let (hours, minutes, seconds) = match parts[..] {
        [m, s] => (0, m, s),
        [h, m, s] => (h, m, s),
        _ => return None,
    };
    Some(Duration::from_secs(
        ((days * 24 + hours) * 60 + minutes) * 60 + seconds,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_holds_what_its_runner_was_given_since_it_started() {
        let start = UNIX_EPOCH + Duration::from_millis(100_500);
        let jobs = Jobs::from([("mac-a".to_owned(), start)]);
        assert!(holds(&jobs, "mac-a", 100), "the same second");
        assert!(holds(&jobs, "mac-a", 5_000));
        assert!(!holds(&jobs, "mac-a", 99), "an earlier job of this runner");
        assert!(!holds(&jobs, "mac-b", 5_000), "an idle runner");
    }

    #[cfg(unix)]
    #[test]
    fn process_ages_are_read() {
        let secs = |t| elapsed(t).map(|d| d.as_secs());
        assert_eq!(secs("00:07"), Some(7));
        assert_eq!(secs("10:26"), Some(626));
        assert_eq!(secs("02:00:01"), Some(7_201));
        assert_eq!(secs("3-01:00:00"), Some(3 * 86_400 + 3_600));
        assert_eq!(secs("7"), None);
        assert_eq!(secs("x:07"), None);
    }

    #[cfg(unix)]
    #[test]
    fn live_workers_are_named_from_their_runner_folder() {
        let scratch = crate::testutil::Scratch::new("jobs-workers");
        let runner = scratch.path().join("actions runner");
        std::fs::create_dir_all(runner.join("bin")).unwrap();
        std::fs::write(runner.join(".runner"), "\u{feff}{\"agentName\": \"mac-a\"}").unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(10_000);
        let jobs = |listing: &str| named(listed_workers(listing, now)?);
        let worker = runner.join("bin/Runner.Worker");
        let listed = format!("9-00:00:00 /sbin/launchd\n   10:00 {}\n", worker.display());
        let start = now - Duration::from_secs(600) - START_MARGIN;
        assert_eq!(
            jobs(&listed).unwrap(),
            Jobs::from([("mac-a".to_owned(), start)])
        );
        let idle = format!("10:00 {}\n", runner.join("bin/Runner.Listener").display());
        assert!(jobs(&idle).unwrap().is_empty());
        assert!(jobs("10:00 Runner.Worker\n").is_err());
        assert!(jobs(&format!("? {}\n", worker.display())).is_err());
        std::fs::write(runner.join(".runner"), "{}").unwrap();
        assert!(jobs(&listed).is_err());
        std::fs::remove_file(runner.join(".runner")).unwrap();
        assert!(jobs(&listed).is_err());
    }
}
