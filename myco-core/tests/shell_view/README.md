# Shell view exact-source harness

This standalone Cargo workspace imports the complete production `view.rs`,
`link.rs`, `id.rs`, `store.rs`, and `extensions.rs` by relative path. It does not
copy their implementations. `baseline-view.rs` is the unmodified oracle from
`git show f18b5eacf38776a214cbf3d7779fe2207580cbee:myco-core/src/neighbor/view.rs`;
keep it alongside the harness so parity tests do not depend on local evidence.

## Scope and limitations

`harness.rs` supplies minimal runtime `Offer` and `NappletIdentity` shape shims
(the view does not consume them). It also supplies the matching two-variant
`nearby::Reach` enum and the production name-derived `nearby::id()` expression.
This avoids full runtime/service/FIPS dependencies while exercising the actual
production view and saved-link implementation, including signed offer fixtures.
The shims do not validate runtime behavior, Nearby discovery, FIPS, JNI, Android,
or two-device integration. Passing this harness is not a full-workspace build
or full-workspace Clippy result. The allocation test measures requested bytes,
not RSS, timing, energy, or live heap.

## Commands

From the repository root (or invoke the script by absolute path from anywhere):

```sh
myco-core/tests/shell_view/run.sh test --locked
myco-core/tests/shell_view/run.sh test --locked real_view_build_allocation -- --nocapture
myco-core/tests/shell_view/run.sh clippy --locked --all-targets -- -D warnings
myco-core/tests/shell_view/run.sh fmt --all -- --check
```

The script changes to its own standalone workspace before invoking Cargo. No
`--manifest-path` is needed; relative paths in Cargo arguments are consequently
relative to this directory. Add `--offline` to test/Clippy commands when all
locked dependencies are cached. A compatible Rust toolchain with Clippy and
rustfmt must be available on `PATH`. Builds always use `CARGO_BUILD_JOBS=1`.
Targets default to the repository's ignored `evidence/shell-view/target`; set
`CARGO_TARGET_DIR` to override it (use an absolute path for unambiguous placement).

Optional explicit overrides, with no Nix requirement by default:

```sh
MYCO_SHELL_VIEW_CARGO=/path/to/cargo myco-core/tests/shell_view/run.sh test --locked
MYCO_SHELL_VIEW_NIX_FLAKE=/path/to/checkout#default myco-core/tests/shell_view/run.sh test --locked
```

`MYCO_SHELL_VIEW_CARGO` is a single executable path/name, not a shell command.
`MYCO_SHELL_VIEW_NIX_FLAKE` opts into `nix develop <flake> --command cargo ...`;
`MYCO_SHELL_VIEW_NIX` optionally overrides the Nix executable. All arguments are
passed without shell evaluation. No specific toolchain store path or other
checkout is selected automatically.

## Optional host memory lock

Set `MYCO_SHELL_VIEW_BUILD_LOCK=/absolute/path/to/shared.lock` to serialize the
entire Cargo command with other heavy builds using `flock` (which must be
installed when locking is active). The lock's parent directory must exist.
On the current shared host, if `/var/lib/hermes/workspace/.myco-heavy-build.lock`
already exists, the runner automatically uses that same host-wide lock. An
explicit override takes precedence. Elsewhere no lock is required by default;
singleton Cargo jobs still apply. Do not wrap the runner in a second acquisition
of the same lock: use the environment override instead.
