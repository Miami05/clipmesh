# clipmesh

[![CI](https://github.com/Miami05/clipmesh/actions/workflows/ci.yml/badge.svg)](https://github.com/Miami05/clipmesh/actions/workflows/ci.yml)

**Copy on one computer, paste on the other.** clipmesh keeps the clipboard of your Windows PC and
your Mac in sync. It is open source and end-to-end encrypted, needs no account, and uses no cloud
that could read what you copy.

**Status: v0.1 alpha.** Text syncs between two paired computers (Windows ↔ macOS). This is
Phase 2 of a [12-phase roadmap](docs/superpowers/specs/2026-12-01-clipmesh-design.md) toward full
continuity across Windows, macOS, iPhone and Android: files, then screens.

## Install

Download the installer from the [latest release](https://github.com/Miami05/clipmesh/releases):

| System | File |
|---|---|
| Windows 10/11 (64-bit) | `clipmesh_0.1.0_x64-setup.exe` (installs for your user, no admin needed) |
| macOS 11 or later (Apple silicon and Intel) | `clipmesh_0.1.0_universal.dmg` |

The builds are **not signed** yet, so both systems warn once:

- **Windows:** "Windows protected your PC" → click **More info** → **Run anyway**.
- **macOS:** open the `.dmg` and drag **clipmesh** into **Applications**, then start it. When macOS
  says it cannot check the app, open **System Settings → Privacy & Security**, scroll down to
  *"clipmesh" was blocked…*, and click **Open Anyway**.

You can check the download against `SHA256SUMS.txt` in the release:
`certutil -hashfile clipmesh_0.1.0_x64-setup.exe SHA256` (Windows) or
`shasum -a 256 clipmesh_0.1.0_universal.dmg` (macOS).

## Use

1. Start clipmesh on both computers. It lives in the tray (Windows) or the menu bar (macOS). The
   icon is **green** while syncing and grey otherwise.
2. **Pair once:** on one computer choose **Pair a new device… → Show code**. On the other, choose
   **Pair a new device… → Enter code** and type the 6 digits. On different networks, also type the
   connection code shown with the digits.
3. Copy on one computer and paste on the other. Paired computers find each other by themselves
   from then on, at home or through an encrypted relay when they are apart.

The menu shows each paired device (connected, nearby or not nearby), and has:
- **Pause:** nothing is sent or received. Copies made while paused stay on that computer.
- **Also sync passwords:** off by default. Passwords from a password manager are sent only when
  this is on on **both** computers. The receiving computer keeps them out of clipboard history and
  clears them after 30 seconds, and also on Quit, logout and sleep.
- **Start at login** and **Quit**.

> **Important: browser passwords are not recognised yet.** A password copied from the password
> manager of **Edge, Chrome, Firefox or Safari**, or from a website, looks like normal text to
> clipmesh and is synced like any other copy, even with *Also sync passwords* off. Click
> **Pause** before copying such a password. Automatic detection is planned for the next version.

## Limits of v0.1

- Passwords copied from a browser's password manager or a website are **not** recognised as
  passwords (see above): pause sync first.
- One other computer at a time.
- Text only: no images or files yet.
- iPhone only through a Mac (Apple's Universal Clipboard). No iPhone, Android or Linux app yet.
- Each computer announces itself on its local network (device key only, no name), also on public
  Wi-Fi. A setting to turn this off is planned.
- More in the [release notes](docs/release-notes/v0.1.0.md).

## How it works

Each computer has its own key. Pairing checks the 6-digit code with SPAKE2, so the code itself
never crosses the network, and a wrong guess costs one of only 5 tries. After that, the computers
talk over [iroh](https://iroh.computer) (QUIC, encrypted end to end with those keys), directly when
possible or through a relay that only sees encrypted traffic. See [SECURITY.md](SECURITY.md).

## Command line

`clipd` is the same engine without a window:

```sh
cargo build --release -p clipd
# computer A                    # computer B
clipd pair                      clipd pair <6-digit code shown on A>
clipd sync                      clipd sync
clipd devices                   # who is paired / nearby
```

`clipd sync --with-passwords` also syncs passwords (both sides must opt in). Only one clipmesh
runs per computer, so `clipd sync` refuses to start while the app runs.

## Build from source

```sh
cargo run --release -p clipmesh-tray   # the app
cargo test --workspace                 # all tests
```

On Linux, leave the app out (it needs webkit2gtk; the Linux app is Phase 8):
`cargo test --workspace --exclude clipmesh-tray`. Installers are built by
[`release.yml`](.github/workflows/release.yml) on a `v*` tag.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
