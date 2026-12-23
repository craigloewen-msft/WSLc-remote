#!/usr/bin/env bash
#
# wslc-remote installer.
#
#   curl -fsSL https://raw.githubusercontent.com/craigloewen-msft/WSLc-remote/main/install.sh | bash
#
# Installs the `wslc` binary (with a `container` alias) into ~/.local/bin and
# its one external dependency: `unfsd` (UNFS3 userspace NFSv3 server), built
# from the official UNFS3 release with wslc-remote's patches as
# `wslc-remote-unfsd`. Distro packages of unfs3 aren't used: they truncate
# files the container opens with O_CREAT (see patch_unfs3_source below).
#
# `wslc` is a static Linux binary. Piped from curl, the installer downloads it
# from the GitHub release; run from a clone, it builds the clone with cargo.
#
# Options (also settable via env):
#   --dir DIR        install directory        (WSLC_REMOTE_INSTALL_DIR, default ~/.local/bin)
#   --ref TAG        release to install       (WSLC_REMOTE_REF, default latest)
#   --skip-deps      do not touch unfsd       (WSLC_REMOTE_SKIP_DEPS=1)
#   --help
#
set -euo pipefail

REPO_SLUG="${WSLC_REMOTE_REPO:-craigloewen-msft/WSLc-remote}"
REF="${WSLC_REMOTE_REF:-latest}"
INSTALL_DIR="${WSLC_REMOTE_INSTALL_DIR:-$HOME/.local/bin}"
SKIP_DEPS="${WSLC_REMOTE_SKIP_DEPS:-0}"
BIN_NAME="wslc"
UNFS3_VERSION="${WSLC_REMOTE_UNFS3_VERSION:-0.11.0}"
# The patched unfsd the installer builds; `wslc` uses only this one (or WSLC_REMOTE_UNFSD).
UNFSD_NAME="wslc-remote-unfsd"
# In the binary since the last patch was added: one without it is built again.
UNFSD_MARKER="wslc-remote: change notifications, in the runtime VM too"

# The installer is normally piped into bash, so its own source arrives on stdin.
# Nothing below may read stdin.
info() { printf '\033[36m[wslc-remote]\033[0m %s\n' "$*"; }
warn() { printf '\033[33m[wslc-remote] warning:\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[31m[wslc-remote] error:\033[0m %s\n' "$*" >&2; exit 1; }

usage() {
  cat <<'EOF'
wslc-remote installer — installs the `wslc` command into ~/.local/bin.

  curl -fsSL https://raw.githubusercontent.com/craigloewen-msft/WSLc-remote/main/install.sh | bash

Piped from curl, it downloads the prebuilt binary from the GitHub release.
Run from a clone (./install.sh), it builds that clone with cargo instead.

Options (also settable via env):
  --dir DIR     install directory        (WSLC_REMOTE_INSTALL_DIR, default ~/.local/bin)
  --ref TAG     release to install       (WSLC_REMOTE_REF, default latest)
  --skip-deps   do not touch unfsd       (WSLC_REMOTE_SKIP_DEPS=1)
  -h, --help    show this help
EOF
  exit 0
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dir)        shift; [[ $# -gt 0 ]] || die "--dir requires an argument"; INSTALL_DIR="$1" ;;
    --dir=*)      INSTALL_DIR="${1#*=}" ;;
    --ref)        shift; [[ $# -gt 0 ]] || die "--ref requires an argument"; REF="$1" ;;
    --ref=*)      REF="${1#*=}" ;;
    --skip-deps)  SKIP_DEPS=1 ;;
    -h|--help)    usage ;;
    *)            die "unknown option '$1' (try --help)" ;;
  esac
  shift
done

# ---------------------------------------------------------------------------
# Preflight

if [[ -z "${BASH_VERSINFO:-}" || ${BASH_VERSINFO[0]} -lt 4 ]]; then
  die "bash 4 or newer is required (run this with bash, not sh)"
fi

DOWNLOADER=""
if command -v curl >/dev/null 2>&1; then DOWNLOADER=curl
elif command -v wget >/dev/null 2>&1; then DOWNLOADER=wget
fi

if ! grep -qiE 'microsoft|wsl' /proc/version 2>/dev/null; then
  warn "this does not look like a WSL distro; wslc-remote only makes sense inside WSL"
