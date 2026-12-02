//! Pairing inside the running engine: show a code and wait ("host"), or type a
//! code shown on another device ("join"). Same device key and network endpoint
//! as sync, so sync keeps running while pairing.
//!
//! On the same network the joining device finds the other one by itself: the
//! waiting device announces its device key by UDP broadcast. Across networks the
//! joiner also needs the long connection code. The broadcast is only a hint —
//! who may pair is decided by the 6-digit code.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail};
use core_net::{Accepted, Node, PairStore, Paired};
use iroh::{EndpointAddr, EndpointId};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::{config, printable};

/// UDP port for "a device is waiting to pair" announcements.
pub const BEACON_PORT: u16 = 47823;
/// `/1`: the waiting device speaks `clipmesh/pair/1` (with the "saved" step).
const BEACON_PREFIX: &str = "clipmesh-pair/1 ";
/// How long a shown code stays valid.
pub const HOST_WINDOW: Duration = Duration::from_secs(5 * 60);
/// How long the joiner listens for a waiting device on the network.
const SEARCH_WINDOW: Duration = Duration::from_secs(30);
/// Guesses at the code allowed per shown code. A guess is counted the moment
/// a joiner's confirmation arrives, before it is checked, so attempts running
/// at the same time cannot get more than this between them.
pub const MAX_FAILED: u32 = 5;
/// Pairing attempts handled at the same time. When all slots are taken, a new
/// attempt pushes out the oldest one that has not guessed yet (a stalled or
/// fake one); attempts that guessed are never pushed out.
pub const MAX_PARALLEL: usize = 4;
/// Devices the joiner tries at most: each costs one guess of its code, so a fake
/// device on the network announcing many identities gets only a few guesses.
const MAX_DEVICES: usize = 3;
/// After a "wrong code" answer, how long the joiner still looks for another
/// device (that answer may have come from a fake one).
const WRONG_CODE_GRACE: Duration = Duration::from_secs(3);

/// Which device to join.
#[derive(Clone, Debug)]
pub enum JoinTarget {
    /// Look for a waiting device on this network (UDP announcements).
    Search,
    /// The device with this connection code, found through the network lookup.
    Device(EndpointId),
    /// The device at this full address (key plus direct addresses).
    Addr(EndpointAddr),
}

/// Stores a pairing in the paired-devices file; can take it back, restoring a
/// name the device had before (re-pairing a known device must not unpair it).
///
/// One store is shared by all attempts against one shown code. Per device it
/// remembers the entry from before the first save and how many saves are not
/// taken back yet; only when the last one is taken back is that entry restored.
/// So a failing or cancelled attempt never removes what a parallel attempt of
/// the same device stored and kept.
pub(crate) struct FileStore {
    dir: PathBuf,
    /// Per device: the entry before the first open save, and open saves.
    open: Mutex<HashMap<EndpointId, (Option<String>, usize)>>,
    /// Saves that are neither kept nor taken back yet: not trusted for sync.
    provisional: Provisional,
}

impl FileStore {
    pub(crate) fn new(dir: &Path, provisional: Provisional) -> Self {
        Self {
            dir: dir.to_path_buf(),
            open: Mutex::new(HashMap::new()),
            provisional,
        }
    }
}

/// Devices with a pairing in flight: already in the paired-devices file (so a
/// failing disk is noticed before the other side is told "saved"), but not
/// confirmed by the other device yet. Sync must not trust them until then: an
/// attempt that is rolled back must never have received a clip.
///
/// Counted per device, so parallel attempts of one device each hold it until
/// they are kept or taken back. In memory only: one engine per device holds
/// the device lock, and only the engine syncs.
#[derive(Clone, Default)]
pub(crate) struct Provisional(Arc<Mutex<HashMap<EndpointId, usize>>>);

impl Provisional {
    fn add(&self, id: EndpointId) {
        *self.lock().entry(id).or_insert(0) += 1;
    }

    fn remove(&self, id: EndpointId) {
        let mut map = self.lock();
        if let Some(n) = map.get_mut(&id) {
            *n -= 1;
            if *n == 0 {
                map.remove(&id);
            }
        }
    }

