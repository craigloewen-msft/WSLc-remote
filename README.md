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

## Requirements

- WSL with container support (provides `wslc.exe`)
- **WSL localhost forwarding** between the container runtime VM and your distro. Both
  `networkingMode=mirrored` and `networkingMode=virtioproxy` (`Consomme`) are supported.
  Run `wslc _check` to test the actual connection instead of relying on the configured
  mode name. After changing `%USERPROFILE%\.wslconfig`, run `wsl --shutdown`.
- bash 4+
- **`wslc-remote-unfsd`**: the [UNFS3](https://github.com/unfs3/unfs3) userspace NFSv3 server,
  built from its official release with wslc-remote's patches. This is the only extra
  dependency. The installer builds it (about a minute) into the install directory and
  installs the build dependencies with apt-get, dnf, zypper or pacman.

  Distro packages of unfs3 and plain source builds aren't used. When a Linux 6.12+ NFS
  client opens an existing file with `O_CREAT` (`>>`, lock files, SQLite) and hasn't looked
  the name up yet, it sends an `UNCHECKED` CREATE. Stock UNFS3 answers that by truncating
  the file. The installer patches UNFS3 to truncate only when the client asks for size 0,
  as RFC 1813 says. `wslc _check` tests for this.
- `flock` (util-linux, part of nearly every distro)

## Usage

Anything you'd run with `wslc`:

```sh
# host bind mounts are transparently served over NFS
wslc run -v $(pwd):/work -w /work --rm debian:trixie-slim bash

# read-only binds stay read-only (the NFS export is read-only too)
wslc run -v $(pwd):/src:ro -v /home/me/data:/data --rm alpine sh

# --mount works as well
wslc run --mount type=bind,source=$(pwd),target=/work --rm alpine sh

# after `wsl --shutdown` or a reboot, start/restart/exec bring the container's shares back first
wslc start my-container
wslc exec -it my-container bash

# everything else is forwarded straight to the real wslc
wslc images
wslc inspect my-container
```

`wslc container run|create|start|restart|exec` work the same way, and `wslc --session NAME ...` does
it all in that session (a share belongs to the session it was made in).

`wslc volume remove` / `wslc volume prune` also tear down the matching NFS share. All other
`volume` subcommands pass straight through.

Some tools run `docker run ...` through a `docker` → `wslc` shim. For them, `run` and `create`
also give these options their docker meaning:

- `--init`: the runtime VM's `docker-init` (tini) runs as the container's PID 1, from a
  read-only `wslc-remote-init` volume, so zombies are reaped and `stop` is quick.
- `-v /path/to/file:/ctr`: a file is bound by its Windows path (wslc would otherwise bind a new,
  empty directory on `C:`). A missing `-v` source directory is created.
- `-e NAME`: the value comes from your environment, passed on through `WSLENV` so it stays off
  the command line; an unset `NAME` is dropped. Values given as `-e NAME=VALUE` are masked in
  wslc-remote's log line. `exec` does the same.
- `--env-file`, `--cidfile`: Linux paths work (`--env-file` in `exec` too).

`wslc run --help`, `wslc create --help` and `wslc exec --help` list these after wslc's own help,
which can't know about them.

wslc-remote adds a few commands of its own, all `_`-prefixed so they can never collide with a
current or future `wslc` subcommand: `wslc _check` and `wslc _help`, plus three for tools that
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
localhost forwarding instead of virtiofs. Shares are reused across runs and torn down with their
volume.

The NFS servers run in your distro, so `wsl --shutdown` or a reboot stops them; containers and
volumes stay. `wsl --shutdown` doesn't stop the runtime VM either: running containers keep
running, and whatever touches their shares waits (the mounts are `hard`) until the server is
back. So `start`, `restart` and `exec` first look up the shares the containers use and restart
their servers on the same port when it's free, which lets those mounts, and whatever waits on
them, carry on. A mount that's gone (after a reboot) is mounted again. A container without
shares starts right away. A mount that can't be brought back under a *running* container is
refused: stop the container, then start it. This needs `wslc` in WSL: a `wslc.exe` run straight
from Windows can't restart a server in a distro that isn't running.

Containers with a restart policy (`--restart always`, `unless-stopped`, `on-failure`) are
restarted by wslc 3.1+ itself when their session starts again, after a reboot for example. That
doesn't go through wslc-remote, so they run on an empty directory instead of your files until you
`wslc stop` and `wslc start` them; `run` and `create` warn about it.

Commands that use the same share wait for each other (up to a minute); commands on different
shares don't. Image pulls happen before that, and a starting container keeps its shares locked
only until it runs. `wslc volume prune` waits for all of them.

wslc-remote only ever stops a server it can tell is its own: the exact command line it started,
listening on the share's port. A port taken by anything else is left alone, and the share moves.

## Troubleshooting

`wslc volume remove <volume>` always cleans a share up, even when its server can't be verified.
To do it by hand instead, stop the share's `wslc-remote-unfsd` (its command line ends in
`<volume>.exports`) and delete its files:

```sh
rm -f ~/.local/state/wslc-remote/shares/<volume>.* ~/.local/state/wslc-remote/<volume>.*
```

Each server's log is `~/.local/state/wslc-remote/<volume>.log`.

## Tests

`bash tests/run.sh` checks how containers' shares are found, the lifecycle locks and the
`start`/`restart`/`exec` argument parsing, with a stub in place of `wslc.exe`
(`tests/stub-wslc`). It needs no container runtime.

`tests/restart-repro.ps1` runs the real thing from PowerShell: a container with a share, then
`wsl --shutdown`, then `wslc start`. It shuts down every running WSL distro.

## Configuration

| Variable | Default | |
|---|---|---|
| `WSLC` | `wslc.exe` on PATH, else `/mnt/c/Program Files/WSL/wslc.exe` | path to the real wslc CLI |
| `WSLC_REMOTE_UNFSD` | `wslc-remote-unfsd` next to `wslc`, else on PATH | path to a patched unfsd binary (see Requirements) |
| `WSLC_REMOTE_BASE_PORT` | `12049` | first port in the range used for NFS servers |
| `WSLC_REMOTE_STATE` | `~/.local/state/wslc-remote` | share state, logs, exports |

The installer also takes `--dir DIR`, `--ref REF` and `--skip-deps`.

## Uninstall

```sh
wslc volume prune           # tear down any remaining NFS shares first
rm -f ~/.local/bin/wslc ~/.local/bin/container ~/.local/bin/wslc-remote-unfsd
rm -rf ~/.local/state/wslc-remote
```

## Support

Although I do work on the WSL team, this is being submitted as a community project from me personally (Craig Loewen) not as a representative of the WSL team. So this project will have community level support. Please treat it as you would any other open source community project. 

## License

MIT. See [LICENSE](LICENSE).
