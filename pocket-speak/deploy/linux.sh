#!/usr/bin/env bash
# linux.sh: build one exact commit of pocket-speak on this Linux machine and
# put it in place of the installed binary, rolling back if it does not check
# out. deploy.sh runs it; it can also be run by hand.
#
#   linux.sh --commit SHA [--bin PATH] [--dir DIR] [--dry-run] [--force]
#            [--skip-tests] [--expect SHORT]
#   linux.sh --status
#
# --commit   the full commit to deploy (deploy.sh resolves a branch to one)
# --bin      the installed binary (default ~/.local/bin/pocket-speak)
# --dir      the deploy's own files: the clone (src/), backups (backup/, the
#            last 2 kept), deploy.log (rotated at 256 KiB) and build.log (the
#            last build's output). Default $XDG_STATE_HOME/pocket-speak-deploy
# --dry-run  say what would happen; fetch nothing, build nothing, change nothing
# --force    deploy even if the installed binary is already that commit
# --expect   the commit `version` must name (default: --commit);
#            only for proving that a failed check rolls back
# --status   print `installed=<version> reader=<version|none>` and exit
#
# The steps, each stopping the deploy on failure:
#   0. stop here if the installed binary already names the commit (unless
#      --force)
#   1. fetch the commit from GitHub (public https) into the clone, detached
#   2. build and test it under `lease run cargo` (POCKET_SPEAK_OUTPUT=null)
#   3. check the built binary names the commit
#   4. back the installed binary up (the last 2 are kept, pruned only after
#      a deploy checks out)
#   5. wait (up to 120 s) for a read in progress to finish
#   6. swap by rename: a Stop hook that runs during the swap finds either the
#      old binary or the new one, never none
#   7. ask the running reader to quit, through the new binary and the old
#      one (a commit may move the socket); the next read starts the new one (on
#      Linux nothing starts a reader at login: the first read does)
#   8. verify: `version` names the commit, `doctor` passes, and a reader
#      started from the new binary on a private socket, with no audio
#      output, reports that version
# A failure in 6-8, or an interrupt (INT, TERM, HUP) there, copies the backup
# back the same way, quits any reader the new binary started, and exits 1
# saying "ROLLED BACK" (130 after an interrupt, so deploy.sh stops there).
#
# The kit (which reader `quit` reaches) follows the usual environment:
# POCKET_SPEAK_HOME, else the XDG directories. A scratch test sets both
# POCKET_SPEAK_HOME and --bin.

set -uo pipefail

REPO=https://github.com/mycosavant/pocket-tts
commit='' bin=$HOME/.local/bin/pocket-speak
dir=${XDG_STATE_HOME:-$HOME/.local/state}/pocket-speak-deploy
dry=0 force=0 skip_tests=0 expect='' status_only=0
while (($#)); do
  case $1 in
    --commit) commit=$2; shift 2 ;;
    --bin) bin=$2; shift 2 ;;
    --dir) dir=$2; shift 2 ;;
    --dry-run) dry=1; shift ;;
    --force) force=1; shift ;;
    --skip-tests) skip_tests=1; shift ;;
    --expect) expect=$2; shift 2 ;;
    --status) status_only=1; shift ;;
    *) echo "linux.sh: unknown argument $1" >&2; exit 2 ;;
  esac
done

