# wslc-remote

Use `wslc` inside a WSL distro.

The installer also provides `container` as an equivalent command:

```sh
container run --rm alpine echo hello
```

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/craigloewen-msft/WSLc-remote/main/install.sh | bash
```

Prefer to read it first (you should):

```sh
curl -fsSL https://raw.githubusercontent.com/craigloewen-msft/WSLc-remote/main/install.sh -o install.sh
less install.sh
bash install.sh
```

`wslc` is a single static Linux binary (x86_64 or aarch64). The installer downloads it from the
latest GitHub release and checks its SHA-256. To build it yourself instead, run `./install.sh`
from a clone: it builds the clone with `cargo` (see [Development](#development)).

## Requirements

- WSL with container support (provides `wslc.exe`)
- **WSL localhost forwarding** between the container runtime VM and your distro. Both
  `networkingMode=mirrored` and `networkingMode=virtioproxy` (`Consomme`) are supported.
  Run `wslc _check` to test the actual connection instead of relying on the configured
  mode name. After changing `%USERPROFILE%\.wslconfig`, run `wsl --shutdown`.
- **`wslc-remote-unfsd`**: the [UNFS3](https://github.com/unfs3/unfs3) userspace NFSv3 server,
  built from its official release with wslc-remote's patches. This is the only extra
  dependency. The installer builds it (about a minute) into the install directory and
  installs the build dependencies with apt-get, dnf, zypper or pacman.

  Distro packages of unfs3 and plain source builds aren't used. When a Linux 6.12+ NFS
  client opens an existing file with `O_CREAT` (`>>`, lock files, SQLite) and hasn't looked
  the name up yet, it sends an `UNCHECKED` CREATE. Stock UNFS3 answers that by truncating
  the file. The installer patches UNFS3 to truncate only when the client asks for size 0,
  as RFC 1813 says. `wslc _check` tests for this. The patches also report file times in full (stock
  UNFS3 reports whole seconds, so a container can miss a second save within one) and answer the
  [change notifications](#file-change-notifications).

## Usage

Anything you'd run with `wslc`:

```sh
# host bind mounts are transparently served over NFS
wslc run -v $(pwd):/work -w /work --rm debian:trixie-slim bash

# read-only binds stay read-only (the NFS export is read-only too)
wslc run -v $(pwd):/src:ro -v /home/me/data:/data --rm alpine sh

# --mount works as well (bind mounts are NFS-ified; other types pass through)
wslc run --mount type=bind,source=$(pwd),target=/work --rm alpine sh

# so do the `container` forms
wslc container run -v $(pwd):/work --rm alpine sh