fi

if ! command -v wslc.exe >/dev/null 2>&1 && [[ ! -x "/mnt/c/Program Files/WSL/wslc.exe" ]]; then
  warn "could not find wslc.exe — install WSL container support, or set \$WSLC to its path"
fi

ARCH="$(uname -m)"
case "$ARCH" in
  x86_64|aarch64) ;;
  arm64) ARCH=aarch64 ;;
  *) die "unsupported CPU architecture '$ARCH' (wslc-remote ships x86_64 and aarch64 builds)" ;;
esac

# ---------------------------------------------------------------------------
# Install the binary

fetch_to() {
  local url="$1" dest="$2"
  case "$DOWNLOADER" in
    curl) curl -fsSL "$url" -o "$dest" ;;
    wget) wget -qO "$dest" "$url" ;;
    *)    die "need curl or wget to download $url" ;;
  esac
}

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

staged="$TMP_DIR/$BIN_NAME"

# build_from_source <dir> : builds the crate in <dir> and stages its binary.
# It's built for musl so it's static: `wslc --wslg` runs this same binary in a
# FROM-scratch relay container inside the runtime VM.
build_from_source() {
  local src="$1" target="$ARCH-unknown-linux-musl" out
  command -v cargo >/dev/null 2>&1 \
    || die "building from source needs Rust's cargo (https://rustup.rs); or install a release: curl -fsSL https://raw.githubusercontent.com/$REPO_SLUG/main/install.sh | bash"
  if command -v rustup >/dev/null 2>&1 && ! rustup target list --installed 2>/dev/null | grep -qx "$target"; then
    info "adding the Rust target $target"
    rustup target add "$target" >/dev/null 2>&1 || warn "could not add the Rust target $target"
  fi
  info "building $src with cargo (target $target)"
  if cargo build --manifest-path "$src/Cargo.toml" --release --locked --quiet --target "$target"; then
    out="$src/target/$target/release/$BIN_NAME"
  else
    warn "could not build for $target; building a dynamically linked binary instead (--wslg will be unavailable)"
    cargo build --manifest-path "$src/Cargo.toml" --release --locked --quiet || die "cargo build failed"
    out="$src/target/release/$BIN_NAME"
  fi
  cp "$out" "$staged"
}

# Run from a clone and we build that clone, so the repo is testable before it
# is ever released.
self_dir=""
if [[ -n "${BASH_SOURCE[0]:-}" && -f "${BASH_SOURCE[0]}" ]]; then
  self_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fi

if [[ -n "$self_dir" && -f "$self_dir/Cargo.toml" && -f "$self_dir/src/main.rs" ]]; then
  build_from_source "$self_dir"
else
  asset="wslc-remote-$ARCH-linux"
  if [[ "$REF" == latest ]]; then
    url="https://github.com/$REPO_SLUG/releases/latest/download/$asset"
  else
    url="https://github.com/$REPO_SLUG/releases/download/$REF/$asset"
  fi
  info "downloading $asset ($REF release of $REPO_SLUG)"
  fetch_to "$url" "$staged" || die "download failed: $url"
  if fetch_to "$url.sha256" "$TMP_DIR/sha256" 2>/dev/null && command -v sha256sum >/dev/null 2>&1; then
    want="$(cut -d' ' -f1 "$TMP_DIR/sha256")"
    got="$(sha256sum "$staged" | cut -d' ' -f1)"
    [[ "$want" == "$got" ]] || die "checksum mismatch for $url (expected $want, got $got)"
  else
    warn "could not verify the download's checksum"
  fi
fi

[[ "$(head -c4 "$staged" | od -An -c | tr -d ' ')" == '177ELF' ]] \
  || die "the staged $BIN_NAME is not a Linux binary (got HTML?)"
chmod +x "$staged"
version="$("$staged" _version 2>/dev/null)" || true
[[ "$version" == wslc-remote* ]] || die "the staged $BIN_NAME does not run or is not wslc-remote"

mkdir -p "$INSTALL_DIR" || die "cannot create install directory: $INSTALL_DIR"
[[ -w "$INSTALL_DIR" ]] || die "install directory is not writable: $INSTALL_DIR"

