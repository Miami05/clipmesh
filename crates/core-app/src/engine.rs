//! The sync engine: keeps the clipboard in sync with paired devices, one at a
//! time; unknown devices are refused. Pairing runs inside it too, on the same
//! device key and network endpoint, so sync keeps going while a new device is
//! paired. Used by the `clipd` CLI and the tray app.
//!
//! [`start`] takes the device lock, then runs the engine on a thread of its
//! own; the returned [`EngineHandle`] drives it (pause, passwords, pairing,
//! forget, shutdown) and a status watch reports what it is doing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail};
use core_clip::Clipboard;
use core_clip::sync::{Control, DEFAULT_POLL, SyncEvent, SyncOptions, run_sync_events};
use core_crypto::pairing::{is_pin, new_pin};
use core_net::{Accepted, CLIP_ALPN, ClipRx, ClipTx, Node, PAIR_ALPN, Paired};
use iroh::{EndpointAddr, EndpointId};
use tokio::sync::{mpsc, oneshot, watch};

use crate::clipboard::SystemClipboard;
use crate::pair::{self, JoinTarget};
use crate::{config, printable};

/// What the engine is doing right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// Name of the device syncing with us right now, if any.
    pub connected: Option<String>,
    /// Its device key.
    pub connected_id: Option<EndpointId>,
    /// Whether the connected device accepts passwords (its "Also sync
    /// passwords"), as it announced it live; `None` while nobody is connected.
    /// Passwords move only when this and [`Status::passwords`] are both on.
    pub peer_passwords: Option<bool>,
    /// Counts the copied passwords held back because the other device does not
    /// accept passwords (this one has them on). Only grows while the engine runs.
    pub passwords_held_back: u64,
    /// The device the last password was held back for.
    pub held_back_by: Option<String>,
    /// A paired device that refused us as unknown: it forgot this device, so
    /// the two must pair again. Not dialled for a while (see
    /// [`REFUSED_BACKOFF`]); cleared by a new pairing, a forget, or a session
    /// with it.
    pub refused_by: Option<String>,
    /// Every paired device, then every unpaired clipmesh device nearby.
    pub devices: Vec<DeviceStatus>,
    /// Pause is on: nothing is sent or applied.
    pub paused: bool,
    /// "Also sync passwords" is on.
    pub passwords: bool,
    /// Where the engine is in its life.
    pub phase: Phase,
    /// The pairing in progress or just finished.
    pub pairing: PairingState,
}

/// Where the engine is in its life.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// Starting the network endpoint.
    #[default]
    Starting,
    /// Running, but the relay network is not reachable (yet): only devices on
    /// this network can connect.
    Offline,
    /// Running and reachable through the relay network.
    Online,
    /// Stopped by [`EngineHandle::shutdown`] (or all handles dropped).
    Stopped,
    /// Stopped because of an error.
    Failed(String),
}

/// The pairing in progress or just finished.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PairingState {
    #[default]
    Idle,
    /// A code is shown; waiting for the other device to type it.
    Waiting,
    /// Typing a code shown on another device.
    Joining,
    /// Paired with this device (its name).
    Paired(String),
    /// The last pairing failed (why).
    Failed(String),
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
    /// Connected only: whether it accepts passwords (see
    /// [`Status::peer_passwords`]).
    pub peer_passwords: Option<bool>,
}

/// How an engine runs.
#[derive(Clone, Debug)]
pub struct Options {
    /// This device's name as shown to others.
    pub name: String,
    /// `None`: "Also sync passwords" comes from the settings file, and
    /// [`EngineHandle::set_passwords`] saves it there (the app). `Some`: fixed
    /// start value that is never read from or written to the file
    /// (`clipd sync [--with-passwords]`).
    pub passwords: Option<bool>,
    /// Keep the clipboard in sync. `false`: pairing only (`clipd pair`), the
    /// clipboard is not touched.
    pub sync: bool,
    /// Use the relay network (off in tests: direct connections only).
    pub relay: bool,
    /// Announce this device on the local network and look for others (mDNS).
    pub discovery: bool,
    /// UDP port of the pairing announcement; `None` = no announcements and no
    /// network search (tests).
    pub beacon: Option<u16>,
    /// How long a shown code stays valid.
    pub host_window: Duration,
    /// How often the clipboard is checked.
    pub poll: Duration,
    /// Start paused (the app keeps Pause across a restart: sleep and wake).
    pub paused: bool,
    /// Start with passwords off whatever the settings file says: the user's
    /// live choice, kept by the app across a restart, also when turning them
    /// off could not be saved. Turning them on later still saves as usual.
    pub passwords_off: bool,
}

impl Options {
    /// The tray app: everything on, passwords setting from the file.
    pub fn app() -> Self {
        Self {
            name: config::device_name(),
            passwords: None,
            sync: true,
            relay: true,
            discovery: true,
            beacon: Some(pair::BEACON_PORT),
            host_window: pair::HOST_WINDOW,
            poll: DEFAULT_POLL,
            paused: false,
            passwords_off: false,
        }
    }

