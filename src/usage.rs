//! `wslc _help`.

use crate::config::{Config, LOOPBACK, UNFSD_NAME};

pub fn text(cfg: &Config) -> String {
    let base = cfg.base_port_display();
    let state = cfg.state_dir.display();
    format!(
        r#"wslc-remote {version} — a transparent, NFS-accelerated drop-in for 'wslc'

Installed as 'wslc' and 'container'; both commands behave the same way.
Commands are handled as follows:

  run, create        Drop-in for 'wslc [container] run'/'create': every host bind
                     mount (-v /host:/ctr, --mount type=bind,...) is
                     transparently served over NFS instead of the slow default
                     virtiofs share. A directory on a Windows drive
                     (/mnt/c/...) is bound by its Windows path instead, which
                     is faster there. With --wslg, the container can also show
                     GUI apps and play audio through WSLg (see below). Host
                     files, missing -v sources, -e NAME, --env-file and
                     --cidfile get their docker meaning. Only options before
                     the image are rewritten. Changes made in this distro to a
                     share are passed on to the containers' file
                     watchers (Vite, webpack, ...), which inotify in the
                     runtime VM would otherwise never see.
  start, restart,    Drop-in for 'wslc [container] start'/'restart'/'exec': the
  exec               NFS shares the container uses are brought back first (their
                     servers, which 'wsl --shutdown' stops, and their mounts in
                     the runtime VM, which a VM restart drops), then the command
                     runs as given. exec's -e NAME and --env-file get their
                     docker meaning, as for run.
  volume             Drop-in for 'wslc volume': 'remove' of a share volume
                     (wslcr_...) tears its NFS share down, and 'prune --all'
                     unmounts unused shares first; all else passes through.
                     Never remove share volumes with wslc.exe itself or with
                     'wslc --session ...': that deletes the host files.
  <anything else>    Forwarded unchanged to 'wslc' (inspect, images, logs, stop,
                     ps/list, system, build, pull, help, --help, ...).

wslc-remote-only commands. They all start with '_' so they can never collide
with a current or future 'wslc' subcommand (bare names like 'status' are NOT
intercepted — they pass straight through to 'wslc'):
  _check                     Check that all dependencies are present
  _serve DIR [--ro] [--json] Serve DIR over NFS on {LOOPBACK} without mounting it,
                             for tools that mount it themselves; prints the port
                             and export (as JSON with --json). Reuses a running
                             server for DIR.
  _unserve DIR [--ro]        Stop serving DIR (kept while a wslc volume uses it)
  _served [--json]           List the directories being served
  _wslg up|down|status|flags Manage the WSLg bridges used by --wslg: start them,
                             stop them ('down --volumes' also removes their
                             volumes), check them, or print the 'wslc run' flags
                             that attach a container to them
  _version                   Print wslc-remote's version
  _help                      Show this help (also shown when run with no arguments)

GUI apps (--wslg): X11 apps get DISPLAY=:0 and audio gets PULSE_SERVER, both
pointing at sockets bridged to this distro's WSLg. Wayland apps run through
waypipe: 'waypipe --socket /mnt/wslg/waypipe.sock server -- APP' in the
container, with XDG_RUNTIME_DIR set (needs waypipe here and in the image).
Binding /tmp/.X11-unix or /mnt/wslg (docker's usual WSLg recipe) implies
--wslg, and those binds are served by the bridges, not NFS. For
GPU rendering add --gpus all -e LD_LIBRARY_PATH=/usr/lib/wsl/lib
-e GALLIUM_DRIVER=d3d12 (needs an image whose Mesa has d3d12). The bridges stay
up for later runs; WSLg's X server has no authentication, so anything that can
reach this distro's localhost can use it until 'wslc _wslg down'.

Dependency: '{UNFSD_NAME}', UNFS3's userspace NFSv3 server built with
wslc-remote's patches by install.sh. Everything else (wslc, WSL localhost
forwarding, runtime NFS client) is part of a working setup. A stock unfsd isn't
used: it empties files the container opens to append. Run 'wslc _check' to
verify everything is in place.

Env: WSLC_REMOTE_BASE_PORT (default {base}), WSLC_REMOTE_STATE (default {state}),
     WSLC_REMOTE_UNFSD (patched unfsd path), WSLC (path to the real wslc.exe),
     WSLC_REMOTE_WSLG_PORT (default 12300; --wslg uses it and the next two ports;
                            give each distro its own),
     WSLC_REMOTE_NOTIFY (0 turns off passing changes on to file watchers),
     WSLC_REMOTE_NOTIFY_WINDOWS (1 passes on those to directories on a Windows
                                 drive too, at some cost in speed)

Examples:
  wslc _check                    # verify dependencies are installed
  container _check               # identical alias installed alongside wslc
  wslc run -v $(pwd):/work -w /work --rm debian:trixie-slim bash
  wslc run -v $(pwd):/src:ro -v /home/me/data:/data --rm alpine sh
  wslc run --wslg --rm my-gui-image xterm   # GUI app shown by WSLg
  wslc inspect my-container      # forwarded straight to the real wslc
  wslc images                    # forwarded straight to the real wslc
  wslc _serve ~/proj --json      # {{"dir":"/home/me/proj","address":"127.0.0.1","port":12049,...}}
"#,
        version = env!("CARGO_PKG_VERSION"),
    )
}
