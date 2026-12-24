//! Docker's meaning for the `run`/`create` options that wslc.exe, a Windows
//! program, reads differently when it is started from this distro. Tools that
//! run `docker run ...` through a docker → wslc shim rely on them.
//!
//! - A host file given by its Linux path is read as a Windows path on the
//!   working directory's drive: wslc binds a new, empty directory of that name
//!   (on C:, from /mnt/c). It is bound by its Windows path instead.
//! - So is a directory on a Windows drive (/mnt/c/...): wslc shares it from
//!   Windows itself, which is much faster than serving this distro's own share
//!   of it (/mnt/c is one) over NFS.
//! - A missing `-v` source is created here as a directory, as docker does,
//!   rather than by wslc.exe on C:. Sockets, FIFOs and devices can't be bound
//!   from this distro at all.
//! - `-e NAME` takes NAME's value from the caller's environment, but wslc.exe
//!   only sees its own Windows environment: NAME is passed on through WSLENV.
//! - wslc.exe opens `--env-file` and `--cidfile` itself, so Linux paths become
//!   Windows paths, and an env file's `NAME` lines go through WSLENV too.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::FileTypeExt;
use std::process::Command;

use crate::paths::logical_path;
use crate::ui::{Context, Result};
use crate::{bail, log};

/// What a host-path bind source is bound as.
#[derive(Debug, PartialEq, Eq)]
pub enum BindSource {
    /// A directory (absolute, normalized), to be served over NFS.
    Dir(String),
    /// A file's Windows path, which wslc.exe binds as it is.
    File(String),
    /// A directory on a Windows drive (absolute, normalized) and its Windows
    /// path, which wslc.exe binds as it is.
    Drive { dir: String, win: String },
}

/// A host-path bind source as docker reads it. A missing one is created as a
/// directory when `create` is set (`-v`, not `--mount`) and it is given as a
/// path (`/...`, `./...`, `../...`, `~/...`); otherwise it is an error. None
/// if it can't be read as a path here (not UTF-8): it is passed on as given.
pub fn bind_source(src: &str, create: bool) -> Result<Option<BindSource>> {
    let Some(path) = logical_path(src) else {
        return Ok(None);
    };
    let Some(abs) = path.to_str().map(String::from) else {
        return Ok(None);
    };
    match fs::metadata(&path) {
        Ok(m) if m.is_dir() => Ok(Some(dir_source(abs))),
        Ok(m) if m.is_file() => {
            let win = win_path(&abs)?;
            if let Some(name) = windows_renames(&win) {
                bail!("cannot bind {abs}: Windows would not open '{name}' by that name; rename it or bind its directory");
            }
            Ok(Some(BindSource::File(win)))
        }
        Ok(m) => {
            let t = m.file_type();
            let kind = if t.is_socket() {
                "a socket"
            } else if t.is_fifo() {
                "a FIFO"
            } else {
                "a device"
            };
            bail!("cannot bind {src}: it is {kind}, and wslc can bind only directories and regular files from WSL")
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let as_path = ["/", "./", "../", "~/"].iter().any(|p| src.starts_with(p));
            if !create || !as_path {
                bail!("bind source path does not exist: {src}");
            }
            log!("creating bind source directory {abs}");
            fs::create_dir_all(&path)
                .context(format!("cannot create bind source directory {abs}"))?;
            Ok(Some(dir_source(abs)))
        }
        Err(e) => bail!("cannot use bind source {src}: {e}"),
    }
}

/// A directory on a Windows drive is bound by its Windows path (`C:\...`);
/// any other one (in this distro, or one wslpath can't place) is served over
/// NFS. So is one whose Windows path Windows would read as another directory
/// (`src.` as `src`): only NFS is sure to reach the directory named.
fn dir_source(abs: String) -> BindSource {
    match win_path(&abs) {
        Ok(win) if is_drive_path(&win) => match windows_renames(&win) {
            None => BindSource::Drive { dir: abs, win },
            Some(name) => {
                log!("serving {abs} over NFS: Windows would not open '{name}' by that name");
                BindSource::Dir(abs)
            }
        },
        _ => BindSource::Dir(abs),
    }
}

