//! Change notifications for shares. A file watcher in a container (Vite,
//! webpack, nodemon, ...) uses inotify, which only reports what its own kernel
//! changes. Edits made in this distro reach the runtime VM over NFS, which has
//! no notifications, so the watcher never hears of them.
//!
//! Each share's server therefore has a watcher next to it, `wslc _notify`, and
//! the share's mount a replay (REPLAY) next to it in the runtime VM. The replay
//! connects to the watcher over TCP, as the mount does to the server. As long
//! as it is connected, the watcher follows the directory with inotify (skipping
//! `.git` and `node_modules`) and sends it what changes, and the replay repeats
//! that through the mount: it creates what was created here, removes what was
//! deleted, touches what was edited. The VM's kernel reports that to the
//! containers' watchers.
//!
//! None of it reaches the files, where it has happened already: the replay runs
//! with a group no one else has, which NFS sends along, and the unfsd that
//! install.sh builds only tells that group that it succeeded.
//!
//! Neither needs looking after. The watcher ends with its server. The replay
//! ends with the mount, connects again when the server comes back, and doesn't
//! keep the VM from stopping when idle.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{self, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{LOOPBACK, PORT_RANGE};
use crate::paths::sh_quote;
use crate::sys;
use crate::ui::{Context, Result};

/// Hidden subcommand that runs a share's watcher.
pub const NOTIFY_MODE: &str = "_notify";

/// Directories that aren't watched: big, and not what a dev server watches.
const SKIP_DIRS: [&str; 2] = [".git", "node_modules"];

/// How long to collect changes (a save is several) before they are sent.
const SETTLE: Duration = Duration::from_millis(100);

/// The most paths the replay gets at once.
const BATCH: usize = 500;

const MASK: u32 = libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR
    | libc::IN_DONT_FOLLOW;

/// The replay's supplementary group, and the one it also has to remove
/// something: unfsd then says that a missing name exists (see install.sh).
const GROUP: &str = "1465076803";
pub const GROUPS_GONE: &str = "1465076803,1465076804";