# everything else is forwarded straight to the real wslc
wslc images
wslc inspect my-container
```

Only options before the image are looked at: everything after it is the container's command
and is passed on untouched (`wslc run alpine grep -v foo` keeps its `-v`). So `-v`, `--mount`
and `--wslg` have to come before the image.

A directory on a Windows drive (`/mnt/c/...`, or `$(pwd)` there) isn't served over NFS. wslc-remote
gives wslc its Windows path (`C:\...`), and wslc shares it from Windows itself, as it does for
`wslc run -v C:\...:/w`. Served from your distro, it would go through two shares, since `/mnt/c` is
already one, and that is many times slower. Unlike under an NFS share, files there keep the owner
and mode the container gives them, as with any Windows-path bind in wslc. What a root container
creates (a file 644, a directory 755) is root's in your distro too, so changing it from the distro
takes sudo. Windows programs aren't affected.

wslc.exe is a Windows program, so a few `run`/`create` options mean something else to it than to
docker when it is started from WSL. wslc-remote gives them docker's meaning, so tools that run
`docker run ...` through a docker → wslc shim work unchanged:

- A host **file** (`-v ~/ca.crt:/ca.crt:ro`, or `--mount type=bind,...`) is bound by its Windows
  path (`\\wsl.localhost\<distro>\...`, or `C:\...` under `/mnt/c`). Given the Linux path, wslc
  would bind a new, empty directory of that name on the working directory's drive.
- A missing `-v` source given as a path (`/...`, `./...`, `~/...`) is created in your distro as
  a directory, as docker does; a missing `--mount` source is an error, as in docker. Sockets,
  FIFOs and devices can't be bound from WSL, so they are refused.
- `-e NAME` gives the container NAME's value from your environment. wslc.exe only sees its
  Windows environment, so NAME goes to it through `WSLENV`, and the value never appears on a
  command line or in the log. NAME is left out when it isn't set, and names Windows programs rely
  on (`PATH`, `TEMP`, ...) are passed as `NAME=VALUE`.
- `--env-file` and `--cidfile` take Linux paths, and an env file's `NAME` lines (without a value)
  take NAME from your environment, as `-e NAME` does.

`exec`'s `-e NAME` and `--env-file` work the same way.

The command line wslc-remote logs shows `-e NAME=VALUE` values as `***`.

`wslc start`, `restart` and `exec` (and their `container` forms) first bring back the shares the
container uses, then run as given. A share's server runs in your distro, so `wsl --shutdown`
stops it while the runtime VM keeps the mount and the container running: anything that touches the
share waits for the server. A runtime VM restart (a reboot, `wslc system session terminate`)
drops the mount instead, and a container started then would see an empty directory, with its
writes staying in the VM. So `start` and `restart` serve each share again on the port it had,
which the mount still uses and reconnects to (whatever was waiting carries on), and mount it
again if the VM lost it, or if its directory was removed and created again (a fresh clone leaves
the mount with a stale handle). `exec` runs in a container that has its mounts, so it only brings back
the servers that are gone, on their ports, without asking the runtime VM anything.

Containers with a restart policy (`--restart always`, `unless-stopped`, `on-failure`) are
restarted by wslc 3.1+ itself when their session starts again, without wslc-remote, so they run on
empty directories until you `wslc restart` them. `run` and `create` warn about it.

`wslc volume remove` (or `rm`/`delete`) of a share volume (`wslcr_…`) tears down its NFS share.
`wslc volume prune --all` first unmounts the shares no container uses, so the volumes it removes
are empty; shares that survive are mounted again by their next `run`. All other `volume`
subcommands pass straight through.

> [!WARNING]
> A share volume's backing store *is* your host directory while it is mounted, and removing a
> volume deletes its backing store. Never remove `wslcr_…` volumes (or `volume prune --all`)
> with `wslc.exe` directly or through global options such as `wslc --session NAME ...`, which
> wslc-remote passes through without looking at them: that deletes the files of the host
> directory. Use `wslc volume rm` / `wslc volume prune` without global options.

wslc-remote adds a few commands of its own, all `_`-prefixed so they can never collide with a
current or future `wslc` subcommand: `wslc _check` and `wslc _help`, `wslc _wslg` (see
[GUI apps](#gui-apps-wslg)), plus three for tools that
mount the NFS export themselves (for example a container engine that drives its own `wslc`
session):

```bash
wslc _serve ~/proj --json   # start (or reuse) a server; prints where it is:
# {"dir":"/home/me/proj","address":"127.0.0.1","port":12049,"export":"/home/me/proj","readOnly":false,"pid":1234}
wslc _serve ~/data --ro     # read-only export, a separate server
wslc _served [--json]       # list served directories
wslc _unserve ~/proj        # stop serving
```

Mount the export in a `wslc` session with `mount -i -t nfs -o
vers=3,addr=127.0.0.1,port=PORT,mountport=PORT,mountvers=3,mountproto=tcp,proto=tcp,nolock,hard
:EXPORT TARGET`. A server is shared by `_serve` and `run -v` of the same directory, and it keeps
running until neither needs it: `_unserve` leaves it up while a `wslc` volume still uses it, and
`wslc volume remove` leaves it up while it's still `_serve`d.

## How it works

For each host bind mount, wslc-remote:

1. starts a `unfsd` NFSv3 server in your distro, exporting that directory on loopback only,
2. creates a `wslc` guest volume and NFS-mounts that server onto the volume's backing store
   inside the runtime VM,
3. rewrites your `-v /host/dir:/ctr` into `-v <volume>:/ctr` and execs the real `wslc`.

The container sees an ordinary bind mount. Traffic goes over NFS on `127.0.0.1` through WSL
localhost forwarding instead of virtiofs. Shares are reused across runs, brought back by
`start`/`restart`/`exec` when their server or mount is gone, and torn down with their volume.

## File change notifications

A file watcher in a container (Vite, webpack, nodemon, `tsc --watch`, ...) uses inotify, and the
runtime VM's inotify only reports what the VM itself changes. Edits made in your distro (your
editor, `git checkout`) arrive over NFS, which carries no change notifications, so without help
the watcher never hears about them and a dev server keeps serving the old code. wslc's own
virtiofs share has the same limit. With docker in your distro, containers and files shared one
kernel, so this worked without polling.

So each share gets a watcher in your distro: a background `wslc _notify` process that follows the
directory with inotify (skipping `.git` and `node_modules`) and repeats each change in the runtime
VM, through the share's NFS mount. It creates what was created, removes what was deleted and sets
the mtime of what was edited, so the VM reports each to the containers' watchers as what it is
(`IN_CREATE`, `IN_DELETE`, `IN_MODIFY`; a rename is a deletion and a creation). None of that reaches
your files. The change is made already, and wslc-remote's patched UNFS3 knows these requests by a
group they carry: it answers them as if it had done what was asked, and touches nothing. Contents,
mode, mtime and ctime stay as they are. Changes a container makes are reported there as usual, and
an edit isn't reported twice.

The watcher runs while a running container uses the share, started by `run`, `start` and `restart`
(and by `exec`, after `wsl --shutdown`), and ends about 20 seconds after the last one stops, so it
doesn't keep the runtime VM up. Closing the terminal doesn't end it, unless WSL was started as
administrator and that terminal wasn't, or the other way round. Its log is
`$WSLC_REMOTE_STATE/<volume>.notify.log`. It needs the UNFS3 this version builds: with an older one
it does nothing (`wslc _check` tells), and `install.sh` builds it again. Set `WSLC_REMOTE_NOTIFY=0`
to turn it off, for example if your watchers poll.

### Windows drives

A directory on a Windows drive is bound by its Windows path (see [Usage](#usage)), so there is no
NFS server in between to tell containers of changes, and nothing in Linux hears of one made from
Windows. If you run a dev server on sources there, set `WSLC_REMOTE_NOTIFY_WINDOWS=1` for `run` and
`create`. wslc-remote then puts its UNFS3 in between after all, but inside the runtime VM, on top of
wslc's own mount of the directory, and Windows PowerShell's `FileSystemWatcher` tells it what
changes, whether from Windows or from your distro. Containers hear of it as above, and the files
aren't touched.

It is off by default because the first use of each file takes about five times as long as with the
direct bind (later ones are as fast or faster). While a running container uses such a share, a
`wslcr-windows-...` container keeps the directory mounted, and a `powershell.exe` (about 70 MB)
watches it. Both go away with the last container that uses it, and `start` brings them back.

## GUI apps (WSLg)

Add `--wslg` to `run` or `create` and the container can show windows and play audio through WSLg,
like apps installed in your distro:

```sh
wslc run --wslg --rm my-image xterm
wslc run --wslg -v $(pwd):/src --rm my-image python3 /src/app.py   # binds are still NFS