    /// `clipd sync [--with-passwords]`.
    pub fn sync_cli(passwords: bool) -> Self {
        Self {
            passwords: Some(passwords),
            ..Self::app()
        }
    }

    /// `clipd pair`: no clipboard, no device list.
    pub fn pairing_only() -> Self {
        Self {
            passwords: Some(false),
            sync: false,
            discovery: false,
            ..Self::app()
        }
    }
}

/// A clipboard the engine can use: also clears a received password that is
/// still on it when the engine stops in the middle of a session.
pub trait EngineClipboard: Clipboard {
    /// Clears a received password if it is still on the clipboard.
    fn wipe_secret(&mut self);
}

impl EngineClipboard for SystemClipboard {
    fn wipe_secret(&mut self) {
        SystemClipboard::wipe_secret(self)
    }
}

/// A code shown on this device, and the pairing it waits for.
pub struct HostPairing {
    /// The 6 digits to type on the other device.
    pub pin: String,
    /// This device's connection code (needed by the other device when it is
    /// not on the same network).
    pub code: EndpointId,
    /// The outcome: the device that paired, or why it did not work.
    pub result: oneshot::Receiver<anyhow::Result<Paired>>,
}

enum Cmd {
    Host(oneshot::Sender<anyhow::Result<HostPairing>>),
    Join(JoinTarget, String, oneshot::Sender<anyhow::Result<Paired>>),
    CancelPairing,
    Addr(oneshot::Sender<EndpointAddr>),
    AddAddr(EndpointAddr),
}

/// State shared by the handle and the engine thread.
struct Shared {
    dir: PathBuf,
    opts: Options,
    ctl: watch::Sender<Control>,
    status: watch::Sender<Status>,
    /// Bumped whenever the paired list changes (pairing, forget).
    paired_rev: watch::Sender<u64>,
    /// Where every pairing of this engine is stored (one store, so a late
    /// rollback of a cancelled attempt cannot undo a newer one).
    store: Arc<pair::FileStore>,
}

struct Inner {
    shared: Arc<Shared>,
    cmd: mpsc::UnboundedSender<Cmd>,
    stop: watch::Sender<bool>,
    done: watch::Receiver<Option<Result<(), String>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// Drives a running engine. Cheap to clone; when the last clone is dropped the
/// engine stops (like [`EngineHandle::shutdown`], without waiting).
#[derive(Clone)]
pub struct EngineHandle {
    inner: Arc<Inner>,
}

/// Starts the engine with the system clipboard. Fails at once (with "already
/// running") if another clipmesh holds this device's lock.
pub fn start(
    dir: PathBuf,
    opts: Options,
) -> anyhow::Result<(EngineHandle, watch::Receiver<Status>)> {
    start_with(dir, opts, SystemClipboard::open)
}

/// Like [`start`], with any clipboard (`open` runs on the engine thread).
pub fn start_with<C, F>(
    dir: PathBuf,
    opts: Options,
    open: F,
) -> anyhow::Result<(EngineHandle, watch::Receiver<Status>)>
where
    C: EngineClipboard + 'static,
    F: FnOnce() -> anyhow::Result<C> + Send + 'static,
{
    let lock = config::lock(&dir)?;
    // Pairings a crashed run left unconfirmed: never trusted, dropped now
    // (only the engine holding the lock has pairings in flight).
    if let Err(e) = pair::FileStore::drop_stale(&dir) {
        eprintln!("{e:#}");
    }
    let passwords = !opts.passwords_off
        && match opts.passwords {
            Some(on) => on,
            None => config::Settings::load(&dir)?.passwords,
        };
    // Pause and passwords hold from the first moment, before the engine runs.
    let mut control = Control {
        passwords,
        ..Control::default()
    };
    control.set_paused(opts.paused);
    let (ctl, _) = watch::channel(control);
    let (status, status_rx) = watch::channel(Status {
        passwords,
        paused: opts.paused,
        ..Status::default()
    });
    let (paired_rev, _) = watch::channel(0);
    let store = Arc::new(pair::FileStore::new(&dir));
    let shared = Arc::new(Shared {
        dir,
        opts,
        ctl,
        status,
        store,
        paired_rev,
    });
    let (cmd, cmd_rx) = mpsc::unbounded_channel();
    let (stop, stop_rx) = watch::channel(false);
    let (done_tx, done) = watch::channel(None);
    let engine_shared = shared.clone();
    let thread = std::thread::Builder::new()
        .name("clipmesh-engine".into())
        .spawn(move || {
            let result = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => {
                    let r = rt.block_on(run(&engine_shared, open, cmd_rx, stop_rx));
                    rt.shutdown_timeout(Duration::from_secs(1));
                    r
                }
                Err(e) => Err(anyhow!("cannot start the engine: {e}")),
            };
            let phase = match &result {
                Ok(()) => Phase::Stopped,
                Err(e) => Phase::Failed(format!("{e:#}")),
            };
            engine_shared.status.send_modify(|s| {
                s.phase = phase;
                clear_connected(s);
            });
            // Free the device for the next start before saying "done".
            drop(lock);
            let _ = done_tx.send(Some(result.map_err(|e| format!("{e:#}"))));
        })?;
    let handle = EngineHandle {
        inner: Arc::new(Inner {
            shared,
            cmd,
            stop,
            done,
            thread: Mutex::new(Some(thread)),
        }),
    };
    Ok((handle, status_rx))
}

