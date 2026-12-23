//! WSLg: GUI apps and audio from containers (`run --wslg`, `_wslg`).
//!
//! WSLg serves X11, PulseAudio and Wayland on Unix sockets in this distro,
//! which containers in the runtime VM can't reach. They are carried over the
//! same runtime VM -> 127.0.0.1 path as the NFS shares:
//!
//! ```text
//! container ── Unix socket in a guest volume ── relay container (runtime VM,
//! host network) ── 127.0.0.1:PORT ── WSL localhost forwarding ── bridge in
//! this distro ── WSLg socket
//! ```
//!
//! Both ends are this binary: `_wslg-bridge` here, `_wslg-relay` in the VM.
//! File descriptors can't cross the TCP hop. X11 doesn't need them, PulseAudio
//! is told not to use shm/memfd, and Wayland is carried by waypipe (`waypipe
//! client` here, `waypipe server` in the container).

mod bridge;
mod proxy;
mod relay;

use std::env;
use std::fs;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub use bridge::{bridge_main, BRIDGE_MODE};
pub use relay::{probe_main, relay_main, self_image, PROBE_MODE, RELAY_MODE};

use crate::config::{Config, LOOPBACK};
use crate::paths::which;
use crate::sys::{self, Lock};
use crate::ui::{Checklist, Result};
use crate::wslc::Wslc;
use crate::{bail, log, warn};
use bridge::{stale_bridge, stale_waypipe, Daemons, WAYPIPE};

const DEFAULT_PORT: u16 = 12300;
/// Where containers see the bridged sockets: X11's socket directory and
/// WSLg's runtime directory (PulseServer, pulse-client.conf, waypipe.sock).
pub const X11_DIR: &str = "/tmp/.X11-unix";
pub const WSLG_DIR: &str = "/mnt/wslg";

/// The first of the three WSLg ports, from `WSLC_REMOTE_WSLG_PORT`.
fn base_port() -> Result<u16> {
    let raw = env_or("WSLC_REMOTE_WSLG_PORT", &DEFAULT_PORT.to_string());
    match raw.parse::<u16>() {
        Ok(p) if p > 0 && p < 65534 => Ok(p),
        _ => bail!(
            "WSLC_REMOTE_WSLG_PORT must be a TCP port number (it uses that port and the next two)"
        ),
    }
}

/// The relay container and its volumes. Every distro shares the one runtime
/// VM, so a non-default port set (e.g. a second distro's) gets its own;
/// otherwise two distros would keep replacing each other's relay.
pub struct Names {
    pub relay: String,
    pub vol_x11: String,
    pub vol_run: String,
}

impl Names {
    fn for_port(port: u16) -> Self {
        let suffix = if port == DEFAULT_PORT {
            String::new()
        } else {
            format!("-{port}")
        };
        Names {
            relay: format!("wslc-remote-wslg{suffix}"),
            vol_x11: format!("wslc-remote-wslg-x11{suffix}"),
            vol_run: format!("wslc-remote-wslg-run{suffix}"),
        }
    }
}

/// A caller's bind of a WSLg socket directory (`-v /tmp/.X11-unix:DST`,
/// `-v /mnt/wslg:DST`), the usual way to give a docker container WSLg. Unix
/// sockets don't work over NFS, so these are served by the bridges instead.
#[derive(Debug, PartialEq, Eq)]
pub struct SocketBind {
    /// `X11_DIR` or `WSLG_DIR`.
    pub dir: &'static str,
    /// Destination in the container, with any `:OPTS` suffix.
    pub dst: String,
}

/// `X11_DIR` or `WSLG_DIR` if `src` names one of them.
pub fn socket_dir(src: &str) -> Option<&'static str> {
    let src = src.trim_end_matches('/');
    [X11_DIR, WSLG_DIR].into_iter().find(|d| *d == src)
}

/// The bridge volumes and environment, plus the caller's own binds of the
/// WSLg socket directories, served from the bridge volumes (a bind to the
/// usual place is already covered).
fn run_flags(names: &Names, binds: &[SocketBind]) -> Vec<String> {
    let (x11, run) = (&names.vol_x11, &names.vol_run);
    let mut flags: Vec<String> = [
        "-v",
        &format!("{x11}:{X11_DIR}"),
        "-v",
        &format!("{run}:{WSLG_DIR}"),
        "-e",
        "DISPLAY=:0",
        "-e",
        &format!("PULSE_SERVER=unix:{WSLG_DIR}/PulseServer"),
        "-e",
        &format!("PULSE_CLIENTCONFIG={WSLG_DIR}/pulse-client.conf"),
    ]
    .map(String::from)
    .to_vec();
    for b in binds {
        let path = b.dst.split(':').next().unwrap_or("").trim_end_matches('/');
        if path != b.dir {
            let vol = if b.dir == X11_DIR { x11 } else { run };
            flags.extend(["-v".to_string(), format!("{vol}:{}", b.dst)]);
        }
    }
    flags
}

