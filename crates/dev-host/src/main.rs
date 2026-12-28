//! `dev-host` command line. See the library docs for what each subcommand does.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use dev_host::cleanup::{self, ProcessLiveness};
use dev_host::config::{self, Budgets};
use dev_host::guard::{self, Rules};
use dev_host::plan::{self, Format, Request};
use dev_host::slots::CargoLockProbe;
use dev_host::{Vars, check, install, shim};

const USAGE: &str = "\
usage:
  dev-host check
      Verify DEV_HOST_ROOT (set, on its own volume, with the .dev-host-root marker), that
      this host's folder <root>/hosts/<host>/ exists, and that every required_mount in
      <root>/dev-host.conf is mounted. <host> is the name the OS reports (macOS
      LocalHostName, Windows computer name, else gethostname), kept to [A-Za-z0-9._-].
      Fails within 10 s, naming each missing piece.
      On macOS, when the root's volume or a required_mount under /Volumes is hung or not
      mounted, it first tries one recovery (at most 60 s more): it gives a listed share up to
      25 s more to answer (an idle NAS may be waking up), force-unmounts it only if it still
      does not answer and no other process uses it, mounts it again with this host's own
      account (never guest) and the login keychain's password, waits for the marker, and runs
      the whole check again. The share comes from ~/.local/share/dev-host/remount.conf
      (<mount point> = smb://<account>@<server>/<share>, no password), else from the mount
      table. Each step goes to stderr (and a ::notice in GitHub Actions); a failure names the
      step, what the mount table showed and the remount error.
      See crates/dev-host/docs/macos-shares.md.
  dev-host init-host
      Create this host's folder <root>/hosts/<host>/ and its locks/ (nothing else), once
      per host. Refuses unless the root and every required_mount pass the check.
  dev-host lock-dir
      Run the check, then print this host's lock folder <root>/hosts/<host>/locks.
  dev-host env [--format sh|github|powershell] [--project NAME] [--worktree PATH]
               [--target TRIPLE] [--session ID] [--slots N] [--warm] [--local-build]
      Print CARGO_TARGET_DIR (a sticky build slot,
      <root>/hosts/<host>/build/<project>/<key>/slot-<n>) and TMPDIR (TEMP/TMP on Windows,
      <root>/hosts/<host>/t/<8-char id>).
      --warm marks this worktree's slot warm: reassigned and evicted last (the 7-day idle
      rule still applies).
      --local-build points both at a new folder (mode 0700) in the system drive's temp
      location instead, outside DEV_HOST_ROOT, with no build slot and nothing from the
      share: for release signing builds. Each call makes a new folder; delete it after.
        sh          eval \"$(dev-host env)\"
        github      dev-host env --format github >> \"$GITHUB_ENV\"
        powershell  dev-host env --format powershell | Out-String | Invoke-Expression
                    (default on Windows; for GitHub Actions on Windows use --format github
                    >> $env:GITHUB_ENV)
  dev-host cargo [--] ARGS...
      Run the real cargo after the checks. Installing dev-host under the name `cargo`
      ahead of the real one on PATH does the same.
  dev-host disk-budget [provision SETTINGS.json --drained | serve | status | runner --worker WORKER.exe PROFILE |
                        grow PROFILE | run PROFILE -- COMMAND [ARGS...]]
      Windows only. Use a single machine-provisioned build volume reservation.
  dev-host cleanup [--dry-run]
      --dry-run lists what would be deleted and deletes nothing.
      Clean this host's folder <root>/hosts/<host>/ only, never another host's: delete
      build slots whose stamp is older than age_days, and t/<id> and campaigns/*/*/work
      entries whose newest file is older than age_days; then, while this host's build/ or
      t/ is over budget, delete their least recently used idle entries (warm slots last;
      when a large one must go, smaller ones that then need not go stay).
      Keeps a build slot given to a CI job that is still running, and t/ entries used since
      the longest running job started, even when nothing in them is open.
      While the shared cache/ plus this host's cache/ is over cache_budget_gb, delete idle
      runners' DevWorks CI build folders (cache/devworks-ci/<runner>/target-macos in this
      host's folder), least recently prepared first. This takes the CI job's own lock
      (devworks-ci/.lock), keeps the folder of a runner with a live Runner.Worker, and keeps
      them all when a live worker cannot be named.
      Only measures this host's locks/, everything else in its cache/, and the shared
      weights/, cache/ and campaigns/*/*/evidence at the root. Never
      deletes an entry whose cargo lock is held or that a live process has open or as its
      working folder (macOS: lsof, Linux: /proc, Windows: handle table and modules). On
      Windows run cleanup elevated: an unelevated cleanup cannot see elevated processes
      (GitHub runner jobs usually are) and prints a warning; schedule it with highest
      privileges (schtasks /Create ... /RL HIGHEST /TR 'powershell -NoProfile -File
      C:\\path\\cleanup.ps1', a wrapper script that runs dev-host cleanup). Prints what
      it removed and the size of each
      top-level folder. Settings in <root>/dev-host.conf (key = value), the budgets
      applying to each host's own folder:
        age_days (default 7), build_budget_gb, t_budget_gb, cache_budget_gb (shared
        cache/ plus this host's cache/), campaigns_work_budget_gb (reported only),
        docker_budget_gb (reported only; GB = 10^9 bytes; unset = no budget);
        required_mount = PATH (repeatable; see check)
  dev-host cleanup --migrate PATH [--dry-run]
      Delete an old copy outside the root under the same liveness checks. Refuses a
      symlink, a filesystem root, $HOME or a folder containing it, the root, a folder
      containing the root, and anything inside the root.
  dev-host guard (--diff BASE | --all | --docs) [--repo DIR] [--path GLOB]...
                 [--allow-prefix PATH]...
      --diff BASE  check lines added since the merge base with BASE (needs full history)
      --all        check every line of every tracked file
      Both check files matching --path (default: .github/** **/scripts/** **/tools/**,
      docs *.md excluded) and fail, with file:line and a reason, on: user app data
      (~/SceneWorks, ~/Library/Application Support/SceneWorks); an absolute-path cargo
      launch; CARGO_TARGET_DIR or --target-dir set to a value not mentioning DEV_HOST_ROOT;
      a <repo>/target assumption (./target/, target/release, $X/target, join(.., \"target\"));
      a machine path (/Users/, /Volumes/, /tmp, /private/tmp, ~/, $HOME/, ${HOME},
      %USERPROFILE%, %PUBLIC%, Path.home(), C:\\..., E:\\...). Exempt: lines with
      `dev-host: allow-path <reason>`, comment-only lines, and paths under
      /opt/homebrew/bin, /usr/bin, /usr/local/bin, /bin, C:\\Windows, C:\\Program Files or an
      --allow-prefix.
      --docs       AGENTS.md must hold a section between <!-- dev-host --> and
                   <!-- /dev-host --> (FEATURE_DEVELOPMENT.md may hold one too); together
                   they must contain: DEV_HOST_ROOT; the layout build/ t/ cache/ weights/
                   campaigns/ locks/; `dev-host env`; `dev-host: allow-path`; and the
                   rule never to search from / or $HOME (\"never search\" with $HOME).
      Exit 0 when clean, 1 on findings, 2 on usage or git errors.
  dev-host install --version X
      Download the dev-host X release binary for this platform (macOS arm64, Windows x64)
      over HTTPS with curl, verify its SHA-256 against the published checksum and that it
      reports version X, then move it into place: $HOME/.local/bin on macOS,
      %LOCALAPPDATA%\\dev-host\\bin on Windows. Nothing is installed on any mismatch.
  dev-host --version
      Print \"dev-host <version>\".

environment: DEV_HOST_ROOT (required except for guard and install), DEV_HOST_SLOTS,
             DEV_HOST_SESSION, DEV_HOST_REAL_CARGO
";

fn main() -> ExitCode {
    let mut args = std::env::args_os();
    let argv0 = args.next().unwrap_or_default();
    let rest: Vec<OsString> = args.collect();
    let vars = Vars::from_process();

    let invoked_as_cargo = Path::new(&argv0)
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cargo"));
    if invoked_as_cargo {
        return run_shim(&vars, &rest);
    }

    let Some(command) = rest.first().and_then(|c| c.to_str()) else {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    };
    match command {
        "check" if rest.len() == 1 => match check::check_host_recovering(&vars) {
            Ok(host) => {
                println!(
                    "dev-host root ok: {} (host folder {})",
                    host.root().display(),
                    host.dir().display()
                );
                ExitCode::SUCCESS
            }
            Err(e) => fail(&format!("dev-host check failed: {e}")),
        },
        "lock-dir" if rest.len() == 1 => match check::check_host(&vars) {
            Ok(host) => {
                println!("{}", host.locks().display());
                ExitCode::SUCCESS
            }
            Err(e) => fail(&format!("dev-host check failed: {e}")),
        },
        "init-host" if rest.len() == 1 => match check::check_host_root(&vars) {
            Ok(host) => match check::init_host(&host) {
                Ok(dir) => {
                    println!("dev-host init-host: {} is ready", dir.display());
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&format!("dev-host init-host: {e}")),
            },
            Err(e) => fail(&format!("dev-host check failed: {e}")),
        },
        "env" => run_env(&vars, &rest[1..]),
        #[cfg(windows)]
        "disk-budget" => match dev_host::windows_disk_budget::command(&vars, &rest[1..]) {
            Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
            Err(error) => fail(&format!("dev-host disk budget: {error}")),
        },
        "cleanup" => run_cleanup(&vars, &rest[1..]),
        "guard" => run_guard(&rest[1..]),
        "install" => run_install(&vars, &rest[1..]),
        "cargo" => {
            let tail = &rest[1..];
            let tail = if tail.first().is_some_and(|a| a == "--") {
                &tail[1..]
            } else {
                tail
            };
            run_shim(&vars, tail)
        }
        "--version" | "-V" => {
            println!("dev-host {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        "--help" | "-h" | "help" => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        _ => {
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn fail(message: &str) -> ExitCode {
    eprintln!("{message}");
    ExitCode::FAILURE
}

fn current_dir() -> Result<PathBuf, String> {
    std::env::current_dir().map_err(|e| format!("cannot read the current folder: {e}"))
}

fn run_env(vars: &Vars, args: &[OsString]) -> ExitCode {
    let mut format = Format::default_for_platform();
    let mut req = Request::default();
    let mut local_build = false;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let flag = flag.to_string_lossy();
        if flag == "--warm" {
            req.warm = true;
            continue;
        }
        if flag == "--local-build" {
            local_build = true;
            continue;
        }
        let Some(value) = it.next().map(|v| v.to_string_lossy().into_owned()) else {
            eprint!("{flag} needs a value\n{USAGE}");
            return ExitCode::from(2);
        };
        match flag.as_ref() {
            "--format" => match Format::parse(&value) {
                Some(f) => format = f,
                None => {
                    eprint!("unknown format {value}\n{USAGE}");
                    return ExitCode::from(2);
                }
            },
            "--project" => req.project = Some(value),
            "--worktree" => req.worktree = Some(PathBuf::from(value)),
            "--target" => req.target = Some(value),
            "--session" => req.session = Some(value),
            "--slots" => match value.parse() {
                Ok(n) => req.slots = Some(n),
                Err(_) => {
                    eprint!("--slots needs a whole number\n{USAGE}");
                    return ExitCode::from(2);
                }
            },
            _ => {
                eprint!("unknown option {flag}\n{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let host = match check::check_host(vars) {
        Ok(host) => host,
        Err(e) => return fail(&format!("dev-host check failed: {e}")),
    };
    if local_build && (req.warm || req.slots.is_some()) {
        return usage_error("--local-build uses no build slot; drop --warm and --slots");
    }
    let result = current_dir()
        .and_then(|cwd| {
            if local_build {
                plan::local_temp_base()
                    .and_then(|base| plan::local_build_assignments(&host, &base, &cwd))
            } else {
                plan::assignments(&host, vars, &cwd, &req)
            }
        })
        .and_then(|a| plan::render(&a, format));
    match result {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => fail(&format!("dev-host env: {e}")),
    }
}

fn run_shim(vars: &Vars, args: &[OsString]) -> ExitCode {
    let launch = std::env::current_exe()
        .map_err(|e| format!("cannot locate this program: {e}"))
        .and_then(|exe| current_dir().map(|cwd| (exe, cwd)))
        .and_then(|(exe, cwd)| {
            shim::prepare(vars, &cwd, &exe, args, |vars| {
                let host = shim::host_check(vars)?;
                #[cfg(windows)]
                dev_host::windows_disk_budget::local(&host)
                    .map_err(|error| format!("disk budget: {error}"))?;
                Ok(host)
            })
        });
    let launch = match launch {
        Ok(launch) => launch,
        Err(e) => return fail(&format!("dev-host cargo shim: refusing to run cargo: {e}")),
    };
    match shim::run(&launch, args) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => fail(&format!("dev-host cargo shim: {e}")),
    }
}

fn usage_error(message: &str) -> ExitCode {
    eprint!("{message}\n{USAGE}");
    ExitCode::from(2)
}

fn run_cleanup(vars: &Vars, args: &[OsString]) -> ExitCode {
    let mut dry_run = false;
    let mut migrate: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.to_string_lossy().as_ref() {
            "--dry-run" => dry_run = true,
            "--migrate" => match it.next() {
                Some(path) => migrate = Some(PathBuf::from(path)),
                None => return usage_error("--migrate needs a path"),
            },
            other => return usage_error(&format!("unknown option {other}")),
        }
    }
    let host = match check::check_host(vars) {
        Ok(host) => host,
        Err(e) => return fail(&format!("dev-host check failed: {e}")),
    };
    let budgets = match config::read(host.root()).and_then(|c| Budgets::from_config(&c.values)) {
        Ok(budgets) => budgets,
        Err(e) => return fail(&format!("dev-host cleanup: {e}")),
    };
    let report = match migrate {
        Some(path) => {
            let home = vars
                .get("HOME")
                .or_else(|| vars.get("USERPROFILE"))
                .map(PathBuf::from);
            current_dir().and_then(|cwd| {
                cleanup::migrate(
                    host.root(),
                    &path,
                    home.as_deref(),
                    &cwd,
                    dry_run,
                    &ProcessLiveness,
                    &CargoLockProbe,
                )
            })
        }
        None => cleanup::run(
            &host,
            &budgets,
            dry_run,
            std::time::SystemTime::now(),
            &ProcessLiveness,
            &CargoLockProbe,
        ),
    };
    match report {
        Ok(report) => {
            print!("{}", report.render());
            if report.errors.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(e) => fail(&format!("dev-host cleanup: {e}")),
    }
}

fn run_install(vars: &Vars, args: &[OsString]) -> ExitCode {
    let version = match args {
        [flag, version] if flag == "--version" => version.to_string_lossy().into_owned(),
        _ => return usage_error("install needs --version X"),
    };
    let Some(triple) = install::platform_triple() else {
        return fail(
            "dev-host install: no released binary for this platform; build it with \
             `cargo build -p dev-host --release`",
        );
    };
    let dir = match install::install_dir(vars, triple) {
        Ok(dir) => dir,
        Err(e) => return fail(&format!("dev-host install: {e}")),
    };
    match install::install(&version, triple, &dir, &install::curl_fetch) {
        Ok(installed) => {
            println!(
                "dev-host install: installed dev-host {version} at {}",
                installed.path.display()
            );
            if let Some(old) = installed.leftover {
                println!(
                    "dev-host install: the previous binary is still running; delete {} once \
                     it exits",
                    old.display()
                );
            }
            let on_path = vars
                .get("PATH")
                .is_some_and(|p| std::env::split_paths(p).any(|d| d == dir));
            if !on_path {
                println!("dev-host install: {} is not on PATH; add it", dir.display());
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(&format!("dev-host install: {e}")),
    }
}

enum GuardMode {
    Diff(String),
    All,
    Docs,
}

fn run_guard(args: &[OsString]) -> ExitCode {
    let mut mode = None;
    let mut repo: Option<PathBuf> = None;
    let mut globs: Vec<String> = Vec::new();
    let mut prefixes: Vec<String> = Vec::new();
    let mut it = args.iter().map(|a| a.to_string_lossy().into_owned());
    while let Some(flag) = it.next() {
        let next_mode = match flag.as_str() {
            "--all" => Some(GuardMode::All),
            "--docs" => Some(GuardMode::Docs),
            "--diff" | "--repo" | "--path" | "--allow-prefix" => {
                let Some(value) = it.next() else {
                    return usage_error(&format!("{flag} needs a value"));
                };
                match flag.as_str() {
                    "--diff" => Some(GuardMode::Diff(value)),
                    "--repo" => {
                        repo = Some(PathBuf::from(value));
                        None
                    }
                    "--path" => {
                        globs.push(value);
                        None
                    }
                    _ => {
                        prefixes.push(value);
                        None
                    }
                }
            }
            other => return usage_error(&format!("unknown option {other}")),
        };
        if let Some(m) = next_mode {
            if mode.is_some() {
                return usage_error("give one of --diff, --all, --docs");
            }
            mode = Some(m);
        }
    }
    let Some(mode) = mode else {
        return usage_error("give one of --diff, --all, --docs");
    };
    let dir = match repo.map(Ok).unwrap_or_else(current_dir) {
        Ok(dir) => dir,
        Err(e) => return fail(&e),
    };
    let top = match guard::repo_top(&dir) {
        Ok(top) => top,
        Err(e) => {
            eprintln!("dev-host guard: {e}");
            return ExitCode::from(2);
        }
    };
    if globs.is_empty() {
        globs = guard::DEFAULT_PATHS.iter().map(|g| g.to_string()).collect();
    }
    let rules = Rules::new(&prefixes);
    let findings = match mode {
        GuardMode::Docs => {
            let missing = guard::check_docs(&top);
            for item in &missing {
                println!("{}: {item}", top.join("AGENTS.md").display());
            }
            return if missing.is_empty() {
                println!("dev-host guard: agent docs carry every dev-host item");
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        GuardMode::Diff(base) => guard::check_diff(&top, &base, &globs, &rules),
        GuardMode::All => guard::check_all(&top, &globs, &rules),
    };
    match findings {
        Ok(findings) if findings.is_empty() => {
            println!("dev-host guard: no new hardcoded paths");
            ExitCode::SUCCESS
        }
        Ok(findings) => {
            for f in &findings {
                print!("{}", f.render());
            }
            let files: std::collections::BTreeSet<&str> =
                findings.iter().map(|f| f.file.as_str()).collect();
            println!(
                "dev-host guard: {} finding(s) in {} file(s); fix them or mark a deliberate \
                 path with `dev-host: allow-path <reason>`",
                findings.len(),
                files.len()
            );
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("dev-host guard: {e}");
            ExitCode::from(2)
        }
    }
}
