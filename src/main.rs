//! wslc-remote: VS Code Remote-WSL-style fast file sharing for `wslc`
//! containers, as a transparent drop-in for `wslc` (installed as `wslc` and
//! `container`).
//!
//! wslc runs containers in a separate VM, so a `-v` host bind crosses that
//! boundary over virtiofs, which is slow for trees with many small files.
//! wslc-remote serves each host bind over NFS on 127.0.0.1 instead (see
//! `share`), and can bridge WSLg into containers (see `wslg`).
//!
//! Dispatch:
//!   run, create    host binds are NFS-ified, `--wslg` is applied, then the
//!   (also under    real `wslc` is exec'd
//!   `container`)
//!   start, restart the shares the container uses are brought back (e.g.
//!   exec (also     after `wsl --shutdown`), then the real `wslc` is exec'd
//!   under `container`)
//!   volume         `remove` tears down shares; `prune` unmounts them first
//!   _notify        a share's change watcher (see `notify`), started by the
//!                  commands above
//!   _verbs         wslc-remote's own commands (`_check`, `_serve`, ...)
//!   anything else  forwarded unchanged to wslc.exe

mod args;
mod cmd;
mod compat;
mod config;
mod drive;
mod nfs;
mod notify;
mod paths;
mod share;
mod state;
mod sys;
mod ui;
mod usage;
mod wslc;
mod wslg;

use std::ffi::OsString;
use std::process::ExitCode;

use config::Config;
use ui::{Error, Result};
use wslc::Wslc;

fn strings(args: &[OsString]) -> Result<Vec<String>> {
    args.iter()
        .map(|a| {
            a.to_str()
                .map(String::from)
                .ok_or_else(|| Error(format!("argument is not valid UTF-8: {a:?}")))
        })
        .collect()
}

fn run(args: Vec<OsString>) -> Result<i32> {
    let Some(first) = args.first() else {
        let cfg = Config::from_env()?;
        eprint!("{}", usage::text(&cfg));
        return Ok(0);
    };
    let Some(verb) = first.to_str() else {
        // Not UTF-8, so no verb of ours: pass it on.
        return Err(Wslc::new(&Config::from_env()?.wslc).exec(&args));
    };
    let rest = &args[1..];

    // Internal modes of the WSLg bridges and relay (the relay runs inside a
    // container, without a wslc.exe or a config).
    match verb {
        wslg::BRIDGE_MODE => return wslg::bridge_main(&strings(rest)?),
        wslg::RELAY_MODE => return wslg::relay_main(&strings(rest)?),
        wslg::PROBE_MODE => return wslg::probe_main(),
        drive::HOLD_MODE => return drive::hold_main(),
        _ => {}
    }

    let cfg = Config::from_env()?;
    let wslc = Wslc::new(&cfg.wslc);
    match verb {
        "run" | "create" => cmd::run::main(&cfg, &wslc, &[verb], &strings(rest)?),
        "start" | "restart" | "exec" => cmd::lifecycle::main(&cfg, &wslc, &[verb], rest),
        "container" => match rest.first().and_then(|a| a.to_str()) {
            Some(sub @ ("run" | "create")) => {
                cmd::run::main(&cfg, &wslc, &[verb, sub], &strings(&rest[1..])?)
            }
            Some(sub @ ("start" | "restart" | "exec")) => {
                cmd::lifecycle::main(&cfg, &wslc, &[verb, sub], &rest[1..])
            }
            _ => Err(wslc.exec(&args)),
        },
        "volume" => cmd::volume::main(&cfg, &wslc, rest),
        "_check" => cmd::check::main(&cfg, &wslc),
        "_serve" => cmd::serve::serve(&cfg, &wslc, &strings(rest)?),
        "_unserve" => cmd::serve::unserve(&cfg, &wslc, &strings(rest)?),
        "_served" => cmd::serve::served(&cfg, &wslc, &strings(rest)?),
        "_wslg" => wslg::command(&cfg, &wslc, &strings(rest)?),
        notify::NOTIFY_MODE => notify::main(&cfg, &wslc, &strings(rest)?),
        "_version" => {
            println!("wslc-remote {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        "_help" | "" => {
            eprint!("{}", usage::text(&cfg));
            Ok(0)
        }
        v if v.starts_with('_') => bail!("unknown wslc-remote command '{v}' (see: wslc _help)"),
        _ => Err(wslc.exec(&args)),
    }
}

fn main() -> ExitCode {
    match run(std::env::args_os().skip(1).collect()) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            ui::error(&e.0);
            ExitCode::FAILURE
        }
    }
}
