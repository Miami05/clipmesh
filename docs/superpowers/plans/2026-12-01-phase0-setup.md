# Phase 0 — Setup Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An empty but real Rust workspace that builds, lints and tests on Windows, macOS and Linux — locally and in GitHub Actions.

**Architecture:** Cargo workspace with four crates from the design (`core-net`, `core-crypto`, `core-clip` as libraries, `clipd` as the CLI/daemon binary). No networking or clipboard logic yet — Phase 1 fills `core-net` and `clipd`.

**Tech Stack:** Rust stable (1.100.x), Cargo workspace, GitHub Actions.

**Spec:** `docs/superpowers/specs/2026-12-01-clipmesh-design.md` (§6 Phase 0, §7 repo layout)

## Global Constraints

- License for every crate: `MIT OR Apache-2.0`; files `LICENSE-MIT` and `LICENSE-APACHE` at repo root.
- Workspace version `0.0.1`, edition `2024`.
- Crate names exactly: `core-net`, `core-crypto`, `core-clip`, `clipd` under `crates/`.
- Local Windows dev uses `x86_64-pc-windows-gnu`; CI Windows uses the default MSVC host. Code must not depend on either.
- No third-party dependencies in Phase 0.
- `cargo fmt --check` and `cargo clippy --workspace --all-targets -- -D warnings` must pass.

## Review Focus

1. Checkout on Windows with CRLF line endings → `cargo fmt --check` must still pass in CI (pin LF via `.gitattributes`). Covered in Task 2.
2. Cloning on the Mac and running `cargo test --workspace` → must pass with no extra setup (rust-toolchain.toml pins the channel). Covered by Task 3 CI `macos-latest`.
3. `clipd` run with an unknown argument → prints usage to stderr and exits non-zero, not a panic. Test in Task 1.
4. A crate added later without the licence field → caught by the licence test in Task 2.
5. CI on Windows MSVC differing from local GNU → Task 3 matrix builds MSVC; local GNU build verified in Task 1.

---

### Task 1: Workspace and crates

**Files:**
- Create: `Cargo.toml` (workspace: members `crates/*`, `[workspace.package]` version/edition/license/repository)
- Create: `crates/core-net/{Cargo.toml,src/lib.rs}`, `crates/core-crypto/{…}`, `crates/core-clip/{…}`
- Create: `crates/clipd/{Cargo.toml,src/main.rs}`, `crates/clipd/tests/cli.rs`

**Interfaces:**
- Produces: `clipd` binary. `clipd --version` → stdout `clipd 0.0.1\n`, exit 0. Any other arg → stderr starts with `usage: clipd`, exit 2. Each lib crate exposes `pub const CRATE_NAME: &str` (e.g. `"core-net"`) as a placeholder so the crate compiles and is testable.

- [ ] **Step 1: Write failing tests** in `crates/clipd/tests/cli.rs` using `std::process::Command::new(env!("CARGO_BIN_EXE_clipd"))`:
  - `version_flag_prints_version`: args `["--version"]` → success, stdout == `"clipd 0.0.1\n"`.
  - `unknown_arg_prints_usage_and_fails`: args `["--bogus"]` → exit code 2, stderr starts with `"usage: clipd"`.
  - In each lib crate: `#[test] fn crate_name_matches() { assert_eq!(CRATE_NAME, "core-net"); }` (respectively).
- [ ] **Step 2: Run** `cargo test --workspace` → FAIL (missing items).
- [ ] **Step 3: Implement** `fn main()` in `crates/clipd/src/main.rs` with `std::env::args`, version from `env!("CARGO_PKG_VERSION")`; the `CRATE_NAME` consts.
- [ ] **Step 4: Run** `cargo test --workspace` → all PASS; `cargo clippy --workspace --all-targets -- -D warnings` → clean; `cargo fmt --check` → clean.
- [ ] **Step 5: Commit** `feat: cargo workspace with core crates and clipd stub`

### Task 2: Repo hygiene

**Files:**
- Create: `LICENSE-MIT`, `LICENSE-APACHE` (standard texts, copyright "2026 Miami05 and clipmesh contributors"), `README.md` (one-paragraph goal, status "Phase 0", build: `cargo test --workspace`), `SECURITY.md` (report privately via GitHub Security Advisories), `.gitignore` (`/target`), `.gitattributes` (`* text=auto eol=lf`), `rust-toolchain.toml` (`channel = "stable"`, components rustfmt, clippy)
- Test: `crates/clipd/tests/licence.rs`

**Interfaces:** Consumes the workspace from Task 1.

- [ ] **Step 1: Write failing test** `every_crate_is_dual_licensed`: run `cargo metadata --no-deps --format-version 1` (via `env!("CARGO")`), and with plain string search (no deps) assert the count of `"license":"MIT OR Apache-2.0"` equals 4.
- [ ] **Step 2: Run** → FAIL until crates inherit `license.workspace = true`.
- [ ] **Step 3: Add** the files above; set `license.workspace = true` in each crate.
- [ ] **Step 4: Run** `cargo test --workspace` → PASS; `git add --renormalize .` shows no unexpected changes.
- [ ] **Step 5: Commit** `chore: licences, readme, security policy, toolchain pin`

### Task 3: CI on Windows, macOS, Linux

**Files:**
- Create: `.github/workflows/ci.yml` — on push + pull_request; matrix `os: [windows-latest, macos-latest, ubuntu-latest]`; steps: checkout, `dtolnay/rust-toolchain@stable` with rustfmt+clippy, `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.

- [ ] **Step 1: Push** branch `phase0-setup`.
- [ ] **Step 2: Verify** `gh run watch` → all three jobs green.
- [ ] **Step 3: Merge** to `main` (fast-forward) after the user agrees; add CI badge to README.
- [ ] **Step 4: Manual check on the Mac (user):** `git clone https://github.com/Miami05/clipmesh && cd clipmesh && cargo test --workspace` → all pass.