target="$INSTALL_DIR/$BIN_NAME"
# Staged beside the target so the final mv is a rename: a running wslc (e.g. a
# WSLg bridge) keeps its old binary instead of failing with "text file busy".
cp "$staged" "$target.new.$$"
mv -f "$target.new.$$" "$target"
info "installed $target ($version)"

container_alias="$INSTALL_DIR/container"
if [[ -e "$container_alias" || -L "$container_alias" ]] \
    && [[ "$(readlink -f "$container_alias")" != "$(readlink -f "$target")" ]]; then
  warn "not replacing existing command: $container_alias"
else
  ln -sfn "$BIN_NAME" "$container_alias"
  info "installed alias $container_alias -> $BIN_NAME"
fi

# ---------------------------------------------------------------------------
# unfsd — UNFS3's official release, built with wslc-remote's patches as
# $UNFSD_NAME. Distro packages of unfs3 aren't used: they all have the CREATE
# truncation bug patch_unfs3_source fixes, which empties files in this distro.

UNFSD_PATH="$INSTALL_DIR/$UNFSD_NAME"

manual_unfsd_instructions() {
  local reason="$1"
  cat >&2 <<EOF

$(printf '\033[33m')wslc-remote is installed, but its one dependency is missing.$(printf '\033[0m')

  Missing: $UNFSD_NAME — UNFS3's userspace NFSv3 server, with wslc-remote's patches.
  Why:     wslc-remote serves each host bind mount over a loopback NFS export,
           which is what makes it faster than the default virtiofs share.
  Reason:  $reason

  Install UNFS3's build dependencies, then run this installer again:

    Debian/Ubuntu: sudo apt-get install build-essential flex bison pkg-config libtirpc-dev rpcsvc-proto
    Fedora/RHEL:   sudo dnf install make gcc flex bison pkgconf-pkg-config libtirpc-devel
    openSUSE:      sudo zypper install make gcc flex bison pkg-config libtirpc-devel
    Arch:          sudo pacman -S --needed base-devel flex bison libtirpc

  Don't point WSLC_REMOTE_UNFSD at a packaged or self-built unfsd without the
  patches: it truncates files the container opens.

  Then verify everything with:

    $BIN_NAME _check

EOF
}

# install_build_deps <sudo> : installs what building UNFS3's release needs.
install_build_deps() {
  local sudo_cmd="$1" pm
  if command -v apt-get >/dev/null 2>&1; then
    info "installing UNFS3 build dependencies with apt-get"
    $sudo_cmd apt-get update -qq \
      && $sudo_cmd apt-get install -y build-essential flex bison pkg-config libtirpc-dev rpcsvc-proto
  elif command -v dnf >/dev/null 2>&1 || command -v yum >/dev/null 2>&1; then
    pm="$(command -v dnf || command -v yum)"
    info "installing UNFS3 build dependencies with $(basename "$pm")"
    $sudo_cmd "$pm" install -y make gcc flex bison pkgconf-pkg-config libtirpc-devel
  elif command -v zypper >/dev/null 2>&1; then
    info "installing UNFS3 build dependencies with zypper"
    $sudo_cmd zypper --non-interactive install make gcc flex bison pkg-config libtirpc-devel
  elif command -v pacman >/dev/null 2>&1; then
    info "installing UNFS3 build dependencies with pacman"
    $sudo_cmd pacman -S --needed --noconfirm base-devel flex bison libtirpc
  else
    warn "no supported package manager found (apt-get, dnf, zypper, pacman); building with what is installed"
  fi
}

