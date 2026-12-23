//! `wslc run` / `wslc create`: NFS-ify host binds (and attach WSLg with
//! `--wslg` or WSLg socket binds), give docker's meaning to the options
//! wslc.exe reads differently (see `compat`), then exec the real wslc.

use crate::args;
use crate::compat::{self, BindSource};
use crate::config::Config;
use crate::share::Shares;
use crate::sys::Lock;
use crate::ui::Result;
use crate::wslc::Wslc;
use crate::wslg::Wslg;
use crate::{bail, log, warn};

/// `verb` is the wslc command, e.g. `["run"]` or `["container", "create"]`.
pub fn main(cfg: &Config, wslc: &Wslc, verb: &[&str], argv: &[String]) -> Result<i32> {
    let sub = verb.join(" ");
    if argv.is_empty() {
        bail!("usage: wslc {sub} <wslc {sub} args...>");
    }
    let shares = Shares::new(cfg, wslc);
    shares.store.ensure()?;
    let mut lock: Option<Lock> = None;
    let mut shared = false;
    let mut wslenv = Vec::new();
    let plan = args::rewrite(
        argv,
        &mut |src, ro, create| {
            let Some(source) = compat::bind_source(src, create)? else {
                warn!("bind source is not a path wslc-remote can read, passing through: {src}");
                return Ok(None);
            };
            let dir = match source {
                BindSource::File(win) => return Ok(Some(win)),
                BindSource::Drive { win, .. } if !cfg.notify_windows => return Ok(Some(win)),
                BindSource::Drive { dir, win } => {
                    if lock.is_none() {
                        lock = Some(shares.lock()?);
                    }
                    return Ok(Some(match shares.share_drive(&dir, ro) {
                        Ok((vol, ..)) => {
                            shared = true;
                            vol
                        }
                        Err(e) => {
                            warn!("{e}; binding {win} directly, so file watchers won't hear of changes made to it from outside the container");
                            win
                        }
                    }));
                }
                BindSource::Dir(dir) => dir,
            };
            if lock.is_none() {
                lock = Some(shares.lock()?);
            }
            let vol = shares.share(&dir, ro)?;
            shared = true;
            Ok(Some(vol))
        },
        &mut compat::translator(&mut wslenv),
    )?;
    drop(lock);

    // wslc 3.1+ restarts such a container by itself when its session starts
    // again, which doesn't go through wslc-remote (see `cmd::lifecycle`).
    if let Some(policy) = plan.restart.as_deref().filter(|p| shared && *p != "no") {
        warn!(
            "--restart {policy}: when its wslc session starts again (after a reboot, or 'wslc system session terminate'), wslc restarts this container by itself, without wslc-remote, so its shares aren't brought back first: it then runs on empty directories instead of your files. 'wslc restart' it to bring them back."
        );
    }

    let mut shown = plan.for_log();
    let mut out = plan.args;
    if plan.wslg {
        let wslg = Wslg::new(cfg, wslc, false)?;
        wslg.up()?;
        // First, so the caller's own -e DISPLAY=... etc. still win.
        let flags = wslg.flags(&plan.wslg_binds);
        shown.splice(0..0, flags.iter().cloned());
        out.splice(0..0, flags);
    }
    log!("wslc {sub} {}", shown.join(" "));
    Err(wslc.exec_env(
        verb.iter().map(|v| v.to_string()).chain(out),
        compat::wslenv_for(&wslenv).as_deref(),
    ))
}
