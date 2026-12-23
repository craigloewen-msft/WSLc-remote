//! NFS shares: serving a host directory with unfsd, and mounting it on a wslc
//! guest volume's backing store in the runtime VM.
//!
//! Data path: container ── wslc guest volume ── NFS mount on the volume's
//! backing store (runtime VM, 127.0.0.1) ── WSL localhost forwarding ── unfsd
//! (this distro) ── ext4 files.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use crate::config::{Config, LOOPBACK};
use crate::nfs::{
    alloc_port, mount_opts, mount_test, reach_snippet, server_current, start_unfsd, vol_name_for,
};
use crate::notify::Notifier;
use crate::paths::{logical_abs, sh_quote};
use crate::state::{Share, Store};
use crate::sys::{self, Lock};
use crate::ui::{Context, Error, Result};
use crate::wslc::Wslc;
use crate::{bail, log, warn};

pub struct Shares<'a> {
    pub cfg: &'a Config,
    pub wslc: &'a Wslc,
    pub store: Store,
}

/// A running server for a directory.
pub struct Served {
    pub dir: String,
    pub key: String,
    pub port: u16,
    pub pid: i32,
    pub ro: bool,
}

/// A volume's backing store in the runtime VM.
pub fn volume_data(vol: &str) -> String {
    format!("/var/lib/docker/volumes/{vol}/_data")
}

impl<'a> Shares<'a> {
    pub fn new(cfg: &'a Config, wslc: &'a Wslc) -> Self {
        Shares {
            cfg,
            wslc,
            store: Store::new(cfg.state_dir.clone()),
        }
    }

