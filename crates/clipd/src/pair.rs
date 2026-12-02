//! `clipd pair`: shows a 6-digit code and waits; `clipd pair <code>` joins.
//!
//! On the same network the joining device finds the other one by itself: the
//! waiting device announces its device key by UDP broadcast. Across networks the
//! joiner also needs the long connection code: `clipd pair <connection-code> <code>`.
//! The broadcast is only a hint — who may pair is decided by the 6-digit code.

use std::collections::HashSet;
use std::io::Write;
use std::time::Duration;

use anyhow::{anyhow, bail};
use core_crypto::pairing::{is_pin, new_pin};
use core_net::{Node, Paired};
use iroh::EndpointId;
use tokio::net::UdpSocket;

use core_app::config;

/// UDP port for "a device is waiting to pair" announcements.
const BEACON_PORT: u16 = 47823;
const BEACON_PREFIX: &str = "clipmesh-pair/0 ";
/// How long `clipd pair` keeps its code valid.
const HOST_WINDOW: Duration = Duration::from_secs(5 * 60);
/// How long the joiner listens for a waiting device on the network.
const SEARCH_WINDOW: Duration = Duration::from_secs(30);
/// Failed attempts allowed before the waiting device gives up. Every failure
/// counts (not just a clear "wrong code"), so a broken-off attempt cannot be
/// used as a free guess.
const MAX_FAILED: u32 = 5;
/// Devices the joiner tries at most: each costs one guess of its code, so a fake
/// device on the network announcing many identities gets only a few guesses.
const MAX_DEVICES: usize = 3;
/// After a "wrong code" answer, how long the joiner still looks for another
/// device (that answer may have come from a fake one).
const WRONG_CODE_GRACE: Duration = Duration::from_secs(3);

async fn start_node() -> anyhow::Result<(Node, std::path::PathBuf, config::Lock)> {
    let dir = config::dir()?;
    // Same device key as sync: two running copies would fight over relay delivery.
    let lock = config::lock(&dir)?;
    let node = Node::bind_with(Some(config::device_key(&dir)?), true).await?;
    eprintln!("connecting to the network...");
    node.online().await?;
    Ok((node, dir, lock))
}

fn remember(dir: &std::path::Path, peer: &Paired) -> anyhow::Result<()> {
    config::Paired::update(dir, |list| {
        list.add(peer.id, &peer.name);
        ((), true)
    })?;
    writeln!(
        std::io::stdout(),
        "paired with {} - now run  clipd sync  on both devices",
        peer.name
    )?;
    Ok(())
}

/// Shows a code and waits for another device to type it.
pub async fn host() -> anyhow::Result<()> {
    let (node, dir, _lock) = start_node().await?;
    let pin = new_pin()?;
    let mut out = std::io::stdout().lock();
    writeln!(out, "pairing code: {} {}", &pin[..3], &pin[3..])?;
    writeln!(out, "on the other device run:  clipd pair {pin}")?;
    writeln!(
        out,
        "(not on the same network? run:  clipd pair {} {pin})",
        node.id()
    )?;
    drop(out);
    eprintln!("waiting up to 5 minutes...");

    let beacon = tokio::spawn(announce(node.endpoint_id()));
    let name = config::device_name();
    let result = tokio::time::timeout(HOST_WINDOW, async {
        let mut failed = 0;
        while let Some(pending) = node.accept().await {
            match node.pair_host(pending, &pin, &name).await {
                Ok(peer) => return Ok(peer),
                // A paired device trying to sync with us is not a guess.
                Err(e) if format!("{e:#}").contains("not a pairing request") => {}
                Err(e) => {
                    eprintln!(
                        "pairing attempt failed: {}",
                        core_app::printable(&format!("{e:#}"))
                    );
                    failed += 1;
                    if failed >= MAX_FAILED {
                        bail!("too many failed attempts - run  clipd pair  again for a new code");
                    }
                }
            }
        }
        Err(anyhow!("network endpoint closed"))
    })
    .await
    .map_err(|_| anyhow!("no device paired within 5 minutes"))
    .and_then(|r| r);
    beacon.abort();
    let result = result.and_then(|peer| remember(&dir, &peer));
    node.close().await;
    result
}

