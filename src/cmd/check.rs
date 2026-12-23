//! `wslc _check`: the patched unfsd, the wslc pieces wslc-remote relies on,
//! and a real loopback probe between the runtime VM and this distro (reach a
//! server, then mount it and append to a file). No installs, and no
//! assumptions about the networking mode.

use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::config::{Config, LOOPBACK};
use crate::nfs::{alloc_port, mount_opts, reach_snippet, start_unfsd};
use crate::notify::NOTIFY_GROUP;
use crate::paths::{make_temp_dir, sh_quote};
use crate::state::Store;
use crate::sys;
use crate::ui::{Checklist, Result};
use crate::wslc::Wslc;

pub fn main(cfg: &Config, wslc: &Wslc) -> Result<i32> {
    let mut c = Checklist::new("wslc-remote — dependency check");

    let unfsd = cfg.unfsd_path();
    match &unfsd {
        Some(p) => c.pass(&format!("userspace NFS server: {}", p.display())),
        None => c.fail(&cfg.unfsd_missing()),
    }

    if wslc.quiet(["version"]) {
        c.pass(&format!("wslc CLI: {}", wslc.exe().display()));
    } else {
        c.fail("wslc CLI not found (set $WSLC or install WSL container support)");
    }

    let session = wslc.session_quiet(["true"]);
    if session {
        c.pass("wslc runtime session works");
    } else {
        c.fail("cannot run in the wslc runtime session");
    }

    if wslc.sh_quiet("modprobe nfs 2>/dev/null; grep -qw nfs /proc/filesystems") {
        c.pass("runtime VM has an NFS client");
    } else {
        c.fail("runtime VM has no nfs client");
    }

    if let (Some(unfsd), true) = (unfsd, session) {
        probe(cfg, wslc, &unfsd, &mut c)?;
    }

    println!();
    if c.ok() {
        println!("all dependencies present");
        Ok(0)
    } else {
        println!("missing dependencies (see above)");
        Ok(1)
    }
}

/// Serve a scratch directory and use it from the runtime VM. The whole data
/// path depends on the VM reaching this distro over 127.0.0.1. The server log
/// is kept if the probe fails, for the messages that point to it.
fn probe(cfg: &Config, wslc: &Wslc, unfsd: &Path, c: &mut Checklist) -> Result<()> {
    let store = Store::new(cfg.state_dir.clone());
    store.ensure()?;
    let dir = make_temp_dir("wslc-remote-check")?;
    let exports = cfg.state_dir.join("_check.exports");
    let log = cfg.state_dir.join("_check.log");
    let passed = probe_in(cfg, wslc, unfsd, c, &store, &dir, &exports, &log);
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_file(&exports);
    if let Ok(true) = passed {
        let _ = fs::remove_file(&log);
    }
    passed.map(|_| ())
}

#[allow(clippy::too_many_arguments)]
fn probe_in(
    cfg: &Config,
    wslc: &Wslc,
    unfsd: &Path,
    c: &mut Checklist,
    store: &Store,
    dir: &Path,
    exports: &Path,
    log: &Path,
) -> Result<bool> {
    let dir_s = dir.to_string_lossy().into_owned();
    fs::write(dir.join("probe"), "one\n")?;
    let port = alloc_port(cfg, store)?;
    let mut server = start_unfsd(unfsd, exports, log, &dir_s, port, false)?;

    let mut passed = false;
    if !sys::wait_until(Duration::from_secs(3), || sys::port_is_up(port)) {
        c.fail(&format!(
            "could not start a local NFS server on {LOOPBACK}:{port} (see {})",
            log.display()
        ));
    } else if !wslc.sh_quiet(&reach_snippet(port)) {
        c.fail(&format!(
            "runtime VM cannot reach this distro on {LOOPBACK} — check WSL localhost forwarding, then run 'wsl --shutdown'"
        ));
    } else {
        c.pass(&format!("runtime VM can reach this distro on {LOOPBACK}"));
        // On a fresh mount the client hasn't looked `probe` up, so Linux 6.12+
        // turns `>>` into an UNCHECKED CREATE, which a stock unfsd answers by
        // truncating the file. And only an unfsd that knows change
        // notifications tells their sender that a missing name exists.
        let script = format!(
            "T=$(mktemp -d) || exit 1; mount -i -t nfs -o {opts} {src} \"$T\" || {{ rmdir \"$T\"; exit 1; }}; echo two >>\"$T/probe\"; rc=$?; setpriv --groups {NOTIFY_GROUP} test -e \"$T/.wslc-remote-notify\" && echo notify; umount -f \"$T\" 2>/dev/null || umount -l \"$T\"; rmdir \"$T\"; exit $rc",
            opts = mount_opts(LOOPBACK, port),
            src = sh_quote(&format!(":{dir_s}")),
        );
        let out = wslc.session_output(["sh", "-c", script.as_str()]);
        let reinstall = format!(
            "it lacks wslc-remote's patch; re-run install.sh{}",
            if cfg.unfsd_from_env {
                " (or unset WSLC_REMOTE_UNFSD)"
            } else {
                ""
            }
        );
        let Some(out) = out else {
            c.fail(&format!(
                "runtime VM could not mount and write a test share (see {})",
                log.display()
            ));
            let _ = server.kill();
            let _ = server.wait();
            return Ok(false);
        };
        if fs::read_to_string(dir.join("probe")).is_ok_and(|s| s == "one\ntwo\n") {
            c.pass("NFS server keeps existing files that are opened to append");
            passed = true;
        } else {
            c.fail(&format!(
                "NFS server '{}' emptied an existing file opened to append — {reinstall}",
                unfsd.display()
            ));
        }
        if out.contains("notify") {
            c.pass("NFS server passes changes on to containers' file watchers");
        } else {
            c.fail(&format!(
                "NFS server '{}' can't pass changes on to containers' file watchers — {reinstall}",
                unfsd.display()
            ));
        }
    }
    let _ = server.kill();
    let _ = server.wait();
    Ok(passed)
}
