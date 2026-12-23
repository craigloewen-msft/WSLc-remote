//! Share state: one `$STATE/shares/<key>.env` file per served directory.
//!
//! The files are shell assignments, as written by the original bash
//! implementation with `printf %q`. They are parsed here without a shell and
//! written back in a form bash can still `source`, so state survives both
//! upgrades and downgrades.
//!
//! ```text
//! DIR PORT PID RO  the served directory and its unfsd
//! VOLUME           the wslc guest volume NFS-mounted from it (`run`/`create`), or empty
//! SERVED           1 if it was also requested with `_serve`
//! DRIVE            1 if DIR is on a Windows drive and served in the runtime VM
//!                  (see `drive`): PORT is one there, and there is no PID
//! ```
//! A server is stopped only once neither owner (VOLUME, SERVED) still needs it.

use std::fs;
use std::path::PathBuf;

use crate::paths::sh_quote;
use crate::ui::{Context, Result};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Share {
    pub dir: String,
    pub volume: String,
    pub port: Option<u16>,
    pub pid: Option<i32>,
    pub ro: bool,
    pub served: bool,
    pub drive: bool,
}

impl Share {
    pub fn to_env(&self) -> String {
        let num = |v: Option<String>| v.unwrap_or_default();
        [
            ("DIR", self.dir.clone()),
            ("VOLUME", self.volume.clone()),
            ("PORT", num(self.port.map(|p| p.to_string()))),
            ("PID", num(self.pid.map(|p| p.to_string()))),
            ("RO", if self.ro { "ro" } else { "" }.to_string()),
            ("SERVED", if self.served { "1" } else { "" }.to_string()),
            ("DRIVE", if self.drive { "1" } else { "" }.to_string()),
        ]
        .iter()
        .map(|(k, v)| format!("{k}={}\n", sh_quote(v)))
        .collect()
    }

    pub fn from_env(text: &str) -> Share {
        let mut s = Share::default();
        for (k, v) in parse_assignments(text) {
            match k.as_str() {
                "DIR" => s.dir = v,
                "VOLUME" => s.volume = v,
                "PORT" => s.port = v.parse().ok(),
                "PID" => s.pid = v.parse().ok(),
                "RO" => s.ro = v == "ro",
                "SERVED" => s.served = v == "1",
                "DRIVE" => s.drive = v == "1",
                _ => {}
            }
        }
        s
    }
}

pub struct Store {
    pub state_dir: PathBuf,
    pub shares_dir: PathBuf,
}

/// Share keys are file names; anything else (e.g. a user-supplied volume name
/// with a `/`) is never looked up.
fn valid_key(key: &str) -> bool {
    !key.is_empty() && !key.starts_with('.') && !key.contains('/')
}

impl Store {
    pub fn new(state_dir: PathBuf) -> Self {
        let shares_dir = state_dir.join("shares");
        Store {
            state_dir,
            shares_dir,
        }
    }

    pub fn ensure(&self) -> Result<()> {
        fs::create_dir_all(&self.shares_dir)
            .context(format!("cannot create {}", self.shares_dir.display()))
    }

    pub fn env_path(&self, key: &str) -> PathBuf {
        self.shares_dir.join(format!("{key}.env"))
    }

    pub fn log_path(&self, key: &str) -> PathBuf {
        self.state_dir.join(format!("{key}.log"))
    }

    pub fn exports_path(&self, key: &str) -> PathBuf {
        self.state_dir.join(format!("{key}.exports"))
    }

    /// The pid file and log of the share's change watcher (see `notify`).
    pub fn notify_pid_path(&self, key: &str) -> PathBuf {
        self.state_dir.join(format!("{key}.notify.pid"))
    }

    /// The pids of the commands a watcher waits for (see `Notifier::ensure`).
    pub fn notify_wanted_path(&self, key: &str) -> PathBuf {
        self.state_dir.join(format!("{key}.notify.wanted"))
    }

