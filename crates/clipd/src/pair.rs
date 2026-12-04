//! `clipd pair`: shows a 6-digit code and waits; `clipd pair <code>` joins.
//!
//! Both run the shared engine in pairing-only mode (no clipboard), so the CLI
//! and the tray app pair through the same code path (`core_app::pair`).

use std::io::Write;
use std::time::Duration;

use anyhow::{anyhow, bail};
use core_app::engine::{self, EngineHandle, Options, Phase, Status};
use core_app::pair::JoinTarget;
use core_app::{config, printable};
use core_crypto::pairing::is_pin;
use core_net::Paired;
use iroh::EndpointId;
use tokio::sync::watch;

fn start() -> anyhow::Result<(EngineHandle, watch::Receiver<Status>)> {
    let dir = config::dir()?;
    // Same lock as sync: two running copies would fight over the device key.
    engine::start(dir, Options::pairing_only())
}

/// Waits (bounded) until the relay network answers, as `clipd pair` did before
/// the engine: the connection code only works across networks once online.
async fn online(status: &mut watch::Receiver<Status>) -> anyhow::Result<()> {
    let wait = async {
        loop {
            match &status.borrow_and_update().phase {
                Phase::Online => return Ok(()),
                Phase::Failed(e) => return Err(anyhow!("{e}")),
                Phase::Stopped => return Err(anyhow!("clipmesh stopped")),
                _ => {}
            }
            if status.changed().await.is_err() {
                return Err(anyhow!("clipmesh stopped"));
            }
        }
    };
    match tokio::time::timeout(Duration::from_secs(30), wait).await {
        Ok(r) => r,
        Err(_) => {
            eprintln!(
                "the relay network is not reachable - only a device on this network can pair"
            );
            Ok(())
        }
    }
}

fn paired(peer: &Paired) -> anyhow::Result<()> {
    writeln!(
        std::io::stdout(),
        "paired with {} - now run  clipd sync  on both devices",
        printable(&peer.name)
    )?;
    Ok(())
}

/// Ends the engine and returns `result`, or the engine's own error.
async fn finish<T>(handle: EngineHandle, result: anyhow::Result<T>) -> anyhow::Result<T> {
    let stopped = handle.stop().await;
    let value = result?;
    stopped.map_err(|e| anyhow!("{e}"))?;
    Ok(value)
}

/// Shows a code and waits for another device to type it.
pub async fn host() -> anyhow::Result<()> {
    let (handle, mut status) = start()?;
    let result = async {
        online(&mut status).await?;
        let pairing = handle.pair_host().await?;
        let pin = &pairing.pin;
        let mut out = std::io::stdout().lock();
        writeln!(out, "pairing code: {} {}", &pin[..3], &pin[3..])?;
        writeln!(out, "on the other device run:  clipd pair {pin}")?;
        writeln!(
            out,
            "(not on the same network? run:  clipd pair {} {pin})",
            pairing.code
        )?;
        drop(out);
        eprintln!("waiting up to 5 minutes...");
        let peer = pairing
            .result
            .await
            .map_err(|_| anyhow!("clipmesh stopped"))?
            .map_err(|e| {
                if format!("{e:#}").contains("too many failed attempts") {
                    anyhow!("too many failed attempts - run  clipd pair  again for a new code")
                } else {
                    e
                }
            })?;
        paired(&peer)
    }
    .await;
    finish(handle, result).await
}

/// Types a code shown on another device. `code` = its connection code if given,
/// else the device is searched for on the local network.
pub async fn join(code: Option<EndpointId>, pin: &str) -> anyhow::Result<()> {
    if !is_pin(pin) {
        bail!("the pairing code is 6 digits, e.g.  clipd pair 482913");
    }
    let (handle, mut status) = start()?;
    let result = async {
        let target = match code {
            Some(id) => {
                online(&mut status).await?;
                JoinTarget::Device(id)
            }
            None => JoinTarget::Search,
        };
        let peer = handle.pair_join(target, pin).await.map_err(|e| {
            let msg = format!("{e:#}");
            if msg.contains("no waiting device found") {
                anyhow!(
                    "no waiting device found on this network - make sure  clipd pair  runs on the \
                     other device, or use  clipd pair <connection-code> {pin}"
                )
            } else if msg.contains("cannot listen on the local network") {
                anyhow!("{msg} - use  clipd pair <connection-code> {pin}")
            } else {
                e
            }
        })?;
        paired(&peer)
    }
    .await;
    finish(handle, result).await
}
