//! The userspace NFS server (UNFS3's `unfsd`, patched) and how the runtime VM
//! mounts it.

use std::fmt::Display;
use std::fs;
use std::path::Path;
use std::process::{Child, Command};

use crate::config::{Config, LOOPBACK, PORT_RANGE};
use crate::state::Store;
use crate::sys;
use crate::ui::{Context, Result};

/// Mount options for the runtime VM. Used with `mount -i`, which skips
/// /sbin/mount.nfs (it can hang on a portmapper probe over forwarded
/// loopback). `hard`, not `soft`: when the loopback connection stalls, `soft`
/// fails I/O after its retries, which let a parallel build truncate files in
/// the distro; `hard` waits for the server (a stuck process can still be
/// killed, and `umount -f` still aborts it).
pub fn mount_opts(addr: &str, port: impl Display) -> String {
    format!(
        "vers=3,addr={addr},port={port},mountport={port},mountvers=3,mountproto=tcp,proto=tcp,nolock,hard,timeo=600,retrans=3"
    )
}

/// Shell code for the runtime VM that waits (up to ~10 s) until it can connect
/// to LOOPBACK:port. WSL's localhost forwarding only picks up a newly
/// listening port after a moment (~1 s).
pub fn reach_snippet(port: u16) -> String {
    format!(
        "i=0; until timeout 1 sh -c 'exec 3<>/dev/tcp/{LOOPBACK}/{port}' 2>/dev/null; do i=$((i+1)); [ $i -ge 40 ] && exit 1; sleep 0.25; done"
    )
}

/// Shell test for the runtime VM, with `$T` set to a volume's backing store:
/// its NFS mount is from the server on `port` and reaches the directory whose
/// inode is `ino`. A directory that was removed and created again (say, by a
/// fresh clone) leaves the mount with a stale handle on the old one. It may
/// even get the old inode number back; `--cached=never` asks the server, which
/// then rejects the stale handle, rather than the client's attribute cache.
/// `timeout` guards against a server that is gone, which a `hard` mount waits
/// for.
pub fn mount_test(port: u16, ino: u64) -> String {
    format!(
        "grep -q \" $T nfs [^ ]*,port={port}[, ]\" /proc/mounts && [ \"$(timeout 5 stat --cached=never -c %i \"$T/.\" 2>/dev/null)\" = {ino} ]"
    )
}

/// A `/proc/mounts` line of the runtime VM: the wslc volume whose backing store
/// it NFS-mounts, and the server port it uses.
pub fn volume_mount(line: &str) -> Option<(&str, u16)> {
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.len() < 4 || f[2] != "nfs" {
        return None;
    }
    let vol = f[1]
        .strip_prefix("/var/lib/docker/volumes/")?
        .strip_suffix("/_data")?;
    let port = f[3]
        .split(',')
        .find_map(|o| o.strip_prefix("port="))?
        .parse()
        .ok()?;
    Some((vol, port))
}

/// Stable per-share key, also used as the wslc volume name. The read-only flag
/// is folded into the hash so read-only and read-write shares of one
/// directory get distinct volumes and servers (distinct export modes).
pub fn vol_name_for(dir: &str, ro: bool) -> String {
    let mut key = dir.as_bytes().to_vec();
    if ro {
        key.extend_from_slice(b"\x1fro");
    }
    let hex = sha1_smol::Sha1::from(&key).digest().to_string();
    format!("wslcr_{}", &hex[..12])
}

fn exports_line(dir: &str, ro: bool) -> Result<String> {
    // unfsd reads a double-quoted path verbatim but has no escapes.
    if dir.contains(['"', '\n']) {
        crate::bail!(
            "cannot share {dir:?}: unfsd can't export a path containing '\"' or a newline"
        );
    }
    // Pinned to the loopback client, the only address the runtime VM reaches us
    // on. `rw` keeps no_root_squash so dockerd's volume-init chown/chmod
    // succeeds (applied as the invoking user, see -s); `insecure` permits the
    // VM's unprivileged source port.
    let opts = if ro {
        "ro,insecure"
    } else {
        "rw,no_root_squash,insecure"
    };
    Ok(format!("\"{dir}\" {LOOPBACK}({opts})\n"))
}

