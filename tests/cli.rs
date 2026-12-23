//! End-to-end tests of the `wslc` binary against a stub wslc.exe (a script
//! that records its arguments) and a stub unfsd (a TCP listener), so the
//! share bookkeeping can be checked without Windows.

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread::sleep;
use std::time::Duration;

const STUB_WSLC: &str = r#"#!/usr/bin/env bash
# One line per call, arguments separated by '|'. Models just enough state:
# $STUB_DIR/mounted (the NFS mount, as a /proc/mounts line) and mounted_ino
# (the inode of the directory it reaches), volumes (one name per line), users
# (output of `docker ps` for any volume filter), inspect (what the runtime VM
# says of the containers `start` names), notified (what a share's change
# watcher replays in the runtime VM), unused (no running container uses it); $STUB_UMOUNT_FAIL makes unmounting fail.
# A change watcher runs on its own, so its calls go to watcher_calls instead,
# and the interop socket it uses to watcher_interop.
case "$*" in *"read -r -d"*) log=watcher_calls ;; *) log=calls ;; esac
(IFS='|'; printf '%s\n' "$*") >>"$STUB_DIR/$log"
printf '%s\n' "${WSLENV-}" >"$STUB_DIR/wslenv"
cd "$STUB_DIR" || exit 1
case "$*" in
  *"read -r -d"*) printf '%s' "${WSL_INTEROP-}" >watcher_interop; [ -e unused ] || cat >>notified ;;
  # A Windows folder's share: the container that keeps it mounted, and what
  # serves it in the runtime VM.
  "run -d --name wslcr-windows-"*) if [ -e flaky ]; then rm flaky; exit 1; fi; touch holder ;;
  *"docker inspect -f "*wslcr-windows-*) [ -e holder ] && echo "true /mnt/{t}" ;;
  "remove -f wslcr-windows-"*) rm -f holder ;;
  *"mount_from()"*) echo mounted 12345 ;;
  *"echo down"*) echo down ;;
  *"mount -i -t nfs"*)
    [[ "$*" =~ volumes/([^/]+)/_data.*,port=([0-9]+) ]]
    echo ":/d /var/lib/docker/volumes/${BASH_REMATCH[1]}/_data nfs rw,vers=3,port=${BASH_REMATCH[2]} 0 0" >mounted
    re=' :([^ ]+) "\$T"$'; [[ "$*" =~ $re ]] && stat -c %i "${BASH_REMATCH[1]}" >mounted_ino ;;
  *umount*) [ -z "$STUB_UMOUNT_FAIL" ] && rm -f mounted mounted_ino ;;
  *"stat --cached=never -c %i"*)
    re=',port=([0-9]+)\[.* = ([0-9]+) \]'
    [[ "$*" =~ $re ]] && grep -q ",port=${BASH_REMATCH[1]} " mounted 2>/dev/null \
      && [ "$(cat mounted_ino)" = "${BASH_REMATCH[2]}" ] ;;
  *"docker inspect --type container"*) cat inspect 2>/dev/null; echo @mounts; cat mounted 2>/dev/null; true ;;
  *"/proc/mounts"*) [ -e mounted ] && cat mounted ;;
  "volume create --driver guest "*) echo "$5" >>volumes ;;
  "volume remove "*|"system session run docker volume rm "*)
    v="${*: -1}"; grep -vx "$v" volumes >volumes.new; mv volumes.new volumes ;;
  "system session run docker volume ls -q") cat volumes 2>/dev/null; true ;;
  "system session run docker ps -aq --filter volume="*) cat users 2>/dev/null; true ;;
  *) exit "${STUB_EXIT:-0}" ;;
esac
"#;

/// Windows PowerShell watching a folder: it saves the script it was given
/// (`-EncodedCommand`) as $STUB_DIR/watch.ps1, and tells of the changes written
/// to $STUB_DIR/fsw until its stdin ends.
const STUB_POWERSHELL: &str = r#"#!/usr/bin/env bash
[ "$3" = -EncodedCommand ] || exit 1
printf '%s' "$4" | base64 -d | iconv -f UTF-16LE -t UTF-8 >"$STUB_DIR/watch.ps1"
tail -n +1 -F "$STUB_DIR/fsw" 2>/dev/null &
cat >/dev/null
kill $!
"#;

