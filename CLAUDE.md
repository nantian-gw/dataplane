# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Primary reference

**`AGENTS.md` is the authoritative guide** for this workspace — read it first. It covers build/test/lint commands, the toolchain pin, the crate dependency map, code conventions, CI jobs, Docker, and known issues. This file only adds what `AGENTS.md` does not cover and flags where it has drifted.

## Quick command reference

```bash
cargo build --workspace                              # build everything
cargo test --workspace                               # all tests
cargo test -p <crate> <test_name>                    # single test in one crate
cargo clippy --workspace -- -D warnings              # lint (must pass in CI)
cargo fmt --all -- --check                           # format check
cargo run --release -p ntgw-app -- --config configs/dataplane/config.yaml   # run
```

Runnable configs live in `configs/dataplane/` (`config.yaml`, `config.production.yaml`).

## Runtime-unwrap governance

Production code is being driven to **zero `unwrap()`/`expect()` in governed source files**. This is enforced, not aspirational:

```bash
scripts/audit-runtime-unwraps.sh            # report current state
scripts/audit-runtime-unwraps.sh --enforce  # fails if governed prod source has unwrap/expect
```

- Scope is production Rust under `crates/*/src/`. **Test code is exempt**: `tests/**`, inline `#[cfg(test)]` items, and files pulled in only via `#[cfg(test)] mod ...;`.
- Progress is tracked per-crate in `docs/runtime-unwrap-*.md`. When touching `ntgw-ai`, `ntgw-stream`, or the "rest crates," prefer `?`/error propagation over `unwrap()`/`expect()` in non-test code.
