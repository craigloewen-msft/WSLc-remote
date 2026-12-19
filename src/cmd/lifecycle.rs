//! `wslc start` / `restart` / `exec`: bring back the NFS shares a container
//! uses, then hand the command to the real wslc unchanged.
//!
//! A share lives in two places that don't go away together: its unfsd in this
//! distro, and the NFS mount on its volume's backing store in the runtime VM.
//!
//! - `wsl --shutdown` stops this distro, and the servers with it, but not the
//!   runtime VM. Its containers keep running on mounts whose server is gone,
//!   and anything that touches them waits (the mounts are `hard`).
//! - A runtime VM restart (a reboot, `wslc system session terminate`) drops
//!   the mounts. A container started then sees its volume's empty directory,
//!   and what it writes stays in the VM instead of reaching your files.
//!
//! So before `start` and `restart`, each share the container uses is served
//! again, on its recorded port when that is free (a mount still using the port
//! then reconnects by itself, and whatever waited on it carries on), and
//! mounted again where the runtime VM lost the mount (see `Shares::restore`).
//! `exec` runs in a container that already has its mounts, so it only brings
//! back the servers that are gone, without asking the runtime VM anything
//! (see `Shares::revive_servers`); its `-e NAME` and `--env-file` then get
//! their docker meaning, as for `run` (see `compat`).

use std::ffi::OsString;

use crate::args::Translate;
use crate::compat;
use crate::config::Config;
use crate::nfs::volume_mount;
use crate::share::Shares;
use crate::ui::Result;
use crate::wslc::Wslc;
use crate::{bail, warn};

/// Options of `wslc restart` that take a value (`wslc restart --help`;
/// `start` has none). If wslc adds one and it isn't listed here, its value is
/// taken for a container name: that name is looked up, not found and
/// skipped, so the command still runs as given.
const RESTART_WITH_VALUE: &[&str] = &["-s", "--signal", "-t", "--timeout"];

/// Options of `wslc exec` that take a value (`wslc exec --help`); the others
/// (`-d -i -t`) are switches and can be combined, as in `-itu root`.
const EXEC_LONG_WITH_VALUE: &[&str] = &["env", "env-file", "user", "workdir"];
const EXEC_SHORT_WITH_VALUE: &str = "euw";

/// `wslc [container] start|restart|exec ARGS`: bring back the shares of the
/// containers named, then exec the real wslc with ARGS as given. `verb` is
/// the wslc command, e.g. `["start"]` or `["container", "exec"]`.
pub fn main(cfg: &Config, wslc: &Wslc, verb: &[&str], args: &[OsString]) -> Result<i32> {
    // Not UTF-8 (in exec's command, say): nothing to look at; pass it on.
    let utf8: Option<Vec<String>> = args.iter().map(|a| a.to_str().map(String::from)).collect();
    if let Some(utf8) = utf8 {
        let shares = Shares::new(cfg, wslc);
        match verb.last() {
            Some(&"exec") => {
                if exec_container(&utf8).is_some() {
                    shares.revive_servers();
                }
                // -e NAME and --env-file get their docker meaning, as for run.
                let mut wslenv = Vec::new();
                let new = exec_args(&utf8, &mut compat::translator(&mut wslenv))?;
                if new != utf8 || !wslenv.is_empty() {
                    return Err(wslc.exec_env(
                        verb.iter().map(|v| v.to_string()).chain(new),
                        compat::wslenv_for(&wslenv).as_deref(),
                    ));
                }
            }
            Some(&"restart") => {
                prepare_start(&shares, true, &container_ids(RESTART_WITH_VALUE, &utf8))?
            }
            _ => prepare_start(&shares, false, &container_ids(&[], &utf8))?,
        }
    }
    Err(wslc.exec(verb.iter().map(OsString::from).chain(args.iter().cloned())))
}

