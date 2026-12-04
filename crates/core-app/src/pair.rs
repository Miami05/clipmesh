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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail};
use core_net::{Accepted, Node, PairStore, Paired, Receipt};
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

/// Stores pairings in the paired-devices file, and can take them back.
///
/// A save writes a `pending` line (one atomic file write): the device is
/// never trusted for sync until [`PairStore::keep`] turns it into a confirmed
/// entry. A confirmed entry from before (re-pairing a known device) is left
/// as it is meanwhile, so taking the save back restores it simply by dropping
/// the pending line. If a write fails, the pending line stays: the device
/// stays untrusted (fail closed) until the engine's next start drops it.
///
/// Every pending line carries a generation (see [`config::Paired`]): a save
/// joins the generation on the line, or starts a new one if there is no line,
/// and its receipt is that generation. A forget drops the line, so the saves
/// from before it and those after it are in different generations. A keep or
/// undo acts on the file only if its generation is still the one on the line:
/// an attempt that saved before a forget can neither promote nor drop the
/// line of an attempt that saved after it, and the forgotten device stays
/// forgotten (also when the forget came from `clipd forget` in another
/// process).
///
/// One store serves the whole engine: every shown code and every join. Per
/// device and generation it counts the saves that are neither kept nor taken
/// back, and the pending line goes only when the last one ends. So a late
/// rollback of an old, cancelled attempt can never undo a newer attempt of the
/// same device.
pub(crate) struct FileStore {
    dir: PathBuf,
    /// Per device and generation: saves neither kept nor taken back yet.
    open: Mutex<HashMap<(EndpointId, u64), usize>>,
    /// The next new generation. Starts from the clock, so it does not repeat
    /// a generation left on disk by an earlier run.
    next: AtomicU64,
}

impl FileStore {
    pub(crate) fn new(dir: &Path) -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        Self {
            dir: dir.to_path_buf(),
            open: Mutex::new(HashMap::new()),
            next: AtomicU64::new(seed),
        }
    }

    /// Ends one open save; true if another one of the same device and
    /// generation is still open.
    fn close_one(
        open: &mut HashMap<(EndpointId, u64), usize>,
        key: (EndpointId, u64),
    ) -> Option<bool> {
        let n = open.get_mut(&key)?;
        *n -= 1;
        if *n == 0 {
            open.remove(&key);
            Some(false)
        } else {
            Some(true)
        }
    }

    /// Drops pending lines left by an engine that did not end its pairings
    /// (a crash). Only while holding the device lock, at engine start: the
    /// pending lines of a running engine belong to live attempts.
    pub(crate) fn drop_stale(dir: &Path) -> anyhow::Result<()> {
        config::Paired::update(dir, |list| {
            let had = !list.pending.is_empty();
            list.pending.clear();
            ((), had)
        })
    }
}

impl PairStore for FileStore {
    fn save(&self, peer: &Paired) -> anyhow::Result<Receipt> {
        let mut open = self.lock();
        let fresh = self.next.fetch_add(1, Ordering::SeqCst);
        let generation = config::Paired::update(&self.dir, |list| {
            (list.set_pending(peer.id, &peer.name, fresh), true)
        })?;
        *open.entry((peer.id, generation)).or_insert(0) += 1;
        Ok(generation)
    }

    fn keep(&self, peer: &Paired, generation: Receipt) {
        let mut open = self.lock();
        let Some(still_open) = Self::close_one(&mut open, (peer.id, generation)) else {
            return; // no open save with this receipt
        };
        let kept = config::Paired::update(&self.dir, |list| {
            let changed = list.confirm(peer.id, &peer.name, generation, still_open);
            ((), changed)
        });
        if let Err(e) = kept {
            // Fail closed: the pending line stays, the device is not trusted.
            eprintln!("could not finish the pairing (pair again): {e:#}");
        }
    }

    fn undo(&self, peer: &Paired, generation: Receipt) {
        let mut open = self.lock();
        match Self::close_one(&mut open, (peer.id, generation)) {
            None => return,       // no open save with this receipt
            Some(true) => return, // another attempt's save still stands
            Some(false) => {}
        }
        let undone = config::Paired::update(&self.dir, |list| {
            let changed = list.drop_pending(&peer.id, generation);
            ((), changed)
        });
        if let Err(e) = undone {
            // Fail closed: the pending line stays, the device is not trusted.
            eprintln!("could not take back the pairing (it stays untrusted): {e:#}");
        }
    }
}

