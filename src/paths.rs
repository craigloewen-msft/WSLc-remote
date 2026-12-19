//! Path helpers that mirror what a shell would do with the same arguments.

use std::env;
use std::ffi::CString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

pub fn is_executable(p: &Path) -> bool {
    p.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// `command -v NAME`: NAME itself if it contains a `/`, else its first
/// executable match on `PATH`.
pub fn which(name: &Path) -> Option<PathBuf> {
    let bytes = name.as_os_str().as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if bytes.contains(&b'/') {
        return is_executable(name).then(|| name.to_path_buf());
    }
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|d| {
            if d.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                d
            }
            .join(name)
        })
        .find(|c| is_executable(c))
}

fn home() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn expand_tilde(p: &str) -> PathBuf {
    if p == "~" {
        home()
    } else if let Some(rest) = p.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(p)
    }
}

/// The working directory as the shell sees it: `$PWD` (which keeps symlinks)
/// when it names the same directory as the physical one.
fn logical_cwd() -> Option<PathBuf> {
    let phys = env::current_dir().ok()?;
    if let Some(pwd) = env::var_os("PWD").map(PathBuf::from) {
        if pwd.is_absolute() {
            if let (Ok(a), Ok(b)) = (pwd.metadata(), phys.metadata()) {
                if a.dev() == b.dev() && a.ino() == b.ino() {
                    return Some(pwd);
                }
            }
        }
    }
    Some(phys)
}

/// `cd P && pwd`: the absolute, lexically normalized form of an existing
/// directory P, without resolving symlinks. Share keys are derived from it, so
/// it must match what earlier (shell) versions of wslc-remote computed.
pub fn logical_abs(p: &str) -> Option<PathBuf> {
    logical_path(p).filter(|p| p.is_dir())
}

/// P made absolute (`~` is the home directory, a relative path starts at the
/// working directory) and lexically normalized, whether or not it exists.
pub fn logical_path(p: &str) -> Option<PathBuf> {
    if p.is_empty() {
        return None;
    }
    let path = expand_tilde(p);
    let joined = if path.is_absolute() {
        path
    } else {
        logical_cwd()?.join(path)
    };
    let mut out = PathBuf::from("/");
    for c in joined.components() {
        match c {
            Component::Normal(s) => out.push(s),
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    Some(out)
}

/// Does a `-v` / `--mount` source refer to a host path rather than a named volume?
pub fn is_host_path(s: &str) -> bool {
    s.starts_with('/') || matches!(s, "~" | "." | "..") || s.contains('/')
}

/// Quote a string for a POSIX shell (and for bash's `source`).
pub fn sh_quote(s: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_./:,+@%=-".contains(c);
    if !s.is_empty() && s.chars().all(safe) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// A fresh private directory under `$TMPDIR` (or /tmp).
pub fn make_temp_dir(prefix: &str) -> std::io::Result<PathBuf> {
    let base = env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let template = base.join(format!("{prefix}.XXXXXX"));
    let c = CString::new(template.into_os_string().into_vec())?;
    let raw = c.into_raw();
    // SAFETY: `raw` is a NUL-terminated buffer that mkdtemp fills in place.
    let res = unsafe { libc::mkdtemp(raw) };
    // SAFETY: `raw` came from CString::into_raw above.
    let c = unsafe { CString::from_raw(raw) };
    if res.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    Ok(PathBuf::from(std::ffi::OsString::from_vec(c.into_bytes())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_paths() {
        for s in ["/a", "./a", "../a", "~", "~/a", ".", "..", "a/b"] {
            assert!(is_host_path(s), "{s}");
        }
        for s in ["myvol", "", "wslcr_abc"] {
            assert!(!is_host_path(s), "{s}");
        }
    }

    #[test]
    fn logical_abs_normalizes_without_resolving_symlinks() {
        let dir = make_temp_dir("wslc-remote-test").unwrap();
        let real = dir.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let p = format!("{}/./link/../link/", dir.display());
        assert_eq!(logical_abs(&p), Some(link.clone()));
        assert_eq!(logical_abs(&format!("{}/missing", dir.display())), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("/home/me/proj"), "/home/me/proj");
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
    }
}