/// Before `start`/`restart` of the containers `ids`: bring back the shares
/// they use (see `Shares::restore`).
fn prepare_start(shares: &Shares, restart: bool, ids: &[String]) -> Result<()> {
    // No share is mounted on a volume: nothing to bring back, so the runtime
    // VM isn't asked anything.
    let any = shares
        .store
        .keys()
        .iter()
        .any(|k| shares.store.load(k).is_some_and(|s| !s.volume.is_empty()));
    if ids.is_empty() || !any {
        return Ok(());
    }

    let seen = inspect(shares.wslc, ids)?;
    let mut wanted: Vec<&str> = Vec::new();
    for c in &seen.containers {
        for v in &c.volumes {
            if shares.store.exists(v) {
                if !wanted.contains(&v.as_str()) {
                    wanted.push(v);
                }
            } else if v.starts_with("wslcr_") && seen.mount_port(v).is_none() {
                // Nothing here can bring this one back.
                bail!(
                    "container '{}' uses volume '{v}', a wslc-remote share with no record in {}, so it would run on an empty directory instead of your files. Recreate it, or start it with wslc.exe to use that directory anyway",
                    c.name,
                    shares.store.shares_dir.display()
                );
            }
        }
    }
    if wanted.is_empty() {
        return Ok(());
    }

    let _lock = shares.lock()?;
    for vol in wanted {
        let before = seen.mount_port(vol);
        let Some((port, remounted)) = shares.restore(vol)? else {
            continue;
        };
        // A running container keeps the mount it started with until it
        // restarts (as `restart` does next): a new mount doesn't reach into it.
        if restart || !remounted {
            continue;
        }
        let why = match before {
            None => "it was started without it (by its restart policy, say), so it sees an empty directory and its writes there stay in the runtime VM".to_string(),
            Some(old) if old != port => format!("it still uses port {old}, whose server is gone"),
            Some(_) => "its mount has a stale handle (the directory was removed and created again)".to_string(),
        };
        for c in &seen.containers {
            if c.running && c.volumes.iter().any(|v| v == vol) {
                warn!(
                    "container '{}' doesn't see share '{vol}': {why}. Restart it: wslc restart {}",
                    c.name, c.name
                );
            }
        }
    }
    Ok(())
}

/// The containers `start`/`restart` name: the arguments that are neither an
/// option nor an option's value.
fn container_ids(with_value: &[&str], args: &[String]) -> Vec<String> {
    let mut ids = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            ids.extend(it.cloned());
            break;
        }
        if a.starts_with('-') && a != "-" {
            if with_value.contains(&a.as_str()) {
                it.next();
            }
            continue;
        }
        ids.push(a.clone());
    }
    ids
}

/// The container `exec` runs in: the first argument that is neither an
/// option nor an option's value. What follows it is its command.
fn exec_container(args: &[String]) -> Option<&str> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            return it.next().map(String::as_str);
        }
        if let Some(long) = a.strip_prefix("--") {
            if EXEC_LONG_WITH_VALUE.contains(&long) {
                it.next();
            }
            continue;
        }
        if let Some(body) = a.strip_prefix('-').filter(|b| !b.is_empty()) {
            // Switches, then at most one option that takes a value, attached
            // (`-uroot`) or as the next argument (`-itu root`).
            if body.find(|c| EXEC_SHORT_WITH_VALUE.contains(c)) == Some(body.len() - 1) {
                it.next();
            }
            continue;
        }
        return Some(a);
    }
    None
}

