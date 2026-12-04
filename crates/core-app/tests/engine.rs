//! The engine driven through its handle, as the tray app does: two (or three)
//! engines in one process, direct connections only (no relay, no discovery, no
//! UDP announcements), each with its own config folder and an in-memory
//! clipboard.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use core_app::config;
use core_app::engine::{self, EngineClipboard, EngineHandle, Options, Status};
use core_app::pair::{JoinTarget, MAX_FAILED, MAX_PARALLEL};
use core_clip::{Clipboard, MemClipboard};
use iroh::EndpointId;
use tokio::sync::watch;

/// In-memory clipboard that remembers a received password, like the system one.
#[derive(Clone, Default)]
struct TestClip {
    mem: MemClipboard,
    secret: Arc<Mutex<Option<String>>>,
}

impl Clipboard for TestClip {
    fn get_text(&mut self) -> anyhow::Result<Option<String>> {
        self.mem.get_text()
    }
    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.mem.set_sensitive(false);
        self.mem.set_text(text)
    }
    fn is_sensitive(&mut self) -> bool {
        self.mem.is_sensitive()
    }
    fn set_secret(&mut self, text: &str) -> anyhow::Result<()> {
        self.mem.set_secret(text)?;
        *self.secret.lock().unwrap() = Some(text.to_owned());
        Ok(())
    }
    fn clear(&mut self) -> anyhow::Result<()> {
        *self.secret.lock().unwrap() = None;
        self.mem.clear()
    }
}

impl EngineClipboard for TestClip {
    fn wipe_secret(&mut self) {
        let Some(s) = self.secret.lock().unwrap().take() else {
            return;
        };
        if self.mem.get_text().ok().flatten().as_deref() == Some(s.as_str()) {
            let _ = self.mem.clear();
        }
    }
}

impl TestClip {
    fn text(&self) -> Option<String> {
        self.mem.clone().get_text().unwrap()
    }
    fn copy(&self, text: &str) {
        self.mem.set_sensitive(false);
        self.mem.clone().set_text(text).unwrap();
    }
    fn copy_password(&self, text: &str) {
        self.mem.clone().set_text(text).unwrap();
        self.mem.set_sensitive(true);
    }
}

struct Dev {
    dir: PathBuf,
    handle: EngineHandle,
    status: watch::Receiver<Status>,
    clip: TestClip,
    id: EndpointId,
}

fn fresh_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("clipmesh-eng-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn options(name: &str) -> Options {
    Options {
        name: name.to_owned(),
        passwords: None,
        sync: true,
        relay: false,
        discovery: false,
        beacon: None,
        host_window: Duration::from_secs(60),
        poll: Duration::from_millis(50),
        paused: false,
        passwords_off: false,
    }
}

fn start_dev(dir: PathBuf, opts: Options, clip: TestClip) -> anyhow::Result<Dev> {
    let id = config::device_key(&dir)?.public();
    let c = clip.clone();
    let (handle, status) = engine::start_with(dir.clone(), opts, move || Ok(c))?;
    Ok(Dev {
        dir,
        handle,
        status,
        clip,
        id,
    })
}

fn dev(name: &str) -> anyhow::Result<Dev> {
    start_dev(fresh_dir(name), options(name), TestClip::default())
}

