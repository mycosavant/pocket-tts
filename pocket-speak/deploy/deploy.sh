#!/usr/bin/env bash
# deploy.sh: put one commit of pocket-speak on every desk machine, from hypha.
#
#   deploy.sh status [--ref REF]
#   deploy.sh [--ref REF] [--dry-run] [--force] [hypha|effatha|all]
#
# REF is a branch or commit of github.com/mycosavant/pocket-tts (public, read
# over https with no credentials); default $POCKET_SPEAK_DEPLOY_REF, else
# DEFAULT_REF below. It is resolved once, here, to a full commit, and every
# machine builds that exact commit from GitHub: a branch that moves during a
# deploy does not split the machines.
#
# Machines (default all):
#   hypha    this machine, by linux.sh
#   effatha  Windows, over ssh: $EFFATHA_SSH, the ssh arguments (e.g.
#            "-p 2222 user@host"), from the environment or from
#            ~/.config/pocket-speak/deploy.env. windows.ps1 runs there, copied
#            to C:\dev\pocket-tts-deploy by each deploy (not by `status`).
#            effatha's WSL has no reader of its own: its Stop hook runs the
#            Windows exe, so it is updated with Windows.
#
# Each machine: fetch, build, test, back up, stop the reader, swap, start it
# again (Windows: the tray, through the Startup shortcut; Linux: nothing
# starts a reader until the next read), verify, and roll back by itself on a
# failed check (see the head of linux.sh and windows.ps1). A machine that fails does not stop the
# others; the exit status is 1 if any failed.
#
# `status` prints each machine's installed binary, its running reader, and
# whether either differs from REF's commit (on effatha, no tray running is
# reported too). A machine whose commit differs from REF's only outside
# what the binary is built from (an upstream sync touching Python alone) is
# "current". It installs nothing; it fetches REF into the deploy clone (see
# below), and `pocket-speak status` may rewrite the reader's state file.
#
# The scripts a deploy runs, linux.sh and the windows.ps1 copied to effatha,
# are REF's own, read from the deploy clone
# ($XDG_STATE_HOME/pocket-speak-deploy/src, shared with linux.sh), not
# whatever branch this file was run from.
#
# Proposed, not installed: drift.timer/drift.service beside this file run
# the deploy clone's `deploy.sh status --notify` hourly, which only sends a desktop note on
# drift (not when a machine is merely unreachable); it never deploys.

set -uo pipefail

DEFAULT_REF=main
REPO=https://github.com/mycosavant/pocket-tts
env_file=${XDG_CONFIG_HOME:-$HOME/.config}/pocket-speak/deploy.env
# shellcheck disable=SC1090
[[ -z ${EFFATHA_SSH:-} && -f $env_file ]] && . "$env_file"
read -r -a effatha_ssh <<<"${EFFATHA_SSH:-}"
win_dir='C:\dev\pocket-tts-deploy'
clone=${XDG_STATE_HOME:-$HOME/.local/state}/pocket-speak-deploy/src
# What the desk binary is built from (as in .github/workflows/android.yml).
build_paths=(pocket-speak rust/src rust/Cargo.toml pocket_tts/config)
# A Ctrl-C reaches the machine's script too, which rolls back by itself; this
# stops the deploy going on to the next machine.
trap 'echo "deploy.sh: interrupted" >&2; exit 130' INT TERM

ref=${POCKET_SPEAK_DEPLOY_REF:-$DEFAULT_REF}
cmd=deploy dry=() force=() notify=0 machines=()
while (($#)); do
  case $1 in
    status) cmd=status; shift ;;
    --ref) ref=$2; shift 2 ;;
    --dry-run) dry=(--dry-run); shift ;;
    --force) force=(--force); shift ;;
    --notify) notify=1; shift ;;
    hypha | effatha) machines+=("$1"); shift ;;
    all) machines+=(hypha effatha); shift ;;
    -h | --help) sed -n '2,30p' "$0"; exit 0 ;;
    *) echo "deploy.sh: unknown argument $1" >&2; exit 2 ;;
  esac
