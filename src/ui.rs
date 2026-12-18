//! Errors and terminal output: `[wslc-remote]` log lines on stderr, and the
//! OK/FAIL checklists printed by `_check` and `_wslg status`.

use std::fmt;
use std::io::{self, IsTerminal};

/// A user-facing error. Printed as `[wslc-remote] error: ...` and exit status 1.
#[derive(Debug)]
pub struct Error(pub String);

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error(e.to_string())
    }
}

pub trait Context<T> {
    fn context(self, msg: impl fmt::Display) -> Result<T>;
}

impl<T, E: fmt::Display> Context<T> for std::result::Result<T, E> {
    fn context(self, msg: impl fmt::Display) -> Result<T> {
        self.map_err(|e| Error(format!("{msg}: {e}")))
    }
}

#[macro_export]
macro_rules! bail {
    ($($arg:tt)*) => { return Err($crate::ui::Error(format!($($arg)*))) };
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::ui::log(&format!($($arg)*)) };
}

#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => { $crate::ui::warn(&format!($($arg)*)) };
}

fn use_color(is_tty: bool) -> bool {
    is_tty && std::env::var_os("NO_COLOR").is_none()
}

fn paint(color: &str, text: &str, enabled: bool) -> String {
    if enabled {
        format!("\x1b[{color}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn to_stderr(color: &str, tag: &str, msg: &str) {
    let tag = paint(color, tag, use_color(io::stderr().is_terminal()));
    eprintln!("{tag} {msg}");
}

pub fn log(msg: &str) {
    to_stderr("36", "[wslc-remote]", msg);
}

pub fn warn(msg: &str) {
    to_stderr("33", "[wslc-remote] warning:", msg);
}

pub fn error(msg: &str) {
    to_stderr("31", "[wslc-remote] error:", msg);
}

/// A list of `OK` / `--` / `FAIL` lines on stdout that remembers whether
/// anything failed.
pub struct Checklist {
    ok: bool,
    color: bool,
}

impl Checklist {
    pub fn new(title: &str) -> Self {
        println!("{title}");
        Checklist {
            ok: true,
            color: use_color(io::stdout().is_terminal()),
        }
    }

    fn line(&self, color: &str, tag: &str, msg: &str) {
        println!("  {} {msg}", paint(color, tag, self.color));
    }

    pub fn pass(&mut self, msg: &str) {
        self.line("32", "OK  ", msg);
    }

    pub fn off(&mut self, msg: &str) {
        self.line("33", "--  ", msg);
    }

    pub fn fail(&mut self, msg: &str) {
        self.line("31", "FAIL", msg);
        self.ok = false;
    }

    pub fn ok(&self) -> bool {
        self.ok
    }
}
