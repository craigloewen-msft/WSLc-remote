//! Shares of directories on a Windows drive, for file watchers' sake
//! (WSLC_REMOTE_NOTIFY_WINDOWS=1). Bound by its Windows path (see `compat`),
//! such a directory is a virtiofs mount of wslc's, and no kernel in between
//! hears of a change made to it from Windows. An NFS server of ours can tell
//! containers of it (see `notify`), but this distro only reaches the drive
//! over a share of its own, which is slow. So the server runs in the runtime
//! VM, next to wslc's mount:
//!
//! container ── wslc guest volume ── NFS mount on the volume's backing store
//! ── unfsd (runtime VM, VM_ADDR) ── wslc's virtiofs mount ── NTFS files.
//!
//! wslc mounts the directory while a container binds it, so one of ours does,
//! from an image that only holds this program: the holder. It keeps the VM
//! up, so all of it is taken down once no running container uses the share
//! (`release_drive`), and brought back like any share whose mount is gone.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::compat;
use crate::nfs::{mount_opts, unused_port, vol_name_for};
use crate::share::{volume_data, Shares};
use crate::state::Share;
use crate::ui::{Context, Result};
use crate::wslg::self_image;
use crate::{bail, log, warn};

/// Hidden mode of the holder container: do nothing until told to stop.
pub const HOLD_MODE: &str = "_hold";

/// Where the server listens in the runtime VM. Not 127.0.0.1: there that is
/// this distro and Windows (WSL localhost forwarding).
const VM_ADDR: &str = "127.77.0.1";

/// The server's files in the runtime VM, gone when it restarts.
const VM_DIR: &str = "/run/wslc-remote";

/// The most that may wait to be written to a share, in bytes (see UP).
const MAX_DIRTY: &str = "16777216";

/// Shell functions for the runtime VM, for the share volume $K, its backing
/// store $T, and the server's exports and pid files $E and $I. A mount is
/// always removed before its server: one without a server hangs whatever looks
/// at it, dockerd included.
const FUNCTIONS: &str = r#"E=/run/wslc-remote/$K.exports I=/run/wslc-remote/$K.pid
pid=$(cat "$I" 2>/dev/null)
args() { [ -n "$pid" ] && tr '\0' '\n' <"/proc/$pid/cmdline" 2>/dev/null; }
clear() {
  if grep -qF " $T nfs " /proc/mounts; then
    timeout 5 umount "$T" 2>/dev/null || umount -f "$T" 2>/dev/null || umount -l "$T"
  fi
  ! grep -qF " $T nfs " /proc/mounts
}
stop() {
  if args | grep -qxF "$E"; then
    kill "$pid"
    i=0; while [ -e "/proc/$pid" ] && [ $((i += 1)) -lt 50 ]; do sleep 0.1; done
  fi
}
"#;

/// Serve the directory $S from the unfsd in $D (through its loader $L, if it
/// has one) and mount it. What is right already is kept. Another distro's
/// wslc-remote may use $P in the same VM: then the server takes the next free
/// port. Says `kept` or `mounted`, and the port.
///
/// What a container wrote and the server doesn't have yet counts as the
/// container's memory, and NFS doesn't make it wait for its own limit: a big
/// write got containers with little memory killed. So no more than $M bytes
/// may wait, if the VM's kernel can do that (6.2 and later).
const UP: &str = r#"exec 3>/dev/null
mount_from() { grep -qF ":$S $T nfs " /proc/mounts; }
ip addr add "$A/32" dev lo 2>/dev/null
mount_from || clear || exit 1
if ! args | grep -qxF "$D/unfsd" || ! grep -qF "\"$S\" $A($X)" "$E"; then
  stop
  printf '"%s" %s(%s)\n' "$S" "$A" "$X" >"$E" || exit 1
  set -- "$D/unfsd"
  [ -z "$L" ] || set -- "$D/$L" --library-path "$D" "$D/unfsd"
  i=0; until "$@" -p -t -l "$A" -n "$P" -m "$P" -i "$I" -e "$E" 2>&3; do
    [ $((i += 1)) -lt 30 ] || { echo "no free port up to $P" >&2; exit 1; }
    P=$((P + 1))
  done
  i=0; until (exec 3<>"/dev/tcp/$A/$P") 2>/dev/null; do
    [ $((i += 1)) -lt 50 ] || exit 1
    sleep 0.1
  done
