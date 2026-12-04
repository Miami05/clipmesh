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

**As built (2026-12-02):**
- **Engine handle.** `engine::start(dir, Options) -> (EngineHandle, watch<Status>)` takes the device lock at once (so "already running" comes back immediately), then runs the engine on its own thread and tokio runtime. The clipboard future never has to be `Send`.
  - `EngineHandle` has `pause`, `set_passwords` (saved in `settings.txt` only in app mode; the CLI's `--with-passwords` neither reads nor writes it), `forget(id)`, `pair_host() -> HostPairing { pin, code, result }`, `pair_join(target, pin)`, `cancel_pairing`, `shutdown(limit)` / `stop()`, `status()` and `subscribe()`.
  - `Status` also has `paused`, `passwords`, `phase` (Starting/Offline/Online/Stopped/Failed) and `pairing`.
  - Shutdown wipes a received password first, then closes the network (bounded to 3 s). It also returns promptly during bind.
  - Being offline at startup is no longer fatal: the engine shows `Offline` until the relay answers.
- **Pairing inside the engine.** One accept loop runs for the whole life of the engine. It completes up to 16 handshakes side by side and hands each connection out by ALPN (sync or the shown code), so pairing works during a live session on the same key and endpoint. Busy or "no code shown" now closes with `CLOSE_BUSY`, never with "unknown device". A new pairing or a forget restarts the dialling round, so a new device that this side must dial gets dialled at once. During a session, other clip connections are turned away at once ("busy"). `connected` is reported only once the peer has answered (its password announcement), so a device whose dial was let in and then turned away by a busy peer never shows green.
- **Concurrent host (the 2d.2 leftover).**
  - Up to 4 attempts run at once.
  - A guess is taken from the 5-guess budget the moment a joiner's confirmation frame arrives, before it is checked. Attempts running side by side therefore cannot get more than 5 guesses between them. With no guess left, the attempt ends unanswered.
  - An attempt that has not guessed within 10 s is dropped and costs nothing. When all slots are full, a new attempt pushes out the oldest one that has not guessed; one that has guessed is never pushed out.
- **`clipmesh/pair/1` with a "saved" step.**
  - Order: H checks J's guess, then sends its confirmation and name. J sends its name. H stores J and says `saved`. J stores H only then, and says `saved`. Without J's `saved`, H takes its entry back, restoring the earlier name if the device was already paired. A drop guard does this on every way out: error, timeout, or the attempt being cancelled.
  - Residual, documented: if J's last `saved` is lost, only J lists H. Their sync is then refused with "pair again"; never the reverse.
  - `/0` is gone, and the beacon is `clipmesh-pair/1`. `clipd pair` uses the same code (engine in pairing-only mode: no clipboard, no mDNS).
- **Pause counter (the 2d.1 leftover).** `Control::pauses` counts every switch to paused. A pause and resume that the sync loop never saw separately therefore still keep the copy made in between at home.
- **Tray app.** `apps/tray` is crate `clipmesh-tray`: Tauri 2.13, plain HTML/JS, `withGlobalTauri`, CSP `'self'`, capabilities limited to event listen/unlisten.
  - **Tray and menu:** the tray is green while syncing and grey otherwise. The menu lists the devices with their states, then Pause, Also sync passwords, Start at login, Pair a new device… and Quit.
  - **Window:** Show code (the 6 digits plus the connection code), Enter code (6 boxes, paste works, optional connection code), and the devices with Forget (confirmed in the page with a second click: wry has no macOS `confirm()` panel). Peer names are set only with `textContent`, and the PIN never goes on a command line.
  - **macOS:** `ActivationPolicy::Accessory`, so there is no Dock icon.
  - **Quit, logout and shutdown:** these arrive as `RunEvent::Exit`. tao raises it on Windows `WM_ENDSESSION` and on macOS `applicationWillTerminate`. The app then calls `shutdown(5 s)`.
  - **Sleep:** stops the engine with `shutdown(2 s)`, and waking starts it again (Pause is kept across this). Windows uses `PowerRegisterSuspendResumeNotification`; macOS uses the NSWorkspace WillSleep/DidWake notifications.
  - **Plugins:** single-instance (a second copy shows the window; `--quit` asks the running one to quit gracefully) and autostart.
  - **Engine refused at start** (e.g. `clipd sync` runs): the menu says why, and the app retries every 15 s.
- **"Also sync passwords" (owner requirement, 2026-12-02).**
  - Still a per-device setting, saved in `settings.txt`, and a password moves only when it is on on both sides (the 2e rule, unchanged).
  - Peer state: `ClipLink::peer_passwords() -> Option<bool>` reads the peer's live announcement. The engine keeps `Status::peer_passwords` in step with it (looked at every 100 ms, written only on a change) and copies it onto the connected device's `DeviceStatus::peer_passwords`. It is `None` while nobody is connected; it is cleared in all three places where `connected` is cleared.
  - Held back: `core_clip::sync::run_sync_events` reports `SyncEvent::PasswordHeldBack` only when this side has passwords on and the peer said no. The engine counts these in `Status::passwords_held_back`, with the device in `held_back_by`. The CLI message is unchanged.
  - Tray: below the checkbox, the menu and the window show "Passwords: syncing with <device>" (both on), the warning "Passwords: on here, off on <device> - turn it on there too", or "Passwords: on here, no device connected". With the setting off, only the unticked checkbox shows. The window has its own switch (command `set_passwords`).
  - A held-back password gives an OS notification, "Password not sent: <device> does not accept passwords" (`tauri-plugin-notification`), at most one a minute. The limit is kept in the app state, so a sleep/wake restart does not reset it.
  - Turning it on (menu or window) first asks one native question (`tauri-plugin-dialog`, "Turn on" / "Cancel"). It explains that copied passwords go to paired devices that also have it on, and are cleared there after 30 s. Only one question shows at a time. Cancel leaves it off; the menu and window are redrawn so a tick set by the click goes back. Turning it off needs no question.
  - Tests: `peer_password_setting_shows_live_on_both_sides` (engine; unknown before connect and after the peer stops, off/on toggled live on either side, held-back counted once while B's clipboard stays untouched), `held_back_password_is_reported_only_when_the_peer_refuses` (core-clip), and the tray's `password_line_follows_both_sides` and `held_back_notice_names_the_device_and_is_rate_limited`.
  - Local check (Windows, scratch config): the window shows the switch. Cancel keeps it off; Turn on shows "on here, no device connected"; off saves `passwords=off` with no question; `--quit` ends the app. Not seen locally: the notification and the "syncing"/warning lines with a real second device, and the macOS dialog/notification.
- **CI.** The tray is a workspace member, so there is one `Cargo.lock`, `-p` works, and the local gates cover it. The ubuntu leg passes `--exclude clipmesh-tray`, because Tauri needs webkit2gtk and the Linux app is Phase 8. Windows and macOS build and test it. `cargo test` now runs with `--locked`.
- **Tests:**
  - `core-net/tests/pairing.rs`: both store, a host cancelled before the joiner confirmed keeps nothing, wrong code stores nothing, a joiner that cannot store makes the host take it back, a host that cannot store means the joiner stores nothing, no guess left means no answer.
  - `core-app/tests/engine.rs` (two or three engines in one process, direct connections only):
    - pairing through the handles, then sync both ways;
    - pause, passwords (saved) and forget through the handle;
    - shutdown in the middle of a session wipes the password (mutation-checked), then the same folder starts again;
    - a second engine is refused;
    - the CLI password flag is not saved;
    - pairing works while a session runs;
    - 6 stalled attempts do not block a real one;
    - every wrong code counts and stalls do not;
    - a busy device does not look connected to a second one, which gets its turn later.
  - Also: `pause_and_resume_between_two_looks_still_counts`, the `FileStore` undo test and the tray status tests.
- **Local check (Windows):** the app starts (scratch config folder), and `clipd sync` is refused with "already running". A second launch shows the window, `--quit` ends the app in about 1 s, and `clipd sync` starts afterwards.
- **Fable review (2026-12-02), fixed:**
  - Pause counter vs. passwords: the sync `select!` is now `biased` (settings first), and nothing is sent while a pause count is unseen. Test `password_copied_during_unseen_pause_stays_here`.
  - Two attempts of one device against one code: the host shares one `FileStore` per code; the entry from before is restored only when the last open save is taken back.
  - Host cancelled or quit at the last step: the joiner takes its own save back when its `saved` cannot be sent or the host closes with anything but `CLOSE_OK` (silence still keeps it, as documented).
  - The Show code pane hides the code whenever the engine leaves "waiting" (joining, idle).
  - `clipmesh-tray --quit` with no copy running exits before the engine starts.
- **Astra/Fable review (2026-12-03), fixed:**
  - A failed or cancelled re-pair no longer brings back a device that was forgotten meanwhile: `FileStore::undo` leaves a device that is gone from the list gone, and a save that finds the device absent resets the remembered earlier entry (forget between two attempts of one device). Test `failed_repair_vs_forget`.
  - Provisional pairings: a save is provisional until the other side confirms (`PairStore::keep`: H on J's `saved`, J on H's `CLOSE_OK`). The engine trusts a device for sync only if it is paired and not provisional (`pair::Provisional`, in memory; superseded by the pending line on disk, see the next review), so an attempt that is rolled back never synced. The joiner's save sits in a drop guard: dropped before its `saved` went out it is taken back, after it kept (as on silence), so a cancelled join never stays provisional (test `joiner_cancelled_after_its_save_does_not_stay_provisional`). Tests `saves_are_untrusted_until_kept` (renamed), `a_pairing_not_confirmed_yet_cannot_sync`, and the `finals` checks in `pairing.rs`.
  - Passwords off fails closed: off (and the wipe) applies live first, then the save is tried; a failed save comes back as an error that the tray shows as a notice in the menu and window ("Not saved: ..."). On applies only once saved. The tick always shows the engine's value. Test `passwords_off_when_save_fails`.
  - Sleep vs. start: `apps/tray/src/lifecycle.rs` serializes every start and stop under one transition lock, so a start under way when sleep arrives is stopped by it. Test `a_stop_during_a_start_leaves_nothing_running`.
  - "Pair again" is shown: `ClipTx::close` remembers a `CLOSE_REFUSED` before replacing the close reason, so `was_refused()` survives. The first refusal is retried after 5 s without a message (the other side may still hold us as provisional for a moment); from the second on, `Status::refused_by` is set (shown as a notice), and the device is not dialled for 60 s. A new pairing, a forget or a real session clears it. Tests `a_device_forgotten_by_its_peer_is_told_to_pair_again`, `a_refusing_device_is_left_alone_for_a_while`.
  - The last "Password not sent" text also stays in the menu and window as a notice until it no longer holds (passwords off here or on there).
- **Sol/Fable review of f215145 (2026-12-03), fixed:**
  - Pending pairings live on disk (replaces the in-memory `pair::Provisional`). A save writes a `pending <code> <name>` line (since the next review `pending:<generation> <code> <name>`) to `paired-devices.txt` in one atomic write. The line is never trusted (`Paired::trusts`) and blocks a confirmed entry of the same device during a re-pair. Older versions skip it, because "pending" is not a key.
    - keep turns it into a confirmed entry, and only if the line is still there, so a forget in between stays forgotten. undo just drops the line, which restores the entry from before.
    - A rollback or keep that cannot be written leaves the line in place, so the device stays untrusted (fail closed). After a crash the device stays untrusted too, and the next engine start drops stale lines under the device lock.
    - Tests: `pending_pairings_are_kept_but_never_trusted`, `a_failed_rollback_or_keep_stays_untrusted`, `a_crash_before_the_confirmation_leaves_it_untrusted`.
  - One `FileStore` per engine counts the open saves per device across every shown code and join. A late rollback of an aborted attempt therefore cannot remove a newer pairing of the same device. Cancelling also awaits the old pairing task. Test `a_late_rollback_never_removes_a_newer_pairing`.
  - Tray redraws: every change asks for a redraw, and the drawing runs on the main thread, one at a time, reading the latest state then (`AppState::view`). A status redraw that was under way can no longer paint over the "Not saved" notice. The window drops older views by `StatusDto::seq`.
  - Restarts keep the live choice: `Options::paused` / `Options::passwords_off` apply to `Control` and `Status` before the engine thread runs. The app passes its Pause and the passwords value the engine had after the user's last change, so a failed "off" save is not undone by sleep/wake or the retry, and there is no unpaused moment after waking. Tests `restart_keeps_live_pause_and_passwords_off` (engine) and `a_failed_passwords_off_shows_at_once_and_holds_across_a_restart` (tray, without Tauri).
  - A refusal that arrives while a dial is still greeting is reported by `connect_clip` (`core_net::is_refusal`) and counted like one in a session. There is no deterministic test, because the timing is the peer's.
  - Stray spaces were removed from the "passwords are off now..." text (asserted in `passwords_off_when_save_fails`), and the `target\release` typo is fixed.
  - Native check of the tray redraw after this fix: not repeated here (owner/Fable).
- **Sol/Astra review of 1b1eaf8 (2026-12-03), fixed:**
  - Forget vs. overlapping pairings of one device: each pending line carries a generation. A save joins the generation on the line or starts a new one, and `PairStore::save` returns it as a receipt; keep/undo act on the file only while their generation is still on the line (open saves counted per device and generation). A forget drops the line, so save(A) → forget → save(B) → keep(A) → undo(B), and the reverse order, leave the device forgotten. This also holds for `clipd forget` from another process (it is read from the file). Test `a_forget_between_overlapping_saves_stays_forgotten`.
  - Tray settings vs. sleep/wake: `Lifecycle::with_engine` applies Pause / passwords and records the choice as one step under the transition lock, and the start options are read inside the start's transition. With no engine (asleep), Pause and an "off" are remembered for the next start. A menu click during a sleep stop waits for it (up to 2 s). Tests `a_setting_change_waits_for_a_transition`, `settings_changed_around_a_restart_hold_in_the_new_engine`.
  - A live session now ends when its peer is no longer *trusted* (`trusts()`, as for new connections), so a pending re-pair line or one left by a failed rollback stops the sync within about 1 s. Test `a_session_ends_when_its_peer_gets_a_pending_line`. Consequence: re-pairing the connected device pauses its sync until the pairing is kept.
  - Show code: one request at a time, requests and Cancel are numbered, and only the newest reply is shown. A reply that arrives after a Cancel cancels that code again. Test `apps/tray/tests/ui/show_code.js` (the real `app.js` in node with a stand-in DOM), run by `cargo test` through `tests/ui.rs` (skipped without node locally, required on CI).
- **Owner live test (2026-12-04, Windows ↔ Mac, release builds):**
  - Passed:
    - the menu bar and tray show green / "connected";
    - copies go both ways, up to 99,999 characters Mac → Windows and 888,921 Windows → Mac;
    - Pause holds both ways, and a copy made while paused stays home after resuming;
    - a Mac Passwords copy arrives on Windows with all three markers and is cleared after 30 s;
    - Quit clears it at once.
  - Found: copying the **same** text again was never sent again, because LoopGuard compared text only. This broke a password re-copy after the other side had cleared it.
    - Fix: `LoopGuard` also tracks the clipboard change token (`sync_token` on every look, `set_token` after the seed, reseed and every received write). A moved token with the same text counts as a new copy, but only for a local copy: a clip received from a peer is never sent back. Reseed after a pause starts fresh, so a re-copy made while paused stays home.
    - `MemClipboard` now has a change token.
    - Codex/Fable review of 7ace2ea, fixed:
      - Re-copies are re-armed only for a text this device really **sent** (`LoopGuard::sent`, set in `send_now`). A received clip, and one that was only seeded (there at start, or copied while paused), never leaves because an app rewrote the clipboard. Office does that on exit, for example.
      - Seed and reseed read the token before and after the text and must match; otherwise sending waits until they do (`resync`, now also at start).
      - `LoopGuard::seed` keeps a received clip marked as received across a pause.
      - The pending double-look compares text **and** token, so a newer copy of the same text whose marker comes late starts the check over.
      - Test `a_clip_whose_token_moves_while_read_at_start_is_not_sent` (mutation-checked) and unit test `a_seed_keeps_a_received_clip_marked_as_received`.
      - Fable recheck of ba08389, fixed:
        - **A password is never downgraded.** `LoopGuard::handled_secret` remembers the last text sent or held back as a password, and `observe` treats that text as sensitive again, even if a rewrite lost the marker or another app was in front on macOS. Test `the_same_password_copied_again_is_sent_again` (now re-copied without the marker; it must arrive marked; mutation-checked).
        - A held-back or skipped password is re-armed, so copying it again once the peer accepts passwords sends it. Test `a_held_back_password_goes_out_when_copied_again_after_the_peer_agrees` (mutation-checked).
        - Accepted: the guard is per session, so after a reconnect a password still on the clipboard is seeded, and the user copies it again to send it.
      - Accepted: a token move on the *sender* after a real send (a clipboard manager, a late format write) sends the same text once more. For a password, that renews the receiver's 30 s.
    - Tests: `copying_the_same_text_again_counts_as_new`, `a_received_clip_is_not_sent_back_when_the_token_moves` and `the_same_password_copied_again_is_sent_again`. The last one fails without the fix (mutation-checked).
  - Not explained: the first password copy after enabling the setting did not arrive, and nothing was logged then because the tray had no log yet. After the tray restarted it worked every time. Likely the same re-copy cause (the same test password copied earlier in the session). To watch.
- **Not done / known:**
  - "Pair again" reaches only the device that dials, which is the one with the smaller key. If that device forgets the other one, it stops dialling, and the forgotten device (the listener) never gets a connection to be refused on. It keeps showing the device as paired, not nearby or nearby, until it is forgotten or paired again there too. Not cheap to fix: the listener would have to dial as well, which breaks the one-dialler rule.
  - After a peer dies uncleanly (power cut, sleep without our close), its session counts as live until the connection times out (QUIC idle timeout / IO timeout). Fable saw about 60 s of "connected", and the peer is told "busy" if it comes back sooner.
  - `keep` writes to disk after the other side confirmed. If that write fails, this side stays untrusted while the other side lists us, so their sync is refused with "pair again".
  - The macOS-only code (`power.rs` NSWorkspace part, `set_activation_policy`) has not been compiled locally. CI on macOS is its first compile.
  - Windows does not tighten the config folder's access list yet (Unix sets 0700/0600). Still open.
  - There is no setting to turn off announcing on the local network (from 2d.2). Still open.
  - The menu is rebuilt on every status change.
  - Behaviour change: `clipd sync` without internet no longer fails after 30 s. It runs offline, so only devices on the same network can connect.
  - The same peer reconnecting while its old session is still believed live is turned away until that session ends. Before, it waited in iroh's queue for the same time.
  - The Windows "Password not sent" notification only appears when the exe runs from `target\release` (tauri-plugin-notification uses the bundle identifier as AppUserModelID, which needs a registered Start-menu shortcut). **2d.4 check:** the installer must register the AUMID / shortcut; verify the notification after installing. Until then the window/menu notice carries it.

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
- Check the Windows notification after a real install (AUMID / Start-menu shortcut registered by the installer, see 2d.3 "Not done").
- Afterwards: an iroh Discord post, This Week in Rust, r/rust, and a grant application (Prototype Fund / NLnet when a call opens).

**As built (2026-12-04):**
- `apps/tray/tauri.conf.json`: bundle active, targets `nsis` + `dmg`, NSIS `installMode: currentUser`, macOS minimum 11.0 with an ad-hoc signature (`signingIdentity: "-"`, so Apple silicon offers "Open Anyway" instead of "damaged"). The version comes from Cargo (`0.1.0`).
- `.github/workflows/release.yml`:
  - Runs on a `v*` tag, or by hand (artifacts only).
  - Windows builds the NSIS installer, macOS the universal `.dmg` (both targets), each after `cargo test --locked`. The Tauri CLI is pinned with `npx @tauri-apps/cli@2.13.0`, matching tauri 2.13.0 in Cargo.lock.
  - An ubuntu job writes `SHA256SUMS.txt` and creates a **draft prerelease**, with notes from `docs/release-notes/<tag>.md`; it fails if that file is missing.
- Rewritten for 0.1: the README (install with SmartScreen/Gatekeeper clicks, use, limits, how it works), SECURITY.md (what is protected, what is not) and `docs/release-notes/v0.1.0.md`.
- Local check: `npx @tauri-apps/cli@2.13.0 build --bundles nsis` produces `clipmesh_0.1.0_x64-setup.exe` (5.8 MiB).

## Open decisions (owner)

- Signing: **unsigned v0.1** (recommended) vs paying for certificates now (Apple 99 €/yr; a Windows certificate costs more).
- Name/icon: keep "clipmesh" plus a simple generated icon for v0.1.

**Owner end-to-end test with installed apps (2026-12-04):**
- Installed Windows app ↔ Mac app (dmg built locally). Copies go both ways.
- Windows → Mac password sync works (first time tested in this direction).
- The **Windows "Password not sent" toast appears** after a real install (AUMID shortcut OK).
- **Found: browser passwords are not recognised.**
  - A real password copied from Edge's password manager on Windows reached the Mac with passwords **off** on Windows.
  - The clip had no marker formats (only UnicodeText/Text), so it counted as normal text; it was also not cleared after 30 s.
  - For v0.1 this is documented prominently (README warning box, SECURITY.md, release notes): Pause before copying one.
- **Not seen yet:** the macOS "Password not sent" notification. Windows was off and the Mac on, a Passwords copy stayed home (correct), but no notification appeared. The owner is checking whether the menu shows the notice and the macOS notification permission. To investigate.

## Next after v0.1 — 2f: browser passwords (owner, 2026-12-04)

- Goal: recognise passwords copied from the password managers of **Edge, Chrome, Firefox and Safari**, and from websites, on Windows and macOS. Do not sync them unless *Also sync passwords* is on on both sides, and then send them marked and cleared after 30 s.
- Ideas to evaluate:
  - Windows: the foreground window or process when the clipboard changes (as macOS already does with `lsappinfo`), plus the window title / URL of the browser's password page (`edge://wallet/passwords`, `chrome://password-manager`, `about:logins`), which is localized and fragile.
  - Check which browsers mark copies at all (Chromium's confidential clipboard data on some platforms), and whether a page can mark a copy.
  - Heuristic: a short single-word clip copied from a browser shortly after an autofill.
- Must fail closed where unsure, and never block normal copies from browsers.
