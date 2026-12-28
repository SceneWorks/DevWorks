//! The GitHub Actions jobs running on this host.
//!
//! A runner starts one `Runner.Worker` process per job and that process ends with the job, so
//! a runner's live worker tells that it runs a job, and the worker's start time tells since
//! when. `dev-host env` records the runner in a build slot's stamp ([`crate::slots`]); a slot
//! stamped by a runner since its live worker started belongs to the running job, whether or
//! not the job has a file open in it.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Process ages are listed in whole seconds; this much earlier is surely before the job's
/// first step.
#[cfg_attr(windows, allow(dead_code))]
const START_MARGIN: Duration = Duration::from_secs(2);

/// A live `Runner.Worker`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Worker {
    /// Its executable, unless this user may not read it.
    pub exe: Option<PathBuf>,
    /// When it started (at the latest); the epoch when that cannot be read.
    pub start: SystemTime,
}

/// One running job: its runner's name, unless that cannot be told, and when it started (at the
/// latest).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Job {
    runner: Option<String>,
    start: SystemTime,
}

/// The jobs running on this host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Jobs {
    jobs: Vec<Job>,
    /// Why some of them have no name.
    unnamed: Option<String>,
}

impl Jobs {
    /// The jobs running now.
    pub fn running() -> Jobs {
        match workers() {
            Ok(workers) => Jobs::named(workers),
            Err(e) => Jobs::unknown(e),
        }
    }

    /// Jobs of any runner may have been running since any time.
    pub fn unknown(why: String) -> Jobs {
        Jobs {
            jobs: vec![Job {
                runner: None,
                start: UNIX_EPOCH,
            }],
            unnamed: Some(why),
        }
    }

    /// The runner folder above a worker's `bin` folder names the runner in `.runner`.
    fn named(workers: Vec<Worker>) -> Jobs {
        let mut out = Jobs::default();
        for Worker { exe, start } in workers {
            let runner = exe.as_deref().and_then(runner_name);
            if runner.is_none() {
                let exe = exe.map_or("a live Runner.Worker".to_owned(), |e| {
                    e.display().to_string()
                });
                out.unnamed = Some(format!("cannot name the runner of {exe}"));
            }
            out.jobs.push(Job { runner, start });
        }
        out
    }

    #[cfg(test)]
    pub fn of(jobs: &[(&str, SystemTime)]) -> Jobs {
        let jobs = jobs.iter().map(|(name, start)| Job {
            runner: Some((*name).to_owned()),
            start: *start,
        });
        Jobs {
            jobs: jobs.collect(),
            unnamed: None,
        }
    }

    /// Why a running job has no name, if one has none.
    pub fn unnamed(&self) -> Option<&str> {
        self.unnamed.as_deref()
    }

    /// Whether `runner` is running a job.
    pub fn is_running(&self, runner: &str) -> bool {
        self.jobs
            .iter()
            .any(|j| j.runner.as_deref() == Some(runner))
    }

    /// Whether the job that `runner` runs now was given something at `given` (Unix seconds).
    pub fn holds(&self, runner: &str, given: u64) -> bool {
        let given = UNIX_EPOCH + Duration::from_secs(given);
        self.jobs
            .iter()
            .any(|j| j.runner.as_deref() == Some(runner) && given >= whole_seconds(j.start))
    }

    /// Whether a named (or, with `named` false, an unnamed) job was already running at `at`.
    pub fn any_since(&self, at: SystemTime, named: bool) -> bool {
        self.jobs
            .iter()
            .any(|j| j.runner.is_some() == named && at >= whole_seconds(j.start))
    }
}