done
((${#machines[@]})) || machines=(hypha effatha)
for m in "${machines[@]}"; do
  if [[ $m == effatha ]] && ((${#effatha_ssh[@]} == 0)); then
    echo "deploy.sh: set EFFATHA_SSH (in the environment or $env_file) to reach effatha" >&2
    exit 2
  fi
done

# REF to a full commit, from GitHub itself.
if [[ $ref =~ ^[0-9a-f]{40}$ ]]; then
  commit=$ref
else
  # An annotated tag's ^{} line names its commit; it comes first if any.
  refs=$(git ls-remote "$REPO" "refs/tags/$ref^{}" "refs/heads/$ref" "refs/tags/$ref")
  commit=$(awk '$2 ~ /\^\{\}$/ {print $1; exit}' <<<"$refs")
  [[ -n $commit ]] || commit=$(awk 'NR==1 {print $1}' <<<"$refs")
  [[ $commit =~ ^[0-9a-f]{40}$ ]] || { echo "deploy.sh: $ref is not a branch or tag of $REPO (give a full commit otherwise)" >&2; exit 2; }
fi
short=${commit:0:7}

# REF's commit into the deploy clone, for its scripts and the drift check.
if [[ ! -d $clone/.git ]]; then
  mkdir -p "$(dirname "$clone")"
  git clone --quiet --no-checkout "$REPO" "$clone" || { echo "deploy.sh: could not clone $REPO" >&2; exit 1; }
fi
git -C "$clone" fetch --quiet origin "$commit" || { echo "deploy.sh: could not fetch $short into $clone" >&2; exit 1; }
scripts=$(mktemp -d)
trap 'rm -rf "$scripts"' EXIT
for f in linux.sh windows.ps1; do
  git -C "$clone" show "$commit:pocket-speak/deploy/$f" >"$scripts/$f" 2>/dev/null ||
    { echo "deploy.sh: $short has no pocket-speak/deploy/$f" >&2; exit 1; }
done
chmod +x "$scripts/linux.sh"

on_effatha() {
  ssh -o ConnectTimeout=10 -o BatchMode=yes "${effatha_ssh[@]}" \
    "powershell -NoProfile -ExecutionPolicy Bypass -File $win_dir\\windows.ps1 $*" 2> >(grep -v -i 'post-quantum\|store now, decrypt\|openssh.com/pq' >&2)
}
# Copies windows.ps1 to effatha with scp, given EFFATHA_SSH's options (ssh's
# -p spelt -P); its last word is the host.
copy_to_effatha() {
  local opts=() args=("${effatha_ssh[@]}") target i
  target=${args[-1]}
  for ((i = 0; i < ${#args[@]} - 1; i++)); do
    if [[ ${args[i]} == -p ]]; then opts+=(-P); else opts+=("${args[i]}"); fi
  done
  if ssh -o ConnectTimeout=10 -o BatchMode=yes "${effatha_ssh[@]}" \
    "powershell -NoProfile -Command \"New-Item -ItemType Directory -Force '$win_dir' | Out-Null\"" >/dev/null 2>&1 &&
    scp -q -o ConnectTimeout=10 -o BatchMode=yes "${opts[@]}" "$scripts/windows.ps1" "$target:${win_dir//\\//}/windows.ps1" \
      2> >(grep -v -i 'post-quantum\|store now, decrypt\|openssh.com/pq' >&2); then
    return 0
  fi
  echo "deploy.sh: could not copy windows.ps1 to effatha" >&2
  return 1
}
# Whether version $1 names commit $2 (git may print more than 7 digits).
names() {
  local h
  h=$(sed -n 's/.*(\([0-9a-f]*\)).*/\1/p' <<<"$1")
  ((${#h} >= 7)) && [[ $2 == "$h"* ]]
}
# Whether version $1's commit builds the same binary as commit $2: they differ
# in nothing the binary is built from. False when the clone lacks that commit.
same_build() {
  local h
  h=$(sed -n 's/.*(\([0-9a-f]*\)).*/\1/p' <<<"$1")
  ((${#h} >= 7)) && [[ $h != *-dirty ]] || return 1
  h=$(git -C "$clone" rev-parse --verify --quiet "$h^{commit}") || return 1
  git -C "$clone" diff --quiet "$h" "$2" -- "${build_paths[@]}"
}

if [[ $cmd == status ]]; then
  drift=()
  printf '%-8s %-22s %-22s %s\n' machine installed reader "vs $ref ($short)"
  for m in "${machines[@]}"; do
    case $m in
      hypha) line=$("$scripts/linux.sh" --status) ;;
      effatha) line=$(on_effatha -Status | tr -d '\r' | tail -n 1) || line= ;;
    esac
    installed=$(sed -n 's/^installed=\(.*\) reader=.*/\1/p' <<<"$line")
    reader=$(sed -n 's/.* reader=\(.*\)$/\1/p' <<<"$line")
    if [[ -z $line ]]; then
      verdict=UNREACHABLE  # not drift: the notifier stays quiet
    elif ! names "$installed" "$commit" && ! same_build "$installed" "$commit"; then
      verdict=DRIFT; drift+=("$m has ${installed:-?}")
    elif [[ $m == effatha && $reader == none ]]; then
      verdict="NO TRAY (no keys)"; drift+=("$m has no tray running")
    elif [[ $reader != none ]] && ! names "$reader" "$commit" && ! same_build "$reader" "$commit"; then
      verdict="DRIFT (reader is old: quit it)"; drift+=("$m's reader is $reader")
    else
      verdict=current
    fi
    printf '%-8s %-22s %-22s %s\n' "$m" "${installed:-?}" "${reader:-?}" "$verdict"
  done
  if ((notify)) && ((${#drift[@]})); then
    notify-send "pocket-speak is behind $ref ($short)" "$(printf '%s\n' "${drift[@]}")" 2>/dev/null
  fi
  exit 0
fi

echo "deploying $ref = $short to ${machines[*]}${dry:+ (dry run)}" >&2
failed=()
for m in "${machines[@]}"; do
  echo "== $m" >&2
  case $m in
    hypha) "$scripts/linux.sh" --commit "$commit" "${dry[@]}" "${force[@]}" ;;
    effatha)
      args=(-Commit "$commit")
      ((${#dry[@]})) && args+=(-DryRun)
      ((${#force[@]})) && args+=(-Force)
      copy_to_effatha && on_effatha "${args[@]}"
      ;;
  esac
  rc=$?
  ((rc == 130)) && { echo "deploy.sh: interrupted on $m; stopping" >&2; exit 130; }
  ((rc == 0)) || failed+=("$m")
done
if ((${#failed[@]})); then
  echo "deploy.sh: failed on ${failed[*]} (each rolled back by itself if it got as far as the swap; see its deploy.log)" >&2
  exit 1
fi
if ((${#dry[@]})); then
  echo "deploy.sh: dry run done; nothing changed" >&2
else
  echo "deploy.sh: ${machines[*]} at $short" >&2
fi