    /// True while a pairing of `id` waits for the other side's confirmation.
    pub(crate) fn contains(&self, id: &EndpointId) -> bool {
        self.lock().contains_key(id)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<EndpointId, usize>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl PairStore for FileStore {
    fn save(&self, peer: &Paired) -> anyhow::Result<()> {
        let mut open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        let before = config::Paired::update(&self.dir, |list| {
            let old = list
                .devices
                .iter()
                .find(|d| d.id == peer.id)
                .map(|d| d.name.clone());
            list.add(peer.id, &peer.name);
            (old, true)
        })?;
        let entry = open.entry(peer.id).or_insert((before.clone(), 0));
        if before.is_none() {
            // Not in the list at this save (new, or forgotten since an earlier
            // open save): taking it all back must leave it out, not restore an
            // entry from before a forget.
            entry.0 = None;
        }
        entry.1 += 1;
        self.provisional.add(peer.id);
        Ok(())
    }

    fn keep(&self, peer: &Paired) {
        self.provisional.remove(peer.id);
    }

    fn undo(&self, peer: &Paired) {
        let mut open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        let Some((_, count)) = open.get_mut(&peer.id) else {
            return;
        };
        self.provisional.remove(peer.id);
        *count -= 1;
        if *count > 0 {
            return; // another attempt's save still stands (or was kept)
        }
        let Some((before, _)) = open.remove(&peer.id) else {
            return;
        };
        let undone = config::Paired::update(&self.dir, |list| {
            // Forgotten since the save (Forget, `clipd forget`): it stays
            // forgotten. Restoring the earlier entry would trust it again.
            if !list.contains(&peer.id) {
                return ((), false);
            }
            match &before {
                Some(old_name) => list.add(peer.id, old_name),
                None => list.devices.retain(|d| d.id != peer.id),
            }
            ((), true)
        });
        if let Err(e) = undone {
            eprintln!("could not take back the pairing: {e:#}");
        }
    }
}

/// Waits (up to `window`) for a device that types `pin`; attempts arrive on
/// `inbox`. Handles up to [`MAX_PARALLEL`] at once, so a stalled attempt cannot
/// hold up a real one. Ends after [`MAX_FAILED`] guesses without success.
pub(crate) async fn host(
    node: Arc<Node>,
    dir: PathBuf,
    name: String,
    pin: String,
    mut inbox: mpsc::Receiver<Accepted>,
    window: Duration,
    provisional: Provisional,
) -> anyhow::Result<Paired> {
    let guesses = Arc::new(AtomicU32::new(MAX_FAILED));
    // Shared, so attempts of the same device cannot undo each other's save.
    let store = Arc::new(FileStore::new(&dir, provisional));
    let mut attempts: JoinSet<anyhow::Result<Paired>> = JoinSet::new();
    // Running attempts, oldest first, with "has guessed" flags.
    let mut live: VecDeque<(tokio::task::Id, tokio::task::AbortHandle, Arc<AtomicBool>)> =
        VecDeque::new();
    let deadline = tokio::time::sleep(window);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => {
                bail!("no device paired within {} minutes", window.as_secs().div_ceil(60))
            }
            conn = inbox.recv() => {
                let Some(conn) = conn else { bail!("network endpoint closed") };
                if guesses.load(Ordering::SeqCst) == 0 {
                    conn.turn_away("no pairing attempts left");
                    continue;
                }
                if live.len() >= MAX_PARALLEL {
                    match live.iter().position(|(_, _, guessed)| !guessed.load(Ordering::SeqCst)) {
                        Some(oldest) => {
                            if let Some((_, handle, _)) = live.remove(oldest) {
                                handle.abort();
                            }
                        }
                        None => {
                            conn.turn_away("busy");
                            continue;
                        }
                    }
                }
                let guessed = Arc::new(AtomicBool::new(false));
                let (node, pin, name, store) =
                    (node.clone(), pin.clone(), name.clone(), store.clone());
                let (left, flag) = (guesses.clone(), guessed.clone());
                let handle = attempts.spawn(async move {
                    let reserve = move || {
                        flag.store(true, Ordering::SeqCst);
                        // Take one guess if any is left.
                        left.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                            .is_ok()
                    };
                    node.pair_host(conn, &pin, &name, reserve, &*store).await
                });
                live.push_back((handle.id(), handle, guessed));
            }
            Some(done) = attempts.join_next_with_id(), if !attempts.is_empty() => {
                let id = match &done {
                    Ok((id, _)) => *id,
                    Err(e) => e.id(),
                };
                live.retain(|(i, _, _)| *i != id);
                match done {
                    Ok((_, Ok(peer))) => return Ok(peer),
                    Ok((_, Err(e))) => {
                        eprintln!("pairing attempt failed: {}", printable(&format!("{e:#}")));
                    }
                    Err(_) => {} // pushed out before it guessed
                }
                let pending_guess = live.iter().any(|(_, _, g)| g.load(Ordering::SeqCst));
                if guesses.load(Ordering::SeqCst) == 0 && !pending_guess {
                    bail!("too many failed attempts - show a new code and try again");
                }
            }
        }
    }
}