/// Start unfsd serving `dir` on LOOPBACK:port.
///
/// `-s` single-user (all I/O as the invoking user), `-p` never register with
/// rpcbind (that can wedge across WSL localhost forwarding), `-t` TCP only,
/// `-d` stay in the foreground, and one port for NFS and MOUNT.
pub fn start_unfsd(
    unfsd: &Path,
    exports: &Path,
    log: &Path,
    dir: &str,
    port: u16,
    ro: bool,
) -> Result<Child> {
    fs::write(exports, exports_line(dir, ro)?)
        .context(format!("cannot write {}", exports.display()))?;
    let port = port.to_string();
    let mut cmd = Command::new(unfsd);
    cmd.args([
        "-s", "-p", "-t", "-d", "-l", LOOPBACK, "-n", &port, "-m", &port, "-e",
    ])
    .arg(exports);
    sys::spawn_detached(&mut cmd, log).context(format!("cannot start {}", unfsd.display()))
}

/// The server runs the unfsd binary in use now, not one an older wslc-remote
/// started (possibly a stock unfsd, which empties files).
pub fn server_current(cfg: &Config, pid: i32) -> bool {
    let Some(want) = cfg.unfsd_path().and_then(|p| p.canonicalize().ok()) else {
        return false;
    };
    fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| exe == want)
}

/// A free port: not reserved by one of our shares, and not in use.
pub fn alloc_port(cfg: &Config, store: &Store) -> Result<u16> {
    unused_port(cfg, store, |p| !sys::port_is_up(p))
}

/// The first port of ours that no share has, and that is `free`.
pub fn unused_port(cfg: &Config, store: &Store, free: impl Fn(u16) -> bool) -> Result<u16> {
    let base = cfg.base_port()?;
    let used = store.used_ports();
    let last = base + (PORT_RANGE - 1);
    (base..=last)
        .find(|p| !used.contains(p) && free(*p))
        .ok_or_else(|| crate::ui::Error(format!("no free port in range {base}-{last}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Same names as `printf '%s' KEY | sha1sum | cut -c1-12` in the bash version.
    #[test]
    fn volume_names_match_bash() {
        assert_eq!(vol_name_for("/home/me/proj", false), "wslcr_bcb8507c92f3");
        assert_eq!(vol_name_for("/home/me/proj", true), "wslcr_c0e6c4eaa071");
        assert_eq!(
            vol_name_for("/home/craig/dev/copilot/wslg-wslc-access/demo/app", true),
            "wslcr_2e1bf6f9c7a0"
        );
    }

    #[test]
    fn volume_mounts() {
        let line = ":/home/me/my\\040dir /var/lib/docker/volumes/wslcr_bcb8507c92f3/_data nfs rw,relatime,vers=3,rsize=1048576,hard,proto=tcp,timeo=600,retrans=3,sec=sys,mountaddr=127.0.0.1,mountvers=3,mountport=12050,mountproto=tcp,local_lock=all,addr=127.0.0.1,port=12049 0 0";
        assert_eq!(volume_mount(line), Some(("wslcr_bcb8507c92f3", 12049)));
        for other in [
            "overlay /var/lib/docker/overlay2/x/merged overlay rw 0 0",
            ":/d /mnt/elsewhere nfs rw,port=12049 0 0",
            ":/d /var/lib/docker/volumes/v/_data nfs rw,mountport=1 0 0",
            "",
        ] {
            assert_eq!(volume_mount(other), None, "{other}");
        }
    }

    #[test]
    fn exports() {
        assert_eq!(
            exports_line("/a b", false).unwrap(),
            "\"/a b\" 127.0.0.1(rw,no_root_squash,insecure)\n"
        );
        assert_eq!(
            exports_line("/d", true).unwrap(),
            "\"/d\" 127.0.0.1(ro,insecure)\n"
        );
        assert!(exports_line("/a\"b", false).is_err());
    }
}