# GPU-accelerated OpenGL: the image's Mesa needs the d3d12 driver (Ubuntu's has it, Alpine's doesn't)
wslc run --wslg --gpus all -e LD_LIBRARY_PATH=/usr/lib/wsl/lib -e GALLIUM_DRIVER=d3d12 --rm my-image glxgears

# Wayland apps run through waypipe (installed in the image and in your distro)
wslc run --wslg -e XDG_RUNTIME_DIR=/tmp --rm my-image waypipe --socket /mnt/wslg/waypipe.sock server -- foot
```

The usual docker recipe for WSLg works too, without `--wslg`: binding `/tmp/.X11-unix` or
`/mnt/wslg` (with `-v` or `--mount type=bind`) turns WSLg on, and those binds are served from the
bridges instead of NFS, which can't carry sockets. So scripts written for docker run unchanged:

```sh
wslc run -v /tmp/.X11-unix:/tmp/.X11-unix -v /mnt/wslg:/mnt/wslg -e DISPLAY=:0 --rm my-image xterm
```

Only the sockets are there: `/mnt/wslg` holds `PulseServer`, `pulse-client.conf` and
`waypipe.sock`, not the rest of WSLg's directory (e.g. no `runtime-dir/wayland-0`).

The container gets `DISPLAY=:0` and `PULSE_SERVER` pointing at sockets bridged to your distro's
WSLg sockets. X11, GTK and Tk apps, OpenGL and audio work this way. An X11 round trip takes
about 10× longer than from the distro (≈40 µs → ≈370 µs), so most apps feel normal and very
chatty X11 apps feel slower.

```sh
wslc _wslg status                # check each bridge, including an X11 handshake from the runtime VM
wslc _wslg up                    # start the bridges, e.g. before 'wslc start' of a --wslg container after a restart
wslc run $(wslc _wslg flags) ... # the flags --wslg adds, for tools that call wslc.exe themselves
wslc _wslg down [--volumes]      # stop the bridges
```

How it works: WSLg's sockets can't cross into the runtime VM (Unix sockets don't work over NFS,
and containers can't use host networking). So wslc-remote bridges them over the same
`127.0.0.1` path as the NFS shares:

1. Background `wslc` processes in your distro listen on `127.0.0.1:12300-12302` and forward each
   connection to WSLg's X11 socket, its PulseAudio socket, and a `waypipe client` on its Wayland
   socket. Only Wayland apps need anything extra: `waypipe`, in your distro and in the image.
2. A relay container (`wslc-remote-wslg`) runs in the runtime VM with host networking. Its image
   is `FROM scratch` with just the `wslc` binary (about 650 KB), built locally on first use, so
   it needs no registry access. It creates Unix sockets in two guest volumes and forwards each
   connection to those ports.
3. `--wslg` mounts the volumes at `/tmp/.X11-unix` and `/mnt/wslg` and sets `DISPLAY`,
   `PULSE_SERVER` and `PULSE_CLIENTCONFIG`. PulseAudio is configured not to use shared memory,
   which can't cross the bridge.

Each distro has its own WSLg, so a second distro using wslc-remote needs its own ports: set
`WSLC_REMOTE_WSLG_PORT` there (e.g. `12400`). A non-default port also gets its own relay and
volumes (`wslc-remote-wslg-12400`, ...), so the distros don't replace each other's.

The bridges stay up for later runs until `wslc _wslg down`. **WSLg's X server has no
authentication**: while the bridges are up, anything that can reach your distro's
`127.0.0.1:12300` can draw windows and read input. That includes other distros and Windows
apps on localhost.

## Configuration

| Variable | Default | |
|---|---|---|
| `WSLC` | `wslc.exe` on PATH, else `/mnt/c/Program Files/WSL/wslc.exe` | path to the real wslc CLI |
| `WSLC_REMOTE_UNFSD` | `wslc-remote-unfsd` next to `wslc`, else on PATH | path to a patched unfsd binary (see Requirements) |
| `WSLC_REMOTE_BASE_PORT` | `12049` | first port in the range used for NFS servers |
| `WSLC_REMOTE_STATE` | `~/.local/state/wslc-remote` | share state, logs, exports |
| `WSLC_REMOTE_WSLG_PORT` | `12300` | first of the 3 ports used by `--wslg` (X11, PulseAudio, Wayland); give each distro its own |
| `WSLC_REMOTE_NOTIFY` | `1` | `0` turns off the [change watchers](#file-change-notifications) of new and restarted shares |
| `WSLC_REMOTE_NOTIFY_WINDOWS` | `0` | `1` passes changes to directories on a [Windows drive](#windows-drives) on too |

The installer also takes `--dir DIR`, `--ref TAG` (a release tag; default `latest`) and
`--skip-deps`.

## Uninstall

```sh
wslc _wslg down --volumes   # stop the WSLg bridges and remove their volumes, if you used --wslg
# tear down the NFS shares: their volumes, then any servers left for `_serve`
for v in $(wslc _served | cut -f5 | grep '^wslcr_'); do wslc volume rm "$v"; done
wslc _served | while IFS=$'\t' read -r dir _ mode _; do
  if [ "$mode" = ro ]; then wslc _unserve "$dir" --ro; else wslc _unserve "$dir"; fi
