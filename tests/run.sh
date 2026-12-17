#!/usr/bin/env bash
# Tests for wslc-remote's container lookup, lifecycle locks, argument parsing
# and docker compatibility, with tests/stub-wslc in place of wslc.exe: no WSL
# container runtime, NFS server or network is used. Needs bash 4.4+ and flock
# (util-linux).
#
#   bash tests/run.sh
#
# Restoring a share itself (unfsd, NFS mount) needs a real setup: see
# tests/restart-repro.ps1.
set -u
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WSLC_REMOTE="$HERE/../wslc"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
export WSLC="$HERE/stub-wslc" STUB_DIR="$T/stub" WSLC_REMOTE_STATE="$T/state"
mkdir -p "$STUB_DIR/containers" "$STUB_DIR/running" "$STUB_DIR/users"
: >"$STUB_DIR/log"

pass=0 fail=0
ok()  { pass=$((pass+1)); printf 'ok    %s\n' "$1"; }
bad() { fail=$((fail+1)); printf 'FAIL  %s\n' "$1"; shift; local l; for l in "$@"; do printf '      %s\n' "$l"; done; }
# check <name> <want> <got>
check() { if [[ "$3" == "$2" ]]; then ok "$1"; else bad "$1" "want: $2" "got:  $3"; fi; }
# in_wslc <code> : run <code> in a subshell that has sourced wslc-remote (which
# only defines its functions when sourced).
in_wslc() { ( source "$WSLC_REMOTE"; set +e; eval "$1" ); }
# lock_free <key> : no process holds the share's lock.
lock_free() { flock -n "$WSLC_REMOTE_STATE/shares/$1.lock" true; }
# wait_free <key> <seconds> : wait until the share's lock is free.
wait_free() { local i; for (( i=0; i<$2*10; i++ )); do lock_free "$1" && return 0; sleep 0.1; done; return 1; }
q() { local a s=""; for a in "$@"; do s+="${s:+ }$(printf '%q' "$a")"; done; printf '%s' "$s"; }

echo "== exec: which argument is the container"
t_exec() { check "exec $1" "$2" "$(in_wslc "exec_container $1; printf %s \"\$EXEC_CTR\"")"; }
t_exec "c1 ls"                          c1
t_exec "-it c1 sh -c 'echo hi'"         c1
t_exec "-e A=1 -w /w c1 ls"             c1
t_exec "--env A -u root c1 id"          c1
t_exec "-itu root c1 id"                c1
t_exec "-eA=1 c1 ls"                    c1
t_exec "--user=0 --workdir=/w c1 ls"    c1
t_exec "--env-file e.env c1 ls"         c1
t_exec "-d -- c1 ls"                    c1
t_exec "-i"                             ""

echo "== start/restart: which arguments are containers"
t_start() { check "$1" "$2" "$(in_wslc "start_ids $1; printf %s \"\${START_IDS[*]-}\"")"; }
t_start "start c1"                      c1
t_start "start -a -i c1"                c1
t_start "restart -t 5 -s KILL c1 c2"    "c1 c2"
t_start "restart --time=5 c1"           c1
t_start "restart --timeout 5 c1"        c1
t_start "start -- c1"                   c1
t_start "start -a"                      ""

echo "== container_shares"
mkdir -p "$WSLC_REMOTE_STATE/shares"
touch "$WSLC_REMOTE_STATE/shares/wslcr_aaaaaaaaaaaa.env" "$WSLC_REMOTE_STATE/shares/wslcr_cccccccccccc.env"
printf 'wslcr_aaaaaaaaaaaa\nnamed-vol\n'          >"$STUB_DIR/containers/c1"
printf 'wslcr_aaaaaaaaaaaa\nwslcr_cccccccccccc\n' >"$STUB_DIR/containers/c2"
printf 'named-vol\n'                              >"$STUB_DIR/containers/c0"
printf 'wslcr_bbbbbbbbbbbb\n'                     >"$STUB_DIR/containers/corphan"
shares() { in_wslc "container_shares $1 2>/dev/null; echo \"rc=\$? shares=\${CTR_SHARES[*]-} ids=\${CTR_IDS[*]-}\""; }
check "tracked shares, once each; other volumes and a missing container skipped" \
  "rc=0 shares=wslcr_aaaaaaaaaaaa wslcr_cccccccccccc ids=c1 c2" "$(shares "c1 c2 gone")"
