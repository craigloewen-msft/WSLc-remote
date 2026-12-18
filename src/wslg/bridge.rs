//! Bridges in this distro: detached `wslc _wslg-bridge PORT SOCKET` processes
//! that forward 127.0.0.1:PORT to a WSLg Unix socket, plus waypipe's client.

use std::fs;
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

use super::proxy::splice;
use crate::config::LOOPBACK;
use crate::sys;
use crate::ui::{Context, Result};
use crate::{bail, log};

/// Hidden subcommand that runs one bridge.
pub const BRIDGE_MODE: &str = "_wslg-bridge";
/// Name (pid file, log) of the waypipe client process.
pub const WAYPIPE: &str = "waypipe-client";

/// `wslc _wslg-bridge PORT SOCKET`: accept on LOOPBACK:PORT and connect each
/// connection to SOCKET. Runs until killed.
pub fn bridge_main(args: &[String]) -> Result<i32> {
    let [port, target] = args else {
        bail!("usage: wslc {BRIDGE_MODE} PORT SOCKET")
    };
    let port: u16 = port.parse().context(format!("bad port '{port}'"))?;
    let listener = TcpListener::bind((LOOPBACK, port))
        .context(format!("cannot listen on {LOOPBACK}:{port}"))?;
    eprintln!("forwarding {LOOPBACK}:{port} -> {target}");
    for conn in listener.incoming() {
        let Ok(tcp) = conn else { continue };
        let _ = tcp.set_nodelay(true);
        let target = target.clone();
        thread::spawn(move || match UnixStream::connect(&target) {
            Ok(unix) => splice(tcp, unix),
            Err(e) => eprintln!("cannot connect to {target}: {e}"),
        });
    }
    Ok(0)
}

/// Detached helper processes, tracked by pid files in the WSLg state dir.
pub struct Daemons {
    pub dir: PathBuf,
}

impl Daemons {
    fn pid_file(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.pid"))
    }

    pub fn log_file(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.log"))
    }

    /// The pid of a running helper. Its command line is checked too, so a
    /// recycled pid is never mistaken for (and killed as) one of ours.
    pub fn alive(&self, name: &str) -> Option<i32> {
        let pid: i32 = fs::read_to_string(self.pid_file(name))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let args = sys::cmdline(pid)?;
        let ours = if name == WAYPIPE {
            Path::new(&args[0])
                .file_name()
                .is_some_and(|n| n == "waypipe")
        } else {
            args.get(1).is_some_and(|a| a == BRIDGE_MODE)
        };
        ours.then_some(pid)
    }

    /// Stop a helper and its children (it leads its own process group).
    pub fn kill(&self, name: &str) {
        if let Some(pid) = self.alive(name) {
            if !sys::terminate_group(pid) {
                sys::terminate(pid);
            }
            log!("WSLg: stopped {name} bridge");
        }
        let _ = fs::remove_file(self.pid_file(name));
    }

    pub fn spawn(&self, name: &str, cmd: &mut Command) -> Result<()> {
        let child = sys::spawn_detached(cmd, &self.log_file(name))?;
        fs::write(self.pid_file(name), format!("{}\n", child.id()))?;
        Ok(())
    }
}

/// A bridge of ours on `port` whose pid file was lost (e.g. the state
/// directory was removed).
pub fn stale_bridge(port: u16) -> Option<i32> {
    let port = port.to_string();
    sys::all_pids().into_iter().find(|&pid| {
        sys::cmdline(pid).is_some_and(|a| a.len() > 2 && a[1] == BRIDGE_MODE && a[2] == port)
    })
}

/// A waypipe client of ours on `socket` whose pid file was lost.
pub fn stale_waypipe(socket: &Path) -> Option<i32> {
    let socket = socket.to_str()?;
    sys::all_pids().into_iter().find(|&pid| {
        sys::cmdline(pid).is_some_and(|a| {
            Path::new(&a[0]).file_name().is_some_and(|n| n == "waypipe")
                && a.windows(2).any(|w| w[0] == "--socket" && w[1] == socket)
        })
    })
}