/// Types `pin` on the device given by `target`.
pub(crate) async fn join(
    node: &Node,
    dir: &Path,
    name: &str,
    target: JoinTarget,
    pin: &str,
    beacon: Option<u16>,
    provisional: Provisional,
) -> anyhow::Result<Paired> {
    let store = FileStore::new(dir, provisional);
    match target {
        JoinTarget::Device(id) => node.pair_join(id, pin, name, &store).await,
        JoinTarget::Addr(addr) => {
            node.add_addr(addr.clone());
            node.pair_join(addr, pin, name, &store).await
        }
        JoinTarget::Search => {
            let port = beacon.ok_or_else(|| anyhow!("network search is turned off"))?;
            let socket = UdpSocket::bind(("0.0.0.0", port)).await.map_err(|e| {
                anyhow!(
                    "cannot listen on the local network ({e}) - use the connection code of the \
                     other device"
                )
            })?;
            search_and_join(node, socket, pin, name, &store).await
        }
    }
}

async fn search_and_join(
    node: &Node,
    socket: UdpSocket,
    pin: &str,
    name: &str,
    store: &FileStore,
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
                    "no waiting device found on this network - make sure the other device shows \
                     a code, or use its connection code"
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
        match node.pair_join(id, pin, name, store).await {
            Ok(peer) => return Ok(peer),
            Err(e) => {
                eprintln!(
                    "could not pair with that device: {}",
                    printable(&format!("{e:#}"))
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
                        "tried {MAX_DEVICES} devices without success - show a new code on the other device"
                    );
                }
            }
        }
    }
}

