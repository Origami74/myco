# Intent payload budget regression

The tests live alongside private `parse_invoke` in
`myco-napplet-runtime/src/nap/intent.rs`. A thread-local counting global allocator
measures the real parse/refusal path, excluding fixture construction and concurrent
test threads. Replies and accepted payload ownership still allocate; the regression
forbids payload-sized temporary allocations when rejecting an oversized payload.

`run.py` copies the exact runtime and nsite-deck sources into a fresh temporary
two-crate workspace under the evidence directory for each invocation. The snapshot
is removed on exit; source SHA-256 hashes, resources, command output, and exit
status remain durable. Existing snapshots (including `evidence/workspace`) are
neither reused nor deleted. Only workspace membership changes: this avoids unrelated FIPS resolution,
not a substitute for full root/Android validation. It holds the shared heavy-build
lock and enforces one cargo build job (also for fmt/clippy).

With cargo, rustc, a C linker, and Python 3 on PATH:

```sh
python3 tests/intent_budget/run.py --evidence /tmp/intent-budget-evidence \
  --label allocation -- test --offline -p myco-napplet-runtime --lib \
  oversized_payload_refusal_has_no_payload_sized_allocation -- --nocapture
python3 tests/intent_budget/run.py --evidence /tmp/intent-budget-evidence \
  --label suite -- test --offline --workspace
python3 tests/intent_budget/run.py --evidence /tmp/intent-budget-evidence \
  --label fmt -- fmt --all --check
python3 tests/intent_budget/run.py --evidence /tmp/intent-budget-evidence \
  --label clippy -- clippy --offline --workspace --all-targets -- -D warnings
```

An optional `--target PATH` reuses an existing Cargo target under the same lock.
Each invocation uses its own temporary source snapshot. The runner does not read
signer keys or change the main checkout.