/// Types a code shown on another device. `code` = its connection code if given,
/// else the device is searched for on the local network.
pub async fn join(code: Option<EndpointId>, pin: &str) -> anyhow::Result<()> {
    if !is_pin(pin) {
        bail!("the pairing code is 6 digits, e.g.  clipd pair 482913");
    }
    // Listen before going online, so no announcement is missed.
    let socket = match code {
        Some(_) => None,
        None => Some(UdpSocket::bind(("0.0.0.0", BEACON_PORT)).await.map_err(|e| {
            anyhow!(
                "cannot listen on the local network ({e}) - use  clipd pair <connection-code> {pin}"
            )
        })?),
    };
    let (node, dir, _lock) = start_node().await?;
    let name = config::device_name();
    let result = match (code, socket) {
        (Some(id), _) => node.pair_join(id, pin, &name).await,
        (None, Some(socket)) => search_and_join(&node, socket, pin, &name).await,
        (None, None) => Err(anyhow!("no connection code and no network search")),
    };
    let result = result.and_then(|peer| remember(&dir, &peer));
    node.close().await;
    result
}

async fn search_and_join(
    node: &Node,
    socket: UdpSocket,
    pin: &str,
    name: &str,
) -> anyhow::Result<Paired> {
    eprintln!("looking for the other device on this network...");
    let me = node.endpoint_id();
    let mut tried = HashSet::new();
    let mut deadline = tokio::time::Instant::now() + SEARCH_WINDOW;
    // A "wrong code" answer is not final: anyone on the network can send a
    // beacon and answer that, which would end the search before the real device
    // is reached. Keep looking a little longer (still at most MAX_DEVICES
    // guesses), then report it.
    let mut wrong_code: Option<anyhow::Error> = None;
    let mut buf = [0u8; 256];
    loop {
        let n = match tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await {
            Err(_) => {
                if let Some(e) = wrong_code {
                    return Err(e);
                }
                bail!(
                    "no waiting device found on this network - make sure  clipd pair  runs on the \
                     other device, or use  clipd pair <connection-code> {pin}"
                )
            }
            Ok(Err(_)) => continue,
            Ok(Ok((n, _))) => n,
        };
        let Some(id) = parse_beacon(&buf[..n]) else {
            continue;
        };
        if id == me || !tried.insert(id) {
            continue;
        }
        eprintln!("found a device, checking the code...");
        match node.pair_join(id, pin, name).await {
            Ok(peer) => return Ok(peer),
            Err(e) => {
                eprintln!(
                    "could not pair with that device: {}",
                    core_app::printable(&format!("{e:#}"))
                );
                if format!("{e:#}").contains("wrong pairing code") {
                    deadline = deadline.min(tokio::time::Instant::now() + WRONG_CODE_GRACE);
                    if tried.len() >= MAX_DEVICES {
                        return Err(e);
                    }
                    wrong_code = Some(e);
                    continue;
                }
                if tried.len() >= MAX_DEVICES {
                    bail!(
                        "tried {MAX_DEVICES} devices without success - run  clipd pair  again on the other device"
                    );
                }
            }
        }
    }
}

/// Announces "this device is waiting to pair" once per second.
async fn announce(id: EndpointId) {
    let Ok(socket) = UdpSocket::bind(("0.0.0.0", 0)).await else {
        return;
    };
    if socket.set_broadcast(true).is_err() {
        return;
    }
    let msg = format!("{BEACON_PREFIX}{id}");
    loop {
        let _ = socket
            .send_to(msg.as_bytes(), ("255.255.255.255", BEACON_PORT))
            .await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn parse_beacon(bytes: &[u8]) -> Option<EndpointId> {
    std::str::from_utf8(bytes)
        .ok()?
        .strip_prefix(BEACON_PREFIX)?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beacon_round_trip_and_garbage() {
        let id = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let msg = format!("{BEACON_PREFIX}{id}");
        assert_eq!(parse_beacon(msg.as_bytes()), Some(id));
        assert_eq!(parse_beacon(b"hello"), None);
        assert_eq!(parse_beacon(b"clipmesh-pair/0 nope"), None);
        assert_eq!(parse_beacon(&[0xff, 0xfe]), None);
    }
}
