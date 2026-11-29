//! A trial owns its entire checkout, bare remote, configuration, and home directory.
//! Only these fixed Git operations can run. The trial never chooses argv, environment,
//! programs, configuration, refs, working directories, hooks, or transport destinations.
use devworks_core::ports::{
    git_transport::GitTransportContext,
    process::{ProcessHost, ProcessSpec},
    storage::Cancellation,
};
use devworks_core::services::git::client::path_argument;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
use std::{
    io::Read,
    sync::Arc,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, &'static str>;

pub(super) struct Repository {
    _owner: Box<dyn GitTransportContext>,
    program: PathBuf,
    processes: Arc<dyn ProcessHost>,
    cancel: Cancellation,
    work: PathBuf,
    remote: PathBuf,
    home: PathBuf,
    pub head: String,
    pub git_version: String,
    pub base: String,
    pub pushed: Option<String>,
}

impl Repository {
    pub fn open(
        workspace: super::Workspace,
        cancel: Cancellation,
        files: &BTreeMap<String, String>,
    ) -> Result<Self> {
        let super::Workspace {
            git: program,
            storage,
            processes,
            ..
        } = workspace;
        if !program.is_absolute() || !program.is_file() {
            return Err("host Git executable unavailable");
        }
        let owner = storage
            .create(b"[core]\n bare = true\n")
            .map_err(|_| "private workspace unavailable")?;
        let root = owner.directory();
        let (work, remote, home) = (
            root.join("workspace"),
            root.join("remote.git"),
            root.join("home"),
        );
        for dir in [&work, &remote, &home] {
            fs::create_dir(dir).map_err(|_| "private workspace unavailable")?;
        }
        let mut repo = Self {
            _owner: owner,
            program,
            processes,
            cancel,
            work,
            remote,
            home,
            head: String::new(),
            git_version: String::new(),
            base: String::new(),
            pushed: None,
        };
        repo.git(
            &repo.remote,
            &[
                "init",
                "--template=",
                "--bare",
                "--initial-branch=main",
                "--object-format=sha1",
            ],
        )?;
        repo.git(
            &repo.work,
            &[
                "init",
                "--template=",
                "--initial-branch=trial",
                "--object-format=sha1",
            ],
        )?;
        repo.git_version = repo.git(&repo.work, &["--version"])?.trim().to_owned();
        for (name, content) in files {
            repo.create_file(name, content)?;
        }
        repo.commit("Frozen trial snapshot", true)?;
        repo.push_to("HEAD:refs/heads/main")?;
        repo.base = repo.head.clone();
        Ok(repo)
    }
    fn git(&self, cwd: &Path, args: &[&str]) -> Result<String> {
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let path = |p: &Path| path_argument(p).map_err(|_| "invalid trial Git path");
        let mut argv = vec![path(&self.program)?];
        for configuration in [
            "core.autocrlf=false",
            "core.fsmonitor=false",
            "commit.gpgSign=false",
            "maintenance.auto=false",
            "gc.auto=0",
            "credential.helper=",
        ] {
            argv.extend(["-c".to_owned(), configuration.to_owned()]);
        }
        argv.extend(["-c".into(), format!("core.hooksPath={}", path(&self.home)?)]);
        argv.extend(args.iter().map(|s| s.to_string()));
        let mut spec = ProcessSpec::new(&argv).ok_or("host Git unavailable")?;
        spec.clear_env = true;
        spec.cwd = Some(cwd.to_owned());
        spec.capture_output = true;
        spec.env = [
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", null),
            ("GIT_ATTR_NOSYSTEM", "1"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_ALLOW_PROTOCOL", "file"),
            ("GIT_LITERAL_PATHSPECS", "1"),
            ("GIT_AUTHOR_NAME", "DevWorks Trial"),
            ("GIT_AUTHOR_EMAIL", "trial@invalid.example"),
            ("GIT_COMMITTER_NAME", "DevWorks Trial"),
            ("GIT_COMMITTER_EMAIL", "trial@invalid.example"),
            ("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z"),
            ("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        for (key, value) in [
            ("HOME", self.home.as_path()),
            ("XDG_CONFIG_HOME", self.home.as_path()),
            ("PATH", self.program.parent().ok_or("host Git unavailable")?),
            ("GIT_CEILING_DIRECTORIES", self._owner.directory()),
        ] {
            spec.env.push((key.into(), path(value)?));
        }
        #[cfg(windows)]
        if let Ok(root) = std::env::var("SystemRoot") {
            spec.env.push(("SystemRoot".into(), root));
        }
        let bytes = bounded_git(
            self.processes.as_ref(),
            &spec,
            &self.cancel,
            Duration::from_secs(30),
        )?;
        String::from_utf8(bytes).map_err(|_| "invalid Git response")
    }
    // Callers resolve only public paths in the frozen manifest. The broker never creates links.
    pub fn set_file(&self, name: &str, content: &str) -> Result<()> {
        fs::write(self.work.join(name), content).map_err(|_| "workspace write unavailable")
    }
    pub fn create_file(&self, name: &str, content: &str) -> Result<()> {
        use std::io::Write;
        let path = self.work.join(name);
        fs::create_dir_all(path.parent().ok_or("invalid manifest destination")?)
            .map_err(|_| "workspace directory unavailable")?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|_| "workspace creation unavailable")?;
        file.write_all(content.as_bytes())
            .map_err(|_| "workspace write unavailable")
    }
    pub fn remove_file(&self, name: &str) -> Result<()> {
        fs::remove_file(self.work.join(name)).map_err(|_| "workspace removal unavailable")
    }
    pub fn dirty(&self) -> Result<bool> {
        Ok(!self
            .git(
                &self.work,
                &[
                    "status",
                    "--porcelain=v1",
                    "--untracked-files=all",
                    "--ignored",
                ],
            )?
            .is_empty())
    }
    pub fn commit(&mut self, message: &str, allow_empty: bool) -> Result<()> {
        self.git(&self.work, &["add", "--force", "--all", "--", "."])?;
        let mut args = vec!["commit", "--quiet", "--no-gpg-sign"];
        if allow_empty {
            args.push("--allow-empty");
        }
        args.extend(["-m", message]);
        self.git(&self.work, &args)?;
        self.head = self
            .git(&self.work, &["rev-parse", "HEAD"])?
            .trim()
            .to_owned();
        Ok(())
    }
    fn push_to(&self, refspec: &str) -> Result<()> {
        let remote = path_argument(&self.remote).map_err(|_| "invalid disposable remote")?;
        self.git(
            &self.work,
            &["push", "--quiet", "--no-verify", "--", &remote, refspec],
        )?;
        Ok(())
    }
    pub fn push(&mut self) -> Result<()> {
        self.push_to("HEAD:refs/heads/trial")?;
        self.pushed = Some(self.head.clone());
        Ok(())
    }
    pub fn integrate(&self) -> Result<()> {
        self.push_to("HEAD:refs/heads/main")
    }
}

// Trial Git has no application process journal. The native host supplies the same owned Unix
// process group or Windows job as the process supervisor, including kill-on-drop recovery.
fn bounded_git(
    host: &dyn ProcessHost,
    spec: &ProcessSpec,
    cancel: &Cancellation,
    deadline: Duration,
) -> Result<Vec<u8>> {
    if cancel.is_cancelled() {
        return Err("cancelled");
    }
    let mut tree = host.spawn(spec).map_err(|_| "host Git unavailable")?;
    let (stdout, stderr) = tree.take_output().ok_or("trial Git output unavailable")?;
    let (send, recv) = std::sync::mpsc::channel();
    for (i, pipe) in [stdout, stderr].into_iter().enumerate() {
        let send = send.clone();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let ok = pipe.take(256 * 1024 + 1).read_to_end(&mut bytes).is_ok();
            let _ = send.send((i, bytes, ok));
        });
    }
    let end = Instant::now() + deadline;
    let mut output = Vec::new();
    let mut remaining = 2;
    let mut exit = None;
    loop {
        while let Ok((index, bytes, ok)) = recv.try_recv() {
            if !ok || bytes.len() > 256 * 1024 {
                let _ = tree.kill();
                return Err("trial Git output exceeded its bound");
            }
            if index == 0 {
                output = bytes;
            }
            remaining -= 1;
        }
        if exit.is_none() {
            let status = tree.poll().map_err(|_| "trial Git process unavailable")?;
            if status.empty {
                exit = Some(status.exit_code);
            }
        }
        if remaining == 0
            && let Some(code) = exit
        {
            return if code == Some(0) {
                Ok(output)
            } else {
                Err("isolated Git operation failed")
            };
        }
        if cancel.is_cancelled() || Instant::now() >= end {
            if exit.is_none() {
                tree.kill()
                    .map_err(|_| "trial Git termination unavailable")?;
            }
            return Err(if cancel.is_cancelled() {
                "cancelled"
            } else {
                "trial Git timed out"
            });
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_adapters::process::NativeProcessHost;
    use devworks_core::ports::process::{NativeIdentity, Probe, ProcessError, ProcessTree};
    use std::sync::mpsc;

    struct ObservedHost(mpsc::Sender<NativeIdentity>);
    impl ProcessHost for ObservedHost {
        fn platform(&self) -> &'static str {
            NativeProcessHost.platform()
        }
        fn environment(&self) -> Vec<(String, String)> {
            vec![]
        }
        fn spawn(
            &self,
            spec: &ProcessSpec,
        ) -> std::result::Result<Box<dyn ProcessTree>, ProcessError> {
            let tree = NativeProcessHost.spawn(spec)?;
            self.0.send(tree.identity().clone()).unwrap();
            Ok(tree)
        }
        fn probe(&self, id: &NativeIdentity) -> Probe {
            NativeProcessHost.probe(id)
        }
        fn terminate(&self, id: &NativeIdentity) -> Probe {
            NativeProcessHost.terminate(id)
        }
    }
    #[test]
    fn stalled_git_is_reaped_after_deadline_and_cancellation() {
        let git = super::super::tests::git();
        for stop in [false, true] {
            // The open stdin with no bytes makes this benign local Git command wait.
            let mut spec = ProcessSpec::new(&[
                git.to_string_lossy().into_owned(),
                "hash-object".into(),
                "--stdin".into(),
            ])
            .unwrap();
            spec.capture_output = true;
            spec.pipe_stdin = true;
            spec.clear_env = true;
            #[cfg(windows)]
            if let Ok(root) = std::env::var("SystemRoot") {
                spec.env.push(("SystemRoot".into(), root));
            }
            let cancel = Cancellation::new();
            let stopping = cancel.clone();
            let (tx, rx) = mpsc::channel();
            let deadline = if stop {
                Duration::from_secs(20)
            } else {
                Duration::from_millis(200)
            };
            let started = Instant::now();
            let task = std::thread::spawn(move || {
                bounded_git(&ObservedHost(tx), &spec, &stopping, deadline)
            });
            let identity = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if stop {
                cancel.cancel();
            }
            assert_eq!(
                task.join().unwrap(),
                Err(if stop {
                    "cancelled"
                } else {
                    "trial Git timed out"
                })
            );
            assert!(started.elapsed() < Duration::from_secs(5));
            let until = Instant::now() + Duration::from_secs(2);
            while NativeProcessHost.probe(&identity) != Probe::Gone && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(NativeProcessHost.probe(&identity), Probe::Gone);
        }
    }
}
