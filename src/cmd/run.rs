//! `wslc run` / `wslc create`: NFS-ify host binds (and attach WSLg with
//! `--wslg` or WSLg socket binds), then exec the real wslc.

use crate::args;
use crate::config::Config;
use crate::paths::logical_abs;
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
    let plan = args::rewrite(argv, &mut |src, ro| {
        let Some(dir) = logical_abs(src).and_then(|p| p.into_os_string().into_string().ok()) else {
            warn!("bind source is not an existing directory, passing through: {src}");
            return Ok(None);
        };
        if lock.is_none() {
            lock = Some(shares.lock()?);
        }
        shares.share(&dir, ro).map(Some)
    })?;
    drop(lock);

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
    Err(wslc.exec(verb.iter().map(|v| v.to_string()).chain(out)))
}
