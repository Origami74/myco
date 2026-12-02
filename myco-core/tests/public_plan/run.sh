#!/usr/bin/env bash
set -eu
export CARGO_BUILD_JOBS=1
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
OUT=$(mktemp -d)
trap 'rm -rf "$OUT"' EXIT
"${PYTHON:-python3}" "$HERE/extract.py" "${1:-$HERE/../../src/public_nodes.rs}" "$OUT/plan.rs"
"${RUSTC:-rustc}" --edition=2021 --test -C codegen-units=1 "$OUT/plan.rs" -o "$OUT/tests"
SNAPSHOT="$OUT/snapshot" "$OUT/tests" --test-threads=1 --nocapture
