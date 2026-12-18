//! The relay in the runtime VM: a container on the VM's host network that
//! serves Unix sockets in two guest volumes and forwards each connection to
//! the distro's bridges on 127.0.0.1. It runs this same (static) binary from a
//! `FROM scratch` image built locally, so it needs no registry or packages.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::Stdio;
use std::thread;
use std::time::Duration;

use super::proxy::splice;
use super::Wslg;
use crate::config::LOOPBACK;
use crate::paths::make_temp_dir;
use crate::ui::{Context, Result};
use crate::{bail, log};

pub const RELAY_MODE: &str = "_wslg-relay";
pub const PROBE_MODE: &str = "_wslg-probe";
const IMAGE_REPO: &str = "wslc-remote-wslg-relay";
const LABEL: &str = "wslc-remote.wslg";

/// Sockets inside the relay container (the X11 volume at /x11, the run volume at /run-wslg).
const X11_SOCK: &str = "/x11/X0";
const PULSE_SOCK: &str = "/run-wslg/PulseServer";
const WAYPIPE_SOCK: &str = "/run-wslg/waypipe.sock";
/// File descriptors can't cross the TCP hop, so PulseAudio clients are told
/// not to use shared memory.
const PULSE_CONF: &str = "/run-wslg/pulse-client.conf";
const PULSE_CONF_TEXT: &str = "enable-shm = no\nenable-memfd = no\nautospawn = no\n";

/// X11 connection setup (little-endian, protocol 11.0, no auth). The server
/// accepted it if the first byte of the reply is 1.
const X11_HELLO: &[u8] = b"l\0\x0b\0\0\0\0\0\0\0\0\0";

extern "C" fn exit_now(_: libc::c_int) {
    // SAFETY: _exit is async-signal-safe.
    unsafe { libc::_exit(0) }
}

/// `/wslc _wslg-relay X11_PORT PULSE_PORT WAYLAND_PORT` (container entrypoint).
pub fn relay_main(args: &[String]) -> Result<i32> {
    let ports: Vec<u16> = args.iter().filter_map(|a| a.parse().ok()).collect();
    let [x11, pulse, wayland] = ports[..] else {
        bail!("usage: wslc {RELAY_MODE} X11_PORT PULSE_PORT WAYLAND_PORT")
    };
    // As PID 1 the relay gets no default signal handling; exit on stop.
    // SAFETY: installs a handler that only calls _exit.
    unsafe {
        libc::signal(
            libc::SIGTERM,
            exit_now as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            exit_now as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
    }
    fs::write(PULSE_CONF, PULSE_CONF_TEXT).context(format!("cannot write {PULSE_CONF}"))?;
    for (path, port) in [
        (X11_SOCK, x11),
        (PULSE_SOCK, pulse),
        (WAYPIPE_SOCK, wayland),
    ] {
        let _ = fs::remove_file(path);
        let listener = UnixListener::bind(path).context(format!("cannot listen on {path}"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o777))?;
        eprintln!("forwarding {path} -> {LOOPBACK}:{port}");
        thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(unix) = conn else { continue };
                thread::spawn(move || match TcpStream::connect((LOOPBACK, port)) {
                    Ok(tcp) => {
                        let _ = tcp.set_nodelay(true);
                        splice(unix, tcp)
                    }
                    Err(e) => eprintln!("cannot connect to {LOOPBACK}:{port}: {e}"),
                });
            }
        });
    }
    loop {
        thread::park();
    }
}

/// `/wslc _wslg-probe`, run in the relay: an X11 handshake through its socket.
pub fn probe_main() -> Result<i32> {
    let mut s = UnixStream::connect(X11_SOCK).context(format!("cannot connect to {X11_SOCK}"))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.write_all(X11_HELLO)?;
    let mut reply = [0u8; 1];
    s.read_exact(&mut reply)
        .context("no reply from the X server")?;
    println!("{}", if reply[0] == 1 { "accepted" } else { "refused" });
    Ok(if reply[0] == 1 { 0 } else { 1 })
}

/// Whether an ELF image has no program interpreter (so it runs in an empty
/// image). Anything that isn't a 64-bit little-endian ELF is given the benefit
/// of the doubt.
pub fn elf_is_static(b: &[u8]) -> bool {
    if b.len() < 64 || &b[..4] != b"\x7fELF" || b[4] != 2 || b[5] != 1 {
        return true;
    }
    let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
    let phoff = u64::from_le_bytes(b[0x20..0x28].try_into().unwrap()) as usize;
    let (size, count) = (u16_at(0x36), u16_at(0x38));
    const PT_INTERP: u32 = 3;
    (0..count)
        .map(|i| phoff + i * size)
        .take_while(|&o| o + 4 <= b.len())
        .all(|o| u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) != PT_INTERP)
}

