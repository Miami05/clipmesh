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