impl EngineHandle {
    fn shared(&self) -> &Shared {
        &self.inner.shared
    }

    fn send(&self, cmd: Cmd) -> anyhow::Result<()> {
        self.inner
            .cmd
            .send(cmd)
            .map_err(|_| anyhow!("clipmesh has stopped"))
    }

    /// The latest status.
    pub fn status(&self) -> Status {
        self.shared().status.borrow().clone()
    }

    /// A fresh receiver for status changes.
    pub fn subscribe(&self) -> watch::Receiver<Status> {
        self.shared().status.subscribe()
    }

    /// Pause on: nothing is sent or applied, in either direction; copies made
    /// meanwhile are not sent after resuming.
    pub fn pause(&self, on: bool) {
        self.shared().ctl.send_modify(|c| c.set_paused(on));
        self.shared().status.send_modify(|s| s.paused = on);
    }

    /// "Also sync passwords". The peer learns it at once; off clears a received
    /// password right away. Saved for the next start (app mode, see
    /// [`Options::passwords`]).
    ///
    /// Fails closed: off always takes effect at once, also when the setting
    /// cannot be saved (the `Err` then says so; the next start may read "on").
    /// On takes effect only once it is saved.
    pub fn set_passwords(&self, on: bool) -> anyhow::Result<()> {
        let apply = || {
            self.shared().ctl.send_modify(|c| c.passwords = on);
            self.shared().status.send_modify(|s| s.passwords = on);
        };
        if !on {
            // Fail closed: off (and the wipe it brings) before anything else.
            apply();
        }
        if self.shared().opts.passwords.is_none() {
            config::Settings { passwords: on }
                .save(&self.shared().dir)
                .map_err(|e| {
                    e.context(if on {
                        "passwords stay off: the setting could not be saved"
                    } else {
                        "passwords are off now, but the setting could not be saved \
                         (the next start may turn them on again)"
                    })
                })?;
        }
        if on {
            apply();
        }
        Ok(())
    }

    /// Removes a paired device: it can no longer connect, and a session with
    /// it ends within a few seconds. `false` if it was not paired.
    pub fn forget(&self, id: EndpointId) -> anyhow::Result<bool> {
        let removed = config::Paired::update(&self.shared().dir, |list| {
            let n = list.remove(&id.to_string());
            (n > 0, n > 0)
        })?;
        if removed {
            self.shared().paired_rev.send_modify(|r| *r += 1);
        }
        Ok(removed)
    }