/// WSL's `wslpath -w`, for machines without WSL: `/mnt/c/...` is `C:\...`,
/// `$STUB_DRIVE/...` is `D:\...`, anything else is in a distro named Test.
const STUB_WSLPATH: &str = r#"#!/usr/bin/env bash
[ "$1" = -w ] || exit 1
case "$2" in
  /mnt/c/*) p="C:${2#/mnt/c}" ;;
  "${STUB_DRIVE:-/-}"/*) p="D:${2#"$STUB_DRIVE"}" ;;
  *) p="//wsl.localhost/Test$2" ;;
esac
printf '%s\n' "${p//\//\\}"
"#;

/// `cmd.exe /d /c whoami.exe /groups`: an interop socket here is a file with
/// the integrity level that programs started through it get.
const STUB_CMD: &str = r#"#!/usr/bin/env bash
echo "Mandatory Label\\Level Label S-1-16-$(cat "$WSL_INTEROP") "
"#;

// A native binary: wslc-remote checks /proc/PID/exe to tell whether a server
// runs the current unfsd, so a script (whose exe is its interpreter) won't do.
const STUB_UNFSD: &str = r#"
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port = &args[args.iter().position(|a| a == "-n").unwrap() + 1];
    let l = std::net::TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
    for c in l.incoming() {
        drop(c);
    }
}
"#;

fn build_stub_unfsd(out: &Path) {
    let src = out.with_extension("rs");
    fs::write(&src, STUB_UNFSD).unwrap();
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let st = Command::new(rustc)
        .arg("-O")
        .arg("-o")
        .arg(out)
        .arg(&src)
        .status()
        .unwrap();
    assert!(st.success(), "building the stub unfsd failed");
}

struct Env {
    root: PathBuf,
    base_port: u16,
}

fn write_exe(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn have(cmd: &str) -> bool {
    Command::new(cmd).arg("--version").output().is_ok()
}

impl Env {
    fn new(name: &str) -> Option<Env> {
        if !have("bash") {
            eprintln!("skipping: needs bash");
            return None;
        }
        let root =
            std::env::temp_dir().join(format!("wslc-remote-it-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("proj")).unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        write_exe(&root.join("wslc.exe"), STUB_WSLC);
        write_exe(&root.join("bin/wslpath"), STUB_WSLPATH);
        write_exe(&root.join("bin/powershell.exe"), STUB_POWERSHELL);
        build_stub_unfsd(&root.join("unfsd"));
        let base_port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
            .min(65000);
        Some(Env { root, base_port })
    }

    fn proj(&self) -> String {
        self.root.join("proj").to_string_lossy().into_owned()
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_wslc"));
        let path = std::env::var("PATH").unwrap_or_default();
        c.args(args)
            .env(
                "PATH",
                format!("{}:{path}", self.root.join("bin").display()),
            )
            .env("WSLC", self.root.join("wslc.exe"))
            .env("WSLC_REMOTE_UNFSD", self.root.join("unfsd"))
            .env("WSLC_REMOTE_STATE", self.root.join("state"))
            .env("WSLC_REMOTE_BASE_PORT", self.base_port.to_string())
            .env("STUB_DIR", &self.root)
            .env("NO_COLOR", "1")
            .env_remove("WSL_INTEROP");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn state(&self, key: &str) -> Option<String> {
        fs::read_to_string(self.root.join("state/shares").join(format!("{key}.env"))).ok()
    }

    fn pid(&self, key: &str) -> i32 {
        let s = self.state(key).unwrap();
        s.lines()
            .find_map(|l| l.strip_prefix("PID="))
            .unwrap()
            .parse()
            .unwrap()
    }

    /// What the runtime VM says of the containers `start` names.
    fn inspect(&self, text: &str) {
        fs::write(self.root.join("inspect"), text).unwrap();
    }

    fn port(&self, key: &str) -> String {
        let s = self.state(key).unwrap();
        s.lines()
            .find_map(|l| l.strip_prefix("PORT="))
            .unwrap()
            .to_string()
    }

    fn clear_calls(&self) {
        let _ = fs::remove_file(self.root.join("calls"));
    }

    /// The pid of the share's change watcher, if it runs.
    fn watcher(&self, key: &str) -> Option<i32> {
        let pid: i32 = fs::read_to_string(self.root.join(format!("state/{key}.notify.pid")))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        alive(pid).then_some(pid)
    }

    /// Wait up to 10 s for the runtime VM's replay to have received `record`.
    fn notified(&self, record: &[u8]) -> bool {
        for _ in 0..100 {
            let got = fs::read(self.root.join("notified")).unwrap_or_default();
            if got.windows(record.len()).any(|w| w == record) {
                return true;
            }
            sleep(Duration::from_millis(100));
        }
        false
    }
}

impl Drop for Env {
    /// Stop every stub unfsd and change watcher this test started, found by
    /// executable or command line rather than by state file, since a test may
    /// remove or rewrite the state.
    fn drop(&mut self) {
        let root = self.root.to_string_lossy().into_owned();
        for e in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
                continue;
            };
            let ours = fs::read_link(e.path().join("exe"))
                .is_ok_and(|exe| exe.starts_with(&self.root))
                || fs::read(e.path().join("cmdline"))
                    .is_ok_and(|c| String::from_utf8_lossy(&c).contains(&root));
            if ours && pid != std::process::id() as i32 {
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn alive(pid: i32) -> bool {
    fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| !c.is_empty())
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// The volume name the bash implementation uses for a directory.
fn key_for(dir: &str) -> String {
    let out = Command::new("bash")
        .args([
            "-c",
            "printf 'wslcr_%s' \"$(printf '%s' \"$1\" | sha1sum | cut -c1-12)\"",
            "_",
            dir,
        ])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn run_shares_binds_and_volume_rm_tears_down() {
    let Some(env) = Env::new("run") else { return };
    let proj = env.proj();
    let key = key_for(&proj);

    let o = env.run(&[
        "run",
        "-v",
        &format!("{proj}:/w:ro,z"),
        "--rm",
        "img",
        "-v",
        "named:/n",
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    // A read-only bind gets its own (read-only) share.
    let ro_key = {
        let out = Command::new("bash")
            .args([
                "-c",
                "printf 'wslcr_%s' \"$(printf '%s\\037ro' \"$1\" | sha1sum | cut -c1-12)\"",
                "_",
                &proj,
            ])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let calls = env.calls();
    assert_eq!(
        calls.last().unwrap(),
        &format!("run|-v|{ro_key}:/w:ro,z|--rm|img|-v|named:/n")
    );
    assert!(calls
        .iter()
        .any(|c| c == &format!("volume|create|--driver|guest|{ro_key}")));
    assert!(calls
        .iter()
        .any(|c| c.contains("mount -i -t nfs") && c.contains(&format!(":{proj}"))));
    let state = env.state(&ro_key).unwrap();
    assert!(
        state.contains("RO=ro") && state.contains(&format!("VOLUME={ro_key}")),
        "{state}"
    );
    let ro_pid = env.pid(&ro_key);
    unsafe { libc::kill(ro_pid, libc::SIGTERM) };
    fs::remove_dir_all(env.root.join("state")).unwrap();
    let _ = fs::remove_file(env.root.join("calls"));

    // rw bind, then reuse.
    let o = env.run(&["run", "-v", &format!("{proj}:/w"), "img"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let pid = env.pid(&key);
    assert!(alive(pid));
    let o = env.run(&["create", "--volume", &format!("{proj}:/w"), "img"]);
    assert!(stderr(&o).contains("reusing share"), "{}", stderr(&o));
    assert_eq!(env.pid(&key), pid);

    let o = env.run(&["_served", "--json"]);
    let json = stdout(&o);
    assert!(
        json.starts_with('[') && json.contains("\"running\":true"),
        "{json}"
    );
    assert!(json.contains(&format!("\"dir\":\"{proj}\"")), "{json}");

    // `volume rm` of the share stops it; other names pass through.
    let o = env.run(&["volume", "rm", &key, "other"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(env.state(&key).is_none());
    assert!(env.calls().iter().any(|c| c == "volume|remove|other"));
    sleep(Duration::from_millis(300));
    assert!(!alive(pid));
}

#[test]
fn serve_and_volume_share_one_server() {
    let Some(env) = Env::new("serve") else { return };
    let proj = env.proj();
    let key = key_for(&proj);

    let o = env.run(&["_serve", &proj, "--json"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let json = stdout(&o);
    assert!(
        json.contains("\"readOnly\":false") && json.contains(&format!("\"export\":\"{proj}\"")),
        "{json}"
    );
    let pid = env.pid(&key);

    // A run of the same directory reuses the server, and it outlives `_unserve`.
    assert!(env
        .run(&["run", "-v", &format!("{proj}:/w"), "img"])
        .status
        .success());
    assert_eq!(env.pid(&key), pid);
    let o = env.run(&["_unserve", &proj]);
    assert!(
        stderr(&o).contains("still used by wslc volume"),
        "{}",
        stderr(&o)
    );
    assert!(alive(pid));

    // Once the volume is gone (e.g. removed by a `volume prune --all` through
    // `wslc --session`), prune reconciles.
    fs::remove_file(env.root.join("volumes")).unwrap();
    assert!(env.run(&["volume", "prune", "-f"]).status.success());
    assert!(env.calls().iter().any(|c| c == "volume|prune|-f"));
    assert!(env.state(&key).is_none());
    sleep(Duration::from_millis(300));
    assert!(!alive(pid));
}

#[test]
fn reads_state_written_by_the_shell_version() {
    let Some(env) = Env::new("compat") else {
        return;
    };
    let proj = env.proj();
    let key = key_for(&proj);
    fs::create_dir_all(env.root.join("state/shares")).unwrap();
    let text = Command::new("bash")
        .args([
            "-c",
            "printf 'DIR=%q\\nVOLUME=%q\\nPORT=%q\\nPID=%q\\nRO=%q\\nSERVED=%q\\n' \"$1\" '' 1 999999 '' 1",
            "_",
            &proj,
        ])
        .output()
        .unwrap()
        .stdout;
    fs::write(env.root.join(format!("state/shares/{key}.env")), text).unwrap();
    let o = env.run(&["_served"]);
    assert_eq!(
        stdout(&o),
        format!("{proj}\t127.0.0.1:1\trw\tstopped\t_serve\n")
    );
}

#[test]
fn passthrough_and_errors() {
    let Some(env) = Env::new("pass") else { return };
    let o = env
        .cmd(&["images", "--format", "a b"])
        .env("STUB_EXIT", "3")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3));
    assert_eq!(env.calls(), ["images|--format|a b"]);

    let o = env.run(&["_nope"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("unknown wslc-remote command '_nope'"));

    let o = env.run(&["_wslg", "flags"]);
    assert!(
        stdout(&o).starts_with("-v wslc-remote-wslg-x11:/tmp/.X11-unix "),
        "{}",
        stdout(&o)
    );

    let o = env
        .cmd(&["images"])
        .env("WSLC", env!("CARGO_BIN_EXE_wslc"))
        .output()
        .unwrap();
    assert!(
        stderr(&o).contains("points back at wslc-remote itself"),
        "{}",
        stderr(&o)
    );

    // As in docker: a missing source given as a relative name is an error
    // (wslc.exe would bind a new directory of that name on the Windows drive).
    let o = env.run(&["run", "-v", "rel/missing:/x", "img"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        stderr(&o).contains("bind source path does not exist: rel/missing"),
        "{}",
        stderr(&o)
    );
    assert!(!env.calls().iter().any(|c| c.starts_with("run|")));
}

fn win(path: &str) -> String {
    format!(r"\\wsl.localhost\Test{}", path.replace('/', r"\"))
}

#[test]
fn files_and_missing_sources_are_bound_as_in_docker() {
    let Some(env) = Env::new("files") else {
        return;
    };
    let proj = env.proj();
    let crt = format!("{proj}/ca.crt");
    fs::write(&crt, "x").unwrap();
    let new = format!("{proj}/new/dir");

    let o = env.run(&[
        "run",
        "-v",
        &format!("{crt}:/c.crt:ro"),
        "--mount",
        &format!("type=bind,src={crt},dst=/d"),
        "-v",
        &format!("{new}:/n"),
        "img",
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(Path::new(&new).is_dir());
    assert_eq!(
        env.calls().last().unwrap(),
        &format!(
            "run|-v|{w}:/c.crt:ro|-v|{w}:/d|-v|{}:/n|img",
            key_for(&new),
            w = win(&crt)
        )
    );

    // --mount doesn't create its source, as in docker.
    let o = env.run(&[
        "run",
        "--mount",
        &format!("type=bind,src={proj}/nope,dst=/x"),
        "img",
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("does not exist"), "{}", stderr(&o));
}

#[test]
fn windows_drive_directories_are_bound_by_their_windows_path() {
    let Some(env) = Env::new("drive") else {
        return;
    };
    let proj = env.proj();
    // The stub wslpath places everything under STUB_DRIVE on drive D:.
    let drive = format!("{proj}/drive");
    fs::create_dir_all(format!("{drive}/src")).unwrap();
    fs::create_dir_all(format!("{drive}/m")).unwrap();
    fs::create_dir_all(format!("{proj}/here")).unwrap();

    let o = env
        .cmd(&[
            "run",
            "-v",
            &format!("{drive}/src:/w:ro"),
            "--mount",
            &format!("type=bind,src={drive}/m,dst=/m,readonly"),
            "-v",
            &format!("{drive}/new dir:/n"),
            "-v",
            &format!("{proj}/here:/h"),
            "img",
        ])
        .env("STUB_DRIVE", &drive)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    // A missing -v source is still created first.
    assert!(Path::new(&format!("{drive}/new dir")).is_dir());
    let here = key_for(&format!("{proj}/here"));
    assert_eq!(
        env.calls().last().unwrap(),
        &format!(r"run|-v|D:\src:/w:ro|-v|D:\m:/m:ro|-v|D:\new dir:/n|-v|{here}:/h|img")
    );
    // Only the distro directory got a share.
    let shares: Vec<_> = fs::read_dir(env.root.join("state/shares"))
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".env"))
        .collect();
    assert_eq!(shares, [format!("{here}.env")]);
}

#[test]
fn env_and_files_wslc_opens_get_their_docker_meaning() {
    let Some(env) = Env::new("env") else {
        return;
    };
    let proj = env.proj();
    // A NAME line takes NAME from the environment too.
    fs::write(format!("{proj}/e.env"), "FROMFILE\nA=1\n").unwrap();
    let o = env
        .cmd(&[
            "run",
            "-e",
            "TOKEN",
            "-ite",
            "UNSET_X",
            "-e",
            "PATH",
            "--env-file",
            &format!("{proj}/e.env"),
            "--cidfile=/tmp/id",
            "img",
        ])
        .env("TOKEN", "s3cr3t")
        .env("FROMFILE", "x")
        .env("WSLENV", "USERPROFILE/p:TOKEN/u")
        .env_remove("UNSET_X")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    let path = std::env::var("PATH").unwrap_or_default();
    let call = env.calls().last().unwrap().clone();
    assert!(
        call.starts_with("run|-e|TOKEN|-it|-e|PATH=")
            && call.ends_with(&format!(
                "|--env-file|{}|--cidfile={}|img",
                win(&format!("{proj}/e.env")),
                win("/tmp/id")
            ))
            && call.contains(&format!("{}:", env.root.join("bin").display()))
            && path.split(':').all(|p| call.contains(p)),
        "{call}"
    );
    // TOKEN's value reaches wslc.exe through WSLENV, never on its command line.
    let wslenv = fs::read_to_string(env.root.join("wslenv")).unwrap();
    assert_eq!(wslenv.trim(), "USERPROFILE/p:TOKEN:FROMFILE");
    assert!(!call.contains("s3cr3t") && !stderr(&o).contains("s3cr3t"));
}

#[test]
fn exec_env_gets_its_docker_meaning() {
    let Some(env) = Env::new("execenv") else {
        return;
    };
    let proj = env.proj();
    let o = env
        .cmd(&[
            "container",
            "exec",
            "-e",
            "TOKEN",
            "-ite",
            "UNSET_X",
            "--env-file",
            &format!("{proj}/e.env"),
            "web",
            "sh",
            "-e",
            "UNSET_X",
        ])
        .env("TOKEN", "s3cr3t")
        .env_remove("WSLENV")
        .env_remove("UNSET_X")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(
        env.calls().last().unwrap(),
        &format!(
            "container|exec|-e|TOKEN|-it|--env-file|{}|web|sh|-e|UNSET_X",
            win(&format!("{proj}/e.env"))
        )
    );
    let wslenv = fs::read_to_string(env.root.join("wslenv")).unwrap();
    assert_eq!(wslenv.trim(), "TOKEN");

    // Nothing to translate: passed on as given.
    let o = env.run(&["exec", "-it", "web", "sh"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(env.calls().last().unwrap(), "exec|-it|web|sh");
}

fn mounts_again(calls: &[String]) -> bool {
    calls.iter().any(|c| c.contains("mount -i -t nfs"))
}

#[test]
fn start_brings_shares_back() {
    let Some(env) = Env::new("start") else {
        return;
    };
    let proj = env.proj();
    let key = key_for(&proj);
    let o = env.run(&[
        "run",
        "-d",
        "--name",
        "web",
        "-v",
        &format!("{proj}:/w"),
        "img",
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    let (pid, port) = (env.pid(&key), env.port(&key));
    env.inspect(&format!("@c web\n@d false {key} named\n"));

    // All in place: the runtime VM is asked which shares the container uses,
    // and whether the mount is current; then the real command.
    env.clear_calls();
    let o = env.run(&["start", "web"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let calls = env.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(calls[0].contains("docker inspect --type container"));
    assert!(calls[1].contains("stat --cached=never -c %i"));
    assert_eq!(calls[2], "start|web");
    assert_eq!(env.pid(&key), pid);

    // The server is gone (`wsl --shutdown`): it comes back on its port, and
    // the runtime VM's mount, which still uses that port, is kept.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    sleep(Duration::from_millis(300));
    env.clear_calls();
    let o = env.run(&["container", "start", "-a", "web"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let new_pid = env.pid(&key);
    assert!(new_pid != pid && alive(new_pid));
    assert_eq!(env.port(&key), port);
    let calls = env.calls();
    assert!(!mounts_again(&calls), "{calls:?}");
    assert_eq!(calls.last().unwrap(), "container|start|-a|web");

    // The mount is gone too (the runtime VM restarted): mounted again.
    fs::remove_file(env.root.join("mounted")).unwrap();
    env.clear_calls();
    let o = env.run(&["restart", "-t", "1", "web"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let calls = env.calls();
    assert!(mounts_again(&calls), "{calls:?}");
    assert!(env.root.join("mounted").exists());
    assert_eq!(calls.last().unwrap(), "restart|-t|1|web");

    // `start` of a running container whose mount was lost (wslc restarted it
    // by itself): mounted again, and the container is told to restart.
    env.inspect(&format!("@c web\n@d true {key}\n"));
    fs::remove_file(env.root.join("mounted")).unwrap();
    let o = env.run(&["start", "web"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(
        stderr(&o).contains("was started without it") && stderr(&o).contains("wslc restart web"),
        "{}",
        stderr(&o)
    );

    // Its directory is removed and created again (a fresh clone, say): the
    // mount's handle is stale, so it is mounted again, and a running container
    // is told to restart.
    // The new one is made before the old one goes, so it can't get its inode
    // number back (a real server rejects the stale handle then too).
    let proj_path = env.root.join("proj");
    let old = env.root.join("proj.old");
    fs::rename(&proj_path, &old).unwrap();
    fs::create_dir(&proj_path).unwrap();
    fs::remove_dir_all(&old).unwrap();
    env.clear_calls();
    let o = env.run(&["start", "web"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(mounts_again(&env.calls()), "{:?}", env.calls());
    assert!(stderr(&o).contains("stale handle"), "{}", stderr(&o));

    // Its port is taken once its server is gone: the share moves, and the
    // running container, still on the old port, is told to restart.
    let pid = env.pid(&key);
    unsafe { libc::kill(pid, libc::SIGTERM) };
    sleep(Duration::from_millis(300));
    let taken = TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
    let o = env.run(&["start", "web"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_ne!(env.port(&key), port);
    assert!(
        stderr(&o).contains(&format!("it still uses port {port}, whose server is gone")),
        "{}",
        stderr(&o)
    );
    drop(taken);
}

#[test]
fn exec_brings_a_gone_server_back() {
    let Some(env) = Env::new("exec") else {
        return;
    };
    let proj = env.proj();
    let key = key_for(&proj);
    let o = env.run(&[
        "run",
        "-d",
        "--name",
        "web",
        "-v",
        &format!("{proj}:/w"),
        "img",
    ]);
    assert!(o.status.success(), "{}", stderr(&o));

    // Every server is up: nothing to do.
    env.clear_calls();
    assert!(env.run(&["exec", "web", "ls"]).status.success());
    assert_eq!(env.calls(), ["exec|web|ls"]);

    // A server is gone: it comes back on its port, which the mount still
    // uses. The runtime VM isn't asked anything.
    let (pid, port) = (env.pid(&key), env.port(&key));
    unsafe { libc::kill(pid, libc::SIGTERM) };
    sleep(Duration::from_millis(300));
    env.clear_calls();
    let o = env.run(&["exec", "-itu", "root", "web", "sh"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(alive(env.pid(&key)) && env.port(&key) == port);
    assert_eq!(env.calls(), ["exec|-itu|root|web|sh"]);

    // Its port is taken: it moves, the command still runs, and that is said.
    unsafe { libc::kill(env.pid(&key), libc::SIGTERM) };
    sleep(Duration::from_millis(300));
    let taken = TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
    let o = env.run(&["container", "exec", "web", "ls"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(
        stderr(&o).contains("as its port was taken"),
        "{}",
        stderr(&o)
    );
    assert_eq!(env.calls().last().unwrap(), "container|exec|web|ls");
    drop(taken);
}

#[test]
fn restart_policy_with_shares_is_warned_about() {
    let Some(env) = Env::new("policy") else {
        return;
    };
    let proj = env.proj();
    let warned = |args: &[&str]| {
        let o = env.run(args);
        assert!(o.status.success(), "{}", stderr(&o));
        stderr(&o).contains("restarts this container by itself")
    };
    let bind = format!("{proj}:/w");
    assert!(warned(&[
        "run",
        "-d",
        "--restart",
        "always",
        "-v",
        &bind,
        "img"
    ]));
    assert!(warned(&[
        "create",
        "--restart=on-failure",
        "-v",
        &bind,
        "img"
    ]));
    assert!(!warned(&["run", "-d", "--restart=no", "-v", &bind, "img"]));
    assert!(!warned(&["run", "-d", "--restart", "always", "img"]));
}

#[test]
fn changes_in_the_distro_are_replayed_for_containers() {
    let Some(env) = Env::new("notify") else {
        return;
    };
    let proj = env.proj();
    let key = key_for(&proj);
    fs::create_dir(env.root.join("proj/src")).unwrap();
    fs::write(env.root.join("proj/src/gone.js"), "x").unwrap();
    let o = env.run(&[
        "run",
        "-d",
        "--name",
        "web",
        "-v",
        &format!("{proj}:/w"),
        "img",
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    let pid = env.watcher(&key).expect("a watcher for the share");

    // A new file and a deletion are replayed as what they are, in the runtime
    // VM's backing store of the volume, by the group unfsd knows.
    fs::write(env.root.join("proj/src/a.js"), "a").unwrap();
    assert!(env.notified(b"+\0src/a.js\0~\0src/a.js\0"));
    fs::remove_file(env.root.join("proj/src/gone.js")).unwrap();
    assert!(env.notified(b"-\0src/gone.js\0"));
    let calls = fs::read_to_string(env.root.join("watcher_calls")).unwrap();
    assert!(calls.contains("|setpriv|--groups|1465076803|bash|-c|"));
    assert!(calls.contains(&format!("|bash|{key}|/var/lib/docker/volumes/{key}/_data|")));

    // `wsl --shutdown` stops it with the distro; exec starts it again.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    sleep(Duration::from_millis(300));
    assert!(env.run(&["exec", "web", "ls"]).status.success());
    assert!(env.watcher(&key).is_some_and(|p| p != pid));

    // Once the runtime VM's side ends, as no running container uses the
    // share, so does the watcher, and exec leaves it at that for a while.
    fs::write(env.root.join("unused"), "").unwrap();
    assert!(env.run(&["volume", "rm", &key]).status.success());
    assert!(env.watcher(&key).is_none());
    assert!(env
        .run(&["run", "-v", &format!("{proj}:/w"), "img"])
        .status
        .success());
    let pid_file = env.root.join(format!("state/{key}.notify.pid"));
    for _ in 0..80 {
        if !pid_file.exists() {
            break;
        }
        sleep(Duration::from_millis(100));
    }
    assert!(!pid_file.exists());
    assert!(env.run(&["exec", "web", "ls"]).status.success());
    assert!(!pid_file.exists());
}

#[test]
fn watchers_outlive_the_terminal() {
    let Some(env) = Env::new("terminal") else {
        return;
    };
    write_exe(&env.root.join("bin/cmd.exe"), STUB_CMD);
    let (own, init) = (env.root.join("7_interop"), env.root.join("1_interop"));
    fs::write(&own, "8192").unwrap();
    // The socket that the watcher of a new share starts wslc.exe through.
    let used_by = |dir: &str| {
        let proj = env.root.join(dir);
        fs::create_dir(&proj).unwrap();
        let used = env.root.join("watcher_interop");
        let _ = fs::remove_file(&used);
        let o = env
            .cmd(&["run", "-v", &format!("{}:/w", proj.display()), "img"])
            .env("WSL_INTEROP", &own)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", stderr(&o));
        for _ in 0..100 {
            match fs::read_to_string(&used) {
                Ok(s) if !s.is_empty() => return PathBuf::from(s),
                _ => sleep(Duration::from_millis(100)),
            }
        }
        panic!("no watcher for {dir}");
    };
    assert_eq!(used_by("no-init"), own);
    // Init's lasts, but wslc has another session for an administrator's.
    fs::write(&init, "12288").unwrap();
    assert_eq!(used_by("other-rights"), own);
    fs::write(&init, "8192").unwrap();
    assert_eq!(used_by("same-rights"), init);
}

#[test]
fn read_only_shares_are_watched_unless_turned_off() {
    let Some(env) = Env::new("rowatch") else {
        return;
    };
    let proj = env.proj();
    let ro_key = {
        let out = Command::new("bash")
            .args([
                "-c",
                "printf 'wslcr_%s' \"$(printf '%s\\037ro' \"$1\" | sha1sum | cut -c1-12)\"",
                "_",
                &proj,
            ])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    // Replaying a change changes nothing, so a read-only share gets it too.
    assert!(env
        .run(&["run", "-v", &format!("{proj}:/r:ro"), "img"])
        .status
        .success());
    assert!(env.state(&ro_key).is_some() && env.watcher(&ro_key).is_some());

    let o = env
        .cmd(&["run", "-v", &format!("{proj}:/w"), "img"])
        .env("WSLC_REMOTE_NOTIFY", "0")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(env.watcher(&key_for(&proj)).is_none());
}

#[test]
fn windows_folders_can_be_served_in_the_runtime_vm() {
    let Some(env) = Env::new("winshare") else {
        return;
    };
    // The stub wslpath places $STUB_DRIVE on D:.
    let drive = format!("{}/drive", env.proj());
    let src = format!("{drive}/src");
    fs::create_dir_all(&src).unwrap();
    let run = |args: &[&str]| {
        let o = env
            .cmd(args)
            .env("STUB_DRIVE", &drive)
            .env("WSLC_REMOTE_NOTIFY_WINDOWS", "1")
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", stderr(&o));
    };
    // wslc.exe may fail once, when it starts several containers.
    fs::write(env.root.join("flaky"), "").unwrap();
    run(&["run", "-d", "-v", &format!("{src}:/w"), "img"]);

    // The container gets a volume, and another one keeps D:\\src mounted.
    let calls = env.calls();
    let key = calls
        .last()
        .unwrap()
        .strip_prefix("run|-d|-v|")
        .and_then(|c| c.strip_suffix(":/w|img"))
        .unwrap()
        .to_string();
    assert!(key.starts_with("wslcr_") && key != key_for(&src), "{key}");
    let holder = key.replace("wslcr_", "wslcr-windows-");
    assert!(calls
        .iter()
        .any(|c| c.starts_with(&format!(r"run|-d|--name|{holder}|-v|D:\src:/dir|"))));
    assert!(env.state(&key).unwrap().contains("DRIVE=1"));
    assert_eq!(env.port(&key), "12345");

    // What Windows tells of is replayed on the volume.
    fs::write(env.root.join("fsw"), "+ a.js\r\n~ a.js\r\n- old\\b.js\r\n").unwrap();
    assert!(env.notified(b"-\0old/b.js\0+\0a.js\0~\0a.js\0"));
    let script = fs::read_to_string(env.root.join("watch.ps1")).unwrap();
    assert!(script.starts_with("$dir = 'D:\\src'\n"), "{script}");

    // Once no running container uses it, all of that is taken down, but not
    // the volume; `start` brings it back.
    let pid = env.watcher(&key).unwrap();
    fs::write(env.root.join("unused"), "").unwrap();
    unsafe { libc::kill(pid, libc::SIGTERM) };
    sleep(Duration::from_millis(200));
    run(&["exec", "web", "ls"]);
    for _ in 0..50 {
        if !env.root.join("holder").exists() {
            break;
        }
        sleep(Duration::from_millis(100));
    }
    assert!(!env.root.join("holder").exists());
    assert!(env.state(&key).is_some());
    env.inspect(&format!("@c web\n@d false {key}\n"));
    run(&["start", "web"]);
    assert!(env.root.join("holder").exists());

    run(&["volume", "rm", &key]);
    assert!(!env.root.join("holder").exists() && env.state(&key).is_none());
}

#[test]
fn start_refuses_a_share_it_has_no_record_of() {
    let Some(env) = Env::new("unknown") else {
        return;
    };
    let proj = env.proj();
    assert!(env
        .run(&["run", "-v", &format!("{proj}:/w"), "img"])
        .status
        .success());

    // Its mount is gone and nothing here can bring it back: the container
    // would start on an empty directory.
    env.inspect("@c old\n@d false wslcr_000000000000\n");
    env.clear_calls();
    let o = env.run(&["start", "old"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("no record"), "{}", stderr(&o));
    assert!(!env.calls().iter().any(|c| c == "start|old"));

    // Containers without shares, and missing ones, start as given.
    env.inspect("@c plain\n@d false named\n");
    let o = env.run(&["start", "plain", "missing"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(env.calls().last().unwrap(), "start|plain|missing");
}

#[test]
fn env_values_stay_out_of_the_log() {
    let Some(env) = Env::new("envlog") else {
        return;
    };
    let o = env.run(&["run", "-e", "TOKEN=s3cr3t", "--rm", "img", "env"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let err = stderr(&o);
    assert!(
        err.contains("wslc run -e TOKEN=*** --rm img env") && !err.contains("s3cr3t"),
        "{err}"
    );
    // wslc.exe still gets the value.
    assert_eq!(
        env.calls().last().unwrap(),
        "run|-e|TOKEN=s3cr3t|--rm|img|env"
    );
}

#[test]
fn container_run_alias_is_rewritten() {
    let Some(env) = Env::new("alias") else { return };
    let proj = env.proj();
    let key = key_for(&proj);
    let o = env.run(&[
        "container",
        "run",
        "-itv",
        &format!("{proj}:/w"),
        "img",
        "grep",
        "-v",
        "x",
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(
        env.calls().last().unwrap(),
        &format!("container|run|-it|-v|{key}:/w|img|grep|-v|x")
    );
    let o = env.run(&["container", "list"]);
    assert!(o.status.success());
    assert_eq!(env.calls().last().unwrap(), "container|list");
}

#[test]
fn share_volume_is_never_removed_while_mounted() {
    let Some(env) = Env::new("delete") else {
        return;
    };
    let proj = env.proj();
    let key = key_for(&proj);
    assert!(env
        .run(&["run", "-v", &format!("{proj}:/w"), "img"])
        .status
        .success());
    let removed = |env: &Env| {
        env.calls()
            .iter()
            .any(|c| c.starts_with("volume|remove|") || c.contains("docker|volume|rm"))
    };

    // An unmount failure keeps the volume (and the share).
    let o = env
        .cmd(&["volume", "delete", &key])
        .env("STUB_UMOUNT_FAIL", "1")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    assert!(!removed(&env));
    assert!(env.state(&key).is_some());

    // So does one for a `wslcr_` volume whose state is gone.
    let o = env
        .cmd(&["volume", "rm", "wslcr_000000000000"])
        .env("STUB_UMOUNT_FAIL", "1")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    assert!(!removed(&env));

    // `delete` is an alias of `remove`, and tears the share down.
    let o = env.run(&["volume", "delete", &key]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(!env.root.join("mounted").exists());
    assert!(removed(&env));
    assert!(env.state(&key).is_none());
}

#[test]
fn prune_all_unmounts_unused_shares_first() {
    let Some(env) = Env::new("prune") else { return };
    let proj = env.proj();
    let key = key_for(&proj);
    assert!(env
        .run(&["run", "-v", &format!("{proj}:/w"), "img"])
        .status
        .success());
    let prune_calls = |env: &Env| {
        env.calls()
            .into_iter()
            .filter(|c| {
                c.starts_with("volume|prune") || (c.contains("umount") && !c.contains("mount -i"))
            })
            .map(|c| {
                if c.contains("umount") {
                    "umount".into()
                } else {
                    c
                }
            })
            .collect::<Vec<String>>()
    };

    // Anonymous-only prunes leave shares alone.
    assert!(env.run(&["volume", "prune", "-f"]).status.success());
    assert_eq!(prune_calls(&env), ["volume|prune|-f"]);

    // A share still used by a container stays mounted.
    fs::write(env.root.join("users"), "abc123\n").unwrap();
    assert!(env.run(&["volume", "prune", "-af"]).status.success());
    assert_eq!(prune_calls(&env)[1..], ["volume|prune|-af"]);

    // One that can't be unmounted stops the prune.
    fs::remove_file(env.root.join("users")).unwrap();
    let o = env
        .cmd(&["volume", "prune", "--all"])
        .env("STUB_UMOUNT_FAIL", "1")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(prune_calls(&env)[2..], ["umount"]);

    // Otherwise it is unmounted before the prune; the share survives (here
    // the prune keeps the volume) and its prune exit status is passed on.
    let o = env
        .cmd(&["volume", "prune", "--all"])
        .env("STUB_EXIT", "2")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(prune_calls(&env)[3..], ["umount", "volume|prune|--all"]);
    assert!(!env.root.join("mounted").exists());
    assert!(env.state(&key).is_some());

    // The next run mounts it again.
    assert!(env
        .run(&["run", "-v", &format!("{proj}:/w"), "img"])
        .status
        .success());
    assert!(env.root.join("mounted").exists());
}