# patch_unfs3_source <dir> : applies wslc-remote's patches to UNFS3's source.
patch_unfs3_source() {
  local src="$1"
  # 1. CREATE: every UNFS3 release opens the file with O_TRUNC, so an UNCHECKED
  #    CREATE of an existing file empties it. Linux 6.12+ NFSv3 clients send one
  #    for every O_CREAT open of a name not in their cache (nfs_atomic_open_v23:
  #    `>>`, lock files, SQLite, ...), with size 0 only for O_TRUNC. Truncate only
  #    when the client sets size 0, as RFC 1813 (and Linux's nfsd) do; atomic_attr
  #    already rejects any other size.
  sed -i \
    -e 's/^\([[:space:]]*int flags = O_RDWR | O_CREAT\) | O_TRUNC \(| O_NONBLOCK;\)$/\1 \2/' \
    -e '/^[[:space:]]*result\.status = join(result\.status, atomic_attr(new_attr));$/a\
        if (new_attr.size.set_it == TRUE)\
            flags = flags | O_TRUNC;' \
    "$src/nfs.c" || return 1
  grep -qx '    int flags = O_RDWR | O_CREAT | O_NONBLOCK;' "$src/nfs.c" || return 1
  [[ "$(grep -cx '            flags = flags | O_TRUNC;' "$src/nfs.c")" == 1 ]] || return 1

  # 2. IPv4 sockets.
  # WSL's virtioproxy/Consomme socket shim returns a positive HRESULT-like value
  # when UNFS3 binds an IPv4-mapped address through an IPv6 socket. Force a real
  # IPv4 socket for IPv4 bind addresses; native IPv6 behavior remains unchanged.
  sed -i \
    -e '/^[[:space:]]*sock = socket(PF_INET6, SOCK_DGRAM, 0);$/,+3c\
    if (IN6_IS_ADDR_V4MAPPED(\&opt_bind_addr) ||\
        IN6_IS_ADDR_V4COMPAT(\&opt_bind_addr)) {\
        sock = socket(PF_INET, SOCK_DGRAM, 0);\
    } else {\
        sock = socket(PF_INET6, SOCK_DGRAM, 0);\
        if ((sock == -1) \&\& (errno == EAFNOSUPPORT))\
            sock = socket(PF_INET, SOCK_DGRAM, 0);\
    }' \
    -e '/^[[:space:]]*sock = socket(PF_INET6, SOCK_STREAM, 0);$/,+3c\
    if (IN6_IS_ADDR_V4MAPPED(\&opt_bind_addr) ||\
        IN6_IS_ADDR_V4COMPAT(\&opt_bind_addr)) {\
        sock = socket(PF_INET, SOCK_STREAM, 0);\
    } else {\
        sock = socket(PF_INET6, SOCK_STREAM, 0);\
        if ((sock == -1) \&\& (errno == EAFNOSUPPORT))\
            sock = socket(PF_INET, SOCK_STREAM, 0);\
    }' \
    "$src/daemon.c" || return 1

  # 3. Change notifications (see src/notify.rs). A file watcher in a container
  #    only hears of what its own kernel does, so wslc-remote's notifier repeats
  #    each change made in this distro through the NFS mount: it creates the new
  #    file, removes the deleted one, sets the mtime of the edited one. The
  #    change is made already, so the server only has to agree: it answers the
  #    notifier, known by a supplementary group no one else has, as if it did
  #    what was asked, and touches nothing.
  cat >"$src/notify.h" <<'EOF' || return 1
/* wslc-remote: requests from its change notifier. See install.sh. */
#define NOTIFY_GID 1465076803   /* "WSLC" */
#define NOTIFY_DIR_GID 1465076804       /* what is gone was a directory */

static int has_group_id(struct svc_req *req, unsigned int gid)
{
    struct authunix_parms *auth = (struct authunix_parms *) req->rq_clntcred;
    unsigned int i;

    if (req->rq_cred.oa_flavor != AUTH_UNIX)
        return 0;
    for (i = 0; i < auth->aup_len; i++)
        if ((unsigned int) auth->aup_gids[i] == gid)
            return 1;
    return 0;
}

#define notifying(req) has_group_id(req, NOTIFY_GID)

#ifdef NOTIFY_OPS
/* install.sh looks for this in the binary (UNFSD_MARKER). */
static const char notify_marker[] __attribute__ ((used)) =
    "wslc-remote: change notifications, in the runtime VM too";

/* Files as clients last left them: their watchers know of those changes. */
static struct {
    dev_t dev;
    ino_t ino;
    off_t size;
    struct timespec mtime;
} notify_known[1024];

static void notify_wrote(const char *path, struct svc_req *req)
{
    backend_statstruct buf;

    if (notifying(req) || backend_lstat(path, &buf) == -1)
        return;
    notify_known[buf.st_ino % 1024].dev = buf.st_dev;
    notify_known[buf.st_ino % 1024].ino = buf.st_ino;
    notify_known[buf.st_ino % 1024].size = buf.st_size;
    notify_known[buf.st_ino % 1024].mtime = buf.st_mtim;
}

/* SETATTR of what was edited here, unless a client did it. */
static nfsstat3 notify_edited(const char *path)
{
    backend_statstruct buf;

    if (backend_lstat(path, &buf) == -1)
        return NFS3ERR_NOENT;
    if (notify_known[buf.st_ino % 1024].dev == buf.st_dev &&
        notify_known[buf.st_ino % 1024].ino == buf.st_ino &&
        notify_known[buf.st_ino % 1024].size == buf.st_size &&
        notify_known[buf.st_ino % 1024].mtime.tv_sec == buf.st_mtim.tv_sec &&
        notify_known[buf.st_ino % 1024].mtime.tv_nsec == buf.st_mtim.tv_nsec)
        return NFS3ERR_ACCES;
    return NFS3_OK;
}

/* REMOVE, RMDIR or RENAME of what was deleted here. If it is there again, the
   client must not take it for gone. */
static nfsstat3 notify_gone(const char *obj)
{
    backend_statstruct buf;

    return backend_lstat(obj, &buf) == -1 ? NFS3_OK : NFS3ERR_ACCES;
}

/* LOOKUP of what was deleted here: a handle and attributes to remove it by. */
static nfsstat3 notify_missing(const char *dir, LOOKUP3args * argp,
                               struct svc_req *req, char *fhbuf,
                               LOOKUP3resok * ok)
{
    static uint64 count = 0;
    backend_statstruct buf;
    unfs3_fh_t *fh;

    /* Unless it is a client's search for a free name, to rename an open file
       to before removing it: that goes on until it finds one. */
    if (strncmp(argp->what.name, ".nfs", 4) == 0 ||
        backend_lstat(dir, &buf) == -1)
        return NFS3ERR_NOENT;
    buf.st_mode =
        has_group_id(req, NOTIFY_DIR_GID) ? S_IFDIR | 0755 : S_IFREG | 0644;
    buf.st_nlink = 1;
    buf.st_size = 0;
    buf.st_ino = (buf.st_ino ^ 0x5753000000000000ULL) + ++count;
    fh = fh_extend(argp->what.dir, buf.st_dev, buf.st_ino, 0);
    if (!fh)
        return NFS3ERR_NAMETOOLONG;
    ok->object = fh_encode(fh, fhbuf);
    ok->obj_attributes = get_post_buf(buf, req);
    return NFS3_OK;
}

/* MKNOD or MKDIR of what was created here: what is there now. */
static nfsstat3 notify_created(nfs_fh3 dir, const char *obj,
                               struct svc_req *req, post_op_fh3 * fh,
                               post_op_attr * attr)
{
    backend_statstruct buf;

    if (backend_lstat(obj, &buf) == -1)
        return NFS3ERR_NOENT;
    /* Or the next request for it searches the whole directory. */
    fh_cache_add(buf.st_dev, buf.st_ino, obj);
    *fh = fh_extend_type(dir, obj, buf.st_mode & S_IFMT);
    *attr = get_post_cached(req);
    return NFS3_OK;
}
#endif
EOF
  # Each handler answers the notifier before it would act. In attr.c, the owner
  # `-s` reports is the client's, so the notifier gets the last client's.
  local ok='result\.status == NFS3_OK)' notify='    if (notifying(rqstp))\n        result.status ='
  sed -i \
    -e 's/^#include "Config\/exports\.h"$/&\n#define NOTIFY_OPS\n#include "notify.h"/' \
    -e "/^SETATTR3res/,/^}/s/^    \(if ($ok\)\$/$notify notify_edited(path);\n    else \1/" \
    -e "/^\(REMOVE\|RMDIR\)3res/,/^}/s/^    \(if ($ok {\)\$/$notify notify_gone(obj);\n    else \1/" \
    -e "/^MKDIR3res/,/^}/s/^    \(if ($ok {\)\$/$notify notify_created(argp->where.dir, obj, rqstp,\n            \&result.MKDIR3res_u.resok.obj, \&result.MKDIR3res_u.resok.obj_attributes);\n    else \1/" \
    -e "/^MKNOD3res/,/^}/s/^    \(if ($ok {\)\$/$notify notify_created(argp->where.dir, obj, rqstp,\n            \&result.MKNOD3res_u.resok.obj, \&result.MKNOD3res_u.resok.obj_attributes);\n    else \1/" \
    -e '/^RENAME3res/,/^}/s/^\( *\)res = backend_rename(from_obj, to_obj);$/\1if (notifying(rqstp)) {\n\1    res = notify_gone(from_obj) == NFS3_OK ? 0 : -1;\n\1    errno = EACCES;\n\1} else\n\1    res = backend_rename(from_obj, to_obj);/' \
    -e '/^LOOKUP3res/,/^}/s/^        if (res == -1)$/        if (res == -1 \&\& errno == ENOENT \&\& notifying(rqstp))\n            result.status = notify_missing(path, argp, rqstp, fhbuf,\n                \&result.LOOKUP3res_u.resok);\n        else if (res == -1)/' \
    -e "/^CREATE3res/,/^}/s/^    \/\* Try to open the file \*\/\$/$notify NFS3ERR_ACCES;\n\n&/" \
    -e '/^\(SETATTR\|WRITE\)3res/,/^}/s/^    \/\* overlaps with resfail \*\/$/    notify_wrote(path, rqstp);\n\n&/' \
    -e '/^CREATE3res/,/^}/s/^    \/\* overlaps with resfail \*\/$/    notify_wrote(obj, rqstp);\n\n&/' \
    "$src/nfs.c" || return 1
  [[ "$(grep -c 'notifying(rqstp)' "$src/nfs.c") $(grep -c '^    notify_wrote(' "$src/nfs.c")" == "8 3" ]] || return 1
  sed -i \
    -e 's/^#include "Config\/exports\.h"$/&\n#include "notify.h"/' \
    -e 's/^            req_gid = auth->aup_gid;$/&\n        }\n        {\n            static unsigned int last_uid = 0, last_gid = 0;\n\n            if (notifying(req)) {\n                req_uid = last_uid;\n                req_gid = last_gid;\n            } else {\n                last_uid = req_uid;\n                last_gid = req_gid;\n            }/' \
    "$src/attr.c" || return 1
  [[ "$(grep -c 'notifying(req)' "$src/attr.c")" == 1 ]] || return 1

  # 4. Times in full. UNFS3 reports whole seconds, so a client that read a file
  #    keeps what it has if the file is written again, at the same size, within
  #    the second (a save, then a formatter's).
  sed -i \
    -e 's/^\(.*pre_op.*\.\([mc]\)time\.nseconds = \)0;$/\1st_cache.st_\2tim.tv_nsec;/' \
    -e 's/^\(.*post_op.*\.\([amc]\)time\.nseconds = \)0;$/\1buf.st_\2tim.tv_nsec;/' \
    "$src/attr.c" || return 1
  [[ "$(grep -c 'nseconds = .*\.st_[amc]tim\.tv_nsec;' "$src/attr.c")" == 5 ]] || return 1

  # 5. A server next to its client. In the runtime VM (see src/drive.rs), the
  #    kernel may write the client's pages back to get the memory unfsd asks
  #    for, and so wait for unfsd itself. PR_SET_IO_FLUSHER rules that out. Only
  #    root may set it, as unfsd is there.
  sed -i \
    -e 's/^#include <sys\/types\.h>$/&\n#include <sys\/prctl.h>/' \
    -e 's/^        unfs3_svc_run();$/        prctl(57 \/* PR_SET_IO_FLUSHER *\/, 1, 0, 0, 0);\n&/' \
    "$src/daemon.c" || return 1
  [[ "$(grep -c 'prctl(57 ' "$src/daemon.c")" == 1 ]] || return 1
}

