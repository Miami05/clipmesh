# clipmesh

[![CI](https://github.com/Miami05/clipmesh/actions/workflows/ci.yml/badge.svg)](https://github.com/Miami05/clipmesh/actions/workflows/ci.yml)

Open-source, end-to-end encrypted continuity for **Windows, macOS, iPhone and Android** (Linux later):
copy on one device and paste on another, drop files between them, and later mirror screens and use a
tablet as an extra display. No accounts, no cloud by default, and no server can read your clipboard.

**Status:** Phase 2d — pre-alpha, command line only. Clipboard text syncs between two paired
computers (Windows ↔ macOS), passwords stay private unless you opt in, and `clipd devices` shows
which paired devices are on your network. The tray / menu-bar app and the v0.1 alpha come next
(see the [Phase 2d plan](docs/superpowers/plans/2026-12-01-phase2d-tray-app.md) and the
[design](docs/superpowers/specs/2026-12-01-clipmesh-design.md) for the 12-phase roadmap).

## Try it (two computers)

```sh
cargo build --release -p clipd
# device A                      # device B
clipd pair                      clipd pair <6-digit code shown on A>
clipd sync                      clipd sync
clipd devices                   # who is paired / nearby
```

`clipd sync --with-passwords` also syncs copied passwords (both sides must opt in; they are
cleared on the receiver after 30 s). `clipd forget <name>` removes a paired device.

## Build

```sh
cargo test --workspace
```

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