    /// Shows a new code: returns it at once; [`HostPairing::result`] tells how
    /// it ended. Replaces a pairing already in progress.
    pub async fn pair_host(&self) -> anyhow::Result<HostPairing> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::Host(tx))?;
        rx.await.map_err(|_| anyhow!("clipmesh has stopped"))?
    }

    /// Types `pin` (shown on the other device). Replaces a pairing already in
    /// progress.
    pub async fn pair_join(&self, target: JoinTarget, pin: &str) -> anyhow::Result<Paired> {
        if !is_pin(pin) {
            bail!("the pairing code is 6 digits, e.g. 482913");
        }
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::Join(target, pin.to_owned(), tx))?;
        rx.await
            .map_err(|_| anyhow!("pairing was cancelled or clipmesh stopped"))?
    }

    /// Stops a pairing in progress (the shown code becomes invalid).
    pub fn cancel_pairing(&self) {
        let _ = self.send(Cmd::CancelPairing);
    }

    /// This device's full address (key plus current direct addresses).
    pub async fn endpoint_addr(&self) -> anyhow::Result<EndpointAddr> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::Addr(tx))?;
        rx.await.map_err(|_| anyhow!("clipmesh has stopped"))
    }

    /// Remembers where a device can be reached, for when the network lookup
    /// cannot find it (no relay, e.g. tests).
    pub fn add_addr(&self, addr: EndpointAddr) {
        let _ = self.send(Cmd::AddAddr(addr));
    }

    /// Waits until the engine has stopped, and says how.
    pub async fn stopped(&self) -> Result<(), String> {
        let mut done = self.inner.done.clone();
        loop {
            if let Some(r) = done.borrow_and_update().clone() {
                return r;
            }
            if done.changed().await.is_err() {
                return Ok(());
            }
        }
    }

    /// Stops the engine and waits for it (async form of [`Self::shutdown`]).
    pub async fn stop(&self) -> Result<(), String> {
        let _ = self.inner.stop.send(true);
        let r = self.stopped().await;
        self.join_thread();
        r
    }

    /// Stops the engine: a received password still on the clipboard is cleared
    /// first, then connections are closed so the other side notices at once.
    /// Blocks until done or `limit` has passed (`Err` then). Safe to call more
    /// than once.
    pub fn shutdown(&self, limit: Duration) -> anyhow::Result<()> {
        let _ = self.inner.stop.send(true);
        let end = std::time::Instant::now() + limit;
        while self.inner.done.borrow().is_none() {
            if std::time::Instant::now() >= end {
                bail!("clipmesh did not stop within {limit:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.join_thread();
        Ok(())
    }

    fn join_thread(&self) {
        let thread = self
            .inner
            .thread
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(t) = thread {
            let _ = t.join();
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

/// Resolves once `stop` turns true (or its sender is gone).
async fn stop_requested(stop: &mut watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            return;
        }
    }
}

/// The engine itself, on its own thread.
async fn run<C: EngineClipboard, F: FnOnce() -> anyhow::Result<C>>(
    shared: &Arc<Shared>,
    open: F,
    cmds: mpsc::UnboundedReceiver<Cmd>,
    mut stop: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let dir = &shared.dir;
    let opts = &shared.opts;
    let key = config::device_key(dir)?;
    let node = tokio::select! {
        n = Node::bind_with(Some(key), opts.relay) => Arc::new(n?),
        _ = stop_requested(&mut stop) => return Ok(()),
    };
    // One clipboard handle for the whole run: on Linux/X11, dropping it can erase
    // a clip we just received.
    let mut clip = if opts.sync { Some(open()?) } else { None };
    shared.status.send_modify(|s| s.phase = Phase::Offline);

    // Announce this device on the local network and watch for the others. Not
    // fatal: on a network without multicast nobody is "nearby", sync still works.
    let nearby = if opts.discovery {
        match node.nearby(true) {
            Ok(n) => Some(n),
            Err(e) => {
                eprintln!("{e:#} - devices nearby will not be shown");
                None
            }
        }
    } else {
        None
    };
    let seen = nearby
        .as_ref()
        .map(|n| n.watch())
        .unwrap_or_else(|| watch::channel(BTreeSet::new()).1);

    let (clip_in_tx, clip_in) = mpsc::channel(8);
    let host_inbox: HostInbox = Arc::new(Mutex::new(None));
    let acceptor = tokio::spawn(accept_loop(
        node.clone(),
        opts.sync.then_some(clip_in_tx),
        host_inbox.clone(),
    ));
    let mut pairing = Pairing::default();

    let sync = async {
        match clip.as_mut() {
            Some(clip) => serve(&node, shared, clip, clip_in).await,
            None => std::future::pending().await,
        }
    };
    let result = tokio::select! {
        r = sync => r,
        _ = track_devices(dir, seen, &shared.status), if opts.sync => Ok(()),
        _ = commands(&node, shared, cmds, &host_inbox, &mut pairing) => Ok(()),
        _ = watch_online(&node, shared, opts.relay) => Ok(()),
        // Stop (Ctrl+C, Quit, logout, sleep): close connections properly so the
        // other side notices at once.
        _ = stop_requested(&mut stop) => Ok(()),
    };
    // Stopping must not leave a received password behind: first thing.
    if let Some(clip) = clip.as_mut() {
        clip.wipe_secret();
    }
    shared.status.send_modify(clear_connected);
    let _ = tokio::time::timeout(Duration::from_secs(1), pairing.cancel()).await;
    acceptor.abort();
    drop(nearby);
    let _ = tokio::time::timeout(Duration::from_secs(3), node.close()).await;
    result
}

/// Marks the engine online once the relay network answers.
async fn watch_online(node: &Node, shared: &Shared, relay: bool) {
    if relay {
        eprintln!("connecting to the network...");
        if node.online().await.is_err() {
            eprintln!(
                "the relay network is not reachable - only devices on this network can connect"
            );
            node.wait_online().await;
        }
        shared.status.send_modify(|s| s.phase = Phase::Online);
    }
    std::future::pending().await
}

/// Where incoming pairing attempts go while a code is shown.
type HostInbox = Arc<Mutex<Option<mpsc::Sender<Accepted>>>>;

/// Handshakes running at once in the accept loop.
const MAX_HANDSHAKES: usize = 16;

/// Takes every incoming connection, completes the handshakes side by side
/// (bounded) and hands each to whoever answers its protocol: sync, or the
/// pairing in progress. Runs for the whole life of the engine, so pairing works
/// during a live sync session too.
async fn accept_loop(node: Arc<Node>, clips: Option<mpsc::Sender<Accepted>>, host: HostInbox) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_HANDSHAKES));
    while let Some(pending) = node.accept().await {
        // Too many handshakes at once: dropping it refuses the connection.
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let (clips, host) = (clips.clone(), host.clone());
        tokio::spawn(async move {
            let _slot = slot;
            let Ok(conn) = pending.accept().await else {
                return;
            };
            if conn.alpn() == CLIP_ALPN {
                match clips {
                    Some(clips) => {
                        if let Err(e) = clips.try_send(conn) {
                            e.into_inner().turn_away("busy");
                        }
                    }
                    None => conn.turn_away("not syncing"),
                }
            } else if conn.alpn() == PAIR_ALPN {
                let inbox = host.lock().unwrap_or_else(|p| p.into_inner()).clone();
                match inbox {
                    Some(inbox) => {
                        if let Err(e) = inbox.try_send(conn) {
                            e.into_inner().turn_away("busy");
                        }
                    }
                    None => conn.turn_away("no pairing code is shown"),
                }
            } else {
                conn.turn_away("not supported");
            }
        });
    }
}