    pub fn notify_log_path(&self, key: &str) -> PathBuf {
        self.state_dir.join(format!("{key}.notify.log"))
    }

    pub fn lock_path(&self) -> PathBuf {
        self.state_dir.join("shares.lock")
    }

    pub fn exists(&self, key: &str) -> bool {
        valid_key(key) && self.env_path(key).is_file()
    }

    pub fn load(&self, key: &str) -> Option<Share> {
        if !valid_key(key) {
            return None;
        }
        fs::read_to_string(self.env_path(key))
            .ok()
            .map(|t| Share::from_env(&t))
    }

    pub fn save(&self, key: &str, share: &Share) -> Result<()> {
        let path = self.env_path(key);
        let tmp = self.shares_dir.join(format!(".{key}.env.tmp"));
        fs::write(&tmp, share.to_env())
            .and_then(|_| fs::rename(&tmp, &path))
            .context(format!("cannot write {}", path.display()))
    }

    /// Forget a share: its state, log and exports file, and its watcher's.
    pub fn forget(&self, key: &str) {
        for p in [
            self.env_path(key),
            self.log_path(key),
            self.exports_path(key),
            self.notify_pid_path(key),
            self.notify_wanted_path(key),
            self.notify_log_path(key),
        ] {
            let _ = fs::remove_file(p);
        }
    }

    /// All share keys, sorted (as a shell glob would list them).
    pub fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = fs::read_dir(&self.shares_dir)
            .map(|d| {
                d.flatten()
                    .filter_map(|e| {
                        e.file_name()
                            .to_str()?
                            .strip_suffix(".env")
                            .map(String::from)
                    })
                    .filter(|k| valid_key(k))
                    .collect()
            })
            .unwrap_or_default();
        keys.sort();
        keys
    }

    pub fn used_ports(&self) -> Vec<u16> {
        self.keys()
            .iter()
            .filter_map(|k| self.load(k)?.port)
            .collect()
    }
}

/// Parse `NAME=value` lines with shell quoting (as produced by bash's
/// `printf %q` or by `sh_quote`).
pub fn parse_assignments(src: &str) -> Vec<(String, String)> {
    let c: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        if c[i].is_whitespace() || c[i] == ';' {
            i += 1;
            continue;
        }
        let start = i;
        while i < c.len() && (c[i].is_ascii_alphanumeric() || c[i] == '_') {
            i += 1;
        }
        if i == start || c.get(i) != Some(&'=') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
            continue;
        }
        let name: String = c[start..i].iter().collect();
        let (value, next) = parse_word(&c, i + 1);
        out.push((name, value));
        i = next;
    }
    out
}

fn push_char(v: &mut Vec<u8>, ch: char) {
    let mut buf = [0; 4];
    v.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
}

fn parse_word(c: &[char], mut i: usize) -> (String, usize) {
    let mut v: Vec<u8> = Vec::new();
    while i < c.len() {
        match c[i] {
            ch if ch.is_whitespace() || ch == ';' => break,
            '\\' => {
                if let Some(&n) = c.get(i + 1) {
                    if n != '\n' {
                        push_char(&mut v, n);
                    }
                }
                i += 2;
            }
            '\'' => {
                i += 1;
                while i < c.len() && c[i] != '\'' {
                    push_char(&mut v, c[i]);
                    i += 1;
                }
                i += 1;
            }
            '$' if c.get(i + 1) == Some(&'\'') => i = parse_ansi_c(c, i + 2, &mut v),
            '"' => {
                i += 1;
                while i < c.len() && c[i] != '"' {
                    match (c[i], c.get(i + 1)) {
                        ('\\', Some(&n @ ('\\' | '"' | '$' | '`'))) => {
                            push_char(&mut v, n);
                            i += 2;
                        }
                        ('\\', Some('\n')) => i += 2,
                        (ch, _) => {
                            push_char(&mut v, ch);
                            i += 1;
                        }
                    }
                }
                i += 1;
            }
            ch => {
                push_char(&mut v, ch);
                i += 1;
            }
        }
    }
    (String::from_utf8_lossy(&v).into_owned(), i)
}

