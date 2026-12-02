# Phase 2d — Tray app + v0.1 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans (native, Opus) — owner's flow per slice: build → PR/CI → Codex Sol review → Fable check → owner's Mac live test → merge.

**Goal:** a small tray / menu-bar app for Windows and macOS that keeps the clipboard in sync with no Terminal, finds the devices around it by itself, and ships as **v0.1 alpha**.

**Architecture:** the sync engine moves out of the `clipd` binary into a library crate (`core-app`) that both `clipd` (CLI) and the Tauri app use. The app runs the engine on Tauri's tokio runtime and talks to it through a command channel (pause, passwords, pair, forget) and a status watch (devices + states). Discovery = iroh's mDNS address lookup (always on) plus the existing UDP pairing beacon.

**Tech Stack:** Rust 2024 (MSVC on Windows), iroh 1.5 + `iroh-mdns-address-lookup`, Tauri 2 (tray + one small window, plain HTML/JS, no bundler), `tauri-plugin-autostart`, `tauri-plugin-single-instance`, GitHub Actions for release builds.

**Spec:** `docs/superpowers/specs/2026-12-01-clipmesh-design.md` (Phase 2 row) + plan `2026-12-01-phase2-clipboard-sync.md` ("Slice 2d" owner requirements and review notes).

## Global Constraints

- Same safety rules as 2a–2e: passwords only with the per-device setting ON on both sides; received passwords marked and cleared after 30 s; fail closed.
- No admin rights needed to build on the work laptop, or to install (per-user installer).
- v0.1 targets **Windows + macOS**. Linux stays Phase 8 (the CLI keeps compiling there).
- Unsigned builds for v0.1 (signing = Phase 6); README documents the SmartScreen / Gatekeeper click-through.
- Commits as Miami05; one PR per sub-slice.

## Review Focus

1. Quit, logout or sleep while a received password is on the clipboard → it must be cleared.
2. Toggling "Also sync passwords" during a live session → the peer learns it at once (re-announce); OFF wipes a received password.
3. Pause → nothing is sent or applied in either direction; resume does not send what was copied while paused.
4. Two copies running (app + `clipd sync`, or the app twice) → the second one refuses to start and says why.
5. A network that blocks mDNS/UDP (office, guest Wi-Fi) → paired devices still connect over the relay; only "nearby" is missing.

---

## 2d.1 — Engine as a library (no visible change)

**Files:** create `crates/core-app/` (`lib.rs`, `config.rs`, `engine.rs`, `pair.rs`, `sensitive.rs` moved from clipd); `crates/clipd` becomes a thin CLI over it.

**Interfaces (produced):**
- `config::{dir, device_key, Paired, Settings { passwords: bool }}`. `Settings` is stored in `settings.txt` (`passwords=on|off`).
- `Engine::start(dir) -> anyhow::Result<(EngineHandle, watch::Receiver<Status>)>`
- `EngineHandle::{pause(bool), set_passwords(bool), forget(id), pair_host() -> PairCode, pair_join(Option<EndpointId>, pin), shutdown()}`. `shutdown` wipes a received password.
- `Status { devices: Vec<DeviceStatus { id, name, state: Connected|Nearby|NotNearby|NearbyUnpaired }>, paused, passwords }`
- A single-instance lock file, `clipmesh.lock`, in the config dir (exclusive OS lock). The second instance gets the error "clipmesh is already running".

