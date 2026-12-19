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
                BindSource::Dir(dir) => dir,
            };
            if lock.is_none() {
                lock = Some(shares.lock()?);
            }
            shares.share(&dir, ro).map(Some)
        },
        &mut compat::translator(&mut wslenv),
    )?;
    drop(lock);

    let mut shown = plan.for_log();
    let mut out = plan.args;
    let mut front = Vec::new();
    match plan.init {
        Some(on) if wslc.run_accepts("--init") => {
            front.push(if on { "--init" } else { "--init=false" }.to_string());
        }
        Some(true) => warn!(
            "this wslc has no --init yet (a later WSL release adds it), so the container runs without one: its command is PID 1, which reaps no zombies and gets signals only if it handles them"
        ),
        _ => {}
    }
    if plan.wslg {
        let wslg = Wslg::new(cfg, wslc, false)?;
        wslg.up()?;
        // First, so the caller's own -e DISPLAY=... etc. still win.
        front.extend(wslg.flags(&plan.wslg_binds));
    }
    shown.splice(0..0, front.iter().cloned());
    out.splice(0..0, front);
    log!("wslc {sub} {}", shown.join(" "));
    Err(wslc.exec_env(
        verb.iter().map(|v| v.to_string()).chain(out),
        compat::wslenv_for(&wslenv).as_deref(),
    ))
}
