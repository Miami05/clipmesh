# Security Policy

clipmesh handles clipboard contents, which can include sensitive data. Please **do not** open public
issues for security problems.

Report vulnerabilities privately through
[GitHub Security Advisories](https://github.com/Miami05/clipmesh/security/advisories/new).
You will get a reply as soon as possible.

clipmesh is an **alpha**. It has not had an external security audit.

## How clipmesh protects your clipboard (v0.1)

**Device keys.** Each computer creates its own Ed25519 key on first start (`device.key` in the
clipmesh config folder). Its public half is the device's identity. Nothing is stored in a cloud
and there is no account.

**Pairing.** One computer shows a 6-digit code and the other types it. The two check the code with
**SPAKE2** (a password-authenticated key exchange): the code never crosses the network, and someone
listening cannot test guesses offline. The showing computer allows at most **5 guesses** per code.
Both computers store each other's key only after both confirmed. A pairing that is cut off half
way is taken back, so it never syncs.

**Sync.** Paired computers connect over [iroh](https://iroh.computer): QUIC with TLS 1.3, where
each side proves it holds its device key. A computer accepts clipboard connections **only from
devices it paired with**. Connections are direct when possible, or go through an iroh relay
server, which forwards encrypted packets it cannot read. By default these are the public relays
run by n0, the iroh maintainers.

**Passwords** are never sent unless *Also sync passwords* is turned on on **both** computers. A
copy counts as a password when the clipboard is marked as one (password managers mark their copies:
`ExcludeClipboardContentFromMonitorProcessing` and related formats on Windows, the nspasteboard.org
types on macOS), or on macOS when it was copied in Apple Passwords, Keychain Access, 1Password,
Bitwarden or KeePassXC. If clipmesh cannot tell, it treats the copy as a password. The receiving
computer writes a received password with the same markers, so it stays out of Windows clipboard
history and cloud clipboard. It clears it after 30 seconds if it is still there, and also on Quit,
logout, sleep, and when the session ends.

## What clipmesh does not protect against (v0.1)

- **Passwords it does not recognise.** Only a copy marked as a password, or (on macOS) made in
  one of the apps listed above, counts as one. The password managers built into **Edge, Chrome,
  Firefox and Safari**, and websites, do not mark their copies, so such a password is synced as
  normal text, even with *Also sync passwords* off, and it is not cleared after 30 seconds. Pause
  sync before copying one. (Seen in testing with Edge on Windows; detection is planned.)
- **Anyone or anything already on your computer.** Malware or another program running as you can
  read the clipboard and the clipmesh config folder, as on any computer without clipmesh. On
  Windows, the config folder (`%APPDATA%\clipmesh`) keeps the default permissions of your user
  profile; clipmesh does not tighten them further yet. On macOS and Linux it is 0700/0600.
- **A paired device.** It gets everything you copy while connected. Forget a device you no longer
  trust, on both sides.
- **The local network sees that you run clipmesh.** Every computer announces its device key (not
  its name) on the local network (mDNS), including public Wi-Fi, so it can be recognised there.
  iroh also publishes the key with the relay it uses to n0's lookup service, so that paired
  devices can find each other from anywhere.
- **Relays see metadata:** which device keys talk to each other, when, and how much, but not the
  contents.
- **Unsigned builds.** v0.1 installers are not code-signed. Download them only from this
  repository's releases and compare them with `SHA256SUMS.txt`.
