# Phase 2 — Desktop Clipboard Sync Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans. Steps use checkbox (`- [ ]`) syntax.

**Goal:** Copy on Windows → paste on the Mac (and back), between paired devices only, password-manager copies skipped. Ends with release **v0.1 alpha**.

**Architecture:** Four slices, each merged and testable on its own:
- **2a — Sync core:** `core-clip` (clip model, loop guard, `Clipboard` trait + fake) and a two-way clip channel in `core-net`. Real clipboard via `arboard`. CLI: `clipd sync` / `clipd sync <code>`.
- **2b — Privacy filter:** skip concealed/transient clips (macOS pasteboard types, Windows clipboard formats) before anything is sent.
- **2c — Pairing:** persistent device key + 6-digit pairing code (SPAKE2) → trusted-peer list; unknown peers are refused. Replaces the long connection code.
- **2d — Tray app + v0.1:** Tauri tray/menu-bar app around the daemon, start at login, unsigned installers built by CI (`release.yml`), GitHub release. Built; see `2026-12-01-phase2d-tray-app.md`.

**Tech Stack:** iroh 1.5, tokio, arboard (clipboard), objc2-app-kit (macOS types), windows-sys (Windows formats), spake2 + blake3 (pairing), directories (config dir), Tauri 2 (2d).

**Spec:** `docs/superpowers/specs/2026-12-01-clipmesh-design.md` §5, §6 Phase 2

## Global Constraints
- Text clips only in Phase 2 (images = later). Max clip = `MAX_FRAME` (1 MiB); bigger clips are skipped with a log line, never truncated.
- A clip received from a peer must never be sent back (loop guard by BLAKE3 hash of the text).
- Sensitive clips (2b) are dropped before hashing/sending; nothing about them is logged except "skipped sensitive clip".
- Unknown peers are refused after 2c; until then the long code is the only access control.
- All Phase 0/1 rules: fmt, clippy `-D warnings`, CI green on 3 OSes, no panics on peer input.

## Review Focus
1. Echo loop: A copies → B sets clipboard → B's watcher sees a change → must NOT send it back (2a test).
2. Same text copied twice in a row → sent once (2a test).
3. Clipboard holds non-text (image/file) or is empty → ignored, no error spam (2a test with fake).
4. Password manager copy → never leaves the device (2b test with fake flags; manual on Mac with 1Password/Keychain).
5. Stranger knows a device's key → connection refused after 2c (2c test).

---

## Slice 2a — Sync core (this slice first)

### Task 1: `core-clip` model and loop guard
**Produces (`crates/core-clip/src/lib.rs`):**
- `pub trait Clipboard: Send { fn get_text(&mut self) -> anyhow::Result<Option<String>>; fn set_text(&mut self, text: &str) -> anyhow::Result<()>; }`
- `pub struct MemClipboard` (fake for tests, `Default`, `Clone` via `Arc<Mutex<Option<String>>>` so two handles see the same clipboard).
- `pub struct LoopGuard` with `fn local_change(&mut self, text: &str) -> bool` (true = new local copy, should be sent) and `fn applied_remote(&mut self, text: &str)` (remember what we just wrote).
- [ ] Tests: `new_copy_is_sent`, `same_copy_twice_sent_once`, `remote_clip_is_not_echoed`, `empty_text_is_ignored`.
- [ ] Implement with `blake3` hashes; commit.

### Task 2: two-way clip channel (`crates/core-net/src/clipchan.rs`)
**Produces:** `pub const CLIP_ALPN: &[u8] = b"clipmesh/clip/0"`; endpoint accepts both ALPNs; `ClipChannel` over one **bi** stream with `send(&mut self, &str)` / `recv(&mut self) -> Result<Option<String>>` using `frame`; `Node::connect_clip(addr) -> ClipChannel`, `Pending::clip_channel() -> ClipChannel`.
- [ ] Test `crates/core-net/tests/clip_channel.rs::both_directions`: A sends "a1", B sends "b1", each receives the other's, both close cleanly.
- [ ] Implement; commit.