impl FileStore {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(EndpointId, u64), usize>> {
        self.open.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Waits (up to `window`) for a device that types `pin`; attempts arrive on
/// `inbox`. Handles up to [`MAX_PARALLEL`] at once, so a stalled attempt cannot
/// hold up a real one. Ends after [`MAX_FAILED`] guesses without success.
pub(crate) async fn host(
    node: Arc<Node>,
    store: Arc<FileStore>,
    name: String,
    pin: String,
    mut inbox: mpsc::Receiver<Accepted>,
    window: Duration,
) -> anyhow::Result<Paired> {
    let guesses = Arc::new(AtomicU32::new(MAX_FAILED));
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
    store: &FileStore,
    name: &str,
    target: JoinTarget,
    pin: &str,
    beacon: Option<u16>,
) -> anyhow::Result<Paired> {
    match target {
        JoinTarget::Device(id) => node.pair_join(id, pin, name, store).await,
        JoinTarget::Addr(addr) => {
            node.add_addr(addr.clone());
            node.pair_join(addr, pin, name, store).await
        }
        JoinTarget::Search => {
            let port = beacon.ok_or_else(|| anyhow!("network search is turned off"))?;
            let socket = UdpSocket::bind(("0.0.0.0", port)).await.map_err(|e| {
                anyhow!(
                    "cannot listen on the local network ({e}) - use the connection code of the \
                     other device"
                )
            })?;
            search_and_join(node, socket, pin, name, store).await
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

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("clipmesh-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn peer(n: u8, name: &str) -> Paired {
        Paired {
            id: id(n),
            name: name.into(),
        }
    }

    fn list(dir: &Path) -> config::Paired {
        config::Paired::load(dir).unwrap()
    }

    /// Writes to the paired-devices file fail from now on (reads still work):
    /// the temp file it is written through is blocked by a folder.
    fn break_writes(dir: &Path) {
        let tmp = dir.join(format!("paired-devices.tmp{}", std::process::id()));
        std::fs::create_dir_all(tmp.join("blocked")).unwrap();
    }

    fn mend_writes(dir: &Path) {
        let tmp = dir.join(format!("paired-devices.tmp{}", std::process::id()));
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn undo_restores_an_earlier_pairing_and_drops_a_new_one() {
        let dir = scratch("undo");
        // Already paired as "Old Mac": re-pairing then undo keeps it paired.
        config::Paired::update(&dir, |l| {
            l.add(id(1), "Old Mac");
            ((), true)
        })
        .unwrap();
        let s = FileStore::new(&dir);
        let repair = peer(1, "New Mac");
        let r = s.save(&repair).unwrap();
        assert!(
            !list(&dir).trusts(&id(1)),
            "a re-pair in flight is not trusted"
        );
        s.undo(&repair, r);
        let l = list(&dir);
        assert!(l.trusts(&id(1)), "an earlier pairing must survive");
        assert_eq!(l.name(&id(1)), "Old Mac");
        // Kept: the new name.
        let r = s.save(&repair).unwrap();
        s.keep(&repair, r);
        assert!(list(&dir).trusts(&id(1)));
        assert_eq!(list(&dir).name(&id(1)), "New Mac");
        // A new device: undo removes it.
        let fresh = peer(2, "Phone");
        let r = s.save(&fresh).unwrap();
        s.undo(&fresh, r);
        let l = list(&dir);
        assert!(!l.contains(&id(2)) && !l.is_pending(&id(2)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two attempts of the same device (Fable, 2d.3 review): the failing one's
    /// undo must not remove what the kept one stored, and when both are taken
    /// back the entry from before comes back.
    #[test]
    fn parallel_attempts_of_one_device_do_not_undo_each_other() {
        let dir = scratch("undo2");
        let s = FileStore::new(&dir);
        let joiner = peer(3, "Joiner");
        let a1 = s.save(&joiner).unwrap(); // attempt 1, before = not paired
        let a2 = s.save(&joiner).unwrap(); // attempt 2
        s.keep(&joiner, a2); // attempt 2 kept
        assert!(!list(&dir).trusts(&id(3)), "attempt 1 is still open");
        s.undo(&joiner, a1); // attempt 1 is cancelled
        assert!(
            list(&dir).trusts(&id(3)),
            "the kept attempt's entry must stay, trusted now"
        );
        // Both taken back: back to not paired.
        let other = peer(4, "Other");
        let o1 = s.save(&other).unwrap();
        let o2 = s.save(&other).unwrap();
        s.undo(&other, o1);
        assert!(list(&dir).is_pending(&id(4)));
        s.undo(&other, o2);
        let l = list(&dir);
        assert!(!l.contains(&id(4)) && !l.is_pending(&id(4)));
        // An undo without a save does nothing.
        s.undo(&other, o2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Sol, 2d.3 review: a cancelled attempt's rollback can run late (its
    /// task is aborted, not awaited), after a newer attempt of the same device
    /// against a new code. One store serves the whole engine, so the late
    /// rollback cannot take away the newer pairing, in either order.
    #[test]
    fn a_late_rollback_never_removes_a_newer_pairing() {
        let dir = scratch("late");
        let s = FileStore::new(&dir);
        let old = peer(9, "Mac");
        let new = peer(9, "Mac");
        // Old attempt saved; the new one saves and is kept; then the old
        // attempt's rollback runs.
        let o = s.save(&old).unwrap();
        let n = s.save(&new).unwrap();
        s.keep(&new, n);
        s.undo(&old, o);
        assert!(list(&dir).trusts(&id(9)), "kept, then late undo");
        config::Paired::update(&dir, |l| ((), l.remove("Mac") > 0)).unwrap();
        // The old rollback runs before the new attempt is kept.
        let o = s.save(&old).unwrap();
        let n = s.save(&new).unwrap();
        s.undo(&old, o);
        assert!(
            list(&dir).is_pending(&id(9)),
            "the new attempt still holds it"
        );
        s.keep(&new, n);
        assert!(list(&dir).trusts(&id(9)), "late undo, then kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A re-pair that fails or is cancelled after the device was forgotten
    /// (Astra/Fable, 2d.3 review): taking the save back must not bring the
    /// forgotten device back, and keeping it neither.
    #[test]
    fn failed_repair_vs_forget() {
        let dir = scratch("undo3");
        config::Paired::update(&dir, |l| {
            l.add(id(5), "Old Mac");
            ((), true)
        })
        .unwrap();
        let s = FileStore::new(&dir);
        let repair = peer(5, "New Mac");
        let r = s.save(&repair).unwrap(); // re-pair in flight
        config::Paired::update(&dir, |l| ((), l.remove(&id(5).to_string()) > 0)).unwrap();
        s.undo(&repair, r); // the re-pair fails afterwards
        assert!(
            !list(&dir).contains(&id(5)),
            "a forgotten device must stay forgotten"
        );
        // Same for a first pairing, forgotten by its name.
        let fresh = peer(6, "Phone");
        let f = s.save(&fresh).unwrap();
        config::Paired::update(&dir, |l| ((), l.remove("Phone") > 0)).unwrap();
        s.undo(&fresh, f);
        let l = list(&dir);
        assert!(l.devices.is_empty() && l.pending.is_empty());
        // Forgotten, then confirmed by the other side: still forgotten.
        let f = s.save(&fresh).unwrap();
        config::Paired::update(&dir, |l| ((), l.remove("Phone") > 0)).unwrap();
        s.keep(&fresh, f);
        assert!(!list(&dir).contains(&id(6)), "kept after a forget");
        // Forgotten between two attempts of the same device: once both are
        // taken back, it stays forgotten.
        config::Paired::update(&dir, |l| {
            l.add(id(5), "Old Mac");
            ((), true)
        })
        .unwrap();
        let r1 = s.save(&repair).unwrap();
        config::Paired::update(&dir, |l| ((), l.remove(&id(5).to_string()) > 0)).unwrap();
        let r2 = s.save(&repair).unwrap();
        s.undo(&repair, r1);
        s.undo(&repair, r2);
        let l = list(&dir);
        assert!(
            !l.contains(&id(5)) && !l.is_pending(&id(5)),
            "a device forgotten between two attempts must stay forgotten"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Sol + Astra, review of 1b1eaf8: two overlapping pairings of one device
    /// with a forget between their saves. Neither attempt's keep or undo may
    /// act on the other's save: the forgotten device stays forgotten.
    #[test]
    fn a_forget_between_overlapping_saves_stays_forgotten() {
        let dir = scratch("fgen");
        let s = FileStore::new(&dir);
        let forget = |dir: &Path| {
            config::Paired::update(dir, |l| ((), l.remove(&id(4).to_string()) > 0)).unwrap();
        };
        // save(A) -> forget -> save(B) -> keep(A) -> undo(B).
        let a = s.save(&peer(4, "Mac")).unwrap();
        forget(&dir);
        let b = s.save(&peer(4, "Mac")).unwrap();
        s.keep(&peer(4, "Mac"), a);
        assert!(!list(&dir).trusts(&id(4)), "A's keep must not promote B");
        s.undo(&peer(4, "Mac"), b);
        let l = list(&dir);
        assert!(
            !l.contains(&id(4)) && !l.is_pending(&id(4)),
            "keep(A), undo(B): forgotten"
        );
        // The reverse: save(A) -> forget -> save(B) -> undo(B) -> keep(A).
        let a = s.save(&peer(4, "Mac")).unwrap();
        forget(&dir);
        let b = s.save(&peer(4, "Mac")).unwrap();
        s.undo(&peer(4, "Mac"), b);
        s.keep(&peer(4, "Mac"), a);
        let l = list(&dir);
        assert!(
            !l.contains(&id(4)) && !l.is_pending(&id(4)),
            "undo(B), keep(A): forgotten"
        );
        // Same from a confirmed entry (a re-pair, forgotten meanwhile).
        config::Paired::update(&dir, |l| {
            l.add(id(4), "Old Mac");
            ((), true)
        })
        .unwrap();
        let a = s.save(&peer(4, "Mac")).unwrap();
        forget(&dir);
        let b = s.save(&peer(4, "Mac")).unwrap();
        s.keep(&peer(4, "Mac"), a);
        s.undo(&peer(4, "Mac"), b);
        let l = list(&dir);
        assert!(!l.contains(&id(4)) && !l.is_pending(&id(4)), "re-pair");
        // B is a real pairing after the forget: kept, it holds, whether A
        // ends before or after it.
        let a = s.save(&peer(4, "Mac")).unwrap();
        forget(&dir);
        let b = s.save(&peer(4, "Mac B")).unwrap();
        s.undo(&peer(4, "Mac"), a);
        assert!(list(&dir).is_pending(&id(4)), "A's undo leaves B's save");
        s.keep(&peer(4, "Mac B"), b);
        assert!(list(&dir).trusts(&id(4)), "B kept, A ended first");
        assert_eq!(list(&dir).name(&id(4)), "Mac B");
        forget(&dir);
        let a = s.save(&peer(4, "Mac")).unwrap();
        forget(&dir);
        let b = s.save(&peer(4, "Mac B")).unwrap();
        s.keep(&peer(4, "Mac B"), b);
        assert!(list(&dir).trusts(&id(4)), "B kept");
        s.keep(&peer(4, "Mac"), a);
        s.undo(&peer(4, "Mac"), a); // a stale receipt, twice: no effect
        let l = list(&dir);
        assert!(l.trusts(&id(4)), "A ending after B changes nothing");
        assert_eq!(l.name(&id(4)), "Mac B");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A save is not trusted until it is kept; parallel attempts of one device
    /// each hold it. Read from the file alone, so every reader agrees.
    #[test]
    fn saves_are_untrusted_until_kept() {
        let dir = scratch("prov");
        let s = FileStore::new(&dir);
        let joiner = peer(7, "Joiner");
        assert!(!list(&dir).trusts(&id(7)));
        let j1 = s.save(&joiner).unwrap();
        assert!(!list(&dir).trusts(&id(7)), "saved but not confirmed");
        let j2 = s.save(&joiner).unwrap(); // a second attempt of the same device
        s.undo(&joiner, j1);
        assert!(
            !list(&dir).trusts(&id(7)),
            "the other attempt is still open"
        );
        s.keep(&joiner, j2);
        assert!(list(&dir).trusts(&id(7)), "kept: trusted now");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Sol, 2d.3 review: a rollback that cannot be written must leave the
    /// device untrusted (it was trusted before: the mark was cleared first and
    /// the entry stayed). Same for a confirmation that cannot be written.
    #[test]
    fn a_failed_rollback_or_keep_stays_untrusted() {
        let dir = scratch("failclosed");
        let s = FileStore::new(&dir);
        let joiner = peer(8, "Joiner");
        let j = s.save(&joiner).unwrap();
        break_writes(&dir);
        s.undo(&joiner, j);
        let l = list(&dir);
        assert!(!l.trusts(&id(8)), "a failed rollback must fail closed");
        assert!(!l.contains(&id(8)));
        mend_writes(&dir);
        // A later attempt still works.
        let j = s.save(&joiner).unwrap();
        break_writes(&dir);
        s.keep(&joiner, j);
        assert!(
            !list(&dir).trusts(&id(8)),
            "an unwritten keep is not trusted"
        );
        mend_writes(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Sol, 2d.3 review: the pending state is on disk. A crash between the
    /// save and the other side's confirmation leaves the device untrusted
    /// after a restart, and the next engine start drops the stale line (a
    /// confirmed entry from before stays).
    #[test]
    fn a_crash_before_the_confirmation_leaves_it_untrusted() {
        let dir = scratch("crash");
        config::Paired::update(&dir, |l| {
            l.add(id(1), "Old Mac");
            ((), true)
        })
        .unwrap();
        {
            let s = FileStore::new(&dir);
            s.save(&peer(2, "Phone")).unwrap();
            s.save(&peer(1, "New Mac")).unwrap();
            // Crash: neither kept nor taken back.
            std::mem::forget(s);
        }
        let l = list(&dir);
        assert!(!l.trusts(&id(2)) && !l.trusts(&id(1)), "after a restart");
        FileStore::drop_stale(&dir).unwrap();
        let l = list(&dir);
        assert!(!l.contains(&id(2)) && l.pending.is_empty());
        assert!(l.trusts(&id(1)), "the pairing from before stays");
        assert_eq!(l.name(&id(1)), "Old Mac");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