/// Waits (up to `secs`) until `ok` holds for the status.
async fn wait_status(dev: &mut Dev, secs: u64, ok: impl Fn(&Status) -> bool) -> bool {
    tokio::time::timeout(Duration::from_secs(secs), async {
        loop {
            if ok(&dev.status.borrow_and_update()) {
                return;
            }
            if dev.status.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    })
    .await
    .is_ok()
}

async fn wait_clip(clip: &TestClip, want: &str) -> bool {
    for _ in 0..80 {
        if clip.text().as_deref() == Some(want) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// `host` shows a code, `joiner` types it; afterwards both know each other's
/// address either way, so it does not matter whose key is smaller (who dials).
async fn pair(host: &Dev, joiner: &Dev) -> anyhow::Result<()> {
    let code = host.handle.pair_host().await?;
    let host_addr = host.handle.endpoint_addr().await?;
    let joined = joiner
        .handle
        .pair_join(JoinTarget::Addr(host_addr), &code.pin)
        .await?;
    assert_eq!(joined.id, host.id);
    let hosted = tokio::time::timeout(Duration::from_secs(20), code.result).await???;
    assert_eq!(hosted.id, joiner.id);
    host.handle.add_addr(joiner.handle.endpoint_addr().await?);
    Ok(())
}

async fn connected(a: &mut Dev, b: &mut Dev) -> bool {
    let (ida, idb) = (a.id, b.id);
    wait_status(a, 30, |s| s.connected_id == Some(idb)).await
        && wait_status(b, 30, |s| s.connected_id == Some(ida)).await
}

fn stop(devs: &[&Dev]) {
    for d in devs {
        d.handle.shutdown(Duration::from_secs(10)).unwrap();
        let _ = std::fs::remove_dir_all(&d.dir);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pair_through_the_engine_then_sync_both_ways() -> anyhow::Result<()> {
    let mut a = dev("pair-a")?;
    let mut b = dev("pair-b")?;
    pair(&a, &b).await?;
    // Both stored the other (each only after the other confirmed).
    assert!(config::Paired::load(&a.dir)?.contains(&b.id));
    assert!(config::Paired::load(&b.dir)?.contains(&a.id));
    assert_eq!(config::Paired::load(&a.dir)?.name(&b.id), "pair-b");
    assert!(connected(&mut a, &mut b).await, "sync must start by itself");
    a.clip.copy("from-a");
    assert!(wait_clip(&b.clip, "from-a").await);
    b.clip.copy("from-b");
    assert!(wait_clip(&a.clip, "from-b").await);
    stop(&[&a, &b]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_passwords_and_forget_through_the_handle() -> anyhow::Result<()> {
    let mut a = dev("ctl-a")?;
    let mut b = dev("ctl-b")?;
    pair(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);

    // Pause on A: nothing goes out, nothing comes in.
    a.handle.pause(true);
    assert!(a.handle.status().paused);
    tokio::time::sleep(Duration::from_millis(300)).await;
    a.clip.copy("while-paused");
    b.clip.copy("from-b");
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(a.clip.text().as_deref(), Some("while-paused"));
    assert_eq!(b.clip.text().as_deref(), Some("from-b"));
    // Resume: the copy made while paused stays here; new ones flow.
    a.handle.pause(false);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(b.clip.text().as_deref(), Some("from-b"));
    a.clip.copy("after");
    assert!(wait_clip(&b.clip, "after").await);

    // Passwords on, on both: saved for the next start, and a password moves.
    a.handle.set_passwords(true)?;
    b.handle.set_passwords(true)?;
    assert!(config::Settings::load(&a.dir)?.passwords);
    assert!(config::Settings::load(&b.dir)?.passwords);
    assert!(a.handle.status().passwords);
    let mut arrived = false;
    for i in 0..20 {
        let pw = format!("hunter2-{i}");
        a.clip.copy_password(&pw);
        tokio::time::sleep(Duration::from_millis(250)).await;
        if b.clip.text().as_deref() == Some(pw.as_str()) {
            arrived = true;
            break;
        }
    }
    assert!(arrived, "with passwords on, on both, a password moves");
    // Off on B wipes the received one at once.
    b.handle.set_passwords(false)?;
    assert!(!config::Settings::load(&b.dir)?.passwords);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(b.clip.text(), None);

    // Forget B on A: the session ends and B is gone from A's list.
    assert!(a.handle.forget(b.id)?);
    assert!(!config::Paired::load(&a.dir)?.contains(&b.id));
    let bid = b.id;
    assert!(
        wait_status(&mut a, 10, |s| s.connected.is_none()
            && s.devices.iter().all(|d| d.id != bid))
        .await,
        "forgetting ends the session and drops the device from the list"
    );
    assert!(!a.handle.forget(b.id)?, "already forgotten");
    stop(&[&a, &b]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_mid_session_wipes_a_received_password() -> anyhow::Result<()> {
    let mut a = dev("wipe-a")?;
    let mut b = dev("wipe-b")?;
    pair(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    a.handle.set_passwords(true)?;
    b.handle.set_passwords(true)?;
    let mut arrived = None;
    for i in 0..20 {
        let pw = format!("s3cret-{i}");
        a.clip.copy_password(&pw);
        tokio::time::sleep(Duration::from_millis(250)).await;
        if b.clip.text().as_deref() == Some(pw.as_str()) {
            arrived = Some(pw);
            break;
        }
    }
    assert!(arrived.is_some(), "password must arrive on B first");
    // The session is still live (30 s timer not run out): stopping cancels it
    // and the engine itself must clear the password.
    b.handle.shutdown(Duration::from_secs(10))?;
    assert_eq!(
        b.clip.text(),
        None,
        "shutdown must wipe the received password"
    );
    assert_eq!(b.handle.status().phase, engine::Phase::Stopped);

    // The device is free again: the same folder starts at once (wake from sleep).
    let b2 = start_dev(b.dir.clone(), options("wipe-b"), TestClip::default())?;
    assert!(
        b2.handle.status().passwords,
        "saved setting is read on start"
    );
    stop(&[&a, &b2]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn second_engine_on_the_same_device_is_refused() -> anyhow::Result<()> {
    let a = dev("twice")?;
    let err = start_dev(a.dir.clone(), options("twice"), TestClip::default())
        .err()
        .expect("second engine must not start");
    assert!(format!("{err:#}").contains("already running"), "{err:#}");
    stop(&[&a]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_password_flag_is_not_saved() -> anyhow::Result<()> {
    let dir = fresh_dir("cli-pw");
    let mut opts = options("cli-pw");
    opts.passwords = Some(true);
    let a = start_dev(dir, opts, TestClip::default())?;
    assert!(a.handle.status().passwords);
    a.handle.set_passwords(false)?;
    a.handle.set_passwords(true)?;
    assert!(
        !a.dir.join("settings.txt").exists(),
        "the CLI's fixed setting must not touch the app's saved one"
    );
    stop(&[&a]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn pairing_works_while_a_session_runs() -> anyhow::Result<()> {
    let mut a = dev("live-a")?;
    let mut b = dev("live-b")?;
    let c = dev("live-c")?;
    pair(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    // C pairs with A while A syncs with B.
    pair(&a, &c).await?;
    assert!(config::Paired::load(&a.dir)?.contains(&c.id));
    assert!(config::Paired::load(&c.dir)?.contains(&a.id));
    // The A-B session was not disturbed.
    assert_eq!(a.handle.status().connected_id, Some(b.id));
    b.clip.copy("still-syncing");
    assert!(wait_clip(&a.clip, "still-syncing").await);
    stop(&[&a, &b, &c]);
    Ok(())
}

/// Opens a pairing connection and stalls before guessing.
async fn stalled_attempt(
    to: iroh::EndpointAddr,
) -> anyhow::Result<(iroh::Endpoint, iroh::endpoint::Connection)> {
    let ep = iroh::Endpoint::builder(iroh::endpoint::presets::N0)
        .relay_mode(iroh::RelayMode::Disabled)
        .bind()
        .await?;
    let conn = ep.connect(to, core_net::PAIR_ALPN).await?;
    let (mut send, _recv) = conn.open_bi().await?;
    // Half a frame: the stream exists, the host waits for the rest forever.
    send.write_all(&[0]).await?;
    std::mem::forget(send);
    Ok((ep, conn))
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_attempts_do_not_block_a_real_one() -> anyhow::Result<()> {
    let a = dev("stall-a")?;
    let b = dev("stall-b")?;
    let code = a.handle.pair_host().await?;
    let addr = a.handle.endpoint_addr().await?;
    // More stalled attempts than there are slots.
    let mut stalls = Vec::new();
    for _ in 0..MAX_PARALLEL + 2 {
        stalls.push(stalled_attempt(addr.clone()).await?);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The real one gets through well before the stalls time out (10 s).
    let started = std::time::Instant::now();
    let joined = b
        .handle
        .pair_join(JoinTarget::Addr(addr), &code.pin)
        .await?;
    assert_eq!(joined.id, a.id);
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "took {:?}",
        started.elapsed()
    );
    let hosted = tokio::time::timeout(Duration::from_secs(20), code.result).await???;
    assert_eq!(hosted.id, b.id);
    for (ep, _conn) in stalls {
        ep.close().await;
    }
    stop(&[&a, &b]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn every_wrong_code_counts_and_stalls_do_not() -> anyhow::Result<()> {
    let a = dev("wrong-a")?;
    let b = dev("wrong-b")?;
    let code = a.handle.pair_host().await?;
    let addr = a.handle.endpoint_addr().await?;
    let wrong = if code.pin == "000000" {
        "000001"
    } else {
        "000000"
    };
    // Stalled attempts before and between the guesses cost nothing.
    let mut stalls = vec![stalled_attempt(addr.clone()).await?];
    for i in 0..MAX_FAILED - 1 {
        let r = b
            .handle
            .pair_join(JoinTarget::Addr(addr.clone()), wrong)
            .await;
        assert!(r.is_err(), "wrong code {i} must fail");
        stalls.push(stalled_attempt(addr.clone()).await?);
    }
    // Still open after MAX_FAILED - 1 wrong guesses and some stalls...
    assert_eq!(a.handle.status().pairing, engine::PairingState::Waiting);
    // ...and the last allowed wrong guess ends it.
    let r = b
        .handle
        .pair_join(JoinTarget::Addr(addr.clone()), wrong)
        .await;
    assert!(r.is_err());
    let hosted = tokio::time::timeout(Duration::from_secs(20), code.result).await??;
    let err = format!("{:#}", hosted.expect_err("too many wrong codes"));
    assert!(err.contains("too many failed attempts"), "{err}");
    // The right code is refused now.
    let r = b.handle.pair_join(JoinTarget::Addr(addr), &code.pin).await;
    assert!(r.is_err(), "no pairing after the window closed");
    assert!(!config::Paired::load(&a.dir)?.contains(&b.id));
    assert!(!config::Paired::load(&b.dir)?.contains(&a.id));
    for (ep, _conn) in stalls {
        ep.close().await;
    }
    stop(&[&a, &b]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_device_does_not_look_connected_to_a_second_one() -> anyhow::Result<()> {
    // Roles by key, so that C is the one that dials A (smaller key dials).
    let mut dirs: Vec<(EndpointId, PathBuf)> = ["busy-1", "busy-2", "busy-3"]
        .iter()
        .map(|n| {
            let d = fresh_dir(n);
            (config::device_key(&d).unwrap().public(), d)
        })
        .collect();
    dirs.sort_by(|x, y| x.0.as_bytes().cmp(y.0.as_bytes()));
    let start =
        |i: usize, name: &str| start_dev(dirs[i].1.clone(), options(name), TestClip::default());
    let mut c = start(0, "busy-c")?;
    let mut b = start(1, "busy-b")?;
    let mut a = start(2, "busy-a")?;
    pair(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    pair(&a, &c).await?;
    // C keeps dialling A, which is busy with B: C must never show "connected".
    let aid = a.id;
    let seen = wait_status(&mut c, 8, |s| s.connected_id == Some(aid)).await;
    assert!(!seen, "C must not look connected to a device busy with B");
    assert_eq!(a.handle.status().connected_id, Some(b.id));
    // Once B goes away, C gets its turn.
    b.handle.shutdown(Duration::from_secs(10))?;
    assert!(
        wait_status(&mut c, 30, |s| s.connected_id == Some(aid)).await,
        "C connects once A is free"
    );
    stop(&[&a, &b, &c]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn peer_password_setting_shows_live_on_both_sides() -> anyhow::Result<()> {
    let mut a = dev("peerpw-a")?;
    let mut b = dev("peerpw-b")?;
    // Nobody connected: unknown.
    assert_eq!(a.handle.status().peer_passwords, None);
    pair(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    let (aid, bid) = (a.id, b.id);

    // Both off: each sees the other as "off", also on its device line.
    assert!(
        wait_status(&mut a, 10, |s| s.peer_passwords == Some(false)
            && s.devices
                .iter()
                .any(|d| d.id == bid && d.peer_passwords == Some(false)))
        .await
    );
    assert!(wait_status(&mut b, 10, |s| s.peer_passwords == Some(false)).await);

    // On on B: A learns it live; B still sees A as off.
    b.handle.set_passwords(true)?;
    assert!(
        wait_status(&mut a, 10, |s| s.peer_passwords == Some(true)
            && s.devices
                .iter()
                .any(|d| d.id == bid && d.peer_passwords == Some(true)))
        .await,
        "a toggle on B must reach A's status"
    );
    assert_eq!(b.handle.status().peer_passwords, Some(false));

    // On on A too: B learns it.
    a.handle.set_passwords(true)?;
    assert!(
        wait_status(&mut b, 10, |s| s.peer_passwords == Some(true)
            && s.devices
                .iter()
                .any(|d| d.id == aid && d.peer_passwords == Some(true)))
        .await,
        "a toggle on A must reach B's status"
    );

    // Off on B again: A sees it, and a password copied on A is held back
    // (counted for the tray's notification) and never reaches B.
    b.handle.set_passwords(false)?;
    assert!(wait_status(&mut a, 10, |s| s.peer_passwords == Some(false)).await);
    b.clip.copy("b-before");
    assert!(wait_clip(&a.clip, "b-before").await);
    assert_eq!(a.handle.status().passwords_held_back, 0);
    a.clip.copy_password("held-back-pw");
    assert!(
        wait_status(&mut a, 10, |s| s.passwords_held_back == 1
            && s.held_back_by.as_deref() == Some("peerpw-b"))
        .await,
        "a held-back password must be reported"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(b.clip.text().as_deref(), Some("b-before"));
    assert_eq!(a.handle.status().passwords_held_back, 1, "counted once");
    // B's side holds nothing back (its setting is off: plain skip).
    assert_eq!(b.handle.status().passwords_held_back, 0);

    // B goes away: unknown again on A.
    b.handle.shutdown(Duration::from_secs(10))?;
    assert!(
        wait_status(&mut a, 15, |s| s.connected.is_none()
            && s.peer_passwords.is_none()
            && s.devices.iter().all(|d| d.peer_passwords.is_none()))
        .await,
        "no session: the peer's setting is unknown"
    );
    stop(&[&a, &b]);
    Ok(())
}

/// A joiner's store that says when the host has stored it (the host sends
/// "saved" first), waits for the test, then fails (the joiner's disk is full).
struct GateStore {
    saved: Mutex<std::sync::mpsc::Sender<()>>,
    go: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl core_net::PairStore for GateStore {
    fn save(&self, _peer: &core_net::Paired) -> anyhow::Result<core_net::Receipt> {
        let _ = self.saved.lock().unwrap().send(());
        let _ = self
            .go
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(20));
        anyhow::bail!("disk full")
    }
    fn undo(&self, _peer: &core_net::Paired, _: core_net::Receipt) {}
}

/// Astra, 2d.3 review: the host stores the joiner before the joiner confirmed.
/// In that window the joiner must not be able to sync (and get clips from an
/// attempt that is then taken back).
#[tokio::test(flavor = "multi_thread")]
async fn a_pairing_not_confirmed_yet_cannot_sync() -> anyhow::Result<()> {
    let a = dev("prov-a")?;
    a.clip.copy("on-a");
    let code = a.handle.pair_host().await?;
    let addr = a.handle.endpoint_addr().await?;
    let j = Arc::new(core_net::Node::bind(false).await?);
    let jid = j.endpoint_id();
    let (saved_tx, saved_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let store = Arc::new(GateStore {
        saved: Mutex::new(saved_tx),
        go: Mutex::new(go_rx),
    });
    let (jn, st, to, pin) = (j.clone(), store.clone(), addr.clone(), code.pin.clone());
    let joiner = tokio::spawn(async move { jn.pair_join(to, &pin, "joiner", &*st).await });
    tokio::task::spawn_blocking(move || saved_rx.recv_timeout(Duration::from_secs(20))).await??;
    // A has stored J as pending (and told it "saved"); J has not confirmed yet.
    let list = config::Paired::load(&a.dir)?;
    assert!(list.is_pending(&jid) && !list.trusts(&jid));
    // The refusal can arrive while the dial is still greeting (then
    // connect_clip says so), or once the channel is up.
    match j.connect_clip(addr).await {
        Err(e) => assert!(core_net::is_refusal(&e), "refused, not {e:#}"),
        Ok((tx, mut rx)) => {
            let got = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await;
            assert!(
                !matches!(got, Ok(Ok(Some(_)))),
                "an unconfirmed pairing must not receive clips: {got:?}"
            );
            assert!(
                tx.link().was_refused(),
                "an unconfirmed pairing must be refused for sync"
            );
        }
    }
    let _ = go_tx.send(());
    assert!(joiner.await?.is_err(), "J could not store: no pairing");
    // A takes its entry back.
    let mut gone = false;
    for _ in 0..100 {
        let list = config::Paired::load(&a.dir)?;
        if !list.contains(&jid) && !list.is_pending(&jid) {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(gone, "the host must take back what J never confirmed");
    a.handle.cancel_pairing();
    j.close().await;
    stop(&[&a]);
    Ok(())
}

/// Makes the settings file impossible to write (a folder in its place).
fn break_settings(dir: &std::path::Path) {
    let path = dir.join("settings.txt");
    let _ = std::fs::remove_file(&path);
    std::fs::create_dir_all(path.join("blocked")).unwrap();
}

/// Astra/Fable, 2d.3 review: turning passwords off must take effect (and wipe
/// a received one) even when the setting cannot be saved; turning them on
/// must not take effect unsaved.
#[tokio::test(flavor = "multi_thread")]
async fn passwords_off_when_save_fails() -> anyhow::Result<()> {
    let mut a = dev("pwfail-a")?;
    let mut b = dev("pwfail-b")?;
    pair(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    a.handle.set_passwords(true)?;
    b.handle.set_passwords(true)?;
    let mut arrived = false;
    for i in 0..20 {
        let pw = format!("pw-{i}");
        a.clip.copy_password(&pw);
        tokio::time::sleep(Duration::from_millis(250)).await;
        if b.clip.text().as_deref() == Some(pw.as_str()) {
            arrived = true;
            break;
        }
    }
    assert!(arrived, "password must arrive on B first");
    break_settings(&b.dir);
    let err = b
        .handle
        .set_passwords(false)
        .expect_err("the save fails and must say so");
    assert!(format!("{err:#}").contains("could not be saved"), "{err:#}");
    assert!(
        format!("{err:#}").contains("saved (the next start"),
        "no stray spaces in the text: {err:#}"
    );
    assert!(!b.handle.status().passwords, "off must apply anyway");
    assert!(
        wait_status(&mut a, 10, |s| s.peer_passwords == Some(false)).await,
        "the peer must learn it is off"
    );
    let mut wiped = false;
    for _ in 0..30 {
        if b.clip.text().is_none() {
            wiped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(wiped, "off must wipe the received password at once");
    // On cannot be saved: it stays off.
    assert!(b.handle.set_passwords(true).is_err());
    assert!(!b.handle.status().passwords, "on must not apply unsaved");
    stop(&[&a, &b]);
    Ok(())
}

/// Fable/Sol, 2d.3 review: a restart (sleep and wake, the retry timer) must
/// not bring back passwords the user turned off when that could not be saved,
/// and must not run unpaused for a moment: both hold from the first status,
/// before the engine thread runs.
#[tokio::test(flavor = "multi_thread")]
async fn restart_keeps_live_pause_and_passwords_off() -> anyhow::Result<()> {
    let dir = fresh_dir("restart-live");
    config::Settings { passwords: true }.save(&dir)?;
    let first = start_dev(dir.clone(), options("restart-live"), TestClip::default())?;
    assert!(first.handle.status().passwords, "on from the file");
    break_settings(&dir);
    assert!(first.handle.set_passwords(false).is_err());
    first.handle.stop().await.map_err(anyhow::Error::msg)?;
    // The file still says on.
    std::fs::remove_dir_all(dir.join("settings.txt"))?;
    config::Settings { passwords: true }.save(&dir)?;
    let opts = Options {
        paused: true,
        passwords_off: true,
        ..options("restart-live")
    };
    let again = start_dev(dir.clone(), opts, TestClip::default())?;
    let s = again.status.borrow().clone();
    assert!(!s.passwords, "the live choice wins over the stale file");
    assert!(s.paused, "paused from the first moment");
    // Turning them on again still saves.
    again.handle.set_passwords(true)?;
    assert!(config::Settings::load(&dir)?.passwords);
    stop(&[&again]);
    Ok(())
}

/// Fable, 2d.3 review: a device forgotten by its peer must hear "pair again"
/// (the refusal used to be lost) and must not redial it in a tight loop.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_forgotten_by_its_peer_is_told_to_pair_again() -> anyhow::Result<()> {
    // Roles by key: B (smaller key) is the one that dials A.
    let mut dirs: Vec<(EndpointId, PathBuf)> = ["refuse-1", "refuse-2"]
        .iter()
        .map(|n| {
            let d = fresh_dir(n);
            (config::device_key(&d).unwrap().public(), d)
        })
        .collect();
    dirs.sort_by(|x, y| x.0.as_bytes().cmp(y.0.as_bytes()));
    let mut b = start_dev(dirs[0].1.clone(), options("refuse-b"), TestClip::default())?;
    let mut a = start_dev(dirs[1].1.clone(), options("refuse-a"), TestClip::default())?;
    pair(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    assert_eq!(b.handle.status().refused_by, None);
    assert!(a.handle.forget(b.id)?);
    assert!(
        wait_status(&mut b, 20, |s| s.refused_by.as_deref() == Some("refuse-a")
            && s.connected.is_none())
        .await,
        "B must learn that A forgot it"
    );
    // Pairing again clears it, and sync comes back.
    pair(&a, &b).await?;
    assert!(
        wait_status(&mut b, 10, |s| s.refused_by.is_none()).await,
        "a new pairing ends the refusal"
    );
    assert!(connected(&mut a, &mut b).await);
    stop(&[&a, &b]);
    Ok(())
}

/// Astra, review of 1b1eaf8: a live session must end as soon as its peer is
/// no longer trusted, which includes a pairing of it in flight (a pending
/// line, e.g. one a failed rollback left behind), not only a forget.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_ends_when_its_peer_gets_a_pending_line() -> anyhow::Result<()> {
    let mut a = dev("pend-a")?;
    let mut b = dev("pend-b")?;
    pair(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    let bid = b.id;
    config::Paired::update(&a.dir, |l| {
        l.set_pending(bid, "pend-b again", 1);
        ((), true)
    })?;
    assert!(
        wait_status(&mut a, 10, |s| s.connected.is_none()).await,
        "A must stop syncing with a device it no longer trusts"
    );
    b.clip.copy("after-pending");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_ne!(a.clip.text().as_deref(), Some("after-pending"));
    stop(&[&a, &b]);
    Ok(())
}

/// Two paired + connected devices; returns (dialler, listener).
async fn pair_connected_dialler_first(tag: &str, window: u64) -> anyhow::Result<(Dev, Dev)> {
    let mk = |n: String| {
        start_dev(
            fresh_dir(&n),
            Options {
                host_window: Duration::from_secs(window),
                ..options(&n)
            },
            TestClip::default(),
        )
    };
    let mut a = mk(format!("{tag}-a"))?;
    let mut b = mk(format!("{tag}-b"))?;
    pair(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    Ok(if a.id.as_bytes() < b.id.as_bytes() {
        (a, b)
    } else {
        (b, a)
    })
}

/// The dialler `d` shows a code; a joiner with the listener's identity gets
/// as far as d's save (real pending line through the engine's own store),
/// d's session ends, then the joiner fails and d takes the line back.
async fn pending_line_cut_then_taken_back(
    d: &mut Dev,
    l: &Dev,
) -> anyhow::Result<core_app::engine::HostPairing> {
    let lid = l.id;
    let code = d.handle.pair_host().await?;
    let addr = d.handle.endpoint_addr().await?;
    let j = Arc::new(core_net::Node::bind_with(Some(config::device_key(&l.dir)?), false).await?);
    assert_eq!(j.endpoint_id(), lid);
    let (saved_tx, saved_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let store = Arc::new(GateStore {
        saved: Mutex::new(saved_tx),
        go: Mutex::new(go_rx),
    });
    let (jn, st, pin) = (j.clone(), store.clone(), code.pin.clone());
    let joiner = tokio::spawn(async move { jn.pair_join(addr, &pin, "again", &*st).await });
    tokio::task::spawn_blocking(move || saved_rx.recv_timeout(Duration::from_secs(20))).await??;
    assert!(config::Paired::load(&d.dir)?.is_pending(&lid));
    assert!(
        wait_status(d, 10, |s| s.connected.is_none()).await,
        "the pending line must end the session"
    );
    // Let the dialler reach its idle wait with the line still there.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let _ = go_tx.send(());
    assert!(joiner.await?.is_err());
    let mut gone = false;
    for _ in 0..100 {
        let list = config::Paired::load(&d.dir)?;
        if !list.is_pending(&lid) {
            assert!(list.trusts(&lid), "the earlier entry is back");
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(gone, "line taken back");
    j.close().await;
    Ok(code)
}

/// A re-pair of the connected device that fails after its save ends the
/// session (pending line) and takes the line back: the dialler dials again
/// at once, without waiting for the shown code to run out.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_ended_by_a_failed_repair_comes_back() -> anyhow::Result<()> {
    let (mut d, mut l) = pair_connected_dialler_first("redial1", 120).await?;
    let lid = l.id;
    let code = pending_line_cut_then_taken_back(&mut d, &l).await?;
    assert!(
        wait_status(&mut d, 10, |s| s.connected_id == Some(lid)).await,
        "the dialler must reconnect once the pending line is gone"
    );
    assert!(connected(&mut d, &mut l).await);
    drop(code);
    stop(&[&d, &l]);
    Ok(())
}

/// The same, when the user then cancels the shown code.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_ended_by_a_repair_comes_back_after_cancel() -> anyhow::Result<()> {
    let (mut d, mut l) = pair_connected_dialler_first("redial2", 120).await?;
    let lid = l.id;
    let code = pending_line_cut_then_taken_back(&mut d, &l).await?;
    d.handle.cancel_pairing();
    assert!(
        wait_status(&mut d, 10, |s| s.connected_id == Some(lid)).await,
        "the dialler must reconnect after the cancel"
    );
    assert!(connected(&mut d, &mut l).await);
    drop(code);
    stop(&[&d, &l]);
    Ok(())
}