### Task 3: sync loop (`crates/core-clip/src/sync.rs`, generic over `Clipboard` + channel halves)
**Produces:** `pub async fn run_sync<C: Clipboard>(clip: C, tx, rx, poll: Duration) -> anyhow::Result<()>` — polls `get_text` every `poll` (300 ms), sends when `LoopGuard::local_change`, applies received text with `set_text` + `applied_remote`. Ends when the peer closes.
- [ ] Test `copy_on_a_appears_on_b_and_not_back` with two `MemClipboard`s over a real two-node channel (relay off): set A="x" → B becomes "x" within 2 s; B does not send "x" back.
- [ ] Implement; commit.

### Task 4: CLI with the real clipboard
- `clipd sync` → bind, `online()`, print `connection code: …`, accept one peer, run `run_sync` with `arboard`.
- `clipd sync <code>` → connect, run `run_sync`.
- `ArboardClipboard` wrapper in `clipd` implementing `Clipboard` (non-text → `Ok(None)`).
- [ ] CLI tests: `sync_with_invalid_code_fails` (exit 1), usage lists `sync`.
- [ ] Push PR, CI green, Sol test + Fable check, merge.
- [ ] **Manual (needs two computers):** Mac `clipd sync`, Windows `clipd sync <code>`; copy on one → Cmd+V/Ctrl+V on the other, both directions.

## Slices 2b–2d
Planned in detail when 2a is merged (each gets its own section here, same format).

### Deferred from Sol review of 2a (2026-12-01)
- Partial-frame stall by a malicious peer: 2c pairing refuses unknown peers.
- Close right after send may drop queued clips: only happens when sync is already ending.
- Simultaneous copies on both machines within one poll cross and swap (stable, no loop) — revisit with changeCount / GetClipboardSequenceNumber in 2b.

---

## Slice 2b — Privacy filter

**Goal:** a clip marked sensitive by a password manager never leaves the device.

### Task 1: `Clipboard::is_sensitive` + sync loop skip
- Add `fn is_sensitive(&mut self) -> bool { false }` (default) to `Clipboard`; forward it in the `&mut T` impl.
- `MemClipboard::set_sensitive(&self, bool)` for tests.
- `send_local_change`: read text, then `is_sensitive()`; if sensitive → mark the text as seen in `LoopGuard` (so it is not sent later either), print `skipped sensitive clip` (no content), return.
- [ ] Test `sensitive_clip_is_never_sent` (core-clip/tests/sync_fake.rs): A copies "secret" flagged sensitive → B stays empty for 1 s; then A copies "x" → B gets "x".

### Task 2: macOS markers (`clipd`, `#[cfg(target_os = "macos")]`)
- Sensitive if `NSPasteboard.generalPasteboard.types` contains any of `org.nspasteboard.ConcealedType`, `org.nspasteboard.TransientType`, `org.nspasteboard.AutoGeneratedType`, `com.agilebits.onepassword`.
- Via `objc2-app-kit` (`NSPasteboard`) + `objc2-foundation` (`NSString`, `NSArray`).

### Task 3: Windows markers (`clipd`, `#[cfg(windows)]`)
- Sensitive if format `ExcludeClipboardContentFromMonitorProcessing` or `Clipboard Viewer Ignore` is present, or `CanIncludeInClipboardHistory` / `CanUploadToCloudClipboard` holds DWORD 0.
- Via `windows-sys` (`RegisterClipboardFormatW`, `IsClipboardFormatAvailable`, `OpenClipboard`, `GetClipboardData`, `GlobalLock`).
- [ ] Manual: on Windows set a clip with `ExcludeClipboardContentFromMonitorProcessing` (PowerShell `DataObject`) → Mac never receives it; normal copy still arrives.
- [ ] Manual (Mac): copy a password from 1Password / Passwords app → Windows never receives it.

Linux (`x-kde-passwordManagerHint`) comes with Phase 8.

---

## Slice 2e — Optional password sync (decided 2026-12-01)

**Decision (owner):** passwords stay blocked by default, but the user can switch on **"Also sync passwords"**. Only between paired devices (needs 2c).

