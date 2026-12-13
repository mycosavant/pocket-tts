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
# reported too). It installs and copies nothing; `pocket-speak status` may
# rewrite the reader's state file.
#
# Proposed, not installed: drift.timer/drift.service beside this file run
# `deploy.sh status --notify` hourly, which only sends a desktop note on
# drift (not when a machine is merely unreachable); it never deploys.

set -uo pipefail

# feat/linux carries every pocket-speak change until the stacked PRs
# (#29-#32) are merged; then this becomes main.
DEFAULT_REF=feat/linux
REPO=https://github.com/mycosavant/pocket-tts
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
env_file=${XDG_CONFIG_HOME:-$HOME/.config}/pocket-speak/deploy.env
# shellcheck disable=SC1090
[[ -z ${EFFATHA_SSH:-} && -f $env_file ]] && . "$env_file"
read -r -a effatha_ssh <<<"${EFFATHA_SSH:-}"
win_dir='C:\dev\pocket-tts-deploy'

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
    scp -q -o ConnectTimeout=10 -o BatchMode=yes "${opts[@]}" "$here/windows.ps1" "$target:${win_dir//\\//}/windows.ps1" \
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

if [[ $cmd == status ]]; then
  drift=()
  printf '%-8s %-22s %-22s %s\n' machine installed reader "vs $ref ($short)"
  for m in "${machines[@]}"; do
    case $m in
      hypha) line=$("$here/linux.sh" --status) ;;
      effatha) line=$(on_effatha -Status | tr -d '\r' | tail -n 1) || line= ;;
    esac
    installed=$(sed -n 's/^installed=\(.*\) reader=.*/\1/p' <<<"$line")
    reader=$(sed -n 's/.* reader=\(.*\)$/\1/p' <<<"$line")
    if [[ -z $line ]]; then
      verdict=UNREACHABLE  # not drift: the notifier stays quiet
    elif ! names "$installed" "$commit"; then
      verdict=DRIFT; drift+=("$m has ${installed:-?}")
    elif [[ $m == effatha && $reader == none ]]; then
      verdict="NO TRAY (no keys)"; drift+=("$m has no tray running")
    elif [[ $reader != none ]] && ! names "$reader" "$commit"; then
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
    hypha) "$here/linux.sh" --commit "$commit" "${dry[@]}" "${force[@]}" ;;
    effatha)
      args=(-Commit "$commit")
      ((${#dry[@]})) && args+=(-DryRun)
      ((${#force[@]})) && args+=(-Force)
      copy_to_effatha && on_effatha "${args[@]}"
      ;;
  esac
  rc=$?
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