/// Announces "this device is waiting to pair" once per second.
pub(crate) async fn announce(id: EndpointId, port: u16) {
    let Ok(socket) = UdpSocket::bind(("0.0.0.0", 0)).await else {
        return;
    };
    if socket.set_broadcast(true).is_err() {
        return;
    }
    let msg = format!("{BEACON_PREFIX}{id}");
    loop {
        let _ = socket
            .send_to(msg.as_bytes(), ("255.255.255.255", port))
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

    fn id(n: u8) -> EndpointId {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    #[test]
    fn beacon_round_trip_and_garbage() {
        let id = id(7);
        let msg = format!("{BEACON_PREFIX}{id}");
        assert_eq!(parse_beacon(msg.as_bytes()), Some(id));
        assert_eq!(parse_beacon(b"hello"), None);
        assert_eq!(parse_beacon(b"clipmesh-pair/1 nope"), None);
        assert_eq!(
            parse_beacon(format!("clipmesh-pair/0 {id}").as_bytes()),
            None,
            "old /0 hosts are not tried"
        );
        assert_eq!(parse_beacon(&[0xff, 0xfe]), None);
    }

    #[test]
    fn undo_restores_an_earlier_pairing_and_drops_a_new_one() {
        let dir = std::env::temp_dir().join(format!("clipmesh-undo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Already paired as "Old Mac": re-pairing then undo keeps it paired.
        config::Paired::update(&dir, |l| {
            l.add(id(1), "Old Mac");
            ((), true)
        })
        .unwrap();
        let s = FileStore::new(&dir, Provisional::default());
        let peer = Paired {
            id: id(1),
            name: "New Mac".into(),
        };
        s.save(&peer).unwrap();
        assert_eq!(config::Paired::load(&dir).unwrap().name(&id(1)), "New Mac");
        s.undo(&peer);
        let list = config::Paired::load(&dir).unwrap();
        assert!(list.contains(&id(1)), "an earlier pairing must survive");
        assert_eq!(list.name(&id(1)), "Old Mac");
        // A new device: undo removes it.
        let s = FileStore::new(&dir, Provisional::default());
        let fresh = Paired {
            id: id(2),
            name: "Phone".into(),
        };
        s.save(&fresh).unwrap();
        s.undo(&fresh);
        assert!(!config::Paired::load(&dir).unwrap().contains(&id(2)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two attempts of the same device against one code (Fable, 2d.3 review):
    /// the failing one's undo must not remove what the kept one stored, and
    /// when both are taken back the entry from before comes back.
    #[test]
    fn parallel_attempts_of_one_device_do_not_undo_each_other() {
        let dir = std::env::temp_dir().join(format!("clipmesh-undo2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = FileStore::new(&dir, Provisional::default());
        let peer = Paired {
            id: id(3),
            name: "Joiner".into(),
        };
        s.save(&peer).unwrap(); // attempt 1, before = not paired
        s.save(&peer).unwrap(); // attempt 2, kept (never undone)
        s.undo(&peer); // attempt 1 is cancelled
        assert!(
            config::Paired::load(&dir).unwrap().contains(&id(3)),
            "the kept attempt's entry must stay"
        );
        // Both taken back: back to not paired.
        let s = FileStore::new(&dir, Provisional::default());
        let other = Paired {
            id: id(4),
            name: "Other".into(),
        };
        s.save(&other).unwrap();
        s.save(&other).unwrap();
        s.undo(&other);
        assert!(config::Paired::load(&dir).unwrap().contains(&id(4)));
        s.undo(&other);
        assert!(!config::Paired::load(&dir).unwrap().contains(&id(4)));
        // An undo without a save does nothing.
        s.undo(&other);
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// A re-pair that fails or is cancelled after the device was forgotten
    /// (Astra/Fable, 2d.3 review): taking the save back must not bring the
    /// forgotten device back.
    #[test]
    fn failed_repair_vs_forget() {
        let dir = std::env::temp_dir().join(format!("clipmesh-undo3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        config::Paired::update(&dir, |l| {
            l.add(id(5), "Old Mac");
            ((), true)
        })
        .unwrap();
        let s = FileStore::new(&dir, Provisional::default());
        let peer = Paired {
            id: id(5),
            name: "New Mac".into(),
        };
        s.save(&peer).unwrap(); // re-pair in flight
        config::Paired::update(&dir, |l| ((), l.remove(&id(5).to_string()) > 0)).unwrap();
        s.undo(&peer); // the re-pair fails afterwards
        assert!(
            !config::Paired::load(&dir).unwrap().contains(&id(5)),
            "a forgotten device must stay forgotten"
        );
        // Same for a first pairing.
        let fresh = Paired {
            id: id(6),
            name: "Phone".into(),
        };
        s.save(&fresh).unwrap();
        config::Paired::update(&dir, |l| ((), l.remove("Phone") > 0)).unwrap();
        s.undo(&fresh);
        assert!(config::Paired::load(&dir).unwrap().devices.is_empty());
        // Forgotten between two attempts of the same device: once both are
        // taken back, it stays forgotten (the second save re-added it).
        config::Paired::update(&dir, |l| {
            l.add(id(5), "Old Mac");
            ((), true)
        })
        .unwrap();
        s.save(&peer).unwrap();
        config::Paired::update(&dir, |l| ((), l.remove(&id(5).to_string()) > 0)).unwrap();
        s.save(&peer).unwrap();
        s.undo(&peer);
        s.undo(&peer);
        assert!(
            !config::Paired::load(&dir).unwrap().contains(&id(5)),
            "a device forgotten between two attempts must stay forgotten"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A save is provisional (not trusted for sync) until it is kept or
    /// taken back; parallel attempts of one device each hold it.
    #[test]
    fn saves_are_provisional_until_kept() {
        let dir = std::env::temp_dir().join(format!("clipmesh-prov-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let prov = Provisional::default();
        let s = FileStore::new(&dir, prov.clone());
        let peer = Paired {
            id: id(7),
            name: "Joiner".into(),
        };
        assert!(!prov.contains(&id(7)));
        s.save(&peer).unwrap();
        assert!(prov.contains(&id(7)), "saved but not confirmed");
        s.save(&peer).unwrap(); // a second attempt of the same device
        s.undo(&peer);
        assert!(prov.contains(&id(7)), "the other attempt is still open");
        s.keep(&peer);
        assert!(!prov.contains(&id(7)), "kept: trusted now");
        assert!(config::Paired::load(&dir).unwrap().contains(&id(7)));
        // Taken back: no longer provisional (and not paired).
        let other = Paired {
            id: id(8),
            name: "Other".into(),
        };
        s.save(&other).unwrap();
        s.undo(&other);
        assert!(!prov.contains(&id(8)));
        // An undo without a save changes nothing.
        s.undo(&other);
        assert!(!prov.contains(&id(8)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
