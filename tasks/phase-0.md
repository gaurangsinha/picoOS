# Phase 0 — Workspace Skeleton, Toolchains & 100% MC/DC Gate

Goal: Establish the Rust Cargo workspace, `#![no_std]` lint rules, RP2040 cross-compilation target, and the automated AST + branch-coverage gate that enforces 100% structural masking MC/DC across all core OS crates from day one.

- [x] **P0-01: Toolchain & Target Verification Script (`cargo xtask check-env`)**
  - **Dependencies:** None
  - **Scope:** Add `rust-toolchain.toml` (pinning nightly with `llvm-tools-preview` and `thumbv6m-none-eabi` target) and implement `cargo xtask check-env` to verify `rustc`, `cargo`, `thumbv6m-none-eabi`, `llvm-cov`, and `cargo-llvm-cov` availability and print exact remediation commands if anything is missing.
  - **Measurable Outcome:** `cargo xtask check-env` exits `0` locally and reports present versions for `rustc +nightly`, `thumbv6m-none-eabi`, `llvm-tools-preview`, and `cargo-llvm-cov`; simulating a missing tool returns a non-zero exit code with a clear install hint.

- [ ] **P0-02: Cargo Workspace, Lint Policy & `#![no_std]` Crate Skeleton**
  - **Dependencies:** P0-01
  - **Scope:** Create root `Cargo.toml` workspace containing `crates/pico-hal-traits`, `crates/pico-exec`, `crates/pico-pipe`, `crates/pico-flashfs`, `crates/pico-vfs`, `crates/pico-shell`, `crates/pico-tools`, `crates/pico-net-svc`, `crates/pico-kernel`, `crates/pico-sim`, `firmware/pico-w-bsp`, and `xtask`. Configure workspace Clippy/Rustc lints denying `unwrap_used`, `expect_used`, `panic`, `todo`, `unreachable`, and `indexing_slicing` in core `#![no_std]` crates, and verify `no_std` compilation without `alloc`.
  - **Measurable Outcome:** `cargo check --workspace` passes on host and `cargo check --target thumbv6m-none-eabi -p pico-hal-traits -p pico-exec -p pico-pipe -p pico-flashfs -p pico-vfs -p pico-shell -p pico-tools -p pico-net-svc -p pico-kernel` exits `0` with zero warnings.

- [ ] **P0-03: AST Structural MC/DC Linter in `xtask`**
  - **Dependencies:** P0-02
  - **Scope:** Build a `syn`-based Rust AST checker inside `xtask` that inspects non-test code in every core OS crate (`crates/pico-*`, excluding `pico-sim`) and rejects: (a) any boolean decision (`if`, `while`, `match` guard, or boolean assignment) containing more than 2 atomic boolean conditions, (b) `unwrap()`, `expect()`, `panic!()`, `todo!()`, `unreachable!()`, unchecked `slice[i]`, or `#[coverage(off)]`/`#[no_coverage]`. Include positive and negative fixture test cases for `xtask` itself.
  - **Measurable Outcome:** `cargo test -p xtask` passes all positive/negative AST fixture tests (e.g., `(a && b) || c` fails with exact `file:line`, while `a && b` and `a || b` pass), and running the linter against the Phase 0 workspace exits `0`.

- [ ] **P0-04: Coverage Gate Integration (`cargo xtask mcdc`)**
  - **Dependencies:** P0-03
  - **Scope:** Wire `cargo xtask mcdc` to run in sequence: (1) AST structural MC/DC check, (2) `cargo +nightly llvm-cov --branch --json` across all core OS crates failing if **any** crate has `< 100.00%` line, region, function, or branch coverage, and (3) `cargo check --target thumbv6m-none-eabi` across core crates. Emit an easy-to-read per-crate summary table and uncovered-branch diagnostics on failure.
  - **Measurable Outcome:** `cargo xtask mcdc` runs end-to-end, exits `0` on the trivial initial core crates, and fails with a non-zero exit code when tested against a deliberately uncovered branch fixture.

- [ ] **P0-05: `.gitignore` & GitHub Actions CI Workflow**
  - **Dependencies:** P0-04
  - **Scope:** Add `.gitignore` (excluding `/target`, `.profraw`, `.profdata`, virtual flash images, UF2 build artifacts) and `.github/workflows/ci.yml` running `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo xtask mcdc`, and `cargo check --target thumbv6m-none-eabi`.
  - **Measurable Outcome:** Running the exact four CI commands locally exits `0`, and `git status` shows no untracked build artifacts.