/// `exec`'s arguments with the values of `-e`/`--env` and `--env-file`
/// handed to `translate`, as `run` does (see `compat`). The container and its
/// command are left alone.
fn exec_args(args: &[String], translate: &mut Translate) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(args.len());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" || !a.starts_with('-') || a == "-" {
            out.push(a.clone());
            out.extend(it.cloned());
            break;
        }
        if let Some(long) = a.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            if !EXEC_LONG_WITH_VALUE.contains(&name) {
                out.push(a.clone());
                continue;
            }
            let Some(value) = inline.map(String::from).or_else(|| it.next().cloned()) else {
                out.push(a.clone());
                continue;
            };
            let new = if matches!(name, "env" | "env-file") {
                translate(name, &value)?
            } else {
                Some(value.clone())
            };
            match (new, inline) {
                (None, _) => {}
                (Some(new), Some(_)) if new == value => out.push(a.clone()),
                (Some(new), Some(_)) => out.push(format!("--{name}={new}")),
                (Some(new), None) => out.extend([a.clone(), new]),
            }
            continue;
        }
        // Switches, then at most one option that takes a value.
        let body = &a[1..];
        let Some(at) = body.find(|c| EXEC_SHORT_WITH_VALUE.contains(c)) else {
            out.push(a.clone());
            continue;
        };
        let (opt, attached) = (&body[at..at + 1], &body[at + 1..]);
        let value = if attached.is_empty() {
            match it.next() {
                Some(v) => v.clone(),
                None => {
                    out.push(a.clone());
                    continue;
                }
            }
        } else {
            attached.strip_prefix('=').unwrap_or(attached).to_string()
        };
        let switches = (at > 0).then(|| format!("-{}", &body[..at]));
        let new = if opt == "e" {
            translate("env", &value)?
        } else {
            Some(value.clone())
        };
        match new {
            Some(new) if new == value => {
                out.push(a.clone());
                if attached.is_empty() {
                    out.push(value);
                }
            }
            // Passed split, as wslc 3.0 reads it too.
            Some(new) => {
                out.extend(switches);
                out.extend([format!("-{opt}"), new]);
            }
            None => out.extend(switches),
        }
    }
    Ok(out)
}

/// A container, as the runtime VM's docker sees it.
#[derive(Debug, PartialEq, Eq)]
struct Container {
    name: String,
    running: bool,
    volumes: Vec<String>,
}

/// What the runtime VM reported: the containers that exist, and the NFS
/// mounts on volume backing stores (volume, server port).
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    containers: Vec<Container>,
    mounts: Vec<(String, u16)>,
}

impl Seen {
    fn mount_port(&self, vol: &str) -> Option<u16> {
        self.mounts
            .iter()
            .find(|(v, _)| v == vol)
            .map(|&(_, port)| port)
    }
}

/// One runtime VM call for both: each container's state and volumes (on a
/// line of its own, marked `@d`, apart from anything docker says on stderr),
/// then the NFS mounts. The container names are arguments, never part of the
/// script.
const INSPECT: &str = r#"for c; do printf '@c %s\n' "$c"; docker inspect --type container --format '@d {{.State.Running}}{{range .Mounts}}{{if eq .Type "volume"}} {{.Name}}{{end}}{{end}}' "$c" 2>&1 || echo @err; done; echo @mounts; grep ' nfs ' /proc/mounts; true"#;

fn inspect(wslc: &Wslc, ids: &[String]) -> Result<Seen> {
    let args = ["sh", "-c", INSPECT, "sh"]
        .into_iter()
        .map(String::from)
        .chain(ids.iter().cloned());
    let Some(out) = wslc.session_output(args) else {
        bail!("cannot ask the runtime VM which NFS shares the container uses");
    };
    parse_inspect(&out)
}