check "a container without shares" "rc=0 shares= ids=c0" "$(shares c0)"
check "an untracked wslcr_ volume is refused" "rc=1" "$(shares corphan | cut -d' ' -f1)"
touch "$STUB_DIR/fail-inspect"
check "an inspect error other than 'No such container' is refused" "rc=1" "$(shares c1 | cut -d' ' -f1)"
rm -f "$STUB_DIR/fail-inspect"

echo "== lifecycle locks"
# Two commands taking the same two shares in opposite order: sorted, so no deadlock.
s=$SECONDS
( in_wslc 'LOCK_WAIT=10; lock_lifecycle shared kb ka; sleep 1' ) 2>/dev/null & p1=$!
( in_wslc 'LOCK_WAIT=10; lock_lifecycle shared ka kb; sleep 1' ) 2>/dev/null & p2=$!
wait $p1; r1=$?; wait $p2; r2=$?
check "opposite order: both get the locks, one after the other" "0 0 short" \
  "$r1 $r2 $( (( SECONDS - s < 5 )) && echo short || echo long)"
# Different shares don't wait for each other.
( in_wslc 'lock_lifecycle shared k1; sleep 6' ) & p1=$!
sleep 0.5; s=$SECONDS
in_wslc 'lock_lifecycle shared k2'; r=$?
check "a different share doesn't wait" "0 short" "$r $( (( SECONDS - s < 2 )) && echo short || echo long)"
# The same share does, and says what it waits for after a short silent wait.
out="$(in_wslc 'LOCK_WAIT=1; lock_lifecycle shared k1' 2>&1)"; r=$?
check "the same share waits, then gives up after LOCK_WAIT" "1 yes" \
  "$r $([[ "$out" == *"waiting for another command using share 'k1'"* && "$out" == *"gave up after 1s"* ]] && echo yes || echo no)"
wait $p1
# `volume prune` takes the barrier exclusively: shared users wait for it.
( in_wslc 'lock_lifecycle exclusive; sleep 2' ) & p1=$!
sleep 0.3; s=$SECONDS
in_wslc 'LOCK_WAIT=10; lock_lifecycle shared k3' 2>/dev/null; r=$?
check "a share waits while the barrier is held exclusively" "0 waited" \
  "$r $( (( SECONDS - s >= 1 )) && echo waited || echo "didn't wait")"
wait $p1