    /// The shares' change watchers (see `notify`).
    pub fn notifier(&self) -> Notifier<'_> {
        Notifier {
            store: &self.store,
            enabled: self.cfg.notify,
        }
    }

    /// Serialize share changes between concurrent wslc-remote invocations.
    pub fn lock(&self) -> Result<Lock> {
        self.store.ensure()?;
        Lock::acquire(&self.store.lock_path())
    }

    /// The share's unfsd pid, if that process still runs and is the server for
    /// this share (and not an unrelated process that reused the pid).
    pub fn live_pid(&self, key: &str, share: &Share) -> Option<i32> {
        let pid = share.pid.filter(|&p| sys::pid_alive(p))?;
        let exports = self.store.exports_path(key);
        let args = sys::cmdline(pid)?;
        (args.last().map(String::as_str) == exports.to_str()).then_some(pid)
    }

    pub fn healthy(&self, key: &str, share: &Share) -> Option<(i32, u16)> {
        let pid = self.live_pid(key, share)?;
        let port = share.port.filter(|&p| sys::port_is_up(p))?;
        Some((pid, port))
    }

    /// Start (or reuse) the unfsd serving `dir_arg` on LOOPBACK, without
    /// mounting it anywhere. The share's state keeps its existing owners.
    pub fn serve(&self, dir_arg: &str, ro: bool) -> Result<Served> {
        self.store.ensure()?;
        let Some(unfsd) = self.cfg.unfsd_path() else {
            bail!("{}", self.cfg.unfsd_missing())
        };
        log!("NFS server: {}", unfsd.display());
        let dir = logical_abs(dir_arg)
            .and_then(|p| p.into_os_string().into_string().ok())
            .ok_or_else(|| Error(format!("no such directory: {dir_arg}")))?;
        let key = vol_name_for(&dir, ro);
        let prev = self.store.load(&key).unwrap_or_default();

        if let Some((pid, port)) = self.healthy(&key, &prev) {
            if server_current(self.cfg, pid) {
                return Ok(Served {
                    dir,
                    key,
                    port,
                    pid,
                    ro,
                });
            }
            log!("restarting the NFS server for {dir}: it runs an outdated unfsd");
        }
        if let Some(pid) = self.live_pid(&key, &prev) {
            sys::terminate(pid);
            if let Some(port) = prev.port {
                sys::wait_until(Duration::from_secs(2), || !sys::tcp_listening(port));
            }
        }

        // The recorded port first, while it is free (as alloc_port checks): an
        // NFS mount still using it (say, under a container that kept running
        // through `wsl --shutdown`) then reconnects to the new server by itself,
        // since NFSv3 is stateless and unfsd's file handles outlive the server.
        let mut started = None;
        if let Some(port) = prev
            .port
            .filter(|&p| !sys::tcp_listening(p) && !sys::port_is_up(p))
        {
            match self.start_server(&unfsd, &key, &dir, port, ro) {
                Ok(pid) => started = Some((port, pid)),
                Err(e) => warn!("{e}; serving {dir} on another port"),
            }
        }
        let (port, pid) = match started {
            Some(s) => s,
            None => {
                let port = alloc_port(self.cfg, &self.store)?;
                match self.start_server(&unfsd, &key, &dir, port, ro) {
                    Ok(pid) => (port, pid),
                    Err(e) => {
                        // A share with a wslc volume is kept as it is: its
                        // containers need it, and the next run or start tries
                        // again. Otherwise leave nothing behind.
                        if prev.volume.is_empty() {
                            let _ = std::fs::remove_file(self.store.env_path(&key));
                            let _ = std::fs::remove_file(self.store.exports_path(&key));
                        }
                        return Err(e);
                    }
                }
            }
        };

        let share = Share {
            dir: dir.clone(),
            port: Some(port),
            pid: Some(pid),
            ro,
            ..prev
        };
        self.store.save(&key, &share)?;
        Ok(Served {
            dir,
            key,
            port,
            pid,
            ro,
        })
    }

    /// Start unfsd serving `dir` on LOOPBACK:`port` and wait until it listens.
    fn start_server(&self, unfsd: &Path, key: &str, dir: &str, port: u16, ro: bool) -> Result<i32> {
        log!(
            "serving {dir} over NFS on {LOOPBACK}:{port}{}",
            if ro { " (read-only)" } else { "" }
        );
        let log = self.store.log_path(key);
        let mut child = start_unfsd(unfsd, &self.store.exports_path(key), &log, dir, port, ro)?;
        let pid = child.id() as i32;

        // Wait for OUR server. Stop the moment it exits (e.g. it couldn't bind
        // the port): otherwise another server already on `port` would pass the
        // check and we'd mount the wrong export.
        let mut exited = false;
        sys::wait_until(Duration::from_secs(5), || {
            exited = child.try_wait().ok().flatten().is_some();
            exited || sys::port_is_up(port)
        });
        if exited || !sys::port_is_up(port) {
            // Kill and reap through `child`: once reaped, its pid may be reused.
            let _ = child.kill();
            let _ = child.wait();
            if exited {
                bail!(
                    "NFS server (unfsd) exited at startup — port {port} may be held by a stale server. See {}",
                    log.display()
                );
            }
            bail!(
                "NFS server did not come up on {LOOPBACK}:{port} (see {})",
                log.display()
            );
        }
        Ok(pid)
    }

    /// Serve `dir` (reusing a running server, e.g. one started by `_serve`) and
    /// NFS-mount it on a wslc guest volume's backing store. Returns the volume.
    pub fn share(&self, dir: &str, ro: bool) -> Result<String> {
        self.share_served(dir, ro).map(|(s, _)| s.key)
    }

    /// `share`, returning the server, and whether the volume had to be
    /// NFS-mounted (again).
    fn share_served(&self, dir: &str, ro: bool) -> Result<(Served, bool)> {
        let s = self.serve(dir, ro)?;
        let vol = s.key.clone();
        let ino = std::fs::metadata(&s.dir)
            .context(format!("cannot read {}", s.dir))?
            .ino();
        // An existing share whose mount reaches `dir` through this server's
        // port (a server that kept running, or one started again on the port
        // the mount uses, which it reconnects to): keep it. Replacing it would
        // fail the I/O of any container still using it.
        let existing = self.store.load(&vol).is_some_and(|c| !c.volume.is_empty());
        if existing && self.mount_current(&vol, s.port, ino) {
            log!(
                "reusing share: {} -> volume '{vol}' (port {})",
                s.dir,
                s.port
            );
            self.notifier().ensure(&vol, &s.dir, true);
            return Ok((s, false));
        }

        // An existing share's mount is missing (the runtime VM restarted),
        // points at a server on another port, or holds a stale handle. The
        // script keeps a current mount too, in case the check above couldn't
        // ask the runtime VM, and unmounts before touching the mount point,
        // which a mount whose server is gone would hang.
        if existing {
            log!("NFS-mounting the backing store of volume '{vol}' again");
        } else {
            log!("creating wslc guest volume '{vol}' and NFS-mounting its backing store");
        }
        self.wslc.create_guest_volume(&vol);
        let script = format!(
            "T={data}; if {current}; then exit 0; fi; if grep -q \" $T nfs \" /proc/mounts; then umount -f \"$T\" 2>/dev/null || umount -l \"$T\"; fi; mkdir -p \"$T\"; {reach}; mount -i -t nfs -o {opts} {src} \"$T\"",
            data = volume_data(&vol),
            current = mount_test(s.port, ino),
            reach = reach_snippet(s.port),
            opts = mount_opts(LOOPBACK, s.port),
            src = sh_quote(&format!(":{}", s.dir)),
        );
        if !self.wslc.sh_visible(&script) {
            // An existing share is kept for its containers: the next run or
            // start tries again.
            if !existing {
                let cur = self.store.load(&vol).unwrap_or_default();
                // Leave a server that `_serve` still needs running; just undo the volume.
                if cur.served {
                    if self.unmount_volume(&vol) {
                        self.wslc.remove_volume(&vol);
                    }
                    self.store.save(
                        &vol,
                        &Share {
                            volume: String::new(),
                            ..cur
                        },
                    )?;
                } else {
                    self.abort_share(&vol, Some(s.pid));
                }
            }
            bail!(
                "failed to NFS-mount volume backing store (see {})",
                self.store.log_path(&vol).display()
            );
        }

        let cur = self.store.load(&vol).unwrap_or_default();
        let share = Share {
            dir: s.dir.clone(),
            volume: vol.clone(),
            port: Some(s.port),
            pid: Some(s.pid),
            ro,
            served: cur.served,
            drive: false,
        };
        self.store.save(&vol, &share)?;
        log!("share ready: {} -> volume '{vol}'", s.dir);
        self.notifier().ensure(&vol, &s.dir, true);
        Ok((s, true))
    }

    /// The NFS mount on a share volume's backing store is from the server on
    /// `port` and reaches the directory with inode `ino` (see `mount_test`).
    fn mount_current(&self, vol: &str, port: u16, ino: u64) -> bool {
        self.wslc.sh_quiet(&format!(
            "T={}; {}",
            volume_data(vol),
            mount_test(port, ino)
        ))
    }

    /// Bring a share back before a container that uses it starts: its server,
    /// on its recorded port when that is free, and the NFS mount on its
    /// volume's backing store. Returns the port it is served on and whether
    /// the mount had to be made again, or None if `vol` is no longer a share
    /// with a volume (a `volume remove` got the lock first, say). See
    /// `cmd::lifecycle`.
    pub fn restore(&self, vol: &str) -> Result<Option<(u16, bool)>> {
        let Some(s) = self.store.load(vol).filter(|s| !s.volume.is_empty()) else {
            return Ok(None);
        };
        require_dir(vol, &s.dir)?;
        if s.drive {
            let (_, port, remounted) = self.share_drive(&s.dir, s.ro)?;
            return Ok(Some((port, remounted)));
        }
        let (served, remounted) = self.share_served(&s.dir, s.ro)?;
        Ok(Some((served.port, remounted)))
    }

    /// Bring back the servers of the shares mounted on volumes whose server
    /// is gone (`wsl --shutdown` stops them), each on its recorded port, which
    /// the runtime VM's mounts still use and reconnect to. The mounts aren't
    /// touched, so the runtime VM isn't asked anything. Problems are warnings:
    /// the command that follows runs anyway. The shares' change watchers,
    /// which stop with this distro too, are started again as well.
    pub fn revive_servers(&self) {
        self.revive_watchers();
        let dead: Vec<(String, Share)> = self
            .store
            .keys()
            .into_iter()
            .filter_map(|k| Some((self.store.load(&k)?, k)))
            // (One served in the runtime VM didn't stop with this distro.)
            .filter(|(s, k)| !s.volume.is_empty() && !s.drive && self.healthy(k, s).is_none())
            .map(|(s, k)| (k, s))
            .collect();
        if dead.is_empty() {
            return;
        }
        let _lock = match self.lock() {
            Ok(l) => l,
            Err(e) => {
                warn!("cannot bring back the NFS servers: {e}");
                return;
            }
        };
        for (key, s) in dead {
            match require_dir(&key, &s.dir).and_then(|_| self.serve(&s.dir, s.ro)) {
                Ok(sv) if Some(sv.port) != s.port => warn!(
                    "share '{key}' is now served on port {}, as its port was taken: containers still using it must be restarted",
                    sv.port
                ),
                Ok(_) => {}
                Err(e) => warn!("{e}"),
            }
        }
    }

    /// Start the change watcher of each share mounted on a volume whose watcher
    /// isn't running; it ends at once if no running container uses the share.
    fn revive_watchers(&self) {
        let notifier = self.notifier();
        for key in self.store.keys() {
            if let Some(s) = self.store.load(&key) {
                if !s.volume.is_empty() && Path::new(&s.dir).is_dir() {
                    notifier.ensure(&key, &s.dir, false);
                }
            }
        }
    }

    /// Unmount the NFS mount on a share volume's backing store, if any. True
    /// only if it is verifiably gone.
    ///
    /// This must succeed before the volume is removed: dockerd removes a local
    /// volume by deleting its `_data` tree, and with the share still mounted
    /// there that deletes the files of the host directory.
    pub fn unmount_volume(&self, vol: &str) -> bool {
        let ok = self.wslc.sh_quiet(&format!(
            "T={}; if grep -q \" $T nfs \" /proc/mounts; then umount -f \"$T\" 2>/dev/null || umount -l \"$T\"; fi; ! grep -q \" $T nfs \" /proc/mounts",
            volume_data(vol)
        ));
        if !ok {
            warn!("could not unmount the NFS share on volume '{vol}'; leaving the volume in place");
        }
        ok
    }

    /// Roll back a partially created share so a failure leaves no unfsd, NFS
    /// mount, guest volume or state behind. Every step is best-effort; the log
    /// is kept for the error message. A volume that can't be unmounted is kept
    /// (and recorded) so it can be removed later with `wslc volume rm`.
    fn abort_share(&self, vol: &str, pid: Option<i32>) {
        warn!("cleaning up partial share '{vol}'");
        self.notifier().stop(vol);
        let unmounted = self.unmount_volume(vol);
        if let Some(pid) = pid {
            sys::terminate(pid);
        }
        if unmounted {
            self.wslc.remove_volume(vol);
            let _ = std::fs::remove_file(self.store.env_path(vol));
            let _ = std::fs::remove_file(self.store.exports_path(vol));
        } else if let Some(cur) = self.store.load(vol) {
            let _ = self.store.save(
                vol,
                &Share {
                    volume: vol.to_string(),
                    ..cur
                },
            );
        }
    }

    /// Stop a share's unfsd (and its change watcher) and forget the share.
    pub fn stop_server(&self, key: &str) {
        self.notifier().stop(key);
        let Some(s) = self.store.load(key) else {
            return;
        };
        if s.drive {
            self.release_drive(key, false);
        }
        if let Some(pid) = self.live_pid(key, &s) {
            log!("stopping NFS server (pid {pid})");
            sys::terminate(pid);
        }
        self.store.forget(key);
    }

    /// Tear down a share's wslc volume (removing containers that still use
    /// it), then stop its server unless `_serve` still needs it. False if
    /// `vol` isn't a share or its NFS mount can't be removed (the share is
    /// then left as it is).
    pub fn stop_share(&self, vol: &str) -> Result<bool> {
        let Some(s) = self.store.load(vol) else {
            warn!("no such share: {vol}");
            return Ok(false);
        };
        // Guest volumes are docker local volumes in the runtime's dockerd: remove
        // any container still holding it, or removing the volume fails.
        let filter = format!("volume={vol}");
        if let Some(out) =
            self.wslc
                .session_output(["docker", "ps", "-aq", "--filter", filter.as_str()])
        {
            let ids: Vec<&str> = out.split_whitespace().collect();
            if !ids.is_empty() {
                log!("removing containers using '{vol}'");
                self.wslc
                    .session_quiet(["docker", "rm", "-f"].into_iter().chain(ids));
            }
        }
        log!("unmounting + removing volume '{vol}'");
        if !self.unmount_volume(vol) {
            return Ok(false);
        }
        if !self.wslc.remove_volume(vol) {
            warn!("could not remove volume '{vol}' (a container may still use it)");
        }
        if s.served {
            self.notifier().stop(vol);
            log!(
                "keeping NFS server (pid {}): {} is still served for '_serve'",
                s.pid.map(|p| p.to_string()).unwrap_or_default(),
                s.dir
            );
            self.store.save(
                vol,
                &Share {
                    volume: String::new(),
                    ..s
                },
            )?;
        } else {
            self.stop_server(vol);
        }
        Ok(true)
    }

    /// Unmount the share volumes that no container uses, so that a
    /// `volume prune --all` can remove them without reaching through the mount
    /// into the host directory. An unmounted share that survives the prune is
    /// mounted again by its next `run`. Fails if any of them can't be checked
    /// or unmounted.
    pub fn unmount_unused(&self) -> Result<()> {
        for key in self.store.keys() {
            let Some(s) = self.store.load(&key) else {
                continue;
            };
            if s.volume.is_empty() {
                continue;
            }
            let filter = format!("volume={key}");
            let Some(users) =
                self.wslc
                    .session_output(["docker", "ps", "-aq", "--filter", filter.as_str()])
            else {
                bail!("cannot list the containers using share volume '{key}'");
            };
            if users.trim().is_empty() {
                self.notifier().stop(&key);
                if !self.unmount_volume(&key) {
                    bail!("cannot unmount share volume '{key}'");
                }
            }
        }
        Ok(())
    }

    /// Drop shares whose backing wslc volume no longer exists (e.g. removed by
    /// `wslc volume prune --all`), unless `_serve` still needs the server.
    pub fn reconcile(&self) -> Result<()> {
        let Some(out) = self.wslc.session_output(["docker", "volume", "ls", "-q"]) else {
            warn!("cannot list volumes; share state not updated");
            return Ok(());
        };
        let volumes: Vec<&str> = out.split_whitespace().collect();
        for key in self.store.keys() {
            let Some(s) = self.store.load(&key) else {
                continue;
            };
            if s.volume.is_empty() || volumes.contains(&key.as_str()) {
                continue;
            }
            if s.served {
                self.notifier().stop(&key);
                self.store.save(
                    &key,
                    &Share {
                        volume: String::new(),
                        ..s
                    },
                )?;
            } else {
                log!("share '{key}' backing volume gone; stopping server + cleaning state");
                self.stop_server(&key);
            }
        }
        Ok(())
    }
}

/// A share's directory must exist to be served again.
fn require_dir(vol: &str, dir: &str) -> Result<()> {
    if !Path::new(dir).is_dir() {
        bail!(
            "cannot bring back share '{vol}': its directory {dir} is missing. Mount it if it is on a drive that isn't mounted yet; if it is gone, remove the share and its containers with 'wslc volume remove {vol}'"
        );
    }
    Ok(())
}
