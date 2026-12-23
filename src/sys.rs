//! Processes, ports and locks.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::ui::{Context, Result};

pub fn pid_alive(pid: i32) -> bool {
    // SAFETY: kill with signal 0 only checks that the process exists.
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

pub fn terminate(pid: i32) -> bool {
    // SAFETY: plain kill(2); pid > 0 so it never signals a group by accident.
    pid > 0 && unsafe { libc::kill(pid, libc::SIGTERM) } == 0
}

/// SIGTERM a whole process group (a process started with setsid and its children).
pub fn terminate_group(pgid: i32) -> bool {
    // SAFETY: plain kill(2) on -pgid; pgid > 1 keeps it away from init/everyone.
    pgid > 1 && unsafe { libc::kill(-pgid, libc::SIGTERM) } == 0
}

/// A process's argv, or None if it is gone (or a zombie).
pub fn cmdline(pid: i32) -> Option<Vec<String>> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if raw.is_empty() {
        return None;
    }
    let mut args: Vec<String> = raw
        .split(|&b| b == 0)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    if args.last().is_some_and(|a| a.is_empty()) {
        args.pop();
    }
    Some(args)
}

/// When a process started, in clock ticks since boot, or None if it is gone (or
/// a zombie). With its pid that tells it from any other for good, also while it
/// becomes another program: `cmdline` is empty for a moment then.
pub fn started_at(pid: i32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // After "PID (NAME)", where NAME may hold anything: the state is field 3,
    // the start time field 22.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

/// Pids of all processes, from /proc.
pub fn all_pids() -> Vec<i32> {
    fs::read_dir("/proc")
        .map(|d| {
            d.flatten()
                .filter_map(|e| e.file_name().to_str()?.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Something in this distro listens on TCP `port`. Asks the kernel instead of
/// connecting: WSL's Windows-side localhost forwarder can keep accepting on a
/// port after this distro stopped listening on it.
pub fn tcp_listening(port: u16) -> bool {
    let suffix = format!(":{port:04X}");
    ["/proc/net/tcp", "/proc/net/tcp6"].iter().any(|f| {
        fs::read_to_string(f).is_ok_and(|text| {
            text.lines().skip(1).any(|l| {
                let cols: Vec<&str> = l.split_whitespace().collect();
                cols.len() > 3 && cols[1].ends_with(&suffix) && cols[3] == "0A"
            })
        })
    })
}

/// A TCP connection to 127.0.0.1:`port` succeeds.
pub fn port_is_up(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_secs(3)).is_ok()
}

/// Poll `cond` every 100 ms until it holds or `timeout` passes.
pub fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Start `cmd` in its own session (no controlling terminal, so it survives
/// the terminal closing and Ctrl-C), with stdin from /dev/null and output
/// written to `log` (replacing what it held).
pub fn spawn_detached(cmd: &mut Command, log: &Path) -> Result<Child> {
    let out = File::create(log).context(format!("cannot write {}", log.display()))?;
    cmd.stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    Ok(cmd.spawn()?)
}

/// An exclusive advisory lock, held until dropped. The file is opened
/// close-on-exec, so neither `exec`'d wslc nor spawned servers inherit it.
pub struct Lock(#[allow(dead_code)] File);

impl Lock {
    pub fn acquire(path: &Path) -> Result<Lock> {
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .context(format!("cannot open lock {}", path.display()))?;
        loop {
            // SAFETY: flock on a valid fd we own.
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(Lock(f));
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e).context(format!("cannot lock {}", path.display()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listening_sees_our_listener() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(tcp_listening(port));
        drop(l);
        // Tests run in parallel, and another one (wslg::proxy's) can get this
        // port for its own listener as soon as it is free: wait that out.
        assert!(wait_until(Duration::from_secs(5), || !tcp_listening(port)));
    }

    #[test]
    fn start_times() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "read -r _; exec sleep 60"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let started = started_at(pid).unwrap();
        assert!(started >= started_at(std::process::id() as i32).unwrap());
        // Another program, but the same process, at every moment.
        drop(child.stdin.take());
        while !cmdline(pid).is_some_and(|a| a[0] == "sleep") {
            assert_eq!(started_at(pid), Some(started));
        }
        assert_eq!(started_at(pid), Some(started));
        // Dead, but not waited for yet.
        child.kill().unwrap();
        assert!(wait_until(Duration::from_secs(5), || started_at(pid).is_none()));
        child.wait().unwrap();
    }

    #[test]
    fn own_cmdline() {
        let args = cmdline(std::process::id() as i32).unwrap();
        assert!(!args.is_empty());
    }
}