**Steps:**
- Move the code.
- `clipd sync`, `pair`, `devices` and `forget` call the engine, and all existing tests stay green.
- New tests:
  - `second_instance_is_refused`;
  - `pause_sends_and_applies_nothing` (fake clipboard);
  - `toggling_passwords_reannounces` (`ClipTx::announce` mid-session; the peer's `peer_accepts_passwords` flips);
  - `passwords_off_wipes_received_secret`.

**As built (2026-12-01):**
- `core-app` has `config` (plus `lock`, `Settings`), `sensitive`, `clipboard::SystemClipboard`, `engine::run(dir, ctl, status, stop)` and `printable`.
- Pause and passwords are a `watch<core_clip::sync::Control>`, consumed live by `run_sync_live`. A password change re-announces; OFF wipes; resume re-seeds.
- `Status` only has `connected` for now; device states come in 2d.2.
- **Change from the plan:** pairing stays in `clipd` (`pair.rs`, now under the lock). Pairing through the running engine moves to 2d.3, where the app needs it.
- `pause_sends_and_applies_nothing`, `toggling_passwords_on_reaches_the_peer` (which also covers "OFF wipes"), `second_instance_is_refused` and `settings_round_trip_and_defaults` are green.
- Live check: a second `clipd sync` or `clipd pair` while sync runs is refused.
- Reviews: the Sol fixes (live settings at send time, re-check after flush, retrying reseed on resume, wipe before announce) and the Fable fixes (no flush while the resume reseed is pending; no "sending a password" log while paused; the toggle test polls).
- Known, for 2d.3: the watch keeps only the latest value. A pause and resume that both happen while the loop is blocked in a send (up to the 30 s IO timeout) is never seen, so the copy made while paused can go out. Fix in 2d.3 with a pause counter in `Control` if the tray can toggle that fast. Also, `engine::run` does not watch `stop` during bind/online (bounded by a timeout).

## 2d.2 — Devices around you (discovery + status)

**Steps:**
- Add `iroh-mdns-address-lookup` to the node.
- Nearby = seen by mDNS or by the UDP beacon in the last 30 s.
- The state of each paired device is computed from whether the session is live and whether the device was seen nearby. Unpaired clipmesh devices seen nearby → `NearbyUnpaired`.
- `clipd devices` prints the states.
- The beacon only says "clipmesh device here" (id + name). It carries no secrets, and pairing still needs the 6-digit code.

**Tests:**
- `status_moves_connected_then_not_nearby` (two nodes, one closes);
- `unpaired_neighbour_shows_as_nearby_unpaired`;
- `relay_still_connects_without_mdns` (local discovery disabled).

**As built (2026-12-02):** `core_net::Node::nearby(announce)` = iroh-mdns-address-lookup 0.6 with service `clipmesh` → `watch<BTreeSet<EndpointId>>`. **No names announced** (iroh user data would also go to the public n0 lookup) → unpaired devices show as `device 1a2b3c`. Engine: `Status { connected, connected_id, devices: Vec<DeviceStatus> }` kept fresh by `track_devices` (nearby change / connect / 3 s). `clipd devices` = 3 s look without announcing (works while sync runs); `clipd sync` prints `devices: ...` on every change. Discovery failure is not fatal. Test `two_devices_see_each_other...` is `#[ignore]` (needs multicast; passes locally in 3 s). The UDP pairing beacon stays as is (pairing via the engine = 2d.3).
- Reviews: Sol (separate silent listener; no busy loop when discovery is off; `clipd devices` hides its own sync). Fable found that swarm-discovery's receiver dies for good on one oversized mDNS packet (Windows WSAEMSGSIZE) without telling anyone. Fix: the announcer is an `Announcer` wrapper registered once on the endpoint, and its inner mDNS instance is replaced every 60 s (it gets the last published addresses). The silent listener is rebuilt at the same pace with a 5 s warm-up carry-over, and a vanished device counts for 10 s more (`Seen`, unit-tested). Live tests: seen in about 3 s; stays visible across the rebuild (75 s test). Known: no goodbye packet (a device that leaves shows "not nearby" after about 2–3 s plus the 10 s grace); the stable key is announced on every network (trackable on public Wi-Fi; an option to turn off announcing is for 2d.3 settings); `clipd devices` can't see a relay-only connection (it shows "not nearby", which is correct for the network).
- Hardening from the 2c review, re-checked against the current code on 2026-12-02. **Already fixed in 2d.1/earlier:** forget counts at once (the list is re-read each round), every failed pairing attempt counts toward `MAX_FAILED`, the device lock stops two endpoints with the same key, the temp file is fresh per process, an incoming attempt no longer restarts dialling, and dialling rotates so a peer that keeps hanging up can't starve the others. **Fixed now:** `Paired::update` puts pairing and `clipd forget` under one short `files.lock`, so neither can undo the other. First-time key creation runs under the same lock, so `clipd devices` and sync starting at once get one key. A `wrong-code` answer during the network search no longer ends it: the joiner keeps looking for 3 s (still ≤ 3 devices = 3 guesses), so a fake beacon can't block the real device.
- **Known, moved to 2d.3** (pairing moves into the engine/UI there): the host checks pairing attempts one at a time, so stalled fake attempts use up the 5-minute window and the 5 failures. The PIN is a command-line argument (the UI's input box replaces it). Pairing has no "saved" acknowledgement. That changes the `clipmesh/pair/0` wire format, so both sides change together. Windows doesn't tighten the folder's access list (Unix sets 0700/0600).

## 2d.3 — The tray app (`apps/tray`, Tauri 2)

**Steps:**
- Tray icon: green = connected, grey = nobody.
- Menu: the device list with states, Pause, Also sync passwords, Start at login, Pair a new device…, Quit.
- A small window for pairing:
  - **Show code**, which displays the 6 digits;
  - **Enter code**, a 6-box input;
  - a devices list with Forget.
- On macOS the app lives in the menu bar only (no Dock icon).
- Quit, and the OS session-end/sleep events, call `EngineHandle::shutdown()`.
- Autostart and single-instance through the plugins. The engine's own lock stays as the hard guard.
- **Live tests (owner):**
  - pair Windows↔Mac from the UI only;
  - copy both ways;
  - pause and resume;
  - passwords toggle;
  - Quit wipes a received password;
  - the reboot comes back by itself.

## 2d.4 — v0.1 release

**Steps:**
- `.github/workflows/release.yml` runs on tag `v*`. It builds:
  - a Windows NSIS installer in **per-user** mode (no admin);
  - a macOS universal `.dmg`;
  - SHA-256 checksums.
- These are attached to a GitHub Release as a draft.
- Version → `0.1.0`.
- Rewrite the README: what it is, a GIF, install (including the SmartScreen/Gatekeeper steps), pairing, limits.
- `SECURITY.md`: pairing, encryption, the password option.
- Release notes listing the known limits:
  - one peer at a time;
  - iPhone only through a Mac;
  - no Linux app yet;
  - unsigned builds.
- Tick the open manual checks from 2a and 2b.
- Afterwards: an iroh Discord post, This Week in Rust, r/rust, and a grant application (Prototype Fund / NLnet when a call opens).

## Open decisions (owner)

- Signing: **unsigned v0.1** (recommended) vs paying for certificates now (Apple 99 €/yr; a Windows certificate costs more).
- Name/icon: keep "clipmesh" plus a simple generated icon for v0.1.