fi
if mount_from && [ "$(timeout 5 stat --cached=never -c %i "$T/." 2>/dev/null)" = "$(stat -c %i "$S/.")" ]; then
  echo "kept $P"
  exit 0
fi
clear && mkdir -p "$T" && timeout 30 mount -i -t nfs -o "@OPTIONS@" ":$S" "$T" || exit 1
b=/sys/class/bdi/$(mountpoint -d "$T")
{ echo 1 >"$b/strict_limit" && echo "$M" >"$b/max_bytes"; } 2>&3
echo "mounted $P""#;

/// `wslc _hold`, the holder container's only process.
pub fn hold_main() -> Result<i32> {
    // SAFETY: a signal set of our own. Blocked and waited for, as the first
    // process of a container gets no default action.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        libc::sigwait(&set, &mut 0);
    }
    Ok(0)
}

/// The volume (and key) of a Windows-drive directory's share: not the one it
/// has if this distro serves it, too (`_serve`, or before there was `drive`).
fn volume_for(dir: &str, ro: bool) -> String {
    vol_name_for(&format!("{dir}\x1fwindows"), ro)
}

fn holder_name(vol: &str) -> String {
    vol.replacen("wslcr_", "wslcr-windows-", 1)
}

/// `NAME=VALUE` lines for the scripts above.
fn assign(vars: &[(&str, &str)]) -> String {
    vars.iter()
        .map(|(k, v)| format!("{k}={}\n", crate::paths::sh_quote(v)))
        .collect()
}