/// `at` without its fraction of a second, since stamps have none.
fn whole_seconds(at: SystemTime) -> SystemTime {
    let secs = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    UNIX_EPOCH + Duration::from_secs(secs)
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

#[cfg(all(unix, not(target_os = "linux")))]
fn workers() -> Result<Vec<Worker>, String> {
    Ok(listed_workers(
        &ps(&["-axo", "etime=,comm="])?,
        SystemTime::now(),
    ))
}

/// Linux `ps` names no executable paths, so those come from `/proc`. Everyone may read a
/// process's name there; only its user (or root) its executable.
#[cfg(target_os = "linux")]
fn workers() -> Result<Vec<Worker>, String> {
    let procs = std::fs::read_dir("/proc").map_err(|e| format!("cannot read /proc: {e}"))?;
    let mut out = Vec::new();
    for entry in procs.flatten() {
        let dir = entry.path();
        if !std::fs::read_to_string(dir.join("comm")).is_ok_and(|c| c.trim_end() == WORKER) {
            continue;
        }
        let exe = std::fs::read_link(dir.join("exe")).ok();
        let pid = entry.file_name();
        let age = ps(&["-o", "etime=", "-p", &pid.to_string_lossy()]);
        // It may have ended since it was listed.
        if dir.exists() {
            let start = started(age.as_deref().unwrap_or_default(), SystemTime::now());
            out.push(Worker { exe, start });
        }
    }
    Ok(out)
}

#[cfg(windows)]
fn workers() -> Result<Vec<Worker>, String> {
    crate::cleanup::windows::workers("Runner.Worker.exe")
}

#[cfg(unix)]
const WORKER: &str = "Runner.Worker";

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

/// The workers in a `ps` listing of `<age> <executable>` lines read at `now`.
#[cfg(all(unix, any(test, not(target_os = "linux"))))]
fn listed_workers(listing: &str, now: SystemTime) -> Vec<Worker> {
    listing
        .lines()
        .filter_map(|line| line.trim().split_once(char::is_whitespace))
        .map(|(age, exe)| (age, Path::new(exe.trim())))
        .filter(|(_, exe)| exe.file_name().is_some_and(|n| n == WORKER))
        .map(|(age, exe)| Worker {
            exe: Some(exe.to_path_buf()),
            start: started(age, now),
        })
        .collect()
}

/// When a process of the given `ps` age started; the epoch when the age cannot be read.
#[cfg(unix)]
fn started(age: &str, now: SystemTime) -> SystemTime {
    elapsed(age.trim())
        .and_then(|age| now.checked_sub(age + START_MARGIN))
        .unwrap_or(UNIX_EPOCH)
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
        let jobs = Jobs::of(&[("mac-a", start)]);
        assert!(jobs.holds("mac-a", 100), "the same second");
        assert!(jobs.holds("mac-a", 5_000));
        assert!(!jobs.holds("mac-a", 99), "an earlier job of this runner");
        assert!(!jobs.holds("mac-b", 5_000), "an idle runner");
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
        let jobs = |listing: &str| Jobs::named(listed_workers(listing, now));
        let worker = runner.join("bin/Runner.Worker");
        let listed = format!("9-00:00:00 /sbin/launchd\n   10:00 {}\n", worker.display());
        let start = now - Duration::from_secs(600) - START_MARGIN;
        assert_eq!(jobs(&listed), Jobs::of(&[("mac-a", start)]));
        let idle = format!("10:00 {}\n", runner.join("bin/Runner.Listener").display());
        assert_eq!(jobs(&idle), Jobs::default());
        // An age that cannot be read counts as the longest.
        let ageless = jobs(&format!("? {}\n", worker.display()));
        assert_eq!(ageless, Jobs::of(&[("mac-a", UNIX_EPOCH)]));

        // A worker without a name hides neither itself nor the named one.
        let given = start.duration_since(UNIX_EPOCH).unwrap().as_secs();
        let both = jobs(&format!("{listed}10:00 Runner.Worker\n"));
        assert!(both.unnamed().is_some());
        assert!(both.is_running("mac-a") && both.holds("mac-a", given));
        assert!(!both.holds("mac-b", given));
        assert!(both.any_since(start, false));
        assert!(!both.any_since(start - Duration::from_secs(60), false));
        std::fs::write(runner.join(".runner"), "{}").unwrap();
        assert!(jobs(&listed).unnamed().is_some());
        std::fs::remove_file(runner.join(".runner")).unwrap();
        assert!(jobs(&listed).unnamed().is_some());
        let hidden = Jobs::named(vec![Worker { exe: None, start }]);
        assert!(hidden.unnamed().is_some() && hidden.any_since(start, false));
    }
}
