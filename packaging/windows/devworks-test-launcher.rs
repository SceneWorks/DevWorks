#![windows_subsystem = "windows"]

use std::os::windows::process::CommandExt;
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(not(cuda_qualification))]
fn main() -> std::io::Result<()> {
    let desktop = std::env::current_exe()?.with_file_name("devworks-desktop.exe");
    // The desktop retains its console subsystem for direct diagnostic and updater calls.
    Command::new(desktop)
        .args(std::env::args_os().skip(1))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}

#[cfg(cuda_qualification)]
fn main() -> std::io::Result<()> {
    cuda::launch()
}

#[cfg(cuda_qualification)]
mod cuda {
    use std::env;
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, File};
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::process::{self, Stdio};

    use super::{CREATE_NO_WINDOW, Command, CommandExt};

    const SEM_FAILCRITICALERRORS: u32 = 0x0001;
    const SEM_NOGPFAULTERRORBOX: u32 = 0x0002;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetErrorMode(mode: u32) -> u32;
    }

    fn toolkit_bin() -> io::Result<PathBuf> {
        let standard = env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .map(|root| root.join(r"NVIDIA GPU Computing Toolkit\CUDA\v12.9"));
        [env::var_os("CUDA_PATH_V12_9").map(PathBuf::from), standard]
            .into_iter()
            .flatten()
            .map(|root| root.join("bin"))
            .find(|bin| bin.is_absolute() && bin.join("cudart64_12.dll").is_file())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "CUDA Toolkit 12.9 runtime bin not found",
                )
            })
    }

    pub(super) fn launch() -> io::Result<()> {
        let args: Vec<_> = env::args_os().skip(1).collect();
        let [flag, profile, ..] = args.as_slice() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing --data-dir",
            ));
        };
        let profile = Path::new(profile);
        if flag != OsStr::new("--data-dir") || !profile.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an absolute --data-dir",
            ));
        }
        fs::create_dir_all(profile)?;
        let mut log = File::create(profile.join("shortcut-launch.log"))?;
        writeln!(log, "launcher: entered")?;
        match desktop(&args, profile, &mut log) {
            Ok(code) => {
                writeln!(log, "launcher: desktop exited 0x{code:08X}")?;
                process::exit(code);
            }
            Err(error) => {
                writeln!(
                    log,
                    "launcher: could not start or wait for desktop: {error}"
                )?;
                Err(error)
            }
        }
    }

    fn desktop(args: &[OsString], profile: &Path, log: &mut File) -> io::Result<i32> {
        let bin = toolkit_bin()?;
        let inherited = env::var_os("PATH").unwrap_or_default();
        let path = env::join_paths(std::iter::once(bin).chain(env::split_paths(&inherited)))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let desktop = env::current_exe()?.with_file_name("devworks-desktop.exe");
        writeln!(log, "launcher: using CUDA Toolkit 12.9 runtime")?;
        // Report a loader error as a process exit instead of blocking on a system error dialog.
        unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
        let mut child = Command::new(desktop)
            .args(args)
            .env("PATH", path)
            .creation_flags(CREATE_NO_WINDOW)
            .stderr(Stdio::from(File::create(
                profile.join("shortcut-desktop.stderr"),
            )?))
            .spawn()?;
        writeln!(log, "launcher: desktop PID {}", child.id())?;
        Ok(child.wait()?.code().unwrap_or(1))
    }
}
