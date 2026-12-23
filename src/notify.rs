//! Change notifications for shares. A file watcher in a container (Vite,
//! webpack, nodemon, ...) uses inotify, and inotify in the runtime VM never
//! hears about edits made in this distro: the VM's kernel only reports what
//! it changes itself, and NFS carries no change notifications (nor does
//! wslc's own virtiofs share). With docker in this distro, containers and
//! files shared one kernel, so watchers worked without polling.
//!
//! So each share gets a watcher here: a detached `wslc _notify KEY DIR` that
//! follows DIR with inotify (skipping `.git` and `node_modules`) and repeats
//! each change in the runtime VM, through the share's NFS mount (REPLAY): it
//! creates what was created here, removes what was deleted, sets the mtime of
//! what was edited. The VM's kernel reports each to the containers' watchers
//! as what it is (IN_CREATE, IN_DELETE, IN_MODIFY).
//!
//! The change is made already, so none of that may reach the files. REPLAY
//! runs with a supplementary group no one else has (NOTIFY_GROUP), which NFS
//! sends along with every request, and the unfsd install.sh builds answers it
//! as if it had done what was asked, without touching anything. It refuses to
//! when that would mislead: to remove what is there again, or to report an
//! edit a container made itself. REPLAY first makes sure that it talks to such
//! an unfsd: only that one says that a name that doesn't exist does.
//!
//! A watcher runs while a running container uses its share. REPLAY keeps an
//! open `wslc.exe system session run`, which keeps the runtime VM up, so it
//! checks that and ends once none does; the watcher ends with it. Until then
//! nothing asks the VM anything, as that would start it. `run`, `start` and
//! `restart` start the watcher before the container, and are waited for: they
//! may have an image to pull first (`Notifier::ensure`).
//!
//! No inotify here hears of a change made from Windows to a directory on a
//! Windows drive, not even this distro's. So for a share of one (see `drive`),
//! Windows PowerShell's FileSystemWatcher tells what changed (WATCH), and the
//! share is taken down when its watcher ends. The rest is the same.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::compat;
use crate::config::Config;
use crate::share::{volume_data, Shares};
use crate::state::Store;
use crate::sys::{self, Lock};
use crate::ui::{Context, Result};
use crate::wslc::Wslc;
use crate::{bail, log};

/// Hidden subcommand that runs one share's watcher.
pub const NOTIFY_MODE: &str = "_notify";

/// Directories that are never watched: big, and not what a dev server
/// watches. Changes in them aren't replayed.
const SKIP_DIRS: &[&str] = &[".git", "node_modules"];

/// How long a burst of events (an editor's save is several) may take before
/// it is sent.
const SETTLE: Duration = Duration::from_millis(100);

/// What a directory watch reports.
const MASK: u32 = libc::IN_MODIFY
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR
    | libc::IN_DONT_FOLLOW;

/// The supplementary group that tells unfsd a request is REPLAY's, and the
/// one that says that the name it is about was a directory's (install.sh).
pub const NOTIFY_GROUP: &str = "1465076803";
const NOTIFY_DIR_GROUP: &str = "1465076804";

/// Names the socket through which Windows programs are started.
const INTEROP: &str = "WSL_INTEROP";

