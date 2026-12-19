//! Calls into the real Windows `wslc.exe`.

use std::ffi::OsStr;
use std::io;
use std::os::unix::io::AsFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::ui::Error;

pub struct Wslc {
    exe: PathBuf,
}

fn stderr_stdio() -> Stdio {
    io::stderr()
        .as_fd()
        .try_clone_to_owned()
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::inherit())
}

fn succeeded(cmd: &mut Command) -> bool {
    cmd.status().is_ok_and(|s| s.success())
}

impl Wslc {
    pub fn new(exe: &Path) -> Self {
        Wslc {
            exe: exe.to_path_buf(),
        }
    }

    pub fn exe(&self) -> &Path {
        &self.exe
    }

    /// `wslc.exe ARGS` with stdin detached. Management calls must not hold the
    /// terminal: wslc.exe keeps its channel open until it sees stdin EOF.
    pub fn command<I, S>(&self, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut c = Command::new(&self.exe);
        c.args(args).stdin(Stdio::null());
        c
    }

    /// `wslc.exe system session run ARGS`: a command in the runtime VM.
    pub fn session<I, S>(&self, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut c = self.command(["system", "session", "run"]);
        c.args(args);
        c
    }

    /// Run ARGS through wslc.exe, discarding output; true on success.
    pub fn quiet<I, S>(&self, args: I) -> bool
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        succeeded(
            self.command(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
    }

    pub fn session_quiet<I, S>(&self, args: I) -> bool
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        succeeded(
            self.session(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
    }

    /// `sh -c SCRIPT` in the runtime VM. Scripts are kept on one line: they
    /// travel through wslc.exe's Windows command line.
    pub fn sh_quiet(&self, script: &str) -> bool {
        self.session_quiet(["sh", "-c", script])
    }

    pub fn sh_visible(&self, script: &str) -> bool {
        succeeded(self.session(["sh", "-c", script]).stdout(stderr_stdio()))
    }

    /// Stdout of a successful runtime-VM command, with Windows line endings removed.
    pub fn session_output<I, S>(&self, args: I) -> Option<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let out = self.session(args).stderr(Stdio::null()).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).replace('\r', ""))
    }

    /// Replace this process with `wslc.exe ARGS`, keeping the terminal. Only
    /// returns on failure.
    pub fn exec<I, S>(&self, args: I) -> Error
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.exec_env(args, None)
    }

    /// `exec`, with WSLENV (which variables Windows programs get from this
    /// distro) set to `wslenv` for wslc.exe when given.
    pub fn exec_env<I, S>(&self, args: I, wslenv: Option<&str>) -> Error
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = Command::new(&self.exe);
        cmd.args(args);
        if let Some(w) = wslenv {
            cmd.env("WSLENV", w);
        }
        let e = cmd.exec();
        Error(format!("cannot run {}: {e}", self.exe.display()))
    }

    /// Whether `wslc run` has the option OPT (say, `--init`, which a later
    /// wslc adds), as its `--help` lists it.
    pub fn run_accepts(&self, opt: &str) -> bool {
        self.command(["run", "--help"]).output().is_ok_and(|o| {
            [&o.stdout, &o.stderr].iter().any(|out| {
                String::from_utf8_lossy(out)
                    .split_whitespace()
                    .any(|w| w == opt)
            })
        })
    }

    /// Run `wslc.exe ARGS` with the terminal and return its success.
    pub fn status<I, S>(&self, args: I) -> bool
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        succeeded(Command::new(&self.exe).args(args))
    }

    pub fn create_guest_volume(&self, name: &str) -> bool {
        self.quiet(["volume", "create", "--driver", "guest", name])
    }

    /// Remove volumes, through wslc or (if it refuses) the runtime's docker.
    pub fn remove_volume(&self, name: &str) -> bool {
        self.quiet(["volume", "remove", name])
            || self.session_quiet(["docker", "volume", "rm", name])
    }
}