- **Protocol:** clips get a small envelope instead of bare text: `{ text, sensitive: bool }` (new ALPN version `clipmesh/clip/1`, old peers refused with a clear message).
- **Sender:** with the setting off → sensitive clips skipped as today. On → sent with `sensitive: true`.
- **Receiver:** a clip with `sensitive: true` is written **with the markers again** (macOS `org.nspasteboard.ConcealedType`; Windows `ExcludeClipboardContentFromMonitorProcessing` + `CanIncludeInClipboardHistory=0` + `CanUploadToCloudClipboard=0`) so Win+V history and clipboard managers do not keep it, and it is **cleared after 30 s** if the clipboard still holds it.
- **Setting:** `clipd sync --with-passwords` until the tray app (2d) has a checkbox; stored per device in the config file.
- [ ] Tests: sensitive clip not sent when off; sent and flagged when on; receiver clears after the timeout (fake clipboard with a short timeout); marker-writing verified live with `clipd check-clipboard` on the receiver.

**Built 2026-12-01** (branch `phase2e-password-sync`):
- Wire: every clip frame starts with a kind character (`t` text, `p` password) instead of a JSON envelope (no serde needed); ALPN `clipmesh/clip/1`, hello `clipmesh-clip-hello/1`. `ClipRx::recv` returns `Clip { text, sensitive }`; `ClipTx::send_clip(text, sensitive)`.
- **Both devices must opt in** (my call, safer than sender-only): the sender sends passwords only with `--with-passwords`, and the receiver applies them only with `--with-passwords`; otherwise it prints "did not take a password ...".
- Receiver: `Clipboard::set_secret` writes with arboard's `exclude_from_history` (macOS ConcealedType; Windows history + cloud + monitoring formats; Linux KDE password hint). A timer in `run_sync_with` clears it after `SECRET_TTL` (30 s) if the clipboard still holds it (a newer copy is left alone). It is also cleared when the session ends (disconnect, `forget`) and on Ctrl+C (`SystemClipboard::wipe_secret`).
- [x] Tests: `password_moves_when_both_opt_in_and_is_cleared`, `receiver_without_opt_in_drops_passwords`, the existing `sensitive_clip_is_never_sent` (default off), `clip_kinds_parse`, CLI `sync_with_passwords_flag_is_accepted_and_typos_are_not`.
- Accepted limits: an old (clip/0) peer just never connects; there's no "please update" message (pre-v0.1, both devices are updated together). The setting is a flag only; storing it per device is for the 2d tray checkbox. A short disconnect clears the received password early (fail safe).
- Sol review fixes: each side sends a settings frame (`a1`/`a0`) at session start, and `ClipTx::send_clip` refuses a password until the peer said `a1`, so a password never even reaches a device that opted out. A failed read or clear keeps the pending wipe and retries every 1 s; the clear only happens if the change token did not move since the check (residual race: a copy landing between the token check and the clear, microseconds, accepted). The exit wipe hashes the clipboard's readback (Windows cuts at NUL).
- Fable fixes: `SystemClipboard::clear` forgets the secret only after a successful clear (else the exit wipe was a no-op); a password copied before the peer's `a0/a1` arrives waits for the answer instead of being dropped (`ClipTx::peer_answered`). Accepted (unlikely timing): a user copy landing between `set_secret` and its readback is treated as the secret; arboard failing between writing the text and adding the exclusion formats leaves it unmarked; a stale exit hash can clear a later identical local copy; re-copying the same password on the sender does not re-send it (hash dedupe) unless something else was copied in between.
- [x] Live 2026-12-01: Mac Passwords → Windows arrived with all 3 Windows exclusion formats and was cleared after 30 s. (Windows → Mac password direction not tested: no password manager on the Windows side.)

