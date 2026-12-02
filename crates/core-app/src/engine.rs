//! The sync engine: keeps the clipboard in sync with paired devices, one at a
//! time; unknown devices are refused. Used by the `clipd` CLI and the tray app.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::Path;
use std::time::Duration;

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
    /// Its device key.
    pub connected_id: Option<EndpointId>,
    /// Every paired device, then every unpaired clipmesh device nearby.
    pub devices: Vec<DeviceStatus>,
}

/// Where a device is, as far as this one can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceState {
    /// Paired and syncing with us right now.
    Connected,
    /// Paired and seen on this network, but not syncing (yet).
    Nearby,
    /// Paired, but neither syncing nor seen on this network.
    NotNearby,
    /// A clipmesh device on this network that is not paired with us.
    NearbyUnpaired,
}

/// One line of the device list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceStatus {
    pub id: EndpointId,
    /// The paired name, or a short form of the key for unpaired devices.
    pub name: String,
    pub state: DeviceState,
}

/// Builds the device list: paired devices first (in pairing order), then
/// unpaired ones seen nearby.
pub fn device_states(
    paired: &config::Paired,
    connected: Option<EndpointId>,
    nearby: &BTreeSet<EndpointId>,
) -> Vec<DeviceStatus> {
    let mut out: Vec<DeviceStatus> = paired
        .devices
        .iter()
        .map(|d| DeviceStatus {
            id: d.id,
            name: d.name.clone(),
            state: if connected == Some(d.id) {
                DeviceState::Connected
            } else if nearby.contains(&d.id) {
                DeviceState::Nearby
            } else {
                DeviceState::NotNearby
            },
        })
        .collect();
    out.extend(
        nearby
            .iter()
            .filter(|id| !paired.contains(id))
            .map(|id| DeviceStatus {
                id: *id,
                name: short_id(id),
                state: DeviceState::NearbyUnpaired,
            }),
    );
    out
}

/// "device 1a2b3c" for a device we have no name for.
pub fn short_id(id: &EndpointId) -> String {
    format!("device {}", &id.to_string()[..6])
}

/// Keeps `status.devices` up to date: on a nearby change, a connect/disconnect,
/// or every few seconds (paired list changed on disk).
async fn track_devices(
    dir: &Path,
    mut nearby: watch::Receiver<BTreeSet<EndpointId>>,
    status: &watch::Sender<Status>,
) {
    let mut own = status.subscribe();
    // False once discovery stopped (or never started): refresh on the timer only.
    let mut discovery = nearby.has_changed().is_ok();
    loop {
        if let Ok(paired) = config::Paired::load(dir) {
            let seen = nearby.borrow_and_update().clone();
            status.send_if_modified(|s| {
                let devices = device_states(&paired, s.connected_id, &seen);
                let changed = devices != s.devices;
                s.devices = devices;
                changed
            });
        }
        own.borrow_and_update();
        tokio::select! {
            r = nearby.changed(), if discovery => discovery = r.is_ok(),
            _ = own.changed() => {}
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
        }
    }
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
    // Announce this device on the local network and watch for the others. Not
    // fatal: on a network without multicast nobody is "nearby", sync still works.
    let nearby = match node.nearby(true) {
        Ok(n) => Some(n),
        Err(e) => {
            eprintln!("{e:#} - devices nearby will not be shown");
            None
        }
    };
    let seen = nearby
        .as_ref()
        .map(|n| n.watch())
        .unwrap_or_else(|| watch::channel(BTreeSet::new()).1);
    // One clipboard handle for the whole run: on Linux/X11, dropping it can erase
    // a clip we just received.
    let mut clip = SystemClipboard::open()?;
    let opts = SyncOptions {
        poll: DEFAULT_POLL,
        ..SyncOptions::default()
    };
    let result = tokio::select! {
        r = serve(&node, dir, &mut clip, opts, &ctl, &status) => r,
        _ = track_devices(dir, seen, &status) => Ok(()),
        // Stop (Ctrl+C, Quit): close connections properly so the other side
        // notices at once.
        _ = stop => Ok(()),
    };
    // Stopping must not leave a received password behind.
    clip.wipe_secret();
    status.send_modify(|s| {
        s.connected = None;
        s.connected_id = None;
    });
    drop(nearby);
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
        status.send_modify(|s| {
            s.connected = Some(peer.clone());
            s.connected_id = Some(peer_id);
        });
        let result = tokio::select! {
            r = run_sync_live(&mut *clip, tx, rx, opts, ctl.clone()) => r,
            _ = forgotten(dir, peer_id) => {
                eprintln!("{peer} was removed from the paired devices - stopped syncing with it");
                Ok(())
            }
        };
        // The forgotten branch drops the session before it can clean up.
        clip.wipe_secret();
        status.send_modify(|s| {
            s.connected = None;
            s.connected_id = None;
        });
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

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> EndpointId {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    #[test]
    fn states_cover_connected_nearby_not_nearby_and_unpaired() {
        let mut paired = config::Paired::default();
        paired.add(id(1), "Mac");
        paired.add(id(2), "iPhone");
        paired.add(id(3), "Laptop");
        let nearby: BTreeSet<_> = [id(1), id(3), id(9)].into();
        let list = device_states(&paired, Some(id(1)), &nearby);
        let states: Vec<_> = list.iter().map(|d| (d.name.as_str(), d.state)).collect();
        assert_eq!(states[0], ("Mac", DeviceState::Connected));
        assert_eq!(states[1], ("iPhone", DeviceState::NotNearby));
        assert_eq!(states[2], ("Laptop", DeviceState::Nearby));
        assert_eq!(list[3].state, DeviceState::NearbyUnpaired);
        assert_eq!(list[3].id, id(9));
        assert!(list[3].name.starts_with("device "));
        assert_eq!(list.len(), 4);
    }
}
