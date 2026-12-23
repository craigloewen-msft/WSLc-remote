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
# In that binary since the last patch was added: one without it is built again.
UNFSD_MARKER="wslc-remote: change notifications"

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

  # 3. File times in full. UNFS3 reports whole seconds, so a client that read a
  #    file misses that it was written again, at the same size, within the second.
  sed -i \
    -e 's/^\(.*pre_op.*\.\([mc]\)time\.nseconds = \)0;$/\1st_cache.st_\2tim.tv_nsec;/' \
    -e 's/^\(.*post_op.*\.\([amc]\)time\.nseconds = \)0;$/\1buf.st_\2tim.tv_nsec;/' \
    "$src/attr.c" || return 1
  [[ "$(grep -c 'nseconds = .*\.st_[amc]tim\.tv_nsec;' "$src/attr.c")" == 5 ]] || return 1

  # 4. Change notifications: every NFS request goes through notify_call.
  cat >"$src/notify.h" <<'EOF' || return 1
/*
 * wslc-remote: change notifications. What changes on this side is repeated
 * through the NFS mount (src/notify.rs), for the inotify over there. It has
 * happened already, so nothing is done here for those requests, known by a
 * supplementary group: they are only told that it was.
 */
#define NOTIFY_GID 1465076803   /* "WSLC" */
#define NOTIFY_GONE_GID 1465076804      /* also has it while it removes */

/* install.sh looks for this in the binary. */
static const char notify_marker[] __attribute__ ((used)) =
    "wslc-remote: change notifications";

/* Files as clients last left them: those changes aren't news over there. */
static fattr3 notify_known[1024];

static void notify_know(post_op_attr * attr)
{
    fattr3 *file = &attr->post_op_attr_u.attributes;

    if (attr->attributes_follow)
        notify_known[file->fileid % 1024] = *file;
}

static int notify_group(struct authunix_parms *auth, gid_t gid)
{
    unsigned int i;

    for (i = 0; i < auth->aup_len; i++)
        if (auth->aup_gids[i] == gid)
            return 1;
    return 0;
}

static char *notify_call(char *(*local) (char *, struct svc_req *),
                         char *args, struct svc_req *req)
{
    static uid_t uid = 0;
    static gid_t gid = 0;
    static uint64 missing = 0;
    static union {
        nfsstat3 status;
        MKNOD3res mknod;        /* and MKDIR3res */
        RENAME3res rename;
    } done;
    struct authunix_parms *auth = (struct authunix_parms *) req->rq_clntcred;
    char *result;
    LOOKUP3res *found;
    fattr3 *now, *known;

    if (req->rq_cred.oa_flavor != AUTH_UNIX)
        return local(args, req);

    if (!notify_group(auth, NOTIFY_GID)) {
        uid = auth->aup_uid;
        gid = auth->aup_gid;
        result = local(args, req);
        if (*(nfsstat3 *) result != NFS3_OK)
            return result;
        if (req->rq_proc == NFSPROC3_WRITE)
            notify_know(&((WRITE3res *) result)->WRITE3res_u.resok.file_wcc.after);
        else if (req->rq_proc == NFSPROC3_SETATTR)
            notify_know(&((SETATTR3res *) result)->SETATTR3res_u.resok.obj_wcc.after);
        else if (req->rq_proc == NFSPROC3_CREATE)
            notify_know(&((CREATE3res *) result)->CREATE3res_u.resok.obj_attributes);
        return result;
    }

    /* With -s, files belong to whoever asks: let that stay the last client. */
    auth->aup_uid = uid;
    auth->aup_gid = gid;
    memset(&done, 0, sizeof(done));
    done.status = NFS3ERR_ACCES;

    switch (req->rq_proc) {
        case NFSPROC3_SETATTR:
            result = (char *) nfsproc3_getattr_3_svc((GETATTR3args *) args, req);
            now = &((GETATTR3res *) result)->GETATTR3res_u.resok.obj_attributes;
            known = &notify_known[now->fileid % 1024];
            if (known->fileid != now->fileid || known->size != now->size ||
                known->mtime.seconds != now->mtime.seconds ||
                known->mtime.nseconds != now->mtime.nseconds)
                done.status = ((GETATTR3res *) result)->status;
            return (char *) &done;

        case NFSPROC3_MKNOD:
        case NFSPROC3_MKDIR:
            /* What is there now is what was created. */
            found = nfsproc3_lookup_3_svc((LOOKUP3args *) args, req);
            done.status = found->status;
            if (found->status == NFS3_OK) {
                done.mknod.MKNOD3res_u.resok.obj.handle_follows = TRUE;
                done.mknod.MKNOD3res_u.resok.obj.post_op_fh3_u.handle =
                    found->LOOKUP3res_u.resok.object;
                done.mknod.MKNOD3res_u.resok.obj_attributes =
                    found->LOOKUP3res_u.resok.obj_attributes;
            }
            return (char *) &done;

        case NFSPROC3_REMOVE:
        case NFSPROC3_RMDIR:
        case NFSPROC3_RENAME:  /* how a client removes a file it has open */
            found = nfsproc3_lookup_3_svc((LOOKUP3args *) args, req);
            if (found->status == NFS3ERR_NOENT)
                done.status = NFS3_OK;
            return (char *) &done;

        case NFSPROC3_LOOKUP:
            /* A client only removes what exists: show it an empty file, with
               the directory's handle. Not under the names that it renames open
               files to, though: it looks for a free one. */
            found = nfsproc3_lookup_3_svc((LOOKUP3args *) args, req);
            if (found->status == NFS3ERR_NOENT &&
                found->LOOKUP3res_u.resok.dir_attributes.attributes_follow &&
                notify_group(auth, NOTIFY_GONE_GID) &&
                strncmp(((LOOKUP3args *) args)->what.name, ".nfs", 4) != 0) {
                found->status = NFS3_OK;
                found->LOOKUP3res_u.resok.object = ((LOOKUP3args *) args)->what.dir;
                found->LOOKUP3res_u.resok.obj_attributes =
                    found->LOOKUP3res_u.resok.dir_attributes;
                now = &found->LOOKUP3res_u.resok.obj_attributes.post_op_attr_u.attributes;
                now->type = NF3REG;
                now->nlink = 1;
                now->size = 0;
                now->fileid ^= ++missing << 40;
            }
            return (char *) found;

        case NFSPROC3_WRITE:
        case NFSPROC3_CREATE:
        case NFSPROC3_SYMLINK:
        case NFSPROC3_LINK:
            return (char *) &done;

        default:
            return local(args, req);
    }
}
EOF
  sed -i \
    -e 's/^#include "Config\/exports\.h"$/&\n#include "notify.h"/' \
    -e '/^static void nfs3_program_3(/,/^}/s/(\*local) ((char \*) &argument, rqstp)/notify_call(local, (char *) \&argument, rqstp)/' \
    "$src/daemon.c" || return 1
  [[ "$(grep -c '"notify\.h"\|notify_call(local' "$src/daemon.c")" == 2 ]] || return 1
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
  info "$UNFSD_PATH lacks patches of this version: building it again"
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
