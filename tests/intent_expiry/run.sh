#!/usr/bin/env bash
# Compile the unchanged production expiry module, including its unit tests.
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
rustc=${RUSTC:-rustc}
export CARGO_BUILD_JOBS=1
exec 9>"$root/../.myco-heavy-build.lock"
flock 9
free -m
ps -eo pid,rss,comm --sort=-rss
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
"$rustc" --edition=2021 --test "$root/tests/intent_expiry/harness.rs" -o "$out/expiry-tests"
"$out/expiry-tests" "$@"