/// Parse INSPECT's output. A container that doesn't exist is left out (the
/// real command reports it); any other failure is an error, since starting
/// the container without its shares would hide your files.
fn parse_inspect(out: &str) -> Result<Seen> {
    let mut containers = Vec::new();
    let mut mounts = Vec::new();
    let mut lines = out.lines().peekable();
    while let Some(line) = lines.next() {
        if line == "@mounts" {
            mounts.extend(
                lines
                    .by_ref()
                    .filter_map(volume_mount)
                    .map(|(v, p)| (v.to_string(), p)),
            );
            break;
        }
        let Some(name) = line.strip_prefix("@c ") else {
            continue;
        };
        let mut body = Vec::new();
        while let Some(l) = lines.next_if(|l| !l.starts_with("@c ") && *l != "@mounts") {
            body.push(l);
        }
        let data = body.iter().find_map(|l| l.strip_prefix("@d "));
        let Some(data) = data.filter(|_| body.last() != Some(&"@err")) else {
            let why = body
                .iter()
                .filter(|l| **l != "@err")
                .copied()
                .collect::<Vec<_>>()
                .join(" ");
            if why.contains("No such container") || why.contains("No such object") {
                continue;
            }
            bail!("cannot inspect container '{name}', so its NFS shares can't be checked: {why}");
        };
        let mut words = data.split_whitespace();
        containers.push(Container {
            name: name.to_string(),
            running: words.next() == Some("true"),
            volumes: words.map(String::from).collect(),
        });
    }
    Ok(Seen { containers, mounts })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn start_and_restart_ids() {
        let ids = |with_value: &[&str], a: &[&str]| container_ids(with_value, &strings(a));
        assert_eq!(ids(&[], &["-a", "-i", "web", "db"]), ["web", "db"]);
        assert_eq!(
            ids(
                RESTART_WITH_VALUE,
                &["-t", "5", "web", "--signal=KILL", "db"]
            ),
            ["web", "db"]
        );
        assert_eq!(
            ids(RESTART_WITH_VALUE, &["-s", "TERM", "--", "-odd-name"]),
            ["-odd-name"]
        );
        assert!(ids(&[], &["--help"]).is_empty());
    }

    #[test]
    fn exec_target() {
        let target = |a: &[&str]| exec_container(&strings(a)).map(String::from);
        for (args, want) in [
            (&["web", "sh"][..], Some("web")),
            (&["-it", "web", "-u", "x"], Some("web")),
            (&["-itu", "root", "web"], Some("web")),
            (&["-uroot", "-w", "/w", "web"], Some("web")),
            (
                &["--env", "A=1", "--env-file=f", "--user", "u", "web"],
                Some("web"),
            ),
            (&["-e", "A", "--", "web", "ls"], Some("web")),
            (&["-it"], None),
        ] {
            assert_eq!(target(args).as_deref(), want, "{args:?}");
        }
    }

    #[test]
    fn exec_translation() {
        let args = strings(&[
            "-e",
            "NAME",
            "-ite",
            "GONE",
            "-eKEEP=1",
            "--env=NAME",
            "--env-file",
            "e.env",
            "-u",
            "root",
            "web",
            "sh",
            "-e",
            "NAME",
        ]);
        let out = exec_args(&args, &mut |name, v| {
            Ok(match (name, v) {
                (_, "GONE") => None,
                (_, "NAME") => Some("NAME=v".to_string()),
                ("env-file", _) => Some(format!("W:\\{v}")),
                _ => Some(v.to_string()),
            })
        })
        .unwrap();
        assert_eq!(
            out,
            strings(&[
                "-e",
                "NAME=v",
                "-it",
                "-eKEEP=1",
                "--env=NAME=v",
                "--env-file",
                "W:\\e.env",
                "-u",
                "root",
                "web",
                "sh",
                "-e",
                "NAME",
            ])
        );
        // Nothing to translate: the arguments as given.
        let same = exec_args(&args, &mut |_, v| Ok(Some(v.to_string()))).unwrap();
        assert_eq!(same, args);
    }

    #[test]
    fn inspect_output() {
        // docker may say something on stderr before its output (a config
        // warning, here): only the @d line is data.
        let out = "@c web\nWARNING: Error loading config file: x\n@d true wslcr_aaaaaaaaaaaa named wslc-remote-wslg-x11\n@c gone\nError response from daemon: No such container: gone\n@err\n@c idle\n@d false\n@mounts\n:/p /var/lib/docker/volumes/wslcr_aaaaaaaaaaaa/_data nfs rw,vers=3,mountport=12049,addr=127.0.0.1,port=12049 0 0\n";
        let seen = parse_inspect(out).unwrap();
        assert_eq!(
            seen.containers,
            [
                Container {
                    name: "web".into(),
                    running: true,
                    volumes: strings(&["wslcr_aaaaaaaaaaaa", "named", "wslc-remote-wslg-x11"]),
                },
                Container {
                    name: "idle".into(),
                    running: false,
                    volumes: vec![],
                },
            ]
        );
        assert_eq!(seen.mount_port("wslcr_aaaaaaaaaaaa"), Some(12049));
        assert_eq!(seen.mount_port("named"), None);

        for bad in [
            "@c web\npermission denied\n@err\n@mounts\n",
            "@c web\nsomething unexpected\n@mounts\n",
        ] {
            let err = parse_inspect(bad).unwrap_err();
            assert!(
                err.0.contains("cannot inspect container 'web'"),
                "{}",
                err.0
            );
        }
    }
}
