//! The sync engine: keeps the clipboard in sync with paired devices, one at a
//! time; unknown devices are refused. Used by the `clipd` CLI and the tray app.

use std::future::Future;
use std::path::Path;

use core_clip::sync::{Control, DEFAULT_POLL, SyncOptions, run_sync_live};
use core_net::{ClipRx, ClipTx, Node};
use iroh::EndpointId;
use tokio::sync::watch;

use crate::clipboard::SystemClipboard;
use crate::{config, printable};

/// What the engine is doing right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// Name of the device syncing with us right now, if any.
    pub connected: Option<String>,
}

/// Runs sync until `stop` resolves (or the network endpoint closes).
///
/// Takes the device lock first: a second copy (another `clipd sync`, `clipd pair`
/// or the tray app) on this device fails with "already running". Pause and the
/// password setting follow `ctl` live. On the way out a received password still
/// on the clipboard is cleared.
pub async fn run(
    dir: &Path,
    ctl: watch::Receiver<Control>,
    status: watch::Sender<Status>,
    stop: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let _lock = config::lock(dir)?;
    let node = Node::bind_with(Some(config::device_key(dir)?), true).await?;
    eprintln!("connecting to the network...");
    node.online().await?;
    // One clipboard handle for the whole run: on Linux/X11, dropping it can erase
    // a clip we just received.
    let mut clip = SystemClipboard::open()?;
    let opts = SyncOptions {
        poll: DEFAULT_POLL,
        ..SyncOptions::default()
    };
    let result = tokio::select! {
        r = serve(&node, dir, &mut clip, opts, &ctl, &status) => r,
        // Stop (Ctrl+C, Quit): close connections properly so the other side
        // notices at once.
        _ = stop => Ok(()),
    };
    // Stopping must not leave a received password behind.
    clip.wipe_secret();
    status.send_modify(|s| s.connected = None);
    node.close().await;
    result
}

/// Pause before dialling the paired devices again.
const REDIAL: std::time::Duration = std::time::Duration::from_secs(5);

async fn serve(
    node: &Node,
    dir: &std::path::Path,
    clip: &mut SystemClipboard,
    opts: SyncOptions,
    ctl: &watch::Receiver<Control>,
    status: &watch::Sender<Status>,
) -> anyhow::Result<()> {
    let me = node.endpoint_id();
    let mut round = 0usize;
    loop {
        // Re-read the list every time: a device removed with  clipd forget  (or
        // newly paired) counts at once, without restarting sync.
        let paired = config::Paired::load(dir)?;
        // Of two paired devices, the one with the smaller key dials and the other
        // waits, so they never open two connections to each other.
        let dial: Vec<EndpointId> = paired
            .devices
            .iter()
            .map(|d| d.id)
            .filter(|id| me.as_bytes() < id.as_bytes())
            .collect();
        round = round.wrapping_add(1);
        let (tx, rx) = {
            // Pinned outside the accept loop, so incoming attempts (even refused
            // ones) do not restart the dialling; dropped before the session starts.
            let mut dialing = std::pin::pin!(dial_any(node, &dial, round));
            loop {
                tokio::select! {
                    pending = node.accept() => {
                        let Some(pending) = pending else { return Ok(()) };
                        let fresh = config::Paired::load(dir)?;
                        match pending.clip_channel_from(|id| fresh.contains(id)).await {
                            Ok(ch) => break ch,
                            Err(e) => eprintln!("{}", printable(&format!("{e:#}"))),
                        }
                    }
                    ch = &mut dialing => break ch,
                }
            }
        };
        let peer_id = tx.peer_id();
        // Check again right before syncing: the device may have been forgotten
        // while we were dialling it.
        let now = config::Paired::load(dir)?;
        if !now.contains(&peer_id) {
            tx.close();
            continue;
        }
        let peer = printable(&now.name(&peer_id));
        let link = tx.link();
        eprintln!("syncing with {peer} - copy something on either device");
        status.send_modify(|s| s.connected = Some(peer.clone()));
        let result = tokio::select! {
            r = run_sync_live(&mut *clip, tx, rx, opts, ctl.clone()) => r,
            _ = forgotten(dir, peer_id) => {
                eprintln!("{peer} was removed from the paired devices - stopped syncing with it");
                Ok(())
            }
        };
        // The forgotten branch drops the session before it can clean up.
        clip.wipe_secret();
        status.send_modify(|s| s.connected = None);
        match result {
            Ok(()) => eprintln!("stopped syncing with {peer}"),
            Err(_) if link.was_refused() => {
                eprintln!("{peer} does not know this device any more - pair again with  clipd pair")
            }
            Err(e) => eprintln!("lost {peer}: {}", printable(&format!("{e:#}"))),
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// Resolves once `id` is no longer in the paired list (checked every 2 s).
async fn forgotten(dir: &std::path::Path, id: EndpointId) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if config::Paired::load(dir).is_ok_and(|p| !p.contains(&id)) {
            return;
        }
    }
}

/// Tries the devices this one should dial until one answers, starting with a
/// different device each round so one that keeps hanging up cannot starve the
/// others. Never returns if there is nobody to dial (the other side dials us).
async fn dial_any(node: &Node, dial: &[EndpointId], round: usize) -> (ClipTx, ClipRx) {
    if dial.is_empty() {
        return std::future::pending().await;
    }
    let mut next = round % dial.len();
    loop {
        for _ in 0..dial.len() {
            let id = dial[next];
            next = (next + 1) % dial.len();
            if let Ok(ch) = node.connect_clip(id).await {
                return ch;
            }
        }
        tokio::time::sleep(REDIAL).await;
    }
}
