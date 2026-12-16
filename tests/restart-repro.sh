#!/usr/bin/env bash
# End-to-end repro of restoring a share on start, around a real `wsl --shutdown`.
# tests/restart-repro.ps1 runs the phases from Windows; by hand:
#   bash tests/restart-repro.sh setup     # in WSL
#   wsl --shutdown                        # in PowerShell
#   bash tests/restart-repro.sh check     # in WSL
#   bash tests/restart-repro.sh cleanup
# Uses only the container wslcr-repro and the directory ~/wslcr-repro.
set -u
exec 2>&1
NAME=wslcr-repro
D="$HOME/wslcr-repro"
STATE="${WSLC_REMOTE_STATE:-$HOME/.local/state/wslc-remote}"
W="$(command -v wslc.exe || echo "/mnt/c/Program Files/WSL/wslc.exe")"   # the real one, to look at the runtime VM

# share_key : the share recorded for $D.
share_key() {
  local f
  for f in "$STATE"/shares/*.env; do
    [[ -e "$f" ]] && grep -qxF "DIR=$(printf '%q' "$D")" "$f" && basename "$f" .env
  done
  return 0
}

# evidence : the share's server and its mount in the runtime VM.
evidence() {
  local k pids
  k="$(share_key)"
  [[ -n "$k" ]] || { echo "  share: none"; return 0; }
  echo "  share: $k ($(source "$STATE/shares/$k.env"; echo "recorded port $PORT"))"
  pids="$(pgrep -f -- "-e $STATE/$k.exports" | tr '\n' ' ')"
  echo "  unfsd serving it: ${pids:-none}"
  echo "  NFS mount in the runtime VM: $("$W" system session run sh -c \
    "grep -o ' /var/lib/docker/volumes/$k/_data nfs [^ ]*' /proc/mounts | grep -o 'hard\|soft\|,port=[0-9]*' | tr -d , | tr '\n' ' ' || echo none" \
    </dev/null | tr -d '\r')"
}

case "${1:-}" in
  setup)
    echo "wslc-remote $(sha256sum <"$(command -v wslc)" | cut -c1-12), $("$W" --version </dev/null | tr -d '\r' | head -1)"
    "$W" remove -f "$NAME" </dev/null >/dev/null 2>&1
    rm -rf "$D"; mkdir -p "$D"
    echo "written on the host before the shutdown" >"$D/marker"
    wslc run -d --name "$NAME" -v "$D:/w" alpine sh -c 'trap exit TERM; while :; do sleep 1; done' >/dev/null
    echo "container sees: $(wslc exec "$NAME" cat /w/marker | tr -d '\r')"
    wslc stop "$NAME" >/dev/null
    echo "container stopped; before the shutdown:"
    evidence ;;
  check)
    echo "after the shutdown, before start:"
    evidence
    s=$SECONDS
    wslc start "$NAME"
    echo "wslc start took $((SECONDS - s))s; after start:"
    evidence
    echo "container sees: $(wslc exec "$NAME" cat /w/marker | tr -d '\r')"
    wslc exec "$NAME" sh -c 'echo "written by the container after the restart" >>/w/marker'
    echo "host sees: $(tail -1 "$D/marker")" ;;
  cleanup)
    k="$(share_key)"
    [[ -z "$k" ]] || wslc volume remove "$k"
    "$W" remove -f "$NAME" </dev/null >/dev/null 2>&1
    rm -rf "$D" ;;
  *)
    echo "usage: $0 setup|check|cleanup"; exit 2 ;;
esac