/// The pairing in progress (at most one).
#[derive(Default)]
struct Pairing {
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Pairing {
    /// Stops the pairing in progress and waits until it has ended, so its own
    /// rollback is done before a new pairing starts. (Host attempts it ran
    /// may still end a moment later: the shared [`pair::FileStore`] keeps
    /// their late rollback from touching a newer pairing.)
    async fn cancel(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
            let _ = t.await;
        }
    }
}

/// Answers the handle's commands until every handle is gone.
async fn commands(
    node: &Arc<Node>,
    shared: &Arc<Shared>,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
    host_inbox: &HostInbox,
    pairing: &mut Pairing,
) {
    let opts = &shared.opts;
    while let Some(cmd) = cmds.recv().await {
        match cmd {
            Cmd::Addr(reply) => {
                let _ = reply.send(node.addr());
            }
            Cmd::AddAddr(addr) => node.add_addr(addr),
            Cmd::CancelPairing => {
                pairing.cancel().await;
                *host_inbox.lock().unwrap_or_else(|p| p.into_inner()) = None;
                shared
                    .status
                    .send_if_modified(|s| set_pairing(s, PairingState::Idle));
            }
            Cmd::Host(reply) => {
                pairing.cancel().await;
                let pin = match new_pin() {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = reply.send(Err(e));
                        continue;
                    }
                };
                let (inbox_tx, inbox) = mpsc::channel(MAX_HANDSHAKES);
                *host_inbox.lock().unwrap_or_else(|p| p.into_inner()) = Some(inbox_tx.clone());
                let (result_tx, result) = oneshot::channel();
                let _ = reply.send(Ok(HostPairing {
                    pin: pin.clone(),
                    code: node.endpoint_id(),
                    result,
                }));
                shared
                    .status
                    .send_modify(|s| s.pairing = PairingState::Waiting);
                let beacon = opts
                    .beacon
                    .map(|port| tokio::spawn(pair::announce(node.endpoint_id(), port)));
                let task = pair::host(
                    node.clone(),
                    shared.store.clone(),
                    opts.name.clone(),
                    pin,
                    inbox,
                    opts.host_window,
                );
                let (shared, host_inbox) = (shared.clone(), host_inbox.clone());
                pairing.task = Some(tokio::spawn(async move {
                    // Stops the announcements and the inbox however this ends
                    // (also when cancelled).
                    let _cleanup = HostCleanup {
                        beacon,
                        inbox: host_inbox,
                        mine: inbox_tx,
                    };
                    let r = task.await;
                    finish_pairing(&shared, &r);
                    let _ = result_tx.send(r);
                }));
            }
            Cmd::Join(target, pin, reply) => {
                pairing.cancel().await;
                *host_inbox.lock().unwrap_or_else(|p| p.into_inner()) = None;
                shared
                    .status
                    .send_modify(|s| s.pairing = PairingState::Joining);
                let (node, shared) = (node.clone(), shared.clone());
                pairing.task = Some(tokio::spawn(async move {
                    let r = pair::join(
                        &node,
                        &shared.store,
                        &shared.opts.name,
                        target,
                        &pin,
                        shared.opts.beacon,
                    )
                    .await;
                    finish_pairing(&shared, &r);
                    let _ = reply.send(r);
                }));
            }
        }
    }
}

/// Nobody is connected any more.
fn clear_connected(s: &mut Status) {
    s.connected = None;
    s.connected_id = None;
    s.peer_passwords = None;
}

fn set_pairing(s: &mut Status, p: PairingState) -> bool {
    let changed = s.pairing != p;
    s.pairing = p;
    changed
}

fn finish_pairing(shared: &Shared, r: &anyhow::Result<Paired>) {
    let state = match r {
        Ok(peer) => {
            shared.paired_rev.send_modify(|n| *n += 1);
            PairingState::Paired(peer.name.clone())
        }
        Err(e) => PairingState::Failed(format!("{e:#}")),
    };
    shared.status.send_modify(|s| s.pairing = state);
}

struct HostCleanup {
    beacon: Option<tokio::task::JoinHandle<()>>,
    inbox: HostInbox,
    mine: mpsc::Sender<Accepted>,
}

