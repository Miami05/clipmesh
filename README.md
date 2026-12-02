# clipmesh

[![CI](https://github.com/Miami05/clipmesh/actions/workflows/ci.yml/badge.svg)](https://github.com/Miami05/clipmesh/actions/workflows/ci.yml)

Open-source, end-to-end encrypted continuity for **Windows, macOS, iPhone and Android** (Linux later):
copy on one device and paste on another, drop files between them, and later mirror screens and use a
tablet as an extra display. No accounts, no cloud by default, and no server can read your clipboard.

**Status:** Phase 2d — pre-alpha. Clipboard text syncs between two paired computers
(Windows ↔ macOS), passwords stay private unless you opt in, and paired devices on your network
show up by themselves. There is now a tray / menu-bar app (built from source; installers come
with v0.1 alpha) next to the `clipd` command line. Both pair the same way, and a device paired
with this version cannot pair with an older one (the pairing protocol changed). See the
[Phase 2d plan](docs/superpowers/plans/2026-12-01-phase2d-tray-app.md) and the
[design](docs/superpowers/specs/2026-12-01-clipmesh-design.md) for the 12-phase roadmap.

## Try it (two computers)

The app (Windows, macOS):

```sh
cargo run --release -p clipmesh-tray
```

The tray icon is green while syncing and grey otherwise. Use **Pair a new device…** to show a
code on one computer and type it on the other. The menu also has Pause, Also sync passwords
(both sides must turn it on), Start at login and Quit. Quit, logout and sleep clear a received
password.

The command line:

```sh
cargo build --release -p clipd
# device A                      # device B
clipd pair                      clipd pair <6-digit code shown on A>
clipd sync                      clipd sync
clipd devices                   # who is paired / nearby
```

`clipd sync --with-passwords` also syncs copied passwords (both sides must opt in; they are
cleared on the receiver after 30 s). `clipd forget <name>` removes a paired device. Only one
clipmesh runs per computer: `clipd sync` refuses to start while the app runs.

## Build

```sh
cargo test --workspace
```

On Linux, leave the app out (it needs webkit2gtk; the Linux app is Phase 8):
`cargo test --workspace --exclude clipmesh-tray`.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
