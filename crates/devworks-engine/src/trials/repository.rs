//! A trial owns its entire checkout, bare remote, configuration, and home directory.
//! Only these fixed Git operations can run. The trial never chooses argv, environment,
//! programs, configuration, refs, working directories, hooks, or transport destinations.
use devworks_core::ports::git_transport::{GitTransportContext, GitTransportFiles};
use devworks_core::services::git::client::path_argument;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

type Result<T> = std::result::Result<T, &'static str>;

pub(super) struct Repository {
    _owner: Box<dyn GitTransportContext>,
    program: PathBuf,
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
        program: &Path,
        storage: &dyn GitTransportFiles,
        files: &BTreeMap<String, String>,
    ) -> Result<Self> {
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
            program: program.into(),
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
        let mut cmd = Command::new(&self.program);
        cmd.env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.home)
            .env("PATH", self.program.parent().ok_or("host Git unavailable")?)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", null)
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("GIT_AUTHOR_NAME", "DevWorks Trial")
            .env("GIT_AUTHOR_EMAIL", "trial@invalid.example")
            .env("GIT_COMMITTER_NAME", "DevWorks Trial")
            .env("GIT_COMMITTER_EMAIL", "trial@invalid.example")
            .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
            .env("GIT_CEILING_DIRECTORIES", self._owner.directory())
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .args([
                "-c",
                "core.autocrlf=false",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "-c",
                "credential.helper=",
                "-c",
            ])
            .arg(format!(
                "core.hooksPath={}",
                path_argument(&self.home).map_err(|_| "invalid hooks directory")?
            ))
            .args(args);
        #[cfg(windows)]
        if let Some(system_root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", system_root);
        }
        let out = cmd.output().map_err(|_| "host Git unavailable")?;
        if !out.status.success() {
            return Err("isolated Git operation failed");
        }
        String::from_utf8(out.stdout).map_err(|_| "invalid Git response")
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