done
rm -f ~/.local/bin/wslc ~/.local/bin/container ~/.local/bin/wslc-remote-unfsd
rm -rf ~/.local/state/wslc-remote
```

## Development

wslc-remote is a small Rust program with two dependencies (`libc`, `sha1_smol`). It needs Rust
1.80+ and, for a static build, the musl target (`rustup target add x86_64-unknown-linux-musl`).

```sh
cargo test                                                     # unit + CLI tests (no Windows needed)
cargo clippy --all-targets -- -D warnings
cargo build --release --target x86_64-unknown-linux-musl       # static binary
./install.sh                                                   # build and install this checkout
```

The CLI tests in `tests/cli.rs` run the real binary against a stub `wslc.exe` and a stub
`unfsd`. `wslc _check` tests the real setup end to end.

| Module | |
|---|---|
| `main.rs` | dispatch: `[container] run`/`create`, `volume`, the `_` commands, and passthrough to `wslc.exe` |
| `args.rs` | finds host binds in `-v`/`--volume`/`--mount` and `--wslg` before the image, and rewrites them (WSLg socket binds turn on `--wslg`) |
| `compat.rs` | docker's meaning for host files, missing sources, `-e NAME`, `--env-file` and `--cidfile`; Windows-drive directories bound by their Windows path |
| `share.rs` | serves a directory and mounts it on a guest volume; reuse, teardown, reconciliation |
| `nfs.rs`, `state.rs` | unfsd command line, volume names, ports; per-share state files |
| `notify.rs` | change watchers: inotify here or `FileSystemWatcher` on Windows, repeated in the runtime VM without touching the files |
| `drive.rs` | Windows-drive directories served in the runtime VM, for their change watchers |
| `wslg/` | `--wslg`: distro-side bridges, the in-VM relay and its `FROM scratch` image |
| `cmd/` | `run`, `start`/`restart`/`exec` (`lifecycle`), `volume`, `_check`, `_serve`/`_unserve`/`_served` |
| `wslc.rs`, `sys.rs`, `paths.rs`, `ui.rs`, `config.rs` | helpers for wslc.exe, processes, paths, output, env |

Pushing a `v*` tag builds the static x86_64 and aarch64 binaries and publishes them as a GitHub
release, which is what the installer downloads.

## Support

Although I do work on the WSL team, this is being submitted as a community project from me personally (Craig Loewen) not as a representative of the WSL team. So this project will have community level support. Please treat it as you would any other open source community project. 

## License

MIT. See [LICENSE](LICENSE).