/// Windows PowerShell, after `$dir = '...'`: a line `OP PATH` for each change
/// in $dir, with REPLAY's OPs and PATH relative to it, and an empty line when
/// changes were lost. (What was deleted may have been a directory: it doesn't
/// say.) `!` is its last, when it can't watch $dir any more. It ends when its
/// stdin does: interop passes no signal on to a Windows program.
const WATCH: &str = r#"$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = New-Object Text.UTF8Encoding $false
$w = New-Object IO.FileSystemWatcher $dir
$w.IncludeSubdirectories = $true
$w.InternalBufferSize = 65536
$w.NotifyFilter = [IO.NotifyFilters]'FileName, DirectoryName, LastWrite, Size'
'Changed', 'Created', 'Deleted', 'Renamed', 'Error' | ForEach-Object { Register-ObjectEvent $w $_ -SourceIdentifier $_ | Out-Null }
$w.EnableRaisingEvents = $true
$end = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
while (-not $end.IsCompleted) {
  $e = Wait-Event -Timeout 1
  if (-not $e) { continue }
  $a = $e.SourceEventArgs
  $isDir = $a.FullPath -and [IO.Directory]::Exists($a.FullPath)
  $lines = switch ($e.SourceIdentifier) {
    'Changed' { if (-not $isDir) { "~ $($a.Name)" } }
    'Created' { if ($isDir) { "+/ $($a.Name)" } else { "+ $($a.Name)" } }
    'Deleted' { "- $($a.Name)" }
    'Renamed' { "- $($a.OldName)"; if ($isDir) { "+/ $($a.Name)" } else { "> $($a.Name)" } }
    'Error' { '' }
  }
  if ($e.SourceIdentifier -eq 'Error') {
    try { $w.EnableRaisingEvents = $false; $w.EnableRaisingEvents = $true } catch { $lines = '!' }
  }
  try { foreach ($l in $lines) { [Console]::Out.WriteLine($l) }; [Console]::Out.Flush() } catch { exit 1 }
  if ($lines -eq '!') { exit 1 }
  Remove-Event -EventIdentifier $e.EventIdentifier
}"#;

/// The least time between two starts of WATCH: one that keeps failing is
/// given up.
const RESTART: Duration = Duration::from_secs(10);

/// How often a watcher looks whether the commands it waits for still run.
const WAIT: Duration = Duration::from_secs(1);

/// How long after a watcher found that nothing uses its share `exec` leaves
/// it at that, rather than start one to look again.
const LOOK_AGAIN: Duration = Duration::from_secs(60);