/// The body of a bash `$'...'` string starting at `i`; returns the index after
/// the closing quote.
fn parse_ansi_c(c: &[char], mut i: usize, v: &mut Vec<u8>) -> usize {
    let digits = |i: usize, max: usize, radix: u32| -> (u32, usize) {
        let mut n = 0;
        let mut len = 0;
        while len < max {
            match c.get(i + len).and_then(|d| d.to_digit(radix)) {
                Some(d) => {
                    n = n * radix + d;
                    len += 1;
                }
                None => break,
            }
        }
        (n, len)
    };
    while i < c.len() && c[i] != '\'' {
        if c[i] != '\\' || i + 1 >= c.len() {
            push_char(v, c[i]);
            i += 1;
            continue;
        }
        let e = c[i + 1];
        i += 2;
        let simple = match e {
            'a' => Some(0x07),
            'b' => Some(0x08),
            'e' | 'E' => Some(0x1b),
            'f' => Some(0x0c),
            'n' => Some(b'\n'),
            'r' => Some(b'\r'),
            't' => Some(b'\t'),
            'v' => Some(0x0b),
            '\\' | '\'' | '"' | '?' => Some(e as u8),
            _ => None,
        };
        if let Some(b) = simple {
            v.push(b);
        } else if e.is_digit(8) {
            let (n, len) = digits(i - 1, 3, 8);
            v.push(n as u8);
            i += len - 1;
        } else if e == 'x' {
            let (n, len) = digits(i, 2, 16);
            if len == 0 {
                v.extend_from_slice(b"\\x");
            } else {
                v.push(n as u8);
            }
            i += len;
        } else {
            v.push(b'\\');
            push_char(v, e);
        }
    }
    i + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const TRICKY: &[&str] = &[
        "",
        "/home/me/proj",
        "/home/me/my dir",
        "it's",
        "/a\nb",
        "tab\there",
        "/x/$HOME/`id`/\"q\"",
        "back\\slash",
        "ünïcode",
    ];

    fn bash_available() -> bool {
        Command::new("bash")
            .arg("-c")
            .arg("true")
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn parses_printf_q() {
        let text = "DIR=/home/me/my\\ dir\nVOLUME=''\nPORT=12049\nPID=3581\nRO=ro\nSERVED=1\n";
        let s = Share::from_env(text);
        assert_eq!(s.dir, "/home/me/my dir");
        assert_eq!(s.volume, "");
        assert_eq!(
            (s.port, s.pid, s.ro, s.served),
            (Some(12049), Some(3581), true, true)
        );
        assert_eq!(
            parse_assignments("A=$'/a\\nb\\'c\\101\\x41'")[0].1,
            "/a\nb'cAA"
        );
        assert_eq!(parse_assignments("A=it\\'s B=\"x\\\"y\"")[1].1, "x\"y");
    }

    #[test]
    fn round_trips() {
        for &dir in TRICKY {
            let s = Share {
                dir: dir.into(),
                volume: "wslcr_x".into(),
                port: Some(1),
                pid: None,
                ro: false,
                served: true,
                drive: true,
            };
            assert_eq!(Share::from_env(&s.to_env()), s, "{dir:?}");
        }
    }

    /// State written by the bash implementation reads back the same, and bash
    /// can source what we write.
    #[test]
    fn compatible_with_bash() {
        if !bash_available() {
            return;
        }
        for &dir in TRICKY {
            let out = Command::new("bash")
                .args(["-c", "printf 'DIR=%q\\n' \"$1\"", "_", dir])
                .output()
                .unwrap();
            assert_eq!(
                Share::from_env(&String::from_utf8(out.stdout).unwrap()).dir,
                dir
            );

            let s = Share {
                dir: dir.into(),
                ..Default::default()
            };
            let out = Command::new("bash")
                .args(["-c", "eval \"$1\"; printf %s \"$DIR\"", "_", &s.to_env()])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), dir);
        }
    }
}