build_unfsd() {
  local sudo_cmd=""
  local archive="$TMP_DIR/unfs3-$UNFS3_VERSION.tar.gz"
  local source_dir="$TMP_DIR/unfs3-$UNFS3_VERSION"
  local build_log="$TMP_DIR/unfs3-build.log"
  local url="https://github.com/unfs3/unfs3/releases/download/unfs3-$UNFS3_VERSION/unfs3-$UNFS3_VERSION.tar.gz"

  if [[ $EUID -ne 0 ]] && command -v sudo >/dev/null 2>&1; then sudo_cmd="sudo"; fi
  if [[ $EUID -ne 0 && -z "$sudo_cmd" ]]; then
    warn "not running as root and no sudo available; building UNFS3 with what is installed"
  else
    install_build_deps "$sudo_cmd" || warn "installing UNFS3's build dependencies failed; trying to build anyway"
  fi

  info "compiling UNFS3 $UNFS3_VERSION from its official release with wslc-remote's patches (build output is shown only on failure)"
  fetch_to "$url" "$archive" \
    || { manual_unfsd_instructions "could not download $url"; return 1; }
  tar -xzf "$archive" -C "$TMP_DIR" \
    || { manual_unfsd_instructions "could not extract $archive"; return 1; }
  patch_unfs3_source "$source_dir" \
    || { manual_unfsd_instructions "could not apply wslc-remote's patches to UNFS3 $UNFS3_VERSION"; return 1; }
  (
    cd "$source_dir"
    ./configure
    make -j"$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)"
  ) >"$build_log" 2>&1 || {
    tail -n 40 "$build_log" >&2
    manual_unfsd_instructions "UNFS3 failed to build"
    return 1
  }

  install -m 0755 "$source_dir/unfsd" "$UNFSD_PATH" \
    || { manual_unfsd_instructions "could not install $UNFSD_PATH"; return 1; }
  info "installed $UNFSD_PATH"
}

