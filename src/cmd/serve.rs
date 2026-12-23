//! Machine-facing verbs: serve a directory without mounting it, for tools that
//! mount the NFS export themselves (e.g. a container engine driving its own
//! wslc session). Exports are only reachable on LOOPBACK.

use crate::config::{Config, LOOPBACK};
use crate::nfs::{mount_opts, vol_name_for};
use crate::paths::logical_abs;
use crate::share::Shares;
use crate::state::Share;
use crate::ui::Result;
use crate::wslc::Wslc;
use crate::{bail, log};

pub fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn share_json(dir: &str, port: u16, pid: i32, ro: bool, running: Option<bool>) -> String {
    let mut s = format!(
        "{{\"dir\":{d},\"address\":\"{LOOPBACK}\",\"port\":{port},\"export\":{d},\"readOnly\":{ro},\"pid\":{pid}",
        d = json_str(dir)
    );
    if let Some(r) = running {
        s.push_str(&format!(",\"running\":{r}"));
    }
    s.push('}');
    s
}

struct ServeArgs {
    dir: String,
    ro: bool,
    json: bool,
}

/// `DIR [--ro] [--json]` in any order.
fn parse(verb: &str, args: &[String]) -> Result<ServeArgs> {
    let (mut dir, mut ro, mut json) = (None, false, false);
    for a in args {
        match a.as_str() {
            "--ro" => ro = true,
            "--json" => json = true,
            s if s.starts_with('-') => bail!("unknown option '{s}' (see: wslc _help)"),
            s => {
                if dir.is_some() {
                    bail!("only one directory may be given");
                }
                dir = Some(s.to_string());
            }
        }
    }
    let Some(dir) = dir else {
        bail!("usage: wslc {verb} DIR [--ro] [--json]")
    };
    Ok(ServeArgs { dir, ro, json })
}

/// `_serve DIR [--ro] [--json]`: serve DIR and print where.
pub fn serve(cfg: &Config, wslc: &Wslc, args: &[String]) -> Result<i32> {
    let a = parse("_serve", args)?;
    let shares = Shares::new(cfg, wslc);
    let _lock = shares.lock()?;
    let s = shares.serve(&a.dir, a.ro)?;
    let prev = shares.store.load(&s.key).unwrap_or_default();
    let share = Share {
        dir: s.dir.clone(),
        port: Some(s.port),
        pid: Some(s.pid),
        ro: s.ro,
        served: true,
        ..prev
    };
    shares.store.save(&s.key, &share)?;
    if a.json {
        println!("{}", share_json(&s.dir, s.port, s.pid, s.ro, None));
    } else {
        println!(
            "{d} is served{ro} at {LOOPBACK}:{p} (export {d}, NFSv3, pid {pid})",
            d = s.dir,
            ro = if s.ro { " read-only" } else { "" },
            p = s.port,
            pid = s.pid
        );
        println!("mount options: {}", mount_opts(LOOPBACK, s.port));
    }
    Ok(0)
}

/// `_unserve DIR [--ro]`: stop serving DIR, unless a wslc volume still uses it.
pub fn unserve(cfg: &Config, wslc: &Wslc, args: &[String]) -> Result<i32> {
    let a = parse("_unserve", args)?;
    let shares = Shares::new(cfg, wslc);
    let _lock = shares.lock()?;
    let dir = logical_abs(&a.dir)
        .and_then(|p| p.into_os_string().into_string().ok())
        .unwrap_or(a.dir);
    let key = vol_name_for(&dir, a.ro);
    let Some(s) = shares.store.load(&key) else {
        log!(
            "{dir} is not served{}",
            if a.ro { " read-only" } else { "" }
        );
        return Ok(0);
    };
    if !s.volume.is_empty() {
        let volume = s.volume.clone();
        shares.store.save(&key, &Share { served: false, ..s })?;
        log!("{dir} is still used by wslc volume '{volume}'; its server stays up until 'wslc volume remove {volume}'");
    } else {
        shares.stop_server(&key);
        log!("stopped serving {dir}");
    }
    Ok(0)
}

/// `_served [--json]`: list the directories wslc-remote serves.
pub fn served(cfg: &Config, wslc: &Wslc, args: &[String]) -> Result<i32> {
    let mut json = false;
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            _ => bail!("unknown argument '{a}' (see: wslc _help)"),
        }
    }
    let shares = Shares::new(cfg, wslc);
    shares.store.ensure()?;
    let mut items = Vec::new();
    for key in shares.store.keys() {
        let Some(s) = shares.store.load(&key) else {
            continue;
        };
        if s.drive {
            continue; // Not served here.
        }
        let running = shares.healthy(&key, &s).is_some();
        let port = s.port.unwrap_or(0);
        if json {
            items.push(share_json(
                &s.dir,
                port,
                s.pid.unwrap_or(0),
                s.ro,
                Some(running),
            ));
        } else {
            let owner = if !s.volume.is_empty() {
                s.volume.as_str()
            } else if s.served {
                "_serve"
            } else {
                ""
            };
            println!(
                "{}\t{LOOPBACK}:{port}\t{}\t{}\t{owner}",
                s.dir,
                if s.ro { "ro" } else { "rw" },
                if running { "running" } else { "stopped" }
            );
        }
    }
    if json {
        println!("[{}]", items.join(","));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json() {
        assert_eq!(json_str("a\"b\\c\nd\u{1}"), r#""a\"b\\c\nd\u0001""#);
        assert_eq!(
            share_json("/p", 12049, 7, true, Some(false)),
            r#"{"dir":"/p","address":"127.0.0.1","port":12049,"export":"/p","readOnly":true,"pid":7,"running":false}"#
        );
    }
}