impl Shares<'_> {
    /// Serve `dir`, a directory on a Windows drive, in the runtime VM and
    /// NFS-mount it on a wslc guest volume's backing store. Returns the
    /// volume, the server's port, and whether it had to be mounted (again).
    pub fn share_drive(&self, dir: &str, ro: bool) -> Result<(String, u16, bool)> {
        self.store.ensure()?;
        let Some(unfsd) = self.cfg.unfsd_path() else {
            bail!("{}", self.cfg.unfsd_missing())
        };
        let win = compat::win_path(dir)?;
        let vol = volume_for(dir, ro);
        let prev = self.store.load(&vol).unwrap_or_default();
        let port = match prev.port {
            Some(p) => p,
            // UP looks whether it is free, in the VM. Here that says nothing, and
            // takes seconds with mirrored networking.
            None => unused_port(self.cfg, &self.store, |_| true)?,
        };
        let src = self.holder(&vol, &win, ro)?;
        let (server, loader) = self.send_unfsd(&unfsd)?;
        self.wslc.create_guest_volume(&vol);
        let share = |port| Share {
            dir: dir.to_string(),
            volume: vol.clone(),
            port: Some(port),
            ro,
            drive: true,
            ..Share::default()
        };
        // On record first, so that `volume rm` finds what a failure leaves.
        self.store.save(&vol, &share(port))?;

        let export = if ro {
            "ro,insecure"
        } else {
            "rw,no_root_squash,insecure"
        };
        let script = [
            assign(&[
                ("K", &vol),
                ("T", &volume_data(&vol)),
                ("S", &src),
                ("D", &server),
                ("L", &loader),
                ("A", VM_ADDR),
                ("P", &port.to_string()),
                ("X", export),
                ("M", MAX_DIRTY),
            ]),
            FUNCTIONS.to_string(),
            UP.replace("@OPTIONS@", &mount_opts(VM_ADDR, "$P")),
        ]
        .concat();
        let out = self
            .wslc
            .session(["bash", "-c", script.as_str()])
            .stdin(Stdio::null())
            .output()?;
        let said = String::from_utf8_lossy(&out.stdout);
        let said = said.trim().split_once(' ');
        let Some((what, Ok(port))) = said.map(|(what, port)| (what, port.parse())) else {
            // One that was there before is kept for its containers.
            if prev.volume.is_empty() && self.unmount_volume(&vol) {
                self.wslc.remove_volume(&vol);
                self.stop_server(&vol);
            }
            bail!(
                "cannot serve {win} in the runtime VM: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        };
        self.store.save(&vol, &share(port))?;
        let mounted = what == "mounted";
        if mounted {
            log!("share ready: {win} -> volume '{vol}' (served in the runtime VM)");
        }
        self.notifier().ensure(&vol, dir, true);
        Ok((vol, port, mounted))
    }

    /// Where wslc mounted the Windows folder `win` in the runtime VM for the
    /// share's holder container, started if it doesn't run.
    fn holder(&self, vol: &str, win: &str, ro: bool) -> Result<String> {
        let name = holder_name(vol);
        let mounted = || {
            let format = "{{.State.Running}} {{range .Mounts}}{{.Source}}{{end}}";
            self.wslc
                .session_output(["docker", "inspect", "-f", format, name.as_str()])
                .and_then(|s| Some(s.trim().strip_prefix("true ")?.to_string()))
                .filter(|s| s.starts_with('/'))
        };
        if let Some(src) = mounted() {
            return Ok(src);
        }
        let image = self_image(self.wslc, &self.store.state_dir)?;
        let bind = format!("{win}:/dir{}", if ro { ":ro" } else { "" });
        let run = || {
            self.wslc.quiet(["remove", "-f", name.as_str()]);
            self.wslc
                .command(["run", "-d", "--name", &name, "-v", &bind])
                .args(["--entrypoint", "/wslc", &image, HOLD_MODE])
                .stdin(Stdio::null())
                .output()
        };
        let mut out = run()?;
        if !out.status.success() {
            // wslc.exe fails now and then (E_UNEXPECTED) when several
            // containers are started at once.
            out = run()?;
        }
        match mounted() {
            Some(src) => Ok(src),
            None => bail!(
                "cannot start the container that keeps {win} mounted: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        }
    }

    /// Copy unfsd to the runtime VM, with the libraries it is linked to, as the
    /// VM's may be older. Returns where, and the name of its loader there
    /// (none if it is linked statically).
    fn send_unfsd(&self, unfsd: &Path) -> Result<(String, String)> {
        let binary = fs::read(unfsd).context(format!("cannot read {}", unfsd.display()))?;
        let hash = sha1_smol::Sha1::from(&binary).digest().to_string();
        let dir = format!("{VM_DIR}/unfsd-{}", &hash[..12]);
        let ldd = Command::new("ldd").arg(unfsd).output();
        let (libs, loader) = libraries(&String::from_utf8_lossy(
            &ldd.map(|o| o.stdout).unwrap_or_default(),
        ));
        if self.wslc.session_quiet(["test", "-d", dir.as_str()]) {
            return Ok((dir, loader));
        }

        let mut files = vec![("unfsd".to_string(), binary)];
        for lib in libs {
            let data = fs::read(&lib).context(format!("cannot read {lib}"))?;
            files.push((base_name(&lib).to_string(), data));
        }
        let mut script = format!("rm -rf {dir}.new && mkdir -p {dir}.new && cd {dir}.new");
        for (name, data) in &files {
            script += &format!(
                " && head -c {} >{}",
                data.len(),
                crate::paths::sh_quote(name)
            );
        }
        script += &format!(" && chmod 755 * && mv {dir}.new {dir}");
        let mut child = self
            .wslc
            .session(["sh", "-c", script.as_str()])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            for (_, data) in &files {
                stdin
                    .write_all(data)
                    .context("cannot copy unfsd to the runtime VM")?;
            }
        }
        if !child.wait()?.success() {
            bail!("cannot copy unfsd to the runtime VM");
        }
        Ok((dir, loader))
    }

    /// Take down what serves the share `vol` in the runtime VM, but not its
    /// volume. With `unless_used`, only if no running container uses it.
    pub fn release_drive(&self, vol: &str, unless_used: bool) {
        let used = if unless_used {
            "[ -z \"$(docker ps -q --filter \"volume=$K\")\" ] || { echo used; exit; }\n"
        } else {
            ""
        };
        let script = [
            &assign(&[("K", vol), ("T", &volume_data(vol))]),
            FUNCTIONS,
            used,
            "clear && stop && rm -f \"$E\" \"$I\" && echo down",
        ]
        .concat();
        let said = self.wslc.session_output(["bash", "-c", script.as_str()]);
        match said.as_deref().map(str::trim) {
            Some("used") => {}
            Some("down") => {
                let holder = holder_name(vol);
                if !self.wslc.quiet(["remove", "-f", holder.as_str()]) {
                    warn!("could not remove container '{holder}', which keeps the runtime VM up");
                }
            }
            _ => warn!("could not take down the server of share '{vol}' in the runtime VM"),
        }
    }
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// From `ldd`'s output: the files a program needs, and the name of the one
/// that loads it.
fn libraries(ldd: &str) -> (Vec<String>, String) {
    let mut libs = Vec::new();
    let mut loader = String::new();
    for line in ldd.lines() {
        let (name, path) = line.split_once(" => ").unwrap_or(("", line));
        let path = path.split(" (0x").next().unwrap_or("").trim();
        if !path.starts_with('/') {
            continue;
        }
        // musl's loader is its libc too, listed under both names.
        if name.is_empty() || base_name(path).starts_with("ld-") {
            loader = base_name(path).to_string();
        }
        if !libs.iter().any(|l: &String| l == path) {
            libs.push(path.to_string());
        }
    }
    (libs, loader)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libraries_from_ldd() {
        let (libs, loader) = libraries(
            "\tlinux-vdso.so.1 (0x00007c1d15869000)\n\
             \tlibtirpc.so.3 => /lib/x86_64-linux-gnu/libtirpc.so.3 (0x00007c1d1533f000)\n\
             \tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007c1d1514b000)\n\
             \t/lib64/ld-linux-x86-64.so.2 (0x00007c1d1586b000)\n",
        );
        assert_eq!(
            libs,
            [
                "/lib/x86_64-linux-gnu/libtirpc.so.3",
                "/lib/x86_64-linux-gnu/libc.so.6",
                "/lib64/ld-linux-x86-64.so.2"
            ]
        );
        assert_eq!(loader, "ld-linux-x86-64.so.2");
        let (libs, loader) = libraries(
            "\t/lib/ld-musl-x86_64.so.1 (0x7f)\n\
             \tlibtirpc.so.3 => /usr/lib/libtirpc.so.3 (0x7f)\n\
             \tlibc.musl-x86_64.so.1 => /lib/ld-musl-x86_64.so.1 (0x7f)\n",
        );
        assert_eq!(libs.len(), 2);
        assert_eq!(loader, "ld-musl-x86_64.so.1");
        // `ldd` on a static binary.
        assert_eq!(
            libraries("\tnot a dynamic executable\n"),
            (vec![], String::new())
        );
    }

    #[test]
    fn names() {
        let vol = volume_for("/mnt/c/src", false);
        assert!(vol.starts_with("wslcr_") && vol != vol_name_for("/mnt/c/src", false));
        assert_ne!(vol, volume_for("/mnt/c/src", true));
        assert_eq!(holder_name("wslcr_0123"), "wslcr-windows-0123");
    }
}