impl Wslg<'_> {
    /// This binary and its relay image tag.
    fn relay_tag() -> Result<(Vec<u8>, String)> {
        let exe = fs::read("/proc/self/exe").context("cannot read this program's binary")?;
        let hash = sha1_smol::Sha1::from(&exe).digest().to_string();
        let tag = format!("{IMAGE_REPO}:{}-{}", env!("CARGO_PKG_VERSION"), &hash[..12]);
        Ok((exe, tag))
    }

    /// The relay container's label value for the current ports and binary;
    /// a relay with any other value is stale.
    pub(super) fn relay_want(&self) -> Result<String> {
        let [x, p, w] = self.ports;
        Ok(format!("{x},{p},{w},{}", Self::relay_tag()?.1))
    }

    /// `docker inspect -f` format giving "RUNNING LABEL" for the relay.
    pub(super) fn relay_state(&self) -> Option<String> {
        let format = format!("{{{{.State.Running}}}} {{{{index .Config.Labels \"{LABEL}\"}}}}");
        self.wslc
            .session_output([
                "docker",
                "inspect",
                "-f",
                format.as_str(),
                self.names.relay.as_str(),
            ])
            .map(|s| s.trim().to_string())
    }

    /// The relay image for this exact binary, built if missing.
    fn relay_image(&self) -> Result<String> {
        let (exe, tag) = Self::relay_tag()?;
        if !elf_is_static(&exe) {
            bail!(
                "the WSLg relay runs this wslc binary inside the runtime VM, so it must be statically linked. \
                 Build it with: cargo build --release --target {}-unknown-linux-musl (install.sh does)",
                std::env::consts::ARCH
            );
        }
        if self
            .wslc
            .session_quiet(["docker", "image", "inspect", tag.as_str()])
        {
            return Ok(tag);
        }

        log!("WSLg: building the relay image {tag} (one time, a few seconds)");
        let ctx = make_temp_dir("wslc-remote-relay")?;
        let built = (|| -> Result<bool> {
            let bin = ctx.join("wslc");
            fs::write(&bin, &exe)?;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;
            fs::write(
                ctx.join("Dockerfile"),
                format!(
                    "FROM scratch\nCOPY wslc /wslc\nENTRYPOINT [\"/wslc\", \"{RELAY_MODE}\"]\n"
                ),
            )?;
            let log = File::create(self.dir.join("relay-build.log"))?;
            let status = self
                .wslc
                .command(["build", "-t", tag.as_str()])
                .arg(&ctx)
                .stdout(log.try_clone()?)
                .stderr(log)
                .status()?;
            Ok(status.success())
        })();
        let _ = fs::remove_dir_all(&ctx);
        if !built? {
            bail!(
                "building the WSLg relay image failed (see {})",
                self.dir.join("relay-build.log").display()
            );
        }
        Ok(tag)
    }

    /// Make sure the relay container runs the current image with the current
    /// ports. It restarts with the runtime VM.
    pub(super) fn ensure_relay(&self) -> Result<()> {
        let tag = self.relay_image()?;
        let want = self.relay_want()?;
        if self.relay_state() == Some(format!("true {want}")) {
            return Ok(());
        }

        let relay = self.names.relay.as_str();
        for v in [&self.names.vol_x11, &self.names.vol_run] {
            self.wslc.create_guest_volume(v);
        }
        self.wslc.session_quiet(["docker", "rm", "-f", relay]);
        let label = format!("{LABEL}={want}");
        let [x, p, w] = self.ports.map(|p| p.to_string());
        let x11_vol = format!("{}:/x11", self.names.vol_x11);
        let run_vol = format!("{}:/run-wslg", self.names.vol_run);
        // Host networking is allowed through the runtime's own docker (not
        // `wslc run`), and is what lets the relay reach 127.0.0.1.
        let started = self
            .wslc
            .session([
                "docker",
                "run",
                "-d",
                "--name",
                relay,
                "--network",
                "host",
                "--restart",
                "unless-stopped",
                "--label",
                &label,
                "-v",
                &x11_vol,
                "-v",
                &run_vol,
                &tag,
                &x,
                &p,
                &w,
            ])
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !started {
            bail!("could not start the WSLg relay container in the runtime VM");
        }
        log!("WSLg: relay container '{relay}' started in the runtime VM");

        // Drop relay images of other wslc-remote builds.
        let images = self.wslc.session_output([
            "docker",
            "image",
            "ls",
            "--format",
            "{{.Repository}}:{{.Tag}}",
            IMAGE_REPO,
        ]);
        for old in images
            .iter()
            .flat_map(|s| s.lines())
            .map(str::trim)
            .filter(|i| !i.is_empty() && *i != tag)
        {
            self.wslc.session_quiet(["docker", "rmi", old]);
        }
        Ok(())
    }

    /// The X server accepts a connection made from inside the runtime VM
    /// through the relay.
    pub(super) fn probe(&self) -> bool {
        self.wslc.session_quiet([
            "docker",
            "exec",
            self.names.relay.as_str(),
            "/wslc",
            PROBE_MODE,
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_dynamic_elf() {
        // /bin/sh is dynamically linked on every distro this runs on.
        if let Ok(b) = fs::read("/bin/sh") {
            assert!(!elf_is_static(&b));
        }
        assert!(elf_is_static(b"not an elf"));
    }
}
