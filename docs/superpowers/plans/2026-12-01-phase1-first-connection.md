# Phase 1 — First Connection Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans. Steps use checkbox (`- [ ]`) syntax.

**Goal:** `clipd listen` on one machine prints a connection code; `clipd send <code>` on another machine sends typed lines, which appear on the listener — encrypted end-to-end over iroh QUIC.

**Architecture:** `core-net` owns everything network: ALPN, line framing, and a small `Node` wrapper around `iroh::Endpoint` (preset `N0` = relay + DNS address lookup, so it works across networks). `clipd` is a thin CLI over it. Connection code = the listener's `EndpointId` (public key) string. Pairing codes/SPAKE2 come in Phase 2.

**Tech Stack:** iroh 1.5, tokio 1, anyhow.

**Spec:** `docs/superpowers/specs/2026-12-01-clipmesh-design.md` §6 Phase 1

## Global Constraints
- ALPN exactly `b"clipmesh/text/0"`.
- Frame = u32 big-endian length + UTF-8 bytes; `MAX_FRAME = 1_048_576` bytes; larger → error, never allocate it.
- No `unwrap()`/`expect()` in library or binary code paths reachable by user input.
- Phase 0 rules still hold: fmt, clippy `-D warnings`, CI green on 3 OSes.

## Review Focus
1. Peer sends a length header > MAX_FRAME → reader errors without allocating (test in Task 1).
2. Stream ends mid-frame → error, not a hang or a silently cut line (Task 1).
3. Invalid connection code → `clipd send` prints `invalid connection code` and exits 1, no panic (Task 3).
4. Non-UTF-8 payload → error, not a panic (Task 1).
5. Listener receives multiple lines in order, then clean end → `None` (Task 2).

---

### Task 1: Framing (`crates/core-net/src/frame.rs`)
**Produces:** `pub const MAX_FRAME: usize`, `pub fn encode(text: &str) -> anyhow::Result<Vec<u8>>`, `pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> anyhow::Result<Option<String>>` (`Ok(None)` on clean EOF before a header).
- [ ] Tests: `roundtrip_ascii_unicode_empty`, `encode_rejects_oversize`, `read_rejects_oversize_header`, `read_errors_on_truncated_body`, `read_errors_on_invalid_utf8`, `clean_eof_is_none`.
- [ ] Implement, run `cargo test -p core-net frame`, commit.

### Task 2: Node (`crates/core-net/src/node.rs`)
**Produces:** `pub const ALPN: &[u8]`; `Node::bind(relay: bool) -> Result<Node>`; `Node::id(&self) -> String`; `Node::addr(&self) -> iroh::EndpointAddr`; `Node::online(&self)`; `Node::accept(&self) -> Result<LineReceiver>`; `Node::connect(&self, addr: impl Into<EndpointAddr>) -> Result<LineSender>`; `LineSender::send(&mut self, &str) -> Result<()>`, `LineSender::finish(self) -> Result<()>`; `LineReceiver::next(&mut self) -> Result<Option<String>>`; `Node::close(self)`.
- [ ] Test `crates/core-net/tests/two_nodes.rs::lines_arrive_in_order`: two nodes with `relay=false`, connect via `addr()`, send "hello", "wörld", "" → receiver gets them in order, then `None`.
- [ ] Implement (one uni stream per connection), run, commit.

### Task 3: CLI (`crates/clipd/src/main.rs`)
- `clipd listen` → bind (relay on), wait `online()`, print `connection code: <id>` to stdout, accept connections in a loop, print each received line to stdout.
- `clipd send <code>` → parse code as `iroh::EndpointId`; on failure stderr `invalid connection code`, exit 1; connect, send each stdin line, finish.
- Keep `--version`; usage text lists the three commands; unknown → exit 2.
- [ ] Tests in `crates/clipd/tests/cli.rs`: existing ones; `send_without_code_prints_usage` (exit 2); `send_with_invalid_code_fails` (exit 1, stderr contains `invalid connection code`).
- [ ] Manual: two terminals on Windows (`listen` / `send <code>`), type lines → they appear.
- [ ] Push branch, CI green, merge.
- [ ] Manual (user, later): Mac runs `clipd listen`, Windows runs `clipd send <code>`.

## Deferred (Sol review, 2026-12-01)
- stdin line size cap and finishing the valid prefix on bad stdin input: stdin is replaced by the real clipboard in Phase 2.
- Bounded concurrency on the listener: Phase 2 pairing limits connections to paired devices.
