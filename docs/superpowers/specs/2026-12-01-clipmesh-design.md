# clipmesh — Design

*Working name; can be renamed before going public.*
**Owner:** Miami05 (solo) · **Date:** 2026-12-01 · **Status:** approved; Phase 2 built, v0.1.0 alpha ready (2026-12-04)

## 1. Intent — why this exists

One open-source, end-to-end encrypted "continuity" layer that makes Windows,
macOS, iPhone, Android (and later Linux) work together the way Apple devices
work with each other: copy on one device, paste on another; drop files
between them; later mirror screens and use a tablet as an extra display.

Why now: Intel Unison is dead, Microsoft Phone Link has no iPhone clipboard,
Google's universal clipboard is Android-only, and Apple's EU DMA iPhone
clipboard API (expected late 2027 / early 2028) will open the last gap. No
open tool covers all platforms well.

The owner's daily setup is **Windows PC + iPhone**; he also has a Mac and an
Android phone. Success = his own daily setup works without thinking about it,
then other people use it.

## 2. Goals / non-goals / anti-goals

**Goals**
- Clipboard sync (text, then images) across Windows, macOS, iPhone, Android.
- File drop between all of them.
- Later: searchable history, Linux, screen mirroring, extra display,
  automatic iPhone sync via Apple's EU API.
- Fully open source; works with zero accounts and zero cloud by default.

**Non-goals (for now)**
- Local AI / Smart Paste (not in scope; also excluded by NLnet Restack).
- Shared mouse/keyboard (Deskflow already does this).
- Reverse-engineering Apple protocols (AWDL, iCloud Universal Clipboard).

**Anti-goals — failure even if it "works"**
- Clipboard content readable by any server, including ours.
- Passwords from password managers leaving the device without the owner's explicit opt-in (2e: `--with-passwords` on BOTH devices; received passwords are excluded from clipboard history and cleared after 30 s; they never enter clipmesh history in Phase 7).
- Tricks that get the app banned from App Store / Play Store
  (background-audio hacks, AccessibilityService clipboard spying).
- Built on employer time/equipment in a way that clouds ownership.

## 3. Constraints

- Solo developer, part-time (~10 h/week). Phases must each end in something
  working and demo-able.
- iOS can only be built on the Mac. iPhone apps cannot read the clipboard in
  the background today → sending from iPhone needs one tap (Action Button /
  Back Tap / Share) until Apple's EU API ships.
- Android 10+ blocks background clipboard reads for normal apps → Quick
  Settings tile / Share target.
- Windows dev machine has no admin rights → Rust GNU toolchain + WinLibs for
  local dev; release builds (MSVC) are produced by GitHub Actions CI.
- License: MIT OR Apache-2.0 (required for NLnet-style grants; keeps
  GPL AirPlay code out of the core — if ever used, as a separate process).

## 4. Approaches considered

| Approach | Trade-off | Decision |
|---|---|---|
| **A. Rust shared core + thin native shells** (Tauri on desktop, Swift on iOS, Kotlin on Android, via UniFFI) | One implementation of crypto/network; native OS hooks everywhere; must learn Rust + Swift + Kotlin over time | **Chosen** |
| B. Go core (gomobile) | Easier language; weak mobile FFI, no async to Swift/Kotlin, CGO pain | Rejected |
| C. Flutter / web-wrapper everywhere | One UI codebase; cannot reach clipboard/keyboard/share extensions natively | Rejected — breaks "native" goal |

## 5. Architecture (decided)

```
            ┌───────────── Rust core (crates/) ─────────────┐
            │ core-net    iroh QUIC: LAN (mDNS) → hole-punch  │
            │             → relay fallback (self-hostable)    │
            │ core-crypto pairing (6-digit code, SPAKE2),     │
            │             per-device keys, revocation         │
            │ core-clip   clip model, dedupe, privacy filter  │
            │ core-store  SQLite history (encrypted)  [Ph. 7] │
            └──────┬──────────────┬──────────────┬────────────┘
                   │              │              │ UniFFI (one façade crate)
   Windows: Win32 clipboard   macOS: NSPasteboard   iOS: Swift app      Android: Kotlin app
   listener (Rust)            polling (Rust)        + keyboard ext.     + QS tile, share
   └── Tauri tray app ──────┘                      + App Intent        target
```

Privacy filter (day 1): skip clips flagged by password managers —
Windows `ExcludeClipboardContentFromMonitorProcessing` / `CanUploadToCloudClipboard=0`,
macOS `org.nspasteboard.ConcealedType` / `TransientType`,
Android `EXTRA_IS_SENSITIVE`, Linux `x-kde-passwordManagerHint`.

## 6. Phases

| # | Phase | Done when | Est. |
|---|---|---|---|
| 0 | Setup: repo, licence, Rust on Windows + Mac, CI skeleton | empty workspace builds on both machines and in CI | 1–2 wk |
| 1 | First connection: two CLI programs, text over iroh, same Wi-Fi | a line typed on Windows appears on the Mac | 3–4 wk |
| 2 | Desktop clipboard: background watcher both sides, 6-digit pairing, privacy filter, Tauri tray | Ctrl+C on Windows → Cmd+V on Mac. **Release v0.1 alpha** | 4–6 wk |
| 3 | iPhone: Swift app over UniFFI, receive clips, keyboard ext. paste, Action Button/Back Tap send | Windows ↔ iPhone works both ways | 6–8 wk |
| 4 | File drop: photos/files/folders between all devices | file sent Windows → iPhone → Mac | 3–4 wk |
| 5 | Android: Kotlin app, QS tile, share target | Android joins the mesh | 4–6 wk |
| 6 | v1.0: signed installers, docs, website, grant application | public v1.0 | 3–4 wk |
| 7 | Searchable history (encrypted SQLite + full-text search) | find a clip from last week on any device | 3–4 wk |
| 8 | Linux (Wayland via wl-clipboard-rs + GNOME extension, X11) | Linux joins the mesh | 4–6 wk |
| 9 | Screen mirroring (desktop↔desktop, Android→PC, iPhone→PC) | phone screen visible on PC | 6–10 wk |
| 10 | Tablet as extra screen (virtual display driver on Windows, macOS virtual display) | iPad/Android tablet extends the PC desktop | 8–12 wk |
| 11 | Automatic iPhone sync via Apple's EU DMA API | EU iPhone syncs with no tap | when Apple ships (≈ late 2027–2028) |

Phases 0–3 ≈ 5–6 months at ~10 h/week (rough estimate).

## 7. Repo layout (Phase 0)

```
clipmesh/
  Cargo.toml            # workspace
  crates/core-net, core-crypto, core-clip, clipd (CLI/daemon)
  apps/desktop (Tauri, Ph.2)  apps/ios (Ph.3)  apps/android (Ph.5)
  docs/  .github/workflows/ci.yml
  LICENSE-MIT  LICENSE-APACHE  README.md  SECURITY.md
```

## 8. Decided vs. left to the builder

**Decided by owner:** all 12 phases including the add-ons; Windows + iPhone is
the target pair; open source on GitHub `Miami05`; solo; work on both the
Windows laptop and the Mac.

**Calls made by Claude (correctable):** working name `clipmesh`; repo private
until Phase 2 works, then public; MIT/Apache-2.0; Mac before iPhone (desktop
pair proves the core first); GNU toolchain locally, MSVC in CI; iroh for
transport; Tauri for desktop UI.

**Left to the builder:** crate internals, wire message format, test strategy
per phase (defined in each phase's plan).