echo "== hold_locks"
# The keeper holds the locks after the caller drops its own copies, and lets go
# once the watch succeeds. The caller (which then execs the real command) keeps
# no lock file open, and neither does the watch (where wslc.exe runs).
rm -f "$T/go"
( in_wslc "lock_lifecycle shared kh
  w() { ls -l /proc/\$BASHPID/fd | grep -c '\.lock\$' >\"$T/watch-fds\"; [[ -e \"$T/go\" ]]; }
  hold_locks w
  ls -l /proc/\$BASHPID/fd | grep -c '\.lock\$' >\"$T/owner-fds\"
  sleep 15" ) & owner=$!
sleep 1
if lock_free kh; then bad "the keeper holds the lock after the caller let go"; else ok "the keeper holds the lock after the caller let go"; fi
check "the caller keeps no lock file open" 0 "$(cat "$T/owner-fds" 2>/dev/null)"
touch "$T/go"
if wait_free kh 5; then ok "released once the watch succeeds"; else bad "released once the watch succeeds"; fi
check "the watch runs without the locks" 0 "$(cat "$T/watch-fds" 2>/dev/null)"
kill $owner 2>/dev/null; wait $owner 2>/dev/null
# ... or when the caller (the real command, by then) exits.
( in_wslc 'lock_lifecycle shared ke; w() { false; }; hold_locks w; sleep 3' ) & owner=$!
sleep 1
if lock_free ke; then bad "held while the caller runs"; else ok "held while the caller runs"; fi
wait $owner
if wait_free ke 5; then ok "released once the caller exits"; else bad "released once the caller exits"; fi
# ... or after HOLD_MAX seconds at most.
( in_wslc 'HOLD_MAX=3; lock_lifecycle shared km; w() { false; }; hold_locks w; sleep 15' ) & owner=$!
sleep 1
if wait_free km 6; then ok "released after HOLD_MAX"; else bad "released after HOLD_MAX"; fi
kill $owner 2>/dev/null; wait $owner 2>/dev/null

echo "== dispatch (whole command, stub wslc)"
export WSLC_REMOTE_STATE="$T/state-dispatch"
mkdir -p "$WSLC_REMOTE_STATE/shares"
: >"$STUB_DIR/log"
bash "$WSLC_REMOTE" start c0; r=$?
check "start without shares: the real command, unchanged" "0 start c0" "$r $(tail -1 "$STUB_DIR/log")"
check "start without shares: no lock taken" "no lock" \
  "$([[ -e "$WSLC_REMOTE_STATE/shares/.lifecycle.lock" ]] && echo locked || echo "no lock")"
: >"$STUB_DIR/log"
bash "$WSLC_REMOTE" exec -it -e 'A=1 2' c0 sh -c 'echo "a b"'
check "exec: arguments passed on as given" "$(q exec -it -e 'A=1 2' c0 sh -c 'echo "a b"')" "$(tail -1 "$STUB_DIR/log")"
check "exec: the container is inspected" "yes" "$(grep -q 'docker inspect .* c0$' "$STUB_DIR/log" && echo yes || echo no)"
# run/create: short options as wslc 3.0 and 3.1+ accept them, passed on split.
t_run() { : >"$STUB_DIR/log"; bash "$WSLC_REMOTE" run "$@" 2>/dev/null; tail -1 "$STUB_DIR/log"; }
check "run: a value attached after flags (-dv), as wslc 3.1 accepts" "run -d -v vol1:/w alpine true" \
  "$(t_run -dvvol1:/w alpine true)"
check "run: attached values (-p8080:80, -e=A=1, -dv=SPEC)" "run -p 8080:80 -e A=1 -d -v vol1:/w alpine true" \
  "$(t_run -p8080:80 -e=A=1 -dv=vol1:/w alpine true)"
check "run: combined flags, value in the next argument (-itv SPEC)" "run -i -t -v vol1:/w alpine true" \
  "$(t_run -itv vol1:/w alpine true)"
check "run: options after the image are the container's" "run alpine echo -dv/x:/y" \
  "$(t_run alpine echo -dv/x:/y)"
# A restart policy on a container with shares gets a warning (called for those only).
rp() { in_wslc "warn_restart_policy $1" 2>&1 | grep -c 'restarts this container by itself'; }
check "restart policy: --restart always / --restart=on-failure:3 warn" "1 1" "$(rp '-d --restart always') $(rp '--restart=on-failure:3')"
check "restart policy: --restart no, or none, don't" "0 0" "$(rp '--restart=no') $(rp '-d --rm')"
: >"$STUB_DIR/log"
bash "$WSLC_REMOTE" container exec c0 true
check "container exec: handled the same way" "container exec c0 true" "$(tail -1 "$STUB_DIR/log")"
: >"$STUB_DIR/log"
bash "$WSLC_REMOTE" --session s1 restart -t 5 c0
check "--session restart -t 5: c0 inspected in that session, '5' not" "yes" \
  "$(grep -q '^--session s1 system session run docker inspect .* c0$' "$STUB_DIR/log" && ! grep -q 'inspect .* 5$' "$STUB_DIR/log" && echo yes || echo no)"
check "--session restart -t 5: the real command, unchanged" "--session s1 restart -t 5 c0" "$(tail -1 "$STUB_DIR/log")"
touch "$WSLC_REMOTE_STATE/shares/wslcr_aaaaaaaaaaaa.env"
: >"$STUB_DIR/log"
bash "$WSLC_REMOTE" start corphan 2>/dev/null; r=$?
check "start with an untracked wslcr_ volume: refused, not run" "1 not run" \
  "$r $(grep -q '^start corphan$' "$STUB_DIR/log" && echo run || echo 'not run')"
: >"$STUB_DIR/log"
bash "$WSLC_REMOTE" exec corphan true 2>/dev/null; r=$?
check "exec with an untracked wslcr_ volume: refused, not run" "1 not run" \
  "$r $(grep -q '^exec corphan true$' "$STUB_DIR/log" && echo run || echo 'not run')"

echo "== docker compatibility: -e NAME, exec arguments, log masking"
# env_opt <args> : ENV_OPT and the WSLENV it leaves, in a clean environment.
envopt() { in_wslc "$1; env_opt $2; printf '%s|%s' \"\${ENV_OPT[*]-}\" \"\${WSLENV-}\""; }
check "-e NAME, NAME set: passed through WSLENV" "-e FOO|FOO" "$(envopt 'export FOO=bar; unset WSLENV' FOO)"
check "-e NAME, NAME unset: dropped" "|" "$(envopt 'unset FOO WSLENV' FOO)"
check "-e NAME, a shell variable that isn't exported: dropped" "|" "$(envopt 'unset WSLENV; FOO=bar' FOO)"
check "-e NAME already in WSLENV with flags: they're dropped, others kept" "-e FOO|BAR/u:FOO" \
  "$(envopt 'export FOO=/home/x WSLENV=FOO/p:BAR/u' FOO)"
check "-e NAME=VALUE: as given, WSLENV untouched" "-e FOO=1|X" "$(envopt 'export WSLENV=X' FOO=1)"
check "-e PATH: passed as NAME=VALUE" "-e PATH=/usr/bin:/bin|" "$(envopt 'export PATH=/usr/bin:/bin; unset WSLENV' PATH)"
check "exec arguments: -e NAME and combined flags" "-i -t -e FOO -w /w c0 sh -c x" \
  "$(in_wslc "export FOO=1; exec_args -it -e FOO -w /w c0 sh -c x; printf %s \"\${EXEC_ARGS[*]}\"")"
check "exec arguments: -e NAME unset dropped, attached -eNAME split" "-e FOO c0 true" \
  "$(in_wslc "export FOO=1; unset BAR; exec_args -e BAR -eFOO c0 true; printf %s \"\${EXEC_ARGS[*]}\"")"
