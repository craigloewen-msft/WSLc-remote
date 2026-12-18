//! NFS shares: serving a host directory with unfsd, and mounting it on a wslc
//! guest volume's backing store in the runtime VM.
//!
//! Data path: container ── wslc guest volume ── NFS mount on the volume's
//! backing store (runtime VM, 127.0.0.1) ── WSL localhost forwarding ── unfsd
//! (this distro) ── ext4 files.

use std::time::Duration;

use crate::config::{Config, LOOPBACK};
use crate::nfs::{
    alloc_port, mount_opts, reach_snippet, server_current, start_unfsd, vol_name_for,
};
use crate::paths::{logical_abs, sh_quote};
use crate::state::{Share, Store};
use crate::sys::{self, Lock};
use crate::ui::{Error, Result};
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
    /// A new server was started (so any existing mount points at a dead one).
    pub fresh: bool,
}

fn volume_data(vol: &str) -> String {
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
                    fresh: false,
                });
            }
            log!("restarting the NFS server for {dir}: it runs an outdated unfsd");
        }
        if let Some(pid) = self.live_pid(&key, &prev) {
            sys::terminate(pid);
        }

        let port = alloc_port(self.cfg, &self.store)?;
        log!(
            "serving {dir} over NFS on {LOOPBACK}:{port}{}",
            if ro { " (read-only)" } else { "" }
        );
        let log = self.store.log_path(&key);
        let mut child = start_unfsd(&unfsd, &self.store.exports_path(&key), &log, &dir, port, ro)?;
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
            let why = if exited {
                format!(
                    "NFS server (unfsd) exited at startup — port {port} may be held by a stale server. See {}",
                    log.display()
                )
            } else {
                format!(
                    "NFS server did not come up on {LOOPBACK}:{port} (see {})",
                    log.display()
                )
            };
            // Kill and reap through `child`: once reaped, its pid may be reused.
            let _ = child.kill();
            let _ = child.wait();
            // Only a share with a wslc volume has anything in the runtime VM to undo.
            if !prev.volume.is_empty() {
                self.abort_share(&key, None);
            } else {
                let _ = std::fs::remove_file(self.store.env_path(&key));
                let _ = std::fs::remove_file(self.store.exports_path(&key));
            }
            bail!("{why}");
        }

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
            fresh: true,
        })
    }

    /// Serve `dir` (reusing a running server, e.g. one started by `_serve`) and
    /// NFS-mount it on a wslc guest volume's backing store. Returns the volume.
    pub fn share(&self, dir: &str, ro: bool) -> Result<String> {
        let s = self.serve(dir, ro)?;
        let vol = s.key.clone();
        if !s.fresh && self.vol_mounted(&vol) {
            // Record the volume so the server outlives `_unserve`.
            if let Some(cur) = self.store.load(&vol).filter(|c| c.volume.is_empty()) {
                self.store.save(
                    &vol,
                    &Share {
                        volume: vol.clone(),
                        ..cur
                    },
                )?;
            }
            log!(
                "reusing share: {} -> volume '{vol}' (port {})",
                s.dir,
                s.port
            );
            return Ok(vol);
        }

        log!("creating wslc guest volume '{vol}' and NFS-mounting its backing store");
        self.wslc.create_guest_volume(&vol);
        // A fresh server means an existing mount points at a dead one: replace it.
        let script = format!(
            "T={data}; mkdir -p \"$T\"; if grep -q \" $T nfs \" /proc/mounts; then [ {fresh} -eq 1 ] || exit 0; umount -f \"$T\" 2>/dev/null || umount -l \"$T\"; fi; {reach}; mount -i -t nfs -o {opts} {src} \"$T\"",
            data = volume_data(&vol),
            fresh = u8::from(s.fresh),
            reach = reach_snippet(s.port),
            opts = mount_opts(s.port),
            src = sh_quote(&format!(":{}", s.dir)),
        );
        if !self.wslc.sh_visible(&script) {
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
        };
        self.store.save(&vol, &share)?;
        log!("share ready: {} -> volume '{vol}'", s.dir);
        Ok(vol)
    }

    pub fn vol_mounted(&self, vol: &str) -> bool {
        self.wslc.sh_quiet(&format!(
            "grep -q ' {} nfs ' /proc/mounts",
            volume_data(vol)
        ))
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

    /// Stop a share's unfsd and forget the share.
    pub fn stop_server(&self, key: &str) {
        let Some(s) = self.store.load(key) else {
            return;
        };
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
            if users.trim().is_empty() && !self.unmount_volume(&key) {
                bail!("cannot unmount share volume '{key}'");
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