- Fable re-check: READY. Fixed: a failed secret write clears the half-written password (else it could be sent back as plain text). Known: only Ctrl+C runs the exit wipe; closing the terminal leaves it (the 2d app's Quit must wipe).

## Slice 2d — Tray app + v0.1 (built 2026-12-04)

Built in 2d.1–2d.4, and tested end to end on Windows and the Mac with the installed apps. The detailed plan and results are in `2026-12-01-phase2d-tray-app.md`. v0.1.0 ships unsigned, and the README gives the install steps. The original requirements follow.

Owner requirements (2026-12-01): the app **finds devices around it by itself**. Paired devices connect automatically. New ones on the same network appear with a **Pair** button, and the 6-digit code is still confirmed once. Every device shows its status: **connected / not nearby / nearby (not paired)**. Optionally notify "Mac connected/lost".

From Fable's review:
1. Move sync, config and pairing out of the `clipd` binary into a library crate (or run `clipd` as a sidecar).
2. Check that Tauri 2 builds on the non-admin laptop, or build in CI only.
3. Tray menu: status, pause, "also sync passwords", pair, devices/forget, quit, start at login.
4. Pause stops both directions and re-seeds on resume.
5. Store the password setting per device. Changing it re-announces or restarts the session; switching it off wipes a received password.
6. Quit runs the wipe.
7. Single-instance guard.
8. Local network discovery that is always on, not only while pairing.

Risks: the tray event loop versus tokio, a macOS menu-bar-only app, unsigned builds (Gatekeeper and SmartScreen).

v0.1 needs:
- a tag-triggered release workflow with checksums;
- a per-user Windows installer;
- a decision on signing (or documented install steps);
- a README rewrite;
- a version bump and release notes with the known limits, including one peer at a time;
- SECURITY.md covering passwords;
- the open manual checks for 2a and 2b.

Order: 2c pairing → 2e password option → 2d tray app + v0.1.

## Slice 2b.1 — Apple Passwords copies (found in the Mac live test, 2026-12-01)

Apple's Passwords app puts only `public.utf8-plain-text` + `NSStringPboardType` on the pasteboard — no concealed marker — so its copies were "normal". Fix: when the change token changes, ask LaunchServices (`/usr/bin/lsappinfo front` → `info -only bundleid`; NSWorkspace.frontmostApplication goes stale without a main run loop) which app is in front; copies made in Passwords, Keychain Access, 1Password, Bitwarden or KeePassXC count as sensitive. `clipd check-clipboard` now waits for the next copy and prints the app it was copied in. Limit: a copy followed by an app switch within one poll (300 ms) is attributed to the new app — the tray "pause sync" (2d) covers the rest.

## Slice 2c — Pairing (built 2026-12-01)

- **Device key:** `device.key` (hex, owner-only) in the config folder (`CLIPMESH_HOME`, `%APPDATA%\clipmesh`, `~/Library/Application Support/clipmesh`, `~/.config/clipmesh`) → the connection code stays the same across restarts.
- **Pairing:** `clipd pair` shows a 6-digit code (valid 5 min, 5 failed attempts; sync attempts from other paired devices do not count) and announces itself by UDP broadcast on port 47823; `clipd pair <code>` on the same network finds it; across networks `clipd pair <connection-code> <code>`. Protocol `clipmesh/pair/0`: SPAKE2 (symmetric, identity = label + both device keys sorted) → key confirmation bound to each device key → names swapped (computer name, cleaned, max 64 chars). The beacon is only a hint; the code decides.
- **Paired list:** `paired-devices.txt`, one `<code> <name>` per line; broken lines are never trusted. `clipd devices`, `clipd forget <name-or-code>`.
- **Sync:** `clipd sync` (no code): unknown devices are closed with code 3 before any clip; of two paired devices the one with the smaller key dials (retry every 5 s), the other waits; one peer at a time (multi-peer fan-out = later). The refused side is told to pair again.
- Tests: SPAKE2 same/wrong code, confirmation bound to keys, garbage message; live-network pairing with names; wrong code fails both sides; unpaired device refused for sync; paired list parse/remove; key created once, damaged key not replaced; CLI errors.
- Known limits: the Windows firewall may block the joiner's UDP listen for non-admins → run `clipd pair` (showing the code) on Windows and type it on the Mac, or use the long code. Guest/corporate Wi-Fi often blocks broadcast → long code.
- Sol review fixes: `forget` takes effect during a running sync (list re-read, session ended within 2 s); host counts every failed attempt (max 5); joiner tries at most 3 devices (fake beacons get few guesses); dialling is not restarted by incoming attempts and rotates the first device; config folder 0700 on Unix, fresh temp file per write.
- Accepted limits: on multi-user Linux the code is visible in the process list while `clipd pair <code>` runs (one guess, 5 min); if one side fails to save the pairing, pair again; running `clipd pair` while `clipd sync` runs on the same device can interrupt sync briefly (warning printed).