/// Runs in the runtime VM as NOTIFY_GROUP, for the share volume `$1`, whose
/// mount is `$2`; `$3` is NOTIFY_GROUP with NOTIFY_DIR_GROUP. Reads batches of
/// `OP\0PATH\0` records from stdin. OP is `+` (created), `-` (deleted), either
/// with a `/` for a directory, `>` (moved here), `~` (edited), `!` (look at
/// this directory again) or `.`, the end of the batch.
///
/// Each batch starts with a look for a name that doesn't exist: only the unfsd
/// that knows REPLAY says that it does, and with any other nothing is done.
/// The same look in a deleted name's directory makes the VM ask unfsd what is
/// there now. Ends when no running container has used the volume for a while,
/// and says so with an empty line.
const REPLAY: &str = r#"trap echo EXIT
used() { [ -n "$(docker ps -q --filter "volume=$1")" ]; }
used "$1" || exit 0
exec 3>&2 2>/dev/null
n=0 idle=0 known= new=() edited=()
look() { [ -e "$1/.wslc-remote-notify-$$-$((n += 1))" ]; }
flush() {
  [ ${#new[@]} = 0 ] || mkfifo -- "${new[@]}"
  # One by one, those a container wrote itself, which unfsd refuses to report,
  # are left alone; many at once is much faster.
  if [ ${#edited[@]} -le 20 ]; then
    for p in "${edited[@]}"; do touch -hmc -- "$p" && : >>"$p"; done
  else
    touch -hmc -- "${edited[@]}"
    for p in "${edited[@]}"; do : >>"$p"; done
  fi
  new=() edited=()
}
while :; do
  IFS= read -r -d "" -t 10 op
  case $? in
    0) IFS= read -r -d "" p || exit 0 ;;
    1) exit 0 ;;
    *) if used "$1"; then idle=0; else [ $((idle += 1)) -lt 2 ] || exit 0; fi; continue ;;
  esac
  if [ -z "$known" ]; then
    if look "$2"; then known=yes; else
      known=no
      [ -n "$told" ] || echo "this unfsd doesn't know change notifications: run install.sh again" >&3
      told=1
    fi
  fi
  [ "$op" != . ] || { flush; known=; continue; }
  [ $known = yes ] || continue
  p=$2/$p d=$2
  case $p in "$2"/*/*) d=${p%/*} ;; esac
  case $op in
    -) look "$d" && { unlink -- "$p" || chmod 755 -- "$d"; } ;;
    -/) look "$d" && { setpriv --groups "$3" rmdir -- "$p" || chmod 755 -- "$d"; } ;;
    +/) flush; mkdir -- "$p" ;;
    +) new+=("$p") ;;
    ">") mkfifo -- "$p" || touch -hmc -- "$p" ;;
    "~") edited+=("$p"); [ ${#edited[@]} -lt 500 ] || flush ;;
    "!") chmod 755 -- "$p" ;;
  esac
done"#;

/// What happened to a path since it was last replayed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Change {
    /// It wasn't there before.
    new: bool,
    /// It was created, or moved here (over what was there, maybe).
    created: bool,
    /// It was written to.
    edited: bool,
    /// It is, or was, a directory.
    dir: bool,
    /// It isn't there any more.
    gone: bool,
}

/// Changed paths, relative to the root ("" when events were lost).
type Changes = BTreeMap<PathBuf, Change>;

/// Add what happened to `path` to what already did.
fn note(changed: &mut Changes, path: PathBuf, change: Change) {
    let all = changed.entry(path).or_insert(change);
    all.created |= change.created;
    all.edited |= change.edited;
    all.dir = change.dir;
    all.gone = change.gone;
}

/// What a watcher's threads tell it.
enum Event {
    Changed(Changes),
    /// The watched directory went away.
    Gone,
    /// REPLAY ended.
    Ended,
}

fn skipped(name: &OsStr) -> bool {
    SKIP_DIRS.iter().any(|s| name == OsStr::new(s))
}

/// The shares' watchers, tracked by pid files next to the share state.
pub struct Notifier<'a> {
    pub store: &'a Store,
    pub enabled: bool,
}

impl Notifier<'_> {
    /// The pid of the share's running watcher. Its command line is checked
    /// too, so a recycled pid is never mistaken for (and killed as) it.
    pub fn alive(&self, key: &str) -> Option<i32> {
        let pid: i32 = fs::read_to_string(self.store.notify_pid_path(key))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let args = sys::cmdline(pid)?;
        (args.get(1).map(String::as_str) == Some(NOTIFY_MODE)
            && args.get(2).map(String::as_str) == Some(key))
        .then_some(pid)
    }

    /// Start the watcher of the share `key` (serving `dir`) unless it runs.
    /// `wanted` if this command is about to start a container that uses the
    /// share: the watcher waits for it, that is for this process, which goes
    /// on as wslc.exe. Otherwise one that uses it may run already. A failure
    /// is a warning: the share works without it.
    pub fn ensure(&self, key: &str, dir: &str, wanted: bool) {
        if !self.enabled {
            return;
        }
        if wanted {
            let pids = self.store.notify_wanted_path(key);
            let pid = std::process::id();
            let started = i32::try_from(pid).ok().and_then(sys::started_at);
            let line = format!("{pid} {}\n", started.unwrap_or_default());
            let noted = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(pids)
                .and_then(|mut f| f.write_all(line.as_bytes()));
            if let Err(e) = noted {
                crate::warn!("cannot watch {dir} for changes: {e}");
                return;
            }
        }
        if self.alive(key).is_some() || (!wanted && self.looked_lately(key)) {
            return;
        }
        let started = std::env::current_exe()
            .map_err(crate::ui::Error::from)
            .and_then(|exe| {
                sys::spawn_detached(
                    Command::new(exe).arg(NOTIFY_MODE).arg(key).arg(dir),
                    &self.store.notify_log_path(key),
                )
            })
            .and_then(|child| {
                fs::write(self.store.notify_pid_path(key), format!("{}\n", child.id()))
                    .context("cannot record the watcher")
            });
        match started {
            Ok(()) if wanted => log!("watching {dir} to pass its changes on to containers"),
            Ok(()) => {}
            Err(e) => crate::warn!("cannot watch {dir} for changes: {e}"),
        }
    }

    /// The last watcher found, a moment ago, that nothing uses the share. (One
    /// that was stopped leaves its pid file.)
    fn looked_lately(&self, key: &str) -> bool {
        if self.store.notify_pid_path(key).exists() {
            return false;
        }
        fs::metadata(self.store.notify_log_path(key))
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|e| e < LOOK_AGAIN))
    }

    /// A command that is about to start a container that uses the share, or
    /// that runs it in the foreground, is still there.
    fn wanted(&self, key: &str) -> bool {
        let path = self.store.notify_wanted_path(key);
        let wanted = fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (pid, started) = l.split_once(' ')?;
                Some((pid.parse().ok()?, started.parse().ok()?))
            })
            .any(|(pid, started)| sys::started_at(pid) == Some(started));
        if !wanted {
            let _ = fs::remove_file(path);
        }
        wanted
    }

    /// Stop the share's watcher, if it runs.
    pub fn stop(&self, key: &str) {
        if let Some(pid) = self.alive(key) {
            // It leads its own process group, with its `wslc.exe` in it.
            if !sys::terminate_group(pid) {
                sys::terminate(pid);
            }
        }
        let _ = fs::remove_file(self.store.notify_pid_path(key));
        let _ = fs::remove_file(self.store.notify_wanted_path(key));
    }
}

/// inotify on a directory tree.
struct Tree {
    fd: OwnedFd,
    root: PathBuf,
    /// Watch descriptor -> directory, relative to the root ("" for the root).
    dirs: HashMap<i32, PathBuf>,
}

impl Tree {
    fn new(root: &Path) -> io::Result<Tree> {
        // SAFETY: inotify_init1 returns a new fd, or -1.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut tree = Tree {
            // SAFETY: fd is a valid descriptor we own.
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            root: root.to_path_buf(),
            dirs: HashMap::new(),
        };
        if !tree.add(Path::new("")) {
            return Err(io::Error::last_os_error());
        }
        Ok(tree)
    }

    /// Watch the directory `rel` and those under it (but not SKIP_DIRS, nor
    /// through symlinks). False if `rel` itself can't be watched.
    fn add(&mut self, rel: &Path) -> bool {
        let path = self.root.join(rel);
        let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: a valid inotify fd and NUL-terminated path.
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c.as_ptr(), MASK) };
        if wd < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENOSPC) {
                eprintln!("cannot watch {}: the inotify watch limit is reached (fs.inotify.max_user_watches)", path.display());
            }
            return false;
        }
        self.dirs.insert(wd, rel.to_path_buf());
        for entry in fs::read_dir(&path).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) && !skipped(&entry.file_name()) {
                self.add(&rel.join(entry.file_name()));
            }
        }
        true
    }

    /// Wait up to `timeout` (None: as long as it takes) for events, and add
    /// the paths they change, relative to the root, to `changed`. False once
    /// the root is gone.
    fn read(&mut self, timeout: Option<Duration>, changed: &mut Changes) -> bool {
        let mut pfd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.map_or(-1, |t| i32::try_from(t.as_millis()).unwrap_or(i32::MAX));
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut pfd, 1, ms) } <= 0 {
            return true;
        }
        let mut buf = vec![0u8; 64 * 1024];
        // SAFETY: reading into a buffer we own, of its length.
        let len = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        let Ok(len) = usize::try_from(len) else {
            return true;
        };
        let header = std::mem::size_of::<libc::inotify_event>();
        let mut at = 0;
        while at + header <= len {
            // SAFETY: the kernel wrote a whole event at `at`; it may be unaligned.
            let ev: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(buf[at..].as_ptr().cast()) };
            let name = &buf[at + header..(at + header + ev.len as usize).min(len)];
            let name = OsStr::from_bytes(name.split(|&b| b == 0).next().unwrap_or(&[]));
            at += header + ev.len as usize;
            if !self.event(ev.wd, ev.mask, name, changed) {
                return false;
            }
        }
        true
    }

    /// One event. False once the root is gone.
    fn event(&mut self, wd: i32, mask: u32, name: &OsStr, changed: &mut Changes) -> bool {
        if mask & libc::IN_Q_OVERFLOW != 0 {
            // Events were lost: at least the root's watchers look again.
            changed.entry(PathBuf::new()).or_default();
            return true;
        }
        let Some(dir) = self.dirs.get(&wd).cloned() else {
            return true;
        };
        let is_root = dir.as_os_str().is_empty();
        if mask & libc::IN_IGNORED != 0 {
            self.dirs.remove(&wd);
            return !is_root;
        }
        if mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
            return !is_root;
        }
        if name.is_empty() || (mask & libc::IN_ISDIR != 0 && skipped(name)) {
            return true;
        }
        let path = dir.join(name);
        let is_dir = mask & libc::IN_ISDIR != 0;
        let created = mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0;
        if created && is_dir {
            self.add(&path);
        }
        let change = Change {
            new: created,
            created,
            edited: mask & libc::IN_MODIFY != 0,
            dir: is_dir,
            gone: mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0,
        };
        note(changed, path, change);
        true
    }
}

/// The batch that replays `changed`, as REPLAY reads it: what is gone first,
/// then what is there, a directory before what is in it.
fn records(changed: &Changes) -> Vec<u8> {
    let mut gone = Vec::new();
    let mut there = Vec::new();
    for (rel, change) in changed {
        let name = rel.as_os_str();
        match change {
            _ if name.is_empty() => record(&mut there, "!", OsStr::new(".")),
            // It came and went between two replays: no one saw it.
            Change {
                gone: true,
                new: true,
                ..
            } => {}
            Change {
                gone: true, dir, ..
            } => {
                record(&mut gone, if *dir { "-/" } else { "-" }, name);
            }
            Change { dir: true, .. } => record(&mut there, "+/", name),
            Change { edited: false, .. } => record(&mut there, ">", name),
            Change { created, .. } => {
                if *created {
                    record(&mut there, "+", name);
                }
                record(&mut there, "~", name);
            }
        }
    }
    gone.extend(there);
    record(&mut gone, ".", OsStr::new(""));
    gone
}

fn record(out: &mut Vec<u8>, op: &str, path: &OsStr) {
    for field in [op.as_bytes(), path.as_bytes()] {
        out.extend_from_slice(field);
        out.push(0);
    }
}

/// REPLAY for one share volume, running in the runtime VM.
struct Replay {
    child: Child,
}

impl Replay {
    /// Start it; `events` hears of its end.
    fn start(wslc: &Wslc, vol: &str, events: mpsc::Sender<Event>) -> Result<Replay> {
        let mut child = wslc
            .session([
                "setpriv",
                "--groups",
                NOTIFY_GROUP,
                "bash",
                "-c",
                REPLAY,
                "bash",
                vol,
                &volume_data(vol),
                &format!("{NOTIFY_GROUP},{NOTIFY_DIR_GROUP}"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("cannot start the replay in the runtime VM")?;
        // Its last line, or the end of its output. (Interop keeps that open
        // until its stdin is closed, so the line comes first.)
        let out = child.stdout.take();
        thread::spawn(move || {
            if let Some(mut out) = out {
                let _ = out.read(&mut [0]);
            }
            let _ = events.send(Event::Ended);
        });
        Ok(Replay { child })
    }

    /// If it can't take them, it is ending.
    fn send(&mut self, records: &[u8]) {
        if let Some(stdin) = &mut self.child.stdin {
            let _ = stdin.write_all(records).and_then(|_| stdin.flush());
        }
    }
}

/// The rights (integrity level) that Windows programs get when they are started
/// through the interop socket `interop`. None if that can't be told in time.
fn windows_rights(interop: &Path) -> Option<String> {
    let whoami = r"%SystemRoot%\System32\whoami.exe";
    let out = Command::new("timeout")
        .args(["5", "cmd.exe", "/d", "/c", whoami, "/groups"])
        .env(INTEROP, interop)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let out = String::from_utf8_lossy(&out.stdout);
    let (_, level) = out.split_once("S-1-16-")?;
    Some(level.chars().take_while(char::is_ascii_digit).collect())
}

/// Go on when the terminal closes. The Windows programs started from it are
/// served by its wsl.exe, and cut off with that: REPLAY ends, and a call that
/// is under way never returns. Those started through init's interop socket
/// last as long as the distro. Its rights are those WSL was started with, and
/// wslc keeps a session of its own for administrators, so it is of no use if
/// this terminal's are others.
fn outlive_terminal() {
    let Some(own) = std::env::var_os(INTEROP).map(PathBuf::from) else {
        return;
    };
    let init = own.with_file_name("1_interop");
    if !init.exists() {
        return;
    }
    match (windows_rights(&own), windows_rights(&init)) {
        (Some(own), Some(init)) if own != init => eprintln!(
            "WSL was started with other rights than this terminal's: changes are passed on until it closes"
        ),
        _ => std::env::set_var(INTEROP, init),
    }
}

/// Tell of the changes in `dir`, whose Windows path is `win`, as WATCH sees
/// them. Returns when it can't any more.
fn watch_windows(dir: &str, win: &str, events: &mpsc::Sender<Event>) {
    let script = format!("$dir = '{}'\n{WATCH}", win.replace('\'', "''"));
    let tell = |path: PathBuf, change: Change| {
        events.send(Event::Changed(Changes::from([(path, change)])))
    };
    loop {
        let started = Instant::now();
        let watch = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand"])
            .arg(encoded_command(&script))
            // Kept open, and never written to: see WATCH.
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn();
        let mut watch = match watch {
            Ok(w) => w,
            Err(e) => {
                eprintln!("cannot start powershell.exe to watch {win}: {e}");
                return;
            }
        };
        let out = watch.stdout.take().map(BufReader::new);
        for line in out.into_iter().flat_map(|o| o.lines()) {
            let Ok(line) = line else { break };
            if line.trim_end() == "!" {
                break;
            }
            if let Some((path, change)) = windows_change(&line) {
                if tell(path, change).is_err() {
                    return;
                }
            }
        }
        // Its interop side only ends once its stdin does.
        drop(watch.stdin.take());
        let _ = watch.wait();
        if !Path::new(dir).is_dir() {
            eprintln!("{dir} is gone");
            return;
        }
        if started.elapsed() < RESTART {
            eprintln!("cannot watch {win}");
            return;
        }
        // The directory was deleted and created again, say.
        eprintln!("watching {win} again");
        if tell(PathBuf::new(), Change::default()).is_err() {
            return;
        }
    }
}

/// A line of WATCH's as a change. None for one in SKIP_DIRS.
fn windows_change(line: &str) -> Option<(PathBuf, Change)> {
    let line = line.trim_end_matches('\r');
    let (op, path) = line.split_once(' ').unwrap_or(("", ""));
    let path = path.replace('\\', "/");
    let mut dirs = path.split('/').rev().skip(1);
    if dirs.any(|d| SKIP_DIRS.contains(&d)) {
        return None;
    }
    let created = matches!(op, "+" | "+/" | ">");
    let change = Change {
        new: created,
        created,
        edited: op == "~",
        dir: op == "+/",
        gone: op == "-",
    };
    Some((PathBuf::from(path), change))
}

/// `powershell.exe -EncodedCommand` takes the script as base64 of UTF-16LE,
/// which no quoting on the way to Windows can break.
fn encoded_command(script: &str) -> String {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | (u32::from(b) << (16 - 8 * i)));
        for i in 0..4 {
            out.push(if i <= c.len() {
                B64[((n >> (18 - 6 * i)) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// `wslc _notify KEY DIR`: replay the changes made in DIR on the share volume
/// KEY while a running container uses it, until DIR goes away, or the watcher
/// is stopped.
pub fn main(cfg: &Config, wslc: &Wslc, args: &[String]) -> Result<i32> {
    let [key, dir] = args else {
        bail!("usage: wslc {NOTIFY_MODE} KEY DIR")
    };
    let shares = Shares::new(cfg, wslc);
    let (store, notifier) = (&shares.store, shares.notifier());
    let drive = store.load(key).is_some_and(|s| s.drive);
    let (tx, events) = mpsc::channel();
    let changes = tx.clone();
    if drive {
        let (dir, win) = (dir.clone(), compat::win_path(dir)?);
        outlive_terminal();
        // If that can't go on, the share is still to be taken down later.
        thread::spawn(move || watch_windows(&dir, &win, &changes));
    } else {
        let mut tree = Tree::new(Path::new(dir)).context(format!("cannot watch {dir}"))?;
        outlive_terminal();
        thread::spawn(move || loop {
            let mut changed = Changes::new();
            let there = tree.read(None, &mut changed);
            let sent = changes.send(Event::Changed(changed));
            if !there || sent.is_err() {
                let _ = changes.send(Event::Gone);
                return;
            }
        });
    }
    eprintln!("replaying the changes in {dir} on volume {key}");

    let mut replay: Option<Replay> = None;
    let mut changed = Changes::new();
    // When to send `changed`: a while after the first of them.
    let mut due: Option<Instant> = None;
    loop {
        if replay.is_none() && !notifier.wanted(key) {
            replay = Some(Replay::start(wslc, key, tx.clone())?);
        }
        let wait = match due {
            Some(at) if replay.is_some() => at.saturating_duration_since(Instant::now()),
            _ if replay.is_none() => WAIT,
            _ => Duration::MAX,
        };
        match events.recv_timeout(wait) {
            Ok(Event::Changed(more)) => {
                for (path, change) in more {
                    note(&mut changed, path, change);
                }
                if !changed.is_empty() {
                    due.get_or_insert_with(|| Instant::now() + SETTLE);
                }
            }
            Ok(Event::Gone) => {
                eprintln!("{dir} is gone; stopping");
                return Ok(0);
            }
            Ok(Event::Ended) => {
                if let Some(mut r) = replay.take() {
                    drop(r.child.stdin.take());
                    let _ = r.child.wait();
                }
                // Under the lock, as a command that wants the watcher finds it
                // running or gone.
                let _lock = Lock::acquire(&store.lock_path())?;
                if !notifier.wanted(key) {
                    eprintln!("no running container uses volume {key}; stopping");
                    let _ = fs::remove_file(store.notify_pid_path(key));
                    if drive {
                        shares.release_drive(key, true);
                    }
                    return Ok(0);
                }
            }
            Err(_) => {}
        }
        if let (Some(r), Some(at)) = (&mut replay, due) {
            if Instant::now() >= at {
                r.send(&records(&changed));
                changed.clear();
                due = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::make_temp_dir;

    /// A change, from the letters of what it was: n(ew) c(reated) e(dited)
    /// d(irectory) g(one).
    fn change(what: &str) -> Change {
        Change {
            new: what.contains('n'),
            created: what.contains('c'),
            edited: what.contains('e'),
            dir: what.contains('d'),
            gone: what.contains('g'),
        }
    }

    fn set(all: &[(&str, &str)]) -> Changes {
        all.iter()
            .map(|(p, c)| (PathBuf::from(p), change(c)))
            .collect()
    }

    #[test]
    fn changes_become_records() {
        let got = records(&set(&[
            ("src/a.js", "e"),
            ("src/gone", "dg"),
            ("src/gone.js", "g"),
            ("src/new", "ncd"),
            ("src/new/b.js", "nce"),
            // Written under another name, then moved over it.
            ("src/saved.js", "nc"),
            ("src/saved.js.tmp", "nceg"),
        ]));
        assert_eq!(
            String::from_utf8(got).unwrap().replace('\0', " "),
            "-/ src/gone - src/gone.js \
             ~ src/a.js +/ src/new + src/new/b.js ~ src/new/b.js > src/saved.js .  "
        );
        assert_eq!(records(&set(&[("", "")])), b"!\0.\0.\0\0");
    }

    #[test]
    fn windows_changes() {
        let c = |l: &str| windows_change(l).map(|(p, c)| (p.to_string_lossy().into_owned(), c));
        assert_eq!(
            c("~ src\\a b.js\r"),
            Some(("src/a b.js".into(), change("e")))
        );
        assert_eq!(
            c("+/ node_modules"),
            Some(("node_modules".into(), change("ncd")))
        );
        assert_eq!(c("+ node_modules\\p\\x.js"), None);
        assert_eq!(c("- .git\\index.lock"), None);
        assert_eq!(c(""), Some((String::new(), Change::default())));

        // An editor's save: a.js is deleted, and a.tmp renamed to it.
        let mut all = Changes::new();
        for line in ["+ a.tmp", "~ a.tmp", "- a.js", "- a.tmp", "> a.js"] {
            let (path, change) = windows_change(line).unwrap();
            note(&mut all, path, change);
        }
        assert_eq!(records(&all), b">\0a.js\0.\0\0");
    }

    #[test]
    fn encoded_commands() {
        assert_eq!(encoded_command("ab"), "YQBiAA==");
        assert_eq!(encoded_command("abc"), "YQBiAGMA");
        assert_eq!(encoded_command("ç"), "5wA=");
    }

    /// Collect what `ops` change, as the watcher would.
    fn changes(tree: &mut Tree, ops: impl FnOnce()) -> Changes {
        ops();
        let mut changed = Changes::new();
        let until = Instant::now() + Duration::from_millis(300);
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            assert!(tree.read(Some(left), &mut changed));
        }
        changed
    }

    #[test]
    fn watches_a_tree() {
        let root = make_temp_dir("wslc-remote-notify").unwrap();
        for d in ["src/old", "node_modules/pkg", ".git"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join("src/a.js"), "x").unwrap();
        fs::write(root.join("src/gone.js"), "x").unwrap();
        let mut tree = Tree::new(&root).unwrap();
        // Skipped directories aren't watched (their own entries here are).
        let got = changes(&mut tree, || {
            fs::write(root.join("src/a.js"), "a").unwrap();
            fs::remove_file(root.join("src/gone.js")).unwrap();
            fs::remove_dir(root.join("src/old")).unwrap();
            fs::write(root.join("node_modules/pkg/x.js"), "x").unwrap();
            fs::write(root.join(".git/index"), "x").unwrap();
        });
        assert_eq!(
            got,
            set(&[("src/a.js", "e"), ("src/gone.js", "g"), ("src/old", "dg"),])
        );

        // A new directory is watched from then on.
        let got = changes(&mut tree, || fs::create_dir(root.join("src/new")).unwrap());
        assert_eq!(got, set(&[("src/new", "ncd")]));
        let got = changes(&mut tree, || {
            fs::write(root.join("src/new/b.js"), "b").unwrap()
        });
        assert_eq!(got, set(&[("src/new/b.js", "nce")]));

        // An editor-style save: write a temporary file, rename it over.
        let got = changes(&mut tree, || {
            fs::write(root.join("src/.a.tmp"), "a2").unwrap();
            fs::rename(root.join("src/.a.tmp"), root.join("src/a.js")).unwrap();
        });
        assert_eq!(records(&got), b">\0src/a.js\0.\0\0");

        // The root going away ends the watch.
        fs::remove_dir_all(&root).unwrap();
        let mut changed = Changes::new();
        let until = Instant::now() + Duration::from_secs(2);
        let mut open = true;
        while open && Instant::now() < until {
            open = tree.read(Some(Duration::from_millis(100)), &mut changed);
        }
        assert!(!open);
    }
}
