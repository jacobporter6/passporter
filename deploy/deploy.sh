#!/usr/bin/env bash
# Deploys passporter-bridge from a commit CI has passed, built in a checkout
# of its own, so work in progress in your clone never reaches the phone.
#
#   deploy/deploy.sh [--dry-run] [REF]       # REF defaults to origin/main
#
# Options:
#   --dry-run    resolve REF, check CI and print what would run; build,
#                install and restart nothing.
#   -h, --help   show this message.
#
# What it does:
#   1. fetches origin and resolves REF to a commit;
#   2. refuses unless the `ci` workflow passed on that commit (`gh`);
#   3. checks the commit out, detached, in the deploy checkout
#      (PASSPORTER_DEPLOY_DIR, default ~/.local/share/passporter/deploy), a
#      git worktree of this clone that nothing else edits;
#   4. runs that checkout's deploy/bridge/setup.sh: release build, install
#      to ~/.local/bin, the PWA, the systemd user unit, restart. setup.sh
#      never touches an existing config.toml;
#   5. runs `passporter doctor`.
#
# This machine's setup.sh flags (--listen, --trusted-proxy; they only shape
# a fresh config) come from local/deploy.env if it exists, a gitignored
# file of shell assignments: LISTEN=ADDR:PORT, TRUSTED_PROXY=IP.
#
# The bridge config's static_dir should name the deploy checkout's PWA,
# <deploy dir>/crates/web/dist, so the UI and the bridge come from the
# same commit.
set -euo pipefail

usage() { sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed -e '$d' -e 's/^# \{0,1\}//'; }

dry_run=0
ref="origin/main"
while [[ $# -gt 0 ]]; do
    case "$1" in
        --dry-run) dry_run=1; shift ;;
        -h|--help) usage; exit 0 ;;
        -*) echo "unknown option: $1 (see --help)" >&2; exit 2 ;;
        *) ref="$1"; shift ;;
    esac
done

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dir="${PASSPORTER_DEPLOY_DIR:-${HOME}/.local/share/passporter/deploy}"
doctor="${HOME}/.local/bin/passporter"

fail() { printf '\n!!! DEPLOY FAILED: %s\n' "$*" >&2; exit 1; }
say() { printf '\n==> %s\n' "$*"; }

# 1. The commit.
git -C "$repo" fetch --quiet origin || fail "git fetch origin failed"
sha="$(git -C "$repo" rev-parse --verify --quiet "${ref}^{commit}")" \
    || fail "${ref} is not a commit"
say "Deploying ${sha:0:12} ($(git -C "$repo" log -1 --format=%s "$sha"))"

# 2. CI passed on it.
command -v gh >/dev/null 2>&1 || fail "gh is needed to check CI"
conclusion="$(cd "$repo" && gh run list --workflow ci --commit "$sha" \
    --json conclusion,status --jq '[.[] | select(.status == "completed")][0].conclusion // ""')" \
    || fail "could not ask GitHub about CI for ${sha:0:12}"
[[ "$conclusion" == "success" ]] \
    || fail "CI has not passed on ${sha:0:12} (latest completed run: ${conclusion:-none})"
echo "CI passed on ${sha:0:12}."

# This machine's flags.
setup_args=()
if [[ -f "${repo}/local/deploy.env" ]]; then
    # shellcheck source=/dev/null
    source "${repo}/local/deploy.env"
    [[ -n "${LISTEN:-}" ]] && setup_args+=(--listen "$LISTEN")
    [[ -n "${TRUSTED_PROXY:-}" ]] && setup_args+=(--trusted-proxy "$TRUSTED_PROXY")
fi

if [[ $dry_run -eq 1 ]]; then
    echo "would check out ${sha:0:12} in ${dir}"
    printf 'would run: %q' "${dir}/deploy/bridge/setup.sh"
    (( ${#setup_args[@]} )) && printf ' %q' "${setup_args[@]}"
    printf '\n'
    printf 'then:      %q doctor\n' "$doctor"
    say "Dry run: nothing built, installed or restarted"
    exit 0
fi

# 3. The deploy checkout.
if [[ -e "$dir" ]]; then
    git -C "$dir" rev-parse --is-inside-work-tree >/dev/null 2>&1 \
        || fail "${dir} exists and is not a git checkout"
    [[ -z "$(git -C "$dir" status --porcelain --untracked-files=no)" ]] \
        || fail "${dir} has local changes: it must only ever hold a deployed commit"
    git -C "$dir" checkout --quiet --detach "$sha"
else
    mkdir -p "$(dirname "$dir")"
    git -C "$repo" worktree add --quiet --detach "$dir" "$sha"
fi

# 4. Build, install, restart.
"${dir}/deploy/bridge/setup.sh" "${setup_args[@]}" || fail "setup.sh exited with $?"

# 5. Check.
say "passporter doctor"
"$doctor" doctor || fail "passporter doctor reported failures (above)"
say "Deployed ${sha:0:12}; doctor passed. The PWA is in ${dir}/crates/web/dist"