check "exec arguments: options after the container are its own" "c0 sh -e BAR" \
  "$(in_wslc "unset BAR; exec_args c0 sh -e BAR; printf %s \"\${EXEC_ARGS[*]}\"")"
check "exec arguments: -e NAME attached after flags (-iteFOO, -e=FOO), as wslc 3.1 accepts" \
  "-i -t -e FOO -e FOO c0 true" \
  "$(in_wslc "export FOO=1; exec_args -iteFOO -e=FOO c0 true; printf %s \"\${EXEC_ARGS[*]}\"")"
echo cert >"$T/ca.crt"
: >"$STUB_DIR/log"
bash "$WSLC_REMOTE" run --rm -dv"$T/ca.crt:/c.crt:ro" alpine true 2>/dev/null
check "run: a file bind attached after flags (-dv<file>) goes by its Windows path" "yes" \
  "$(grep -q '^run --rm -d -v \\\\\\\\wsl' "$STUB_DIR/log" && echo yes || echo no)"
out="$(in_wslc 'log_cmd run -e A=s3cret -e B alpine' 2>&1)"
check "log line: -e values masked" "yes" "$([[ "$out" == *"-e A=***"* && "$out" != *s3cret* ]] && echo yes || echo no)"
: >"$STUB_DIR/log"
FOO=bar bash "$WSLC_REMOTE" exec -e FOO c0 true
check "exec -e NAME, whole command: NAME reaches wslc.exe through WSLENV" "exec -e FOO c0 true|yes" \
  "$(tail -1 "$STUB_DIR/log")|$(grep -qE '(^|:)FOO$' "$STUB_DIR/wslenv" && echo yes || echo no)"
: >"$STUB_DIR/log"
FOO=bar bash "$WSLC_REMOTE" exec -iteFOO c0 true
check "exec -iteNAME, whole command: passed on split, which wslc 3.0 reads" "exec -i -t -e FOO c0 true" \
  "$(tail -1 "$STUB_DIR/log")"

: >"$STUB_DIR/log"
out="$(bash "$WSLC_REMOTE" run -v "$T/nohelp:/x" --help 2>/dev/null)"
check "run --help: wslc's help, then wslc-remote's options; nothing else done" "run -v $T/nohelp:/x --help|yes|no dir" \
  "$(tail -1 "$STUB_DIR/log")|$([[ "$out" == *"--init "* ]] && echo yes || echo no)|$([[ -e "$T/nohelp" ]] && echo dir || echo 'no dir')"
out="$(bash "$WSLC_REMOTE" run --rm alpine echo --help 2>/dev/null)"
check "a --help after the image is the container's" "no" "$([[ "$out" == *wslc-remote* ]] && echo yes || echo no)"

echo
echo "$pass passed, $fail failed"
[[ $fail -eq 0 ]]