/// The first name in Windows path WIN that Windows would not open as it is:
/// it drops a final `.` or space, takes device names (`con`, `nul.txt`) for
/// the device, and rejects some characters. None if every name is safe.
/// Errs on the safe side; a false alarm only costs a native bind.
fn windows_renames(win: &str) -> Option<&str> {
    let rest = if is_drive_path(win) {
        &win[3..]
    } else if let Some(unc) = win.strip_prefix(r"\\") {
        // Skip `server\share\`.
        unc.splitn(3, ['\\', '/']).nth(2).unwrap_or("")
    } else {
        win
    };
    rest.split(['\\', '/'])
        .filter(|n| !n.is_empty())
        .find(|n| !windows_keeps(n))
}

fn windows_keeps(name: &str) -> bool {
    if name.ends_with(['.', ' ']) {
        return false;
    }
    if name
        .chars()
        .any(|c| c.is_ascii_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return false;
    }
    // A device name, whatever its case and extension (`Con .txt` too).
    let base = name.split('.').next().unwrap_or("").trim_end_matches(' ');
    let upper = base.to_ascii_uppercase();
    let device = match upper.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        _ => {
            let mut cs = upper.chars();
            let head: String = cs.by_ref().take(3).collect();
            let digit = cs.next();
            (head == "COM" || head == "LPT")
                && cs.next().is_none()
                && matches!(digit, Some('0'..='9' | '¹' | '²' | '³'))
        }
    };
    !device
}

/// wslpath's output without its line ending. Nothing else is trimmed: a
/// final space or U+00A0 there is part of the name.
fn wslpath_stdout(out: &[u8]) -> String {
    let s = String::from_utf8_lossy(out);
    let s = s.strip_suffix('\n').unwrap_or(&s);
    s.strip_suffix('\r').unwrap_or(s).to_string()
}