impl Drop for HostCleanup {
    fn drop(&mut self) {
        if let Some(b) = self.beacon.take() {
            b.abort();
        }
        let mut slot = self.inbox.lock().unwrap_or_else(|p| p.into_inner());
        // Only our own inbox: a newer pairing may have replaced it already.
        if slot.as_ref().is_some_and(|s| s.same_channel(&self.mine)) {
            *slot = None;
        }
    }
}

/// Builds the device list: paired devices first (in pairing order), then
/// unpaired ones seen nearby.
///
/// `peer_passwords` belongs to the `connected` device.
pub fn device_states(
    paired: &config::Paired,
    connected: Option<EndpointId>,
    peer_passwords: Option<bool>,
    nearby: &BTreeSet<EndpointId>,
) -> Vec<DeviceStatus> {
    let mut out: Vec<DeviceStatus> = paired
        .devices
        .iter()
        .map(|d| {
            let is_connected = connected == Some(d.id);
            DeviceStatus {
                id: d.id,
                name: d.name.clone(),
                state: if is_connected {
                    DeviceState::Connected
                } else if nearby.contains(&d.id) {
                    DeviceState::Nearby
                } else {
                    DeviceState::NotNearby
                },
                peer_passwords: if is_connected { peer_passwords } else { None },
            }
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
                peer_passwords: None,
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
                let devices = device_states(&paired, s.connected_id, s.peer_passwords, &seen);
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

/// Pause before dialling the paired devices again.
const REDIAL: Duration = Duration::from_secs(5);

/// How long a paired device that refused us as unknown ("pair again") is not
/// dialled. A new pairing or a forget ends the wait at once.
pub const REFUSED_BACKOFF: Duration = Duration::from_secs(60);

/// Trusted for sync: paired, and not a pairing still waiting for the other
/// side's confirmation.
fn trusted(paired: &config::Paired, id: &EndpointId) -> bool {
    paired.trusts(id)
}

/// Paired devices that refused us as unknown: how often in a row, and until
/// when they are not dialled.
///
/// The first refusal is retried soon and not reported: right after a pairing
/// the other side may still hold us as provisional for a moment (its
/// confirmation is on the way). From the second on it really forgot us: the
/// app says "pair again" and the device is left alone for [`REFUSED_BACKOFF`].
#[derive(Default)]
struct Refused(std::collections::HashMap<EndpointId, (tokio::time::Instant, u32)>);

impl Refused {
    /// Notes a refusal; true if it is to be reported ("pair again").
    fn note(&mut self, id: EndpointId, now: tokio::time::Instant) -> bool {
        let e = self.0.entry(id).or_insert((now, 0));
        e.1 += 1;
        let report = e.1 > 1;
        e.0 = now + if report { REFUSED_BACKOFF } else { REDIAL };
        report
    }

    /// True if `id` may be dialled (its wait, if any, ran out).
    fn may_dial(&self, id: &EndpointId, now: tokio::time::Instant) -> bool {
        self.0.get(id).is_none_or(|(until, _)| *until <= now)
    }

    /// When the next wait that is still running ends, if any.
    fn next_end(&self, now: tokio::time::Instant) -> Option<tokio::time::Instant> {
        self.0.values().map(|(u, _)| *u).filter(|u| *u > now).min()
    }

    /// A real session with `id`: its refusals are over.
    fn answered(&mut self, id: &EndpointId) {
        self.0.remove(id);
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

async fn serve<C: EngineClipboard>(
    node: &Node,
    shared: &Shared,
    clip: &mut C,
    mut incoming: mpsc::Receiver<Accepted>,
) -> anyhow::Result<()> {
    let dir = &shared.dir;
    let status = &shared.status;
    let opts = SyncOptions {
        poll: shared.opts.poll,
        ..SyncOptions::default()
    };
    let mut paired_rev = shared.paired_rev.subscribe();
    let mut seen_rev = *paired_rev.borrow();
    let me = node.endpoint_id();
    let mut round = 0usize;
    let mut refused = Refused::default();
    'rounds: loop {
        // Re-read the list every time: a device removed with  clipd forget  (or
        // newly paired) counts at once, without restarting sync.
        let rev = *paired_rev.borrow_and_update();
        if rev != seen_rev {
            // Paired again or forgotten: a refusal from before no longer holds.
            seen_rev = rev;
            refused.clear();
            status.send_if_modified(|s| s.refused_by.take().is_some());
        }
        let paired = config::Paired::load(dir)?;
        let now = tokio::time::Instant::now();
        // Of two paired devices, the one with the smaller key dials and the other
        // waits, so they never open two connections to each other. A device that
        // refused us lately is left alone for a while.
        let dial: Vec<EndpointId> = paired
            .devices
            .iter()
            .map(|d| d.id)
            .filter(|id| me.as_bytes() < id.as_bytes())
            .filter(|id| trusted(&paired, id))
            .filter(|id| refused.may_dial(id, now))
            .collect();
        // Paired devices we would dial but do not trust right now (a pairing of
        // them is in flight): looked at again every second, so a pending line
        // taken back (failed, cancelled or expired pairing) dials them again.
        let held_back = paired
            .devices
            .iter()
            .any(|d| me.as_bytes() < d.id.as_bytes() && !trusted(&paired, &d.id));
        let retry_at = refused.next_end(now);
        round = round.wrapping_add(1);
        let (tx, rx) = {
            // Pinned outside the accept loop, so incoming attempts (even refused
            // ones) do not restart the dialling; dropped before the session starts.
            let mut dialing = std::pin::pin!(dial_any(node, &dial, round));
            loop {
                tokio::select! {
                    conn = incoming.recv() => {
                        let Some(conn) = conn else { return Ok(()) };
                        let fresh = config::Paired::load(dir)?;
                        match conn.clip_channel_from(|id| trusted(&fresh, id)).await {
                            Ok(ch) => break ch,
                            Err(e) => eprintln!("{}", printable(&format!("{e:#}"))),
                        }
                    }
                    dialed = &mut dialing => match dialed {
                        Dialed::Channel(tx, rx) => break (tx, rx),
                        // Refused while the dial was being set up: counted
                        // like a refusal during a session.
                        Dialed::Refused(id) => {
                            let peer = printable(&paired.name(&id));
                            note_refusal(&mut refused, status, &peer, id);
                            continue 'rounds;
                        }
                    },
                    // Paired list changed (a new device to dial): start over.
                    _ = paired_rev.changed() => continue 'rounds,
                    // A held-back device may be trusted again.
                    _ = tokio::time::sleep(Duration::from_secs(1)), if held_back => {
                        let fresh = config::Paired::load(dir)?;
                        if paired.devices.iter().any(|d| {
                            me.as_bytes() < d.id.as_bytes()
                                && !trusted(&paired, &d.id)
                                && trusted(&fresh, &d.id)
                        }) {
                            continue 'rounds;
                        }
                    }
                    // A device that refused us may be dialled again.
                    _ = tokio::time::sleep_until(retry_at.unwrap_or(now)), if retry_at.is_some() => {
                        continue 'rounds
                    }
                }
            }
        };
        let peer_id = tx.peer_id();
        // Check again right before syncing: the device may have been forgotten
        // while we were dialling it.
        let now = config::Paired::load(dir)?;
        if !trusted(&now, &peer_id) {
            tx.close();
            continue;
        }
        let peer = printable(&now.name(&peer_id));
        let link = tx.link();
        let (events_tx, events) = mpsc::unbounded_channel();
        let ctl = shared.ctl.subscribe();
        let result = tokio::select! {
            r = run_sync_events(&mut *clip, tx, rx, opts, ctl, Some(events_tx)) => r,
            _ = untrusted(dir, peer_id) => {
                eprintln!(
                    "{peer} is no longer trusted (forgotten, or a pairing of it is in flight) - stopped syncing with it"
                );
                Ok(())
            }
            // "Connected" only once the other side really syncs with us: a
            // device busy with another one lets the connection in, then turns
            // it away without ever answering.
            // Also keeps the peer's password setting in the status, live.
            _ = watch_peer(&link, status, &peer, peer_id) => Ok(()),
            _ = report_events(events, status, &peer) => Ok(()),
            // One peer at a time: others are turned away at once ("busy"), so
            // their dial fails instead of waiting in a queue.
            _ = turn_away_others(&mut incoming) => Ok(()),
        };
        // The untrusted branch drops the session before it can clean up.
        clip.wipe_secret();
        status.send_modify(clear_connected);
        if link.was_refused() {
            note_refusal(&mut refused, status, &peer, peer_id);
        } else {
            if link.answered() {
                // A real session: a refusal from before is over.
                refused.answered(&peer_id);
                status.send_if_modified(|s| {
                    let was = s.refused_by.as_deref() == Some(peer.as_str());
                    if was {
                        s.refused_by = None;
                    }
                    was
                });
            }
            match result {
                Ok(()) => eprintln!("stopped syncing with {peer}"),
                Err(e) => eprintln!("lost {peer}: {}", printable(&format!("{e:#}"))),
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// How often the peer's password setting is looked at (a cheap atomic read).
const PEER_LOOK: Duration = Duration::from_millis(100);

/// Sets `connected` once the peer has answered, then keeps `peer_passwords`
/// in step with what it announces. Never returns.
async fn watch_peer(
    link: &core_net::ClipLink,
    status: &watch::Sender<Status>,
    peer: &str,
    peer_id: EndpointId,
) {
    while !link.answered() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    eprintln!("syncing with {peer} - copy something on either device");
    status.send_modify(|s| {
        s.connected = Some(peer.to_owned());
        s.connected_id = Some(peer_id);
        s.peer_passwords = link.peer_passwords();
    });
    loop {
        tokio::time::sleep(PEER_LOOK).await;
        let now = link.peer_passwords();
        // Only real changes: the tray redraws on every status change.
        status.send_if_modified(|s| {
            let changed = s.peer_passwords != now;
            s.peer_passwords = now;
            changed
        });
    }
}

/// Counts the session's [`SyncEvent`]s into the status. Never returns.
async fn report_events(
    mut events: mpsc::UnboundedReceiver<SyncEvent>,
    status: &watch::Sender<Status>,
    peer: &str,
) {
    while let Some(event) = events.recv().await {
        match event {
            SyncEvent::PasswordHeldBack => status.send_modify(|s| {
                s.passwords_held_back = s.passwords_held_back.wrapping_add(1);
                s.held_back_by = Some(peer.to_owned());
            }),
        }
    }
    std::future::pending().await
}

/// Turns away every clip connection that arrives (during a session). Never
/// returns, also not when the queue closes (the session ends on its own).
async fn turn_away_others(incoming: &mut mpsc::Receiver<Accepted>) {
    while let Some(conn) = incoming.recv().await {
        conn.turn_away("busy with another device");
    }
    std::future::pending().await
}

/// Resolves once `id` is no longer trusted for sync (checked every second):
/// forgotten, or a pairing of it is in flight (a pending line, also one left
/// by a rollback that could not be written). Same check as for a new
/// connection ([`config::Paired::trusts`]).
async fn untrusted(dir: &Path, id: EndpointId) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if config::Paired::load(dir).is_ok_and(|p| !p.trusts(&id)) {
            return;
        }
    }
}

/// Tries the devices this one should dial until one answers, starting with a
/// different device each round so one that keeps hanging up cannot starve the
/// others. Never returns if there is nobody to dial (the other side dials us).
/// How a dial ended.
enum Dialed {
    Channel(ClipTx, ClipRx),
    /// This device refused us as not paired before the channel was set up.
    Refused(EndpointId),
}

/// It forgot us: say so (also in the status, for the app), and do not dial it
/// again and again (see [`Refused`]).
fn note_refusal(refused: &mut Refused, status: &watch::Sender<Status>, peer: &str, id: EndpointId) {
    if refused.note(id, tokio::time::Instant::now()) {
        eprintln!("{peer} does not know this device any more - pair again");
        status.send_modify(|s| s.refused_by = Some(peer.to_owned()));
    }
}

async fn dial_any(node: &Node, dial: &[EndpointId], round: usize) -> Dialed {
    if dial.is_empty() {
        return std::future::pending().await;
    }
    let mut next = round % dial.len();
    loop {
        for _ in 0..dial.len() {
            let id = dial[next];
            next = (next + 1) % dial.len();
            match node.connect_clip(id).await {
                Ok((tx, rx)) => return Dialed::Channel(tx, rx),
                Err(e) if core_net::is_refusal(&e) => return Dialed::Refused(id),
                Err(_) => {}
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
        let list = device_states(&paired, Some(id(1)), Some(false), &nearby);
        let states: Vec<_> = list.iter().map(|d| (d.name.as_str(), d.state)).collect();
        assert_eq!(states[0], ("Mac", DeviceState::Connected));
        assert_eq!(states[1], ("iPhone", DeviceState::NotNearby));
        assert_eq!(states[2], ("Laptop", DeviceState::Nearby));
        assert_eq!(list[3].state, DeviceState::NearbyUnpaired);
        // The peer's password setting belongs to the connected device only.
        assert_eq!(list[0].peer_passwords, Some(false));
        assert!(list[1..].iter().all(|d| d.peer_passwords.is_none()));
        assert_eq!(list[3].id, id(9));
        assert!(list[3].name.starts_with("device "));
        assert_eq!(list.len(), 4);
    }
    /// A device that refused us is retried soon once, then left alone for a
    /// while (and reported).
    #[test]
    fn a_refusing_device_is_left_alone_for_a_while() {
        let t0 = tokio::time::Instant::now();
        let mut r = Refused::default();
        assert!(r.may_dial(&id(1), t0));
        assert_eq!(r.next_end(t0), None);
        // First refusal: maybe still provisional there; retried after REDIAL.
        assert!(!r.note(id(1), t0), "the first refusal is not reported");
        assert!(!r.may_dial(&id(1), t0 + Duration::from_secs(1)));
        assert!(r.may_dial(&id(2), t0), "only the device that refused");
        assert_eq!(r.next_end(t0), Some(t0 + REDIAL));
        let t1 = t0 + REDIAL;
        assert!(r.may_dial(&id(1), t1));
        assert_eq!(r.next_end(t1), None, "the wait ran out");
        // Second: reported, and a long wait.
        assert!(r.note(id(1), t1));
        assert!(!r.may_dial(&id(1), t1 + REFUSED_BACKOFF - Duration::from_millis(1)));
        assert!(r.may_dial(&id(1), t1 + REFUSED_BACKOFF));
        assert!(r.note(id(1), t1), "still refusing: still reported");
        // A real session ends it; so does a new pairing or forget.
        r.answered(&id(1));
        assert!(r.may_dial(&id(1), t1) && !r.note(id(1), t1));
        r.clear();
        assert!(r.may_dial(&id(1), t0));
    }
}