/// Runs in the runtime VM next to the mount `$1` of the server on port `$2`,
/// once; `$3` is the watcher's port, `$4` GROUPS_GONE. Reads NUL-terminated
/// records: what happened (`-` gone, `/` new directory, `+` new, `~` edited)
/// and the path; an empty one ends a batch. That is only replayed if a missing
/// name exists, so never on another server, or without the mount.
const REPLAY: &str = r#"exec 2>/dev/null 9>"/run/wslc-notify-$2${1//\//-}"
flock -n 9 || exit
n=0 gone=() dirs=() new=() edited=()
while grep -q " $1 nfs .*,port=$2[, ]" /proc/mounts; do
  exec 3<>"/dev/tcp/127.0.0.1/$3" && while IFS= read -r -d "" r <&3; do
    p=$1/${r:1}
    case $r in
      -*) gone+=("$p") ;;
      /*) dirs+=("$p") ;;
      +*) new+=("$p") ;;
      "~"*) edited+=("$p") ;;
      *)
        if setpriv --groups "$4" test -e "$1/.wslc-notify-$$-$((n += 1))"; then
          setpriv --groups "$4" rm -f -- "${gone[@]}"
          mkdir -- "${dirs[@]}"
          mkfifo -- "${new[@]}"
          touch -hmc -- "${edited[@]}"
          for p in "${edited[@]}"; do : >>"$p"; done
        fi
        gone=() dirs=() new=() edited=() ;;
    esac
  done
  sleep 0.5
done"#;

/// The port of the watcher of the server on `port`.
pub fn watcher_port(port: u16) -> u16 {
    port.saturating_add(PORT_RANGE)
}

/// Shell code for the runtime VM that starts the replay for the mount `$T` of
/// the server on `port`, unless it runs.
pub fn replay_snippet(port: u16) -> String {
    format!(
        "setsid -f setpriv --groups {GROUP} bash -c {} wslc-notify \"$T\" {port} {} {GROUPS_GONE} </dev/null >/dev/null 2>&1",
        sh_quote(REPLAY),
        watcher_port(port)
    )
}

/// Start the watcher of `dir`, served on `port` by the process `server`.
pub fn start(dir: &str, port: u16, server: i32, log: &Path) -> Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg(NOTIFY_MODE)
        .arg(server.to_string())
        .arg(watcher_port(port).to_string())
        .arg(dir);
    sys::spawn_detached(&mut cmd, log).map(drop)
}

/// `wslc _notify SERVER PORT DIR`: send what changes in DIR to the replay that
/// connects to PORT, until the process SERVER ends.
pub fn main(args: &[String]) -> Result<i32> {
    let (server, port, dir) = match args {
        [server, port, dir] => (server.parse::<i32>(), port.parse::<u16>(), dir),
        _ => crate::bail!("usage: wslc {NOTIFY_MODE} SERVER PORT DIR"),
    };
    let (Ok(server), Ok(port)) = (server, port) else {
        crate::bail!("SERVER and PORT must be numbers")
    };
    // SAFETY: pidfd_open returns a new descriptor, or -1.
    let server = own(unsafe { libc::syscall(libc::SYS_pidfd_open, server, 0) } as RawFd)
        .context("the server is gone")?;
    // The watcher of the server that this one replaces may still have it.
    let mut listener = TcpListener::bind((LOOPBACK, port));
    sys::wait_until(Duration::from_secs(5), || {
        if listener.is_err() {
            listener = TcpListener::bind((LOOPBACK, port));
        }
        listener.is_ok()
    });
    let listener = listener.context(format!("cannot listen on {LOOPBACK}:{port}"))?;
    while !ready([&server, &listener], None)[0] {
        let (replay, _) = listener.accept()?;
        let root = PathBuf::from(dir);
        thread::spawn(move || {
            use io::ErrorKind::{BrokenPipe, ConnectionReset, NotFound};
            match follow(&root, replay) {
                Err(e) if !matches!(e.kind(), BrokenPipe | ConnectionReset | NotFound) => {
                    eprintln!("cannot watch {}: {e}", root.display());
                }
                _ => {}
            }
        });
    }
    Ok(0)
}

/// Send what changes in `root` to `replay`, until either is gone.
fn follow(root: &Path, mut replay: TcpStream) -> io::Result<()> {
    let mut tree = Tree::new(root)?;
    loop {
        if ready([&replay, &tree.inotify], None)[0] {
            return Ok(());
        }
        let mut changed = Changes::new();
        let until = Instant::now() + SETTLE;
        loop {
            tree.read(&mut changed)?;
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || !ready([&tree.inotify], Some(left))[0] {
                break;
            }
        }
        replay.write_all(&records(root, &changed))?;
    }
}

/// Take ownership of a descriptor that a system call returned.
fn own(fd: RawFd) -> io::Result<OwnedFd> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a new, valid descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Wait (None: as long as it takes) until one of `fds` can be read or was
/// closed by its other end, and tell which.
fn ready<const N: usize>(fds: [&dyn AsRawFd; N], timeout: Option<Duration>) -> [bool; N] {
    let mut polled = fds.map(|f| libc::pollfd {
        fd: f.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    let ms = timeout.map_or(-1, |t| t.as_millis() as i32);
    // SAFETY: N valid pollfds.
    while unsafe { libc::poll(polled.as_mut_ptr(), N as libc::nfds_t, ms) } < 0
        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
    {}
    polled.map(|p| p.revents != 0)
}

/// Changed paths, relative to the root, and whether something new came there.
type Changes = BTreeMap<PathBuf, bool>;

/// `changed` as REPLAY reads it, from what is there now.
fn records(root: &Path, changed: &Changes) -> Vec<u8> {
    let mut out = Vec::new();
    let mut record = |what: &str, path: &Path| {
        out.extend_from_slice(what.as_bytes());
        out.extend_from_slice(path.as_os_str().as_bytes());
        out.push(0);
    };
    for (i, (path, new)) in changed.iter().enumerate() {
        match fs::symlink_metadata(root.join(path)).map(|m| m.file_type()) {
            Err(_) => record("-", path),
            Ok(t) if t.is_dir() && *new => record("/", path),
            Ok(t) => {
                if *new {
                    record("+", path);
                }
                // Not through a symlink, nor a FIFO, which would wait.
                if t.is_file() || t.is_dir() {
                    record("~", path);
                }
            }
        }
        if (i + 1) % BATCH == 0 || i + 1 == changed.len() {
            record("", Path::new(""));
        }
    }
    out
}

/// inotify on a directory tree.
struct Tree {
    inotify: OwnedFd,
    root: PathBuf,
    /// Watch descriptor -> directory, relative to the root.
    dirs: HashMap<i32, PathBuf>,
}

impl Tree {
    fn new(root: &Path) -> io::Result<Tree> {
        let mut tree = Tree {
            // SAFETY: inotify_init1 returns a new descriptor, or -1.
            inotify: own(unsafe { libc::inotify_init1(libc::IN_CLOEXEC) })?,
            root: root.to_path_buf(),
            dirs: HashMap::new(),
        };
        tree.add(Path::new(""))?;
        Ok(tree)
    }

    /// Watch the directory `rel` and those under it.
    fn add(&mut self, rel: &Path) -> io::Result<()> {
        let path = self.root.join(rel);
        let name = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: a valid inotify descriptor and NUL-terminated path.
        let wd = unsafe { libc::inotify_add_watch(self.inotify.as_raw_fd(), name.as_ptr(), MASK) };
        if wd < 0 {
            return Err(io::Error::last_os_error());
        }
        self.dirs.insert(wd, rel.to_path_buf());
        for entry in fs::read_dir(&path)?.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                self.add_new(&rel.join(entry.file_name()));
            }
        }
        Ok(())
    }

    /// `add`, unless it is to be skipped or is gone already.
    fn add_new(&mut self, rel: &Path) {
        if SKIP_DIRS.iter().any(|s| rel.ends_with(s)) {
            return;
        }
        match self.add(rel) {
            Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => eprintln!(
                "not watching {}: fs.inotify.max_user_watches is reached",
                rel.display()
            ),
            _ => {}
        }
    }

    /// Read the events there are, and add what they change to `changed`. Fails
    /// once the root is gone.
    fn read(&mut self, changed: &mut Changes) -> io::Result<()> {
        const HEADER: usize = std::mem::size_of::<libc::inotify_event>();
        let mut buf = [0u8; 64 * 1024];
        // SAFETY: reading into a buffer we own, of its length.
        let len =
            unsafe { libc::read(self.inotify.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        let mut events = &buf[..usize::try_from(len).map_err(|_| io::Error::last_os_error())?];
        while events.len() >= HEADER {
            // SAFETY: the kernel wrote a whole event here, maybe unaligned.
            let ev: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(events.as_ptr().cast()) };
            let (event, rest) = events.split_at(HEADER + ev.len as usize);
            events = rest;
            let name = event[HEADER..].split(|&b| b == 0).next().unwrap_or(&[]);
            self.event(ev.wd, ev.mask, OsStr::from_bytes(name), changed)?;
        }
        Ok(())
    }

    fn event(&mut self, wd: i32, mask: u32, name: &OsStr, changed: &mut Changes) -> io::Result<()> {
        if mask & libc::IN_Q_OVERFLOW != 0 {
            // Some were lost: at least have the root looked at again.
            changed.entry(PathBuf::new()).or_default();
        }
        let Some(dir) = self.dirs.get(&wd) else {
            return Ok(());
        };
        if mask & (libc::IN_IGNORED | libc::IN_MOVE_SELF) != 0 {
            if dir.as_os_str().is_empty() {
                return Err(io::ErrorKind::NotFound.into());
            }
            if mask & libc::IN_IGNORED != 0 {
                self.dirs.remove(&wd);
            }
        } else if !name.is_empty() {
            let path = dir.join(name);
            let new = mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0;
            if new && mask & libc::IN_ISDIR != 0 {
                self.add_new(&path);
            }
            *changed.entry(path).or_default() |= new;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::make_temp_dir;

    /// What the replay is sent after `ops`, NULs as spaces.
    fn sent(tree: &mut Tree, ops: impl FnOnce(&Path)) -> String {
        ops(&tree.root);
        let mut changed = Changes::new();
        while ready([&tree.inotify], Some(SETTLE))[0] {
            tree.read(&mut changed).unwrap();
        }
        let out = String::from_utf8(records(&tree.root, &changed)).unwrap();
        out.replace('\0', " ")
    }

    #[test]
    fn a_tree_is_followed() {
        let root = make_temp_dir("wslc-remote-notify").unwrap();
        for d in ["src/old", "node_modules/pkg", ".git"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        for f in ["src/a", "src/gone"] {
            fs::write(root.join(f), "x").unwrap();
        }
        let mut tree = Tree::new(&root).unwrap();

        let got = sent(&mut tree, |r| {
            fs::write(r.join("src/a"), "a").unwrap();
            fs::remove_file(r.join("src/gone")).unwrap();
            fs::remove_dir(r.join("src/old")).unwrap();
            fs::write(r.join("node_modules/pkg/x"), "x").unwrap();
            fs::write(r.join(".git/index"), "x").unwrap();
        });
        assert_eq!(got, "~src/a -src/gone -src/old  ");

        // A new directory is followed from then on.
        let got = sent(&mut tree, |r| fs::create_dir(r.join("src/new")).unwrap());
        assert_eq!(got, "/src/new  ");
        let got = sent(&mut tree, |r| fs::write(r.join("src/new/b"), "b").unwrap());
        assert_eq!(got, "+src/new/b ~src/new/b  ");

        // A save by way of another file, and a link, which isn't followed.
        let got = sent(&mut tree, |r| {
            fs::write(r.join("src/a.tmp"), "a2").unwrap();
            fs::rename(r.join("src/a.tmp"), r.join("src/a")).unwrap();
            std::os::unix::fs::symlink("/etc/hosts", r.join("src/link")).unwrap();
        });
        assert_eq!(got, "+src/a ~src/a -src/a.tmp +src/link  ");

        fs::remove_dir_all(&root).unwrap();
        let mut changed = Changes::new();
        while tree.read(&mut changed).is_ok() {}
    }

    #[test]
    fn many_changes_are_sent_in_batches() {
        let changed = (0..BATCH + 1).map(|i| (PathBuf::from(format!("{i}")), false));
        let out = records(Path::new("/nonexistent"), &changed.collect());
        assert_eq!(out.windows(2).filter(|w| w == b"\0\0").count(), 2);
        assert!(records(Path::new("/"), &Changes::new()).is_empty());
    }
}
