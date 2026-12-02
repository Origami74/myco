#!/usr/bin/env bash
set -euo pipefail
HARNESS_DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HARNESS_DIR/../../.." && pwd)
# Select the standalone [workspace] even when invoked from the repository root.
cd "$HARNESS_DIR"
export CARGO_BUILD_JOBS=1
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/evidence/shell-view/target}"

# Portable by default; opt into a particular Cargo binary or Nix development shell.
command=("${MYCO_SHELL_VIEW_CARGO:-cargo}" "$@")
if [[ -n ${MYCO_SHELL_VIEW_NIX_FLAKE:-} ]]; then
    command=("${MYCO_SHELL_VIEW_NIX:-nix}" develop "$MYCO_SHELL_VIEW_NIX_FLAKE" --command "${command[@]}")
fi

# Share this host's existing memory guard, without requiring flock elsewhere.
lock=${MYCO_SHELL_VIEW_BUILD_LOCK:-}
if [[ -z $lock && -f /var/lib/hermes/workspace/.myco-heavy-build.lock ]]; then
    lock=/var/lib/hermes/workspace/.myco-heavy-build.lock
fi
if [[ -n $lock ]]; then
    exec flock "$lock" "${command[@]}"
fi
exec "${command[@]}"