/// `C:\...` or `C:/...`.
fn is_drive_path(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

fn is_windows_path(p: &str) -> bool {
    p.starts_with(r"\\") || is_drive_path(p)
}

/// The path wslc.exe should get for the Linux path P of a file it opens
/// itself: `\\wsl.localhost\<distro>\...`, or `C:\...` under /mnt/c. A
/// Windows path is kept as it is.
pub fn win_path(p: &str) -> Result<String> {
    if is_windows_path(p) {
        return Ok(p.to_string());
    }
    let Some(abs) = logical_path(p) else {
        bail!("cannot translate {p} to a Windows path");
    };
    let out = Command::new("wslpath")
        .arg("-w")
        .arg(&abs)
        .output()
        .context("cannot run wslpath")?;
    let win = wslpath_stdout(&out.stdout);
    if !out.status.success() || win.is_empty() {
        bail!(
            "cannot translate {p} to a Windows path: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(win)
}

/// Variables Windows programs rely on: wslc.exe keeps its own values, so
/// these are passed as `NAME=VALUE` rather than through WSLENV.
const WINDOWS_NAMES: &[&str] = &[
    "APPDATA",
    "COMPUTERNAME",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "OS",
    "PATH",
    "PATHEXT",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
    "WSLENV",
];

/// What `-e ARG` becomes.
#[derive(Debug, PartialEq, Eq)]
enum EnvArg {
    /// Passed on as it is (`NAME=VALUE`, or not a variable name).
    Keep,
    /// Left out: NAME isn't set here (docker passes nothing then either).
    Drop,
    /// Passed as `NAME=VALUE`.
    Value(String),
    /// Passed on as `-e NAME`, with NAME added to wslc.exe's WSLENV: its value
    /// then never appears on a command line or in the log.
    Wslenv(String),
}

/// `-e ARG`: `-e NAME` gets NAME's value from `lookup` (this environment).
fn env_arg(arg: &str, lookup: impl Fn(&str) -> Option<String>) -> EnvArg {
    let mut chars = arg.chars();
    let is_name = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !is_name {
        return EnvArg::Keep;
    }
    let Some(value) = lookup(arg) else {
        return EnvArg::Drop;
    };
    let upper = arg.to_ascii_uppercase();
    if WINDOWS_NAMES.contains(&upper.as_str()) || upper.starts_with("WSL_") {
        return EnvArg::Value(format!("{arg}={value}"));
    }
    EnvArg::Wslenv(arg.to_string())
}

/// The `args::Translate` of `run` and `create`: `-e` per `env_arg` (the
/// names to pass through WSLENV go to `wslenv`), and Windows paths for
/// `--env-file` and `--cidfile`.
pub fn translator(
    wslenv: &mut Vec<String>,
) -> impl FnMut(&str, &str) -> Result<Option<String>> + '_ {
    move |name, value| {
        let lookup = |n: &str| std::env::var_os(n).map(|v| v.to_string_lossy().into_owned());
        if name == "env-file" {
            // wslc.exe looks `NAME` lines up in its own environment too.
            for n in env_file_names(value) {
                if let EnvArg::Wslenv(n) = env_arg(&n, lookup) {
                    wslenv.push(n);
                }
            }
        }
        if name != "env" {
            return win_path(value).map(Some);
        }
        Ok(match env_arg(value, lookup) {
            EnvArg::Keep => Some(value.to_string()),
            EnvArg::Drop => None,
            EnvArg::Value(v) => Some(v),
            EnvArg::Wslenv(n) => {
                wslenv.push(n);
                Some(value.to_string())
            }
        })
    }
}

/// The names an env file at Linux path P passes without a value (`NAME`
/// lines, which take NAME from the environment, as `-e NAME` does). None
/// for a Windows path, or a file that can't be read (wslc.exe reports that).
fn env_file_names(p: &str) -> Vec<String> {
    if is_windows_path(p) {
        return Vec::new();
    }
    let text = logical_path(p)
        .and_then(|p| fs::read_to_string(p).ok())
        .unwrap_or_default();
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.contains('='))
        .map(String::from)
        .collect()
}

/// WSLENV for wslc.exe: this process's with `names` added, or None if there
/// are none to add.
pub fn wslenv_for(names: &[String]) -> Option<String> {
    (!names.is_empty()).then(|| wslenv_with(&std::env::var("WSLENV").unwrap_or_default(), names))
}

/// WSLENV for wslc.exe, given the current one, with NAMES added as they are.
/// An entry already there for one of them loses its flags on purpose: `/p`
/// and `/l` would hand the container a Windows path instead of the Linux
/// value, and `/u` would keep the value from wslc.exe (`/w` changes nothing
/// here). Only wslc.exe's WSLENV changes, not the caller's.
fn wslenv_with(current: &str, names: &[String]) -> String {
    let named = |e: &str| {
        names
            .iter()
            .any(|n| e.split('/').next() == Some(n.as_str()))
    };
    current
        .split(':')
        .filter(|e| !e.is_empty() && !named(e))
        .chain(names.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::make_temp_dir;

    #[test]
    fn env_args() {
        let lookup = |n: &str| (n != "UNSET").then(|| format!("v-{n}"));
        assert_eq!(env_arg("A=1", lookup), EnvArg::Keep);
        assert_eq!(env_arg("9X", lookup), EnvArg::Keep);
        assert_eq!(env_arg("UNSET", lookup), EnvArg::Drop);
        assert_eq!(env_arg("TOKEN", lookup), EnvArg::Wslenv("TOKEN".into()));
        assert_eq!(env_arg("Path", lookup), EnvArg::Value("Path=v-Path".into()));
        assert_eq!(
            env_arg("WSL_DISTRO_NAME", lookup),
            EnvArg::Value("WSL_DISTRO_NAME=v-WSL_DISTRO_NAME".into())
        );
    }

    #[test]
    fn names_from_env_files() {
        let dir = make_temp_dir("wslc-remote-envfile").unwrap();
        let f = dir.join("e.env");
        fs::write(&f, "A=1\n  TOKEN \n# NOTE\n\nB=\nUNSET\n").unwrap();
        assert_eq!(env_file_names(f.to_str().unwrap()), ["TOKEN", "UNSET"]);
        assert!(env_file_names(&format!("{}/missing", dir.display())).is_empty());
        assert!(env_file_names(r"C:\x\e.env").is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wslenv() {
        let names = ["TOKEN".to_string(), "B".to_string()];
        assert_eq!(wslenv_with("", &names), "TOKEN:B");
        assert_eq!(
            wslenv_with("USERPROFILE/p:TOKEN/up:BB/l:B/w:", &names),
            "USERPROFILE/p:BB/l:TOKEN:B"
        );
        assert_eq!(wslenv_with("A/u", &[]), "A/u");
    }

    #[test]
    fn windows_paths() {
        for p in [r"C:\x\f", "c:/x", r"\\wsl.localhost\D\f"] {
            assert!(is_windows_path(p), "{p}");
            assert_eq!(win_path(p).unwrap(), p);
        }
        for p in ["/c", "C:", "./x", "x:y"] {
            assert!(!is_windows_path(p), "{p}");
        }
        assert!(is_drive_path(r"C:\") && is_drive_path("d:/x"));
        assert!(!is_drive_path(r"\\wsl.localhost\D\f") && !is_drive_path(r"\\server\share"));
    }

    #[test]
    fn wslpath_output_loses_only_its_line_ending() {
        assert_eq!(wslpath_stdout(b"C:\\x\n"), r"C:\x");
        assert_eq!(wslpath_stdout(b"C:\\x\r\n"), r"C:\x");
        for name in ["src ", "src.", "src\u{a0}", "src\t"] {
            let p = format!(r"C:\p\{name}");
            assert_eq!(wslpath_stdout(format!("{p}\n").as_bytes()), p, "{name:?}");
        }
    }

    #[test]
    fn names_windows_would_open_differently() {
        for (p, name) in [
            (r"C:\p\src.", "src."),
            (r"C:\p\src ", "src "),
            (r"C:\p\a.\b", "a."),
            (r"C:\p\...", "..."),
            (r"C:\p\con", "con"),
            (r"C:\p\Nul.txt", "Nul.txt"),
            (r"C:\p\Con .x", "Con .x"),
            (r"C:\p\COM1", "COM1"),
            (r"C:\p\lpt²", "lpt²"),
            (r"C:\p\conin$", "conin$"),
            (r"C:\p\a:b", "a:b"),
            ("C:\\p\\a\tb", "a\tb"),
            (r"\\wsl.localhost\Test\x\f.", "f."),
        ] {
            assert_eq!(windows_renames(p), Some(name), "{p}");
        }
        for p in [
            r"C:\",
            r"C:\p\src",
            "C:\\p\\src\u{a0}",
            r"C:\p\a b",
            r"C:\p\console",
            r"C:\p\com10",
            r"C:\p\.git",
            r"C:\p\. ",
            r"\\wsl.localhost\Test\x",
            r"\\wsl.localhost\Test",
        ] {
            assert_eq!(windows_renames(p), None, "{p}");
        }
    }

    #[test]
    fn bind_sources() {
        let dir = make_temp_dir("wslc-remote-compat").unwrap();
        let d = dir.to_string_lossy().into_owned();
        assert_eq!(
            bind_source(&d, false).unwrap(),
            Some(BindSource::Dir(d.clone()))
        );

        // A missing -v source given as a path is created; others are errors.
        let new = format!("{d}/a/b");
        assert_eq!(
            bind_source(&new, true).unwrap(),
            Some(BindSource::Dir(new.clone()))
        );
        assert!(dir.join("a/b").is_dir());
        assert!(bind_source(&format!("{d}/missing"), false).is_err());
        assert!(bind_source("rel/missing", true).is_err());

        let fifo = dir.join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo on a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let err = bind_source(fifo.to_str().unwrap(), true).unwrap_err();
        assert!(err.0.contains("a FIFO"), "{}", err.0);

        fs::remove_dir_all(dir).unwrap();
    }
}