UNFSD_OK=1
if [[ "$SKIP_DEPS" == 1 ]]; then
  info "skipping dependency check (--skip-deps)"
elif [[ -x "$UNFSD_PATH" ]] && grep -qaF "$UNFSD_MARKER" "$UNFSD_PATH"; then
  info "found $UNFSD_PATH"
elif [[ -x "$UNFSD_PATH" ]]; then
  info "$UNFSD_PATH lacks patches this version relies on: building it again"
  build_unfsd || warn "keeping the old $UNFSD_PATH: file watchers in containers won't hear of changes made in this distro"
elif ! build_unfsd; then
  # build_unfsd already explained why.
  UNFSD_OK=0
fi
if [[ -n "${WSLC_REMOTE_UNFSD:-}" ]]; then
  warn "WSLC_REMOTE_UNFSD is set, so $BIN_NAME uses $WSLC_REMOTE_UNFSD instead of $UNFSD_PATH;
  unless it has wslc-remote's patches, it truncates files the container opens"
fi

# ---------------------------------------------------------------------------
# PATH and collisions

PATH_UPDATED=0
case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *)
    printf -v path_line 'export PATH=%q:$PATH' "$INSTALL_DIR"
    for profile in "$HOME/.profile" "$HOME/.bashrc"; do
      touch "$profile"
      grep -Fqx "$path_line" "$profile" || printf '\n%s\n' "$path_line" >>"$profile"
    done
    info "added $INSTALL_DIR to PATH for new shells"
    PATH_UPDATED=1
    ;;
esac

# wslc-remote installs itself as `wslc`, shadowing anything else with that name.
existing="$(command -v "$BIN_NAME" 2>/dev/null || true)"
if [[ -n "$existing" && "$existing" != "$target" ]]; then
  warn "another '$BIN_NAME' is earlier on your PATH and will win: $existing
  (wslc-remote was installed at $target)"
fi

echo
if [[ "$UNFSD_OK" == 1 ]]; then
  if [[ "$PATH_UPDATED" == 1 ]]; then
    info "done. Refresh PATH in this shell, then verify:"
    printf '  export PATH=%q:$PATH\n  %s _check\n' "$INSTALL_DIR" "$BIN_NAME"
  else
    info "done. Verify with:  $BIN_NAME _check"
  fi
else
  if [[ "$PATH_UPDATED" == 1 ]]; then
    info "done — install $UNFSD_NAME (see above), then refresh PATH and verify:"
    printf '  export PATH=%q:$PATH\n  %s _check\n' "$INSTALL_DIR" "$BIN_NAME"
  else
    info "done — install $UNFSD_NAME (see above), then verify with:  $BIN_NAME _check"
  fi
fi