# The version a binary reports, or "none"/"unknown".
version_of() {
  [[ -x $1 ]] || { echo none; return; }
  local v
  v=$("$1" version 2>/dev/null) && [[ $v == "pocket-speak "* ]] && { echo "${v#pocket-speak }"; return; }
  echo unknown
}
# The commit a version string names ("0.1.0 (5cf4d4a)" -> 5cf4d4a).
hash_of() { sed -n 's/.*(\([0-9a-f]*\)).*/\1/p' <<<"$1"; }
# Whether version $1 names commit $2 (git may print more than 7 digits).
names() {
  local h
  h=$(hash_of "$1")
  ((${#h} >= 7)) && [[ $2 == "$h"* ]]
}
# The running reader's version, or "none".
reader_version() {
  local reply
  reply=$("$bin" status 2>/dev/null) || { echo none; return; }
  sed -n 's/.*"version":"\([^"]*\)".*/\1/p' <<<"$reply" | grep . || echo unknown
}

if ((status_only)); then
  echo "installed=$(version_of "$bin") reader=$(reader_version)"
  exit 0
fi

[[ $commit =~ ^[0-9a-f]{40}$ ]] || { echo "linux.sh: --commit needs a full 40-hex commit" >&2; exit 2; }
short=${commit:0:7}
expect=${expect:-$commit}
src=$dir/src
backups=$dir/backup
log=$dir/deploy.log
mkdir -p "$dir" "$backups"

# One deploy at a time on this machine.
exec 9>"$dir/deploy.lock"
flock -n 9 || { echo "linux.sh: another deploy holds $dir/deploy.lock" >&2; exit 1; }

if [[ -f $log ]] && (($(stat -c %s "$log") > 262144)); then mv -f "$log" "$log.old"; fi
say() { printf '%s %s\n' "$(date -u +%FT%TZ)" "$*" | tee -a "$log" >&2; }
die() { say "FAILED: $*"; exit 1; }

before=$(version_of "$bin")
before_hash=$( [[ -e $bin ]] && sha256sum "$bin" | cut -c1-64)
mode=; ((dry)) && mode=' [dry run]'
say "deploy $short to $bin (installed: $before)$mode"

if ((dry)); then
  say "would fetch $commit from $REPO into $src"
  say "would build and test (lease run cargo) in $src/pocket-speak"
  if names "$before" "$commit" && ((!force)); then
    say "installed binary is already $short: nothing would change"
  else
    say "would back up $bin to $backups, swap it, quit the reader, verify, roll back on failure"
  fi
  exit 0
fi

if names "$before" "$commit" && ((!force)); then
  say "installed binary is already $before; nothing to do"
  exit 0
fi

# 1. Fetch.
if [[ ! -d $src/.git ]]; then
  git clone --quiet --no-checkout "$REPO" "$src" >>"$log" 2>&1 || die "git clone $REPO"
fi
git -C "$src" fetch --quiet origin "$commit" >>"$log" 2>&1 || die "git fetch $commit"
git -C "$src" -c advice.detachedHead=false checkout --quiet --force --detach "$commit" >>"$log" 2>&1 \
  || die "git checkout $commit"
[[ $(git -C "$src" rev-parse HEAD) == "$commit" ]] || die "the clone is not at $commit"

# 2. Build and test.
ws=$src/pocket-speak
tests='cargo test --release --locked -p pocket-speak'
((skip_tests)) && tests=true
say "building (output in $dir/build.log)"
if ! (cd "$ws" && lease run cargo --wait 900 --purpose "pocket-speak deploy $short" -- \
  env POCKET_SPEAK_OUTPUT=null sh -c "cargo build --release --locked -p pocket-speak && $tests") \
  >"$dir/build.log" 2>&1; then
  tail -n 20 "$dir/build.log" >&2
  die "build or tests failed; nothing was changed"
fi
grep -E '^test result:' "$dir/build.log" | awk '{p+=$4; f+=$6} END {if (NR) print "tests: " p " passed, " f " failed"}' \
  | while read -r line; do say "$line"; done

# 3. The built binary must name the commit.
built=$ws/target/release/pocket-speak
got=$(version_of "$built")
names "$got" "$commit" || die "built binary says $got, not $short; nothing was changed"
if [[ $before == "$got" ]] && ((!force)); then
  say "installed binary is already $got; nothing to do"
  exit 0
fi

# 4. Back up (if there is anything installed).
backup=
if [[ -e $bin ]]; then
  tag=$(sed -n 's/.*(\([^)]*\)).*/\1/p' <<<"$before"); tag=${tag:-unknown}
  backup=$backups/pocket-speak.$(date -u +%Y%m%dT%H%M%SZ).$tag
  cp -p "$bin" "$backup" || die "backing up $bin"
  [[ $(sha256sum "$backup" | cut -c1-64) == "$before_hash" ]] || die "backup $backup does not match $bin; nothing was changed"
  say "backed up $before (sha256 ${before_hash:0:16}) to $backup"
fi

# Puts $1 in place of $bin by rename, so the path always names a binary.
swap_in() {
  local tmp
  tmp=$(dirname "$bin")/.pocket-speak.deploy-$$
  cp "$1" "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$bin"
}
quit_reader() {
  "$bin" quit >/dev/null 2>&1
  [[ -n $backup ]] && "$backup" quit >/dev/null 2>&1
  # After a rollback $bin is the old binary again: the new one reaches a
  # reader it started if it moved the socket.
  [[ -x $built ]] && "$built" quit >/dev/null 2>&1
  return 0
}
serve_pid='' smoke=''

rollback() {
  trap - INT TERM HUP
  local rc=1
  [[ $1 == interrupted ]] && rc=130
  say "verify failed: $*"
  if [[ -n $serve_pid ]]; then
    kill "$serve_pid" 2>/dev/null
    wait "$serve_pid" 2>/dev/null
    rm -rf "$smoke"
  fi
  if [[ -z $backup ]]; then
    quit_reader
    rm -f "$bin"
    say "ROLLED BACK: removed $bin (nothing was installed before)"
    exit $rc
  fi
  rm -f "$(dirname "$bin")/.pocket-speak.deploy-$$"
  if [[ $(sha256sum "$bin" 2>/dev/null | cut -c1-64) != "$before_hash" ]]; then
    swap_in "$backup" || { say "ROLLBACK FAILED: could not restore $backup to $bin"; exit $rc; }
  fi
  quit_reader
  local now_hash
  now_hash=$(sha256sum "$bin" | cut -c1-64)
  if [[ $now_hash == "$before_hash" ]]; then
    say "ROLLED BACK to $before (sha256 ${before_hash:0:16}); $bin says $(version_of "$bin")"
  else
    say "ROLLBACK FAILED: $bin has sha256 ${now_hash:0:16}, expected ${before_hash:0:16} (backup: $backup)"
  fi
  exit $rc
}

# 5. Let a read in progress finish.
for _ in $(seq 120); do
  "$bin" status 2>/dev/null | grep -q '"state":"speaking"' || break
  sleep 1
done

# 6. Swap; 7. quit the old reader. From here an interrupt rolls back.
trap 'rollback "interrupted"' INT TERM HUP
swap_in "$built" || rollback "could not put the new binary in place"
was=$(reader_version)
quit_reader
if [[ $was == none ]]; then
  say "swapped in $got; no reader was running"
else
  say "swapped in $got; asked the reader ($was) to quit; the next read starts the new one"
fi

# 8. Verify.
now=$(version_of "$bin")
names "$now" "$expect" || rollback "$bin says $now, expected $expect"
doctor=$("$bin" doctor 2>&1) || { printf '%s\n' "$doctor" >>"$log"; rollback "doctor failed"; }
grep '^FAIL' <<<"$doctor" | while read -r line; do say "doctor: $line"; done
smoke=$dir/smoke-$$
mkdir -p "$smoke"
POCKET_SPEAK_OUTPUT=null "$bin" serve --socket "$smoke/s.sock" --state "$smoke/state.json" \
  --log "$smoke/serve.log" --idle-exit 60 </dev/null >/dev/null 2>&1 9>&- &
serve_pid=$!
reader=none
for _ in $(seq 120); do
  reply=$("$bin" status --socket "$smoke/s.sock" 2>/dev/null) && {
    reader=$(sed -n 's/.*"version":"\([^"]*\)".*/\1/p' <<<"$reply"); break; }
  kill -0 "$serve_pid" 2>/dev/null || break
  sleep 0.5
done
"$bin" quit --socket "$smoke/s.sock" >/dev/null 2>&1
for _ in $(seq 20); do kill -0 "$serve_pid" 2>/dev/null || break; sleep 0.25; done
kill "$serve_pid" 2>/dev/null
wait "$serve_pid" 2>/dev/null
rm -rf "$smoke"
serve_pid=''
names "$reader" "$expect" || rollback "a reader from the new binary reported ${reader:-nothing}, expected $expect"

trap - INT TERM HUP
# Keep the last 2 backups, by the time in their names; never this run's.
if [[ -n $backup ]]; then
  find "$backups" -maxdepth 1 -name 'pocket-speak.*' -printf '%f\n' | sort -r | tail -n +3 \
    | while read -r old; do [[ $backups/$old == "$backup" ]] || rm -f -- "$backups/$old"; done
fi
say "OK: $bin is $now; doctor passed; a reader from it started and reported $reader"