pub struct Wslg<'a> {
    wslc: &'a Wslc,
    names: Names,
    dir: PathBuf,
    daemons: Daemons,
    /// X11, PulseAudio, Wayland.
    ports: [u16; 3],
    x_sock: PathBuf,
    pulse_sock: PathBuf,
    wayland_sock: PathBuf,
    waypipe_sock: PathBuf,
    /// Explain optional parts that are off (for `_wslg up`).
    verbose: bool,
}

fn is_socket(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.file_type().is_socket())
}

fn env_or(name: &str, default: &str) -> String {
    env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

impl<'a> Wslg<'a> {
    /// Ports and this distro's WSLg sockets. Read only by WSLg commands, so a
    /// bad setting doesn't affect anything else.
    pub fn new(cfg: &Config, wslc: &'a Wslc, verbose: bool) -> Result<Self> {
        let port = base_port()?;
        let display = env_or("DISPLAY", ":0");
        let display = display
            .rsplit(':')
            .next()
            .unwrap_or("")
            .split('.')
            .next()
            .unwrap_or("");
        let display = if display.is_empty() { "0" } else { display };
        let pulse = env_or("PULSE_SERVER", "unix:/mnt/wslg/PulseServer");
        let wayland_display = env_or("WAYLAND_DISPLAY", "wayland-0");
        let wayland_sock = if wayland_display.starts_with('/') {
            PathBuf::from(&wayland_display)
        } else {
            PathBuf::from(env_or("XDG_RUNTIME_DIR", "/mnt/wslg/runtime-dir")).join(&wayland_display)
        };
        // Pid files and the waypipe socket are per port set too.
        let dir = match port {
            DEFAULT_PORT => cfg.wslg_dir(),
            _ => cfg.wslg_dir().join(port.to_string()),
        };
        Ok(Wslg {
            wslc,
            names: Names::for_port(port),
            daemons: Daemons { dir: dir.clone() },
            ports: [port, port + 1, port + 2],
            x_sock: PathBuf::from(format!("/tmp/.X11-unix/X{display}")),
            pulse_sock: PathBuf::from(pulse.strip_prefix("unix:").unwrap_or(&pulse)),
            wayland_sock,
            waypipe_sock: dir.join("waypipe-client.sock"),
            dir,
            verbose,
        })
    }

    /// The `wslc run` flags that attach a container to the bridges.
    pub fn flags(&self, binds: &[SocketBind]) -> Vec<String> {
        run_flags(&self.names, binds)
    }

    /// Serialize changes so parallel `run --wslg` calls don't replace each
    /// other's bridges.
    fn lock(&self) -> Result<Lock> {
        fs::create_dir_all(&self.dir)?;
        Lock::acquire(&self.dir.join("lock"))
    }

    /// Make sure a bridge forwards LOOPBACK:port to `target`. False if
    /// `target` doesn't exist.
    fn bridge(&self, name: &str, port: u16, target: &Path) -> Result<bool> {
        if self.daemons.alive(name).is_some() && sys::tcp_listening(port) {
            return Ok(true);
        }
        if !is_socket(target) {
            return Ok(false);
        }
        self.daemons.kill(name);
        if sys::tcp_listening(port) {
            let Some(pid) = stale_bridge(port) else {
                bail!("port {port} is already in use; set WSLC_REMOTE_WSLG_PORT to the first of 3 free ports")
            };
            if !sys::terminate_group(pid) {
                sys::terminate(pid);
            }
            sys::wait_until(Duration::from_secs(2), || !sys::tcp_listening(port));
        }
        let exe = env::current_exe()?;
        self.daemons.spawn(
            name,
            Command::new(exe)
                .arg(BRIDGE_MODE)
                .arg(port.to_string())
                .arg(target),
        )?;
        if !sys::wait_until(Duration::from_secs(3), || sys::tcp_listening(port)) {
            bail!(
                "WSLg {name} bridge did not start on {LOOPBACK}:{port} (see {})",
                self.daemons.log_file(name).display()
            );
        }
        log!("WSLg {name}: {LOOPBACK}:{port} -> {}", target.display());
        Ok(true)
    }

    /// waypipe client on WSLg's Wayland socket, bridged like the rest.
    /// Optional: without waypipe, X11 and audio still work.
    fn wayland(&self) -> Result<()> {
        let Some(waypipe) = which("waypipe".as_ref()) else {
            if self.verbose {
                log!("WSLg: waypipe isn't installed here, so Wayland is off (X11 and audio work)");
            }
            return Ok(());
        };
        if !is_socket(&self.wayland_sock) {
            if self.verbose {
                warn!(
                    "no Wayland socket at {}, so Wayland is off",
                    self.wayland_sock.display()
                );
            }
            return Ok(());
        }
        if self.daemons.alive(WAYPIPE).is_none() || !is_socket(&self.waypipe_sock) {
            self.daemons.kill(WAYPIPE);
            if let Some(pid) = stale_waypipe(&self.waypipe_sock) {
                sys::terminate(pid);
            }
            let _ = fs::remove_file(&self.waypipe_sock);
            let mut cmd = Command::new(waypipe);
            cmd.env("WAYLAND_DISPLAY", &self.wayland_sock)
                .arg("--socket")
                .arg(&self.waypipe_sock)
                .arg("client");
            self.daemons.spawn(WAYPIPE, &mut cmd)?;
            if !sys::wait_until(Duration::from_secs(3), || is_socket(&self.waypipe_sock)) {
                bail!(
                    "waypipe client did not start (see {})",
                    self.daemons.log_file(WAYPIPE).display()
                );
            }
        }
        self.bridge("wayland", self.ports[2], &self.waypipe_sock)?;
        Ok(())
    }

    /// Start or repair the bridges and the relay. Quick when all is running.
    pub fn up(&self) -> Result<()> {
        if !is_socket(&self.x_sock) {
            bail!(
                "no WSLg X11 socket at {}. Is WSLg enabled (guiApplications in .wslconfig)?",
                self.x_sock.display()
            );
        }
        let _lock = self.lock()?;
        self.bridge("x11", self.ports[0], &self.x_sock)?;
        if !self.bridge("pulse", self.ports[1], &self.pulse_sock)? {
            warn!(
                "no PulseAudio socket at {}, so audio is off",
                self.pulse_sock.display()
            );
        }
        self.wayland()?;
        self.ensure_relay()
    }

    /// Stop the bridges and remove the relay (and, with `volumes`, its volumes).
    pub fn down(&self, volumes: bool) -> Result<()> {
        let _lock = self.lock()?;
        for name in ["x11", "pulse", "wayland", WAYPIPE] {
            self.daemons.kill(name);
        }
        // Helpers whose pid files were lost (e.g. a wiped state dir).
        let stale = self.ports.map(stale_bridge);
        for pid in stale
            .into_iter()
            .chain([stale_waypipe(&self.waypipe_sock)])
            .flatten()
        {
            if !sys::terminate_group(pid) {
                sys::terminate(pid);
            }
        }
        let _ = fs::remove_file(&self.waypipe_sock);
        let Names {
            relay,
            vol_x11,
            vol_run,
        } = &self.names;
        if self
            .wslc
            .session_quiet(["docker", "rm", "-f", relay.as_str()])
        {
            log!("WSLg: removed relay container '{relay}'");
        }
        if volumes {
            if self
                .wslc
                .quiet(["volume", "remove", vol_x11.as_str(), vol_run.as_str()])
            {
                log!("WSLg: removed volumes {vol_x11} {vol_run}");
            } else {
                warn!("could not remove the WSLg volumes (a container may still use them)");
            }
        }
        Ok(())
    }

    fn running(&self, name: &str, port: u16) -> bool {
        self.daemons.alive(name).is_some() && sys::tcp_listening(port)
    }

    /// Check each bridge, the relay, and an X11 handshake made from inside the
    /// runtime VM through the relay's socket.
    pub fn status(&self) -> bool {
        let [x, p, w] = self.ports;
        let mut c = Checklist::new("wslc-remote — WSLg bridges");
        if self.running("x11", x) {
            c.pass(&format!("X11: {LOOPBACK}:{x} -> {}", self.x_sock.display()));
        } else {
            c.fail("X11 bridge is not running (wslc _wslg up)");
        }
        if self.running("pulse", p) {
            c.pass(&format!(
                "PulseAudio: {LOOPBACK}:{p} -> {}",
                self.pulse_sock.display()
            ));
        } else if !is_socket(&self.pulse_sock) {
            c.off(&format!(
                "PulseAudio off: no socket at {}",
                self.pulse_sock.display()
            ));
        } else {
            c.fail("PulseAudio bridge is not running (wslc _wslg up)");
        }
        if self.running("wayland", w) {
            c.pass(&format!(
                "Wayland (waypipe): {LOOPBACK}:{w} -> {}",
                self.wayland_sock.display()
            ));
        } else if which("waypipe".as_ref()).is_none() {
            c.off("Wayland off: waypipe isn't installed in this distro");
        } else if !is_socket(&self.wayland_sock) {
            c.off(&format!(
                "Wayland off: no socket at {}",
                self.wayland_sock.display()
            ));
        } else {
            c.fail("Wayland bridge is not running (wslc _wslg up)");
        }
        let relay = &self.names.relay;
        match self.relay_state() {
            Some(state) if state.starts_with("true ") => {
                if self
                    .relay_want()
                    .ok()
                    .is_some_and(|want| state == format!("true {want}"))
                {
                    c.pass(&format!("relay container '{relay}' runs in the runtime VM"));
                } else {
                    c.fail(&format!(
                        "relay container '{relay}' is from another wslc build or port set (wslc _wslg up)"
                    ));
                }
                if self.probe() {
                    c.pass("X server accepts a connection made from the runtime VM");
                } else {
                    c.fail("X11 handshake through the relay failed");
                }
            }
            _ => c.fail(&format!(
                "relay container '{relay}' is not running (wslc _wslg up)"
            )),
        }
        c.ok()
    }
}

/// `wslc _wslg up|down [--volumes]|status|flags`
pub fn command(cfg: &Config, wslc: &Wslc, args: &[String]) -> Result<i32> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["up"] => {
            Wslg::new(cfg, wslc, true)?.up()?;
            log!("WSLg bridges ready; add --wslg to 'wslc run'");
        }
        ["down"] => Wslg::new(cfg, wslc, false)?.down(false)?,
        ["down", "--volumes"] => Wslg::new(cfg, wslc, false)?.down(true)?,
        ["down", ..] => bail!("usage: wslc _wslg down [--volumes]"),
        ["status"] => {
            return Ok(if Wslg::new(cfg, wslc, false)?.status() {
                0
            } else {
                1
            })
        }
        ["flags"] => println!("{}", Wslg::new(cfg, wslc, false)?.flags(&[]).join(" ")),
        _ => bail!("usage: wslc _wslg up|down [--volumes]|status|flags (see: wslc _help)"),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_per_port() {
        let n = Names::for_port(DEFAULT_PORT);
        assert_eq!(
            [n.relay, n.vol_x11, n.vol_run],
            [
                "wslc-remote-wslg",
                "wslc-remote-wslg-x11",
                "wslc-remote-wslg-run"
            ]
        );
        let n = Names::for_port(12400);
        assert_eq!(
            [n.relay, n.vol_x11, n.vol_run],
            [
                "wslc-remote-wslg-12400",
                "wslc-remote-wslg-x11-12400",
                "wslc-remote-wslg-run-12400"
            ]
        );
    }

    #[test]
    fn socket_dirs() {
        assert_eq!(socket_dir("/tmp/.X11-unix/"), Some(X11_DIR));
        assert_eq!(socket_dir("/mnt/wslg"), Some(WSLG_DIR));
        assert_eq!(socket_dir("/mnt/wslg/runtime-dir"), None);
        assert_eq!(socket_dir("/tmp"), None);
    }

    #[test]
    fn caller_binds_elsewhere_reuse_the_volumes() {
        let names = Names::for_port(12400);
        let bind = |dir, dst: &str| SocketBind {
            dir,
            dst: dst.to_string(),
        };
        let base = run_flags(&names, &[]);
        assert_eq!(
            base[..2],
            ["-v", "wslc-remote-wslg-x11-12400:/tmp/.X11-unix"]
        );
        // Binds to the usual place are already there; a second mount there
        // would be rejected as a duplicate.
        let usual = [
            bind(X11_DIR, "/tmp/.X11-unix/:ro"),
            bind(WSLG_DIR, "/mnt/wslg"),
        ];
        assert_eq!(run_flags(&names, &usual), base);
        let other = run_flags(&names, &[bind(WSLG_DIR, "/w:ro")]);
        assert_eq!(
            other[base.len()..],
            ["-v", "wslc-remote-wslg-run-12400:/w:ro"]
        );
    }
}
