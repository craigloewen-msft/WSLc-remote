//! `wslc volume`: removing a share's volume tears the whole share down, and
//! `prune` makes sure it can't delete host files through a share's NFS mount.
//! All else passes through.

use std::ffi::OsString;

use crate::config::Config;
use crate::share::Shares;
use crate::ui::Result;
use crate::wslc::Wslc;
use crate::{log, warn};

pub fn main(cfg: &Config, wslc: &Wslc, args: &[OsString]) -> Result<i32> {
    let shares = Shares::new(cfg, wslc);
    match args.first().and_then(|a| a.to_str()) {
        Some("rm" | "remove" | "delete") => remove(&shares, wslc, &args[1..]),
        Some("prune") => {
            let all = prunes_named(&args[1..]);
            let _lock = shares.lock()?;
            if all {
                shares.unmount_unused()?;
            }
            let ok =
                wslc.status(std::iter::once(OsString::from("volume")).chain(args.iter().cloned()));
            shares.reconcile()?;
            Ok(if ok { 0 } else { 1 })
        }
        _ => Err(wslc.exec(std::iter::once(OsString::from("volume")).chain(args.iter().cloned()))),
    }
}

fn remove(shares: &Shares, wslc: &Wslc, args: &[OsString]) -> Result<i32> {
    let _lock = shares.lock()?;
    let mut rc = 0;
    let mut passthrough: Vec<OsString> = vec!["volume".into(), "remove".into()];
    let mut names = 0;
    for v in args {
        let name = v.to_string_lossy();
        if name.starts_with('-') {
            passthrough.push(v.clone());
        } else if shares.store.exists(&name) {
            log!("'{name}' is a wslc-remote share; tearing it down");
            if !shares.stop_share(&name)? {
                rc = 1;
            }
        } else if name.starts_with("wslcr_") && !shares.unmount_volume(&name) {
            // A share volume whose state is gone may still be mounted.
            warn!("not removing '{name}'");
            rc = 1;
        } else {
            passthrough.push(v.clone());
            names += 1;
        }
    }
    if names > 0 && !wslc.status(&passthrough) {
        rc = 1;
    }
    Ok(rc)
}

/// Whether `volume prune ARGS` removes named volumes too (`-a`/`--all`), not
/// just anonymous ones.
fn prunes_named(args: &[OsString]) -> bool {
    let mut it = args.iter().map(|a| a.to_string_lossy());
    while let Some(a) = it.next() {
        match a.as_ref() {
            "--filter" => {
                it.next();
            }
            "--all" | "--all=true" | "--all=1" => return true,
            s if s.starts_with('-') && !s.starts_with("--") && s[1..].contains('a') => return true,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_all_detection() {
        let yes = |a: &[&str]| prunes_named(&a.iter().map(OsString::from).collect::<Vec<_>>());
        assert!(yes(&["-a"]) && yes(&["-fa"]) && yes(&["--all"]) && yes(&["-f", "--all=true"]));
        assert!(!yes(&[]) && !yes(&["-f"]) && !yes(&["--all=false"]));
        assert!(!yes(&["--filter", "-a"]) && !yes(&["--filter=label=a"]));
    }
}
