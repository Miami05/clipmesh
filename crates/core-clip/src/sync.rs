//! The sync loop: watch the local clipboard, send new copies, apply peer copies.

use std::time::Duration;

use core_net::{ClipRx, ClipTx, MAX_CLIP};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::{Clipboard, LoopGuard};

/// How often the local clipboard is checked.
pub const DEFAULT_POLL: Duration = Duration::from_millis(300);

/// How long a password received from a peer stays on the clipboard.
pub const SECRET_TTL: Duration = Duration::from_secs(30);

/// How [`run_sync_with`] behaves.
#[derive(Clone, Copy, Debug)]
pub struct SyncOptions {
    /// How often the local clipboard is checked.
    pub poll: Duration,
    /// Send copied passwords, and accept passwords from the peer. Off by default:
    /// a password only moves when BOTH devices turned this on.
    pub passwords: bool,
    /// How long a received password stays on the clipboard before it is cleared.
    pub secret_ttl: Duration,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            poll: DEFAULT_POLL,
            passwords: false,
            secret_ttl: SECRET_TTL,
        }
    }
}

/// Settings that can change while a session runs (tray app: Pause, the
/// "Also sync passwords" checkbox).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Control {
    /// Nothing is sent or applied while paused; copies made meanwhile are not
    /// sent after resuming.
    pub paused: bool,
    /// See [`SyncOptions::passwords`].
    pub passwords: bool,
    /// Counts every switch to paused. A watch only keeps the latest value, so a
    /// pause and resume that both happen while the loop is busy (e.g. a slow
    /// send) would otherwise go unseen, and a copy made meanwhile would go out.
    pub pauses: u64,
}

impl Control {
    /// Pauses or resumes, counting the pause (see [`Control::pauses`]).
    pub fn set_paused(&mut self, on: bool) {
        if on && !self.paused {
            self.pauses = self.pauses.wrapping_add(1);
        }
        self.paused = on;
    }
}

/// Something the user may want to hear about (the tray shows a notification;
/// the CLI prints its own message either way).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncEvent {
    /// A copied password was held back: passwords are on here, but the other
    /// device said it does not accept them.
    PasswordHeldBack,
}

/// [`run_sync_with`] with passwords off.
pub async fn run_sync<C: Clipboard>(
    clip: C,
    tx: ClipTx,
    rx: ClipRx,
    poll: Duration,
) -> anyhow::Result<()> {
    let opts = SyncOptions {
        poll,
        ..SyncOptions::default()
    };
    run_sync_with(clip, tx, rx, opts).await
}

/// A received password still on the clipboard, and when to clear it.
struct Secret {
    until: Instant,
    hash: blake3::Hash,
}

/// Runs until the peer closes the channel (`Ok`) or the connection breaks (`Err`).
///
/// Whatever is on the clipboard when sync starts is NOT sent — only new copies are.
/// A received password still on the clipboard when this returns is cleared.
pub async fn run_sync_with<C: Clipboard>(
    clip: C,
    tx: ClipTx,
    rx: ClipRx,
    opts: SyncOptions,
) -> anyhow::Result<()> {
    let (_keep, ctl) = watch::channel(Control {
        passwords: opts.passwords,
        ..Control::default()
    });
    run_sync_live(clip, tx, rx, opts, ctl).await
}

/// Like [`run_sync_with`], but pause and the password setting follow `ctl` live
/// (`opts.passwords` is ignored). A password setting change is announced to the
/// peer at once; switching it off clears a received password right away.
pub async fn run_sync_live<C: Clipboard>(
    clip: C,
    tx: ClipTx,
    rx: ClipRx,
    opts: SyncOptions,
    ctl: watch::Receiver<Control>,
) -> anyhow::Result<()> {
    run_sync_events(clip, tx, rx, opts, ctl, None).await
}

/// Like [`run_sync_live`], and also reports [`SyncEvent`]s on `events`.
pub async fn run_sync_events<C: Clipboard>(
    mut clip: C,
    mut tx: ClipTx,
    mut rx: ClipRx,
    opts: SyncOptions,
    mut ctl: watch::Receiver<Control>,
    events: Option<mpsc::UnboundedSender<SyncEvent>>,
) -> anyhow::Result<()> {
    let mut now_ctl = *ctl.borrow_and_update();
    let mut ctl_open = true;
    // ClipRx::recv is not cancel-safe, so it gets its own task feeding a channel.
    let (incoming_tx, mut incoming) = mpsc::channel(16);
    let reader = tokio::spawn(async move {
        loop {
            let msg = rx.recv().await;
            let done = !matches!(msg, Ok(Some(_)));
            if incoming_tx.send(msg).await.is_err() || done {
                break;
            }
        }
    });

    let mut guard = LoopGuard::default();
    // What is on the clipboard now is marked as seen, never sent. If it cannot be
    // read cleanly yet, nothing is sent until it can (same as after a resume).
    let seeded = reseed(&mut clip, &mut guard);
    let mut pending: Option<(String, Option<u64>)> = None;
    let mut secret: Option<Secret> = None;
    let mut tick = tokio::time::interval(opts.poll);
    // After sleep/wake, do not fire a burst of missed ticks.
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Tell the peer whether it may send us passwords.
    if let Err(e) = tx.announce(now_ctl.passwords).await {
        reader.abort();
        tx.close();
        return Err(e);
    }
    // The outbox reads the settings live, so a change made while a send is in
    // progress (e.g. during the flush pause) is honoured at the moment of sending.
    let mut out = Outbox {
        tx: &mut tx,
        live: ctl.clone(),
        seen_pauses: now_ctl.pauses,
        events,
    };
    // After a resume, sending waits until the clipboard could be read once, so a
    // copy made while paused is never taken for a new one.
    let mut resync = !seeded;

    let result = loop {
        let wipe_at = secret.as_ref().map(|s| s.until);
        tokio::select! {
            // A settings change is handled before anything else that is ready
            // at the same time: a poll must never act on a pause it has not seen.
            // (The settings change rarely, so this cannot starve the others.)
            biased;
            changed = ctl.changed(), if ctl_open => {
                if changed.is_err() {
                    ctl_open = false; // nobody can change the settings any more
                    continue;
                }
                let new = *ctl.borrow_and_update();
                if new.passwords != now_ctl.passwords {
                    // Clear locally first: the announcement may wait on the network.
                    if !new.passwords {
                        secret = wipe(&mut clip, &mut guard, secret.take());
                    }
                    if let Err(e) = out.tx.announce(new.passwords).await {
                        break Err(e);
                    }
                }
                // Paused (and maybe resumed already) since the last look.
                let paused_meanwhile = new.pauses != now_ctl.pauses;
                if new.paused || paused_meanwhile {
                    pending = None;
                }
                if (now_ctl.paused || paused_meanwhile) && !new.paused {
                    // Resuming: what was copied while paused stays here.
                    resync = !reseed(&mut clip, &mut guard);
                }
                now_ctl = new;
                out.seen_pauses = new.pauses;
            }
            // Second, so a peer that keeps sending cannot hold off the clearing
            // of a received password.
            _ = wait_until(wipe_at) => {
                secret = wipe(&mut clip, &mut guard, secret.take());
            }
            msg = incoming.recv() => match msg {
                Some(Ok(Some(_))) if now_ctl.paused => {
                    eprintln!("paused - ignored a clip from the other device");
                }
                Some(Ok(Some(peer))) => {
                    if peer.sensitive && !out.passwords() {
                        eprintln!(
                            "did not take a password from the other device - start sync with  \
                             --with-passwords  on both devices to allow it"
                        );
                        continue;
                    }
                    // Just resumed and the clipboard could not be read yet: what is
                    // there may have been copied while paused, so it is not flushed.
                    if resync {
                        resync = !reseed(&mut clip, &mut guard);
                    }
                    // A local copy made since the last poll must go out first,
                    // or the incoming clip would overwrite it unseen.
                    if !resync && let Err(e) =
                        send_local_change(&mut clip, &mut guard, &mut pending, &mut out, true).await
                    {
                        break Err(e);
                    }
                    // The settings may have changed during the flush.
                    if out.paused() || (peer.sensitive && !out.passwords()) {
                        continue;
                    }
                    let written = if peer.sensitive {
                        clip.set_secret(&peer.text)
                    } else {
                        clip.set_text(&peer.text)
                    };
                    if let Err(e) = written {
                        eprintln!("could not write clipboard: {e:#}");
                        // A half-written password (text on the clipboard, markers
                        // missing) must not stay there or be sent back as text.
                        // Record whatever of it landed (Windows may have cut it at
                        // a NUL) as seen, so it is never sent on, and clear it at
                        // once through the retrying wipe.
                        if peer.sensitive {
                            let landed = match clip.get_text() {
                                Ok(Some(t)) if !t.is_empty() && peer.text.starts_with(&t) => t,
                                _ => peer.text.clone(),
                            };
                            guard.applied_remote(&landed);
                            guard.set_token(clip.change_token());
                            secret = Some(Secret {
                                until: Instant::now(),
                                hash: blake3::hash(landed.as_bytes()),
                            });
                        }
                        continue;
                    }
                    // Remember what the clipboard really holds now: the OS may have
                    // normalised it (line endings, NUL), and that must not echo back.
                    let readback = clip.get_text().ok().flatten();
                    let now = readback.as_deref().unwrap_or(&peer.text);
                    guard.applied_remote(now);
                    let token = clip.change_token();
                    guard.set_token(token);
                    secret = peer.sensitive.then(|| Secret {
                        until: Instant::now() + opts.secret_ttl,
                        hash: blake3::hash(now.as_bytes()),
                    });
                }
                Some(Ok(None)) | None => break Ok(()),
                Some(Err(e)) => break Err(e),
            },
            _ = tick.tick() => {
                if now_ctl.paused {
                    continue;
                }
                if resync {
                    resync = !reseed(&mut clip, &mut guard);
                    continue;
                }
                if let Err(e) =
                    send_local_change(&mut clip, &mut guard, &mut pending, &mut out, false).await
                {
                    break Err(e);
                }
            }
        }
    };
    // Sync is over: a received password must not outlive it on the clipboard.
    // The clipboard may be busy for a moment: try a few times.
    for _ in 0..5 {
        secret = wipe(&mut clip, &mut guard, secret.take());
        if secret.is_none() {
            break;
        }
        tokio::time::sleep(WIPE_RETRY / 5).await;
    }
    reader.abort();
    tx.close();
    result
}

/// Records what is on the clipboard now as already seen (after a pause).
/// False if the clipboard could not be read: try again later, send nothing.
/// The change token is read before and after the text and must match, so the
/// text is paired with the right token (on Windows, reading delayed-rendered
/// data may move it).
fn reseed<C: Clipboard>(clip: &mut C, guard: &mut LoopGuard) -> bool {
    let token = clip.change_token();
    match clip.get_text() {
        Ok(Some(current)) => {
            if clip.change_token() != token {
                return false; // changed while reading: try again later
            }
            // A clip received from the peer stays marked as received, and a
            // re-copy of the last text made while paused stays here.
            guard.seed(&current, token);
            true
        }
        Ok(None) => {
            guard.reset();
            true
        }
        Err(_) => false,
    }
}

/// Sleeps until `at`; forever if there is nothing to wait for.
async fn wait_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Pause before trying again to clear a password when the clipboard was busy.
const WIPE_RETRY: Duration = Duration::from_secs(1);

/// Clears the clipboard if it still holds the received password `secret` (a newer
/// copy made by the user is left alone). Returns the secret again, due a moment
/// later, if the clipboard could not be read or cleared right now.
fn wipe<C: Clipboard>(
    clip: &mut C,
    guard: &mut LoopGuard,
    secret: Option<Secret>,
) -> Option<Secret> {
    let secret = secret?;
    let retry = |s: Secret| {
        Some(Secret {
            until: Instant::now() + WIPE_RETRY,
            hash: s.hash,
        })
    };
    let token = clip.change_token();
    match clip.get_text() {
        Ok(Some(t)) if blake3::hash(t.as_bytes()) == secret.hash => {}
        Ok(_) => return None, // replaced or emptied: nothing to clear
        Err(_) => return retry(secret),
    }
    // Something copied between the check and now must not be erased.
    if clip.change_token() != token {
        return retry(secret);
    }
    match clip.clear() {
        Ok(()) => {
            guard.reset();
            eprintln!("cleared the received password from the clipboard");
            None
        }
        Err(e) => {
            eprintln!("could not clear the received password yet: {e:#}");
            retry(secret)
        }
    }
}

/// Where local copies go, and the live settings (pause, passwords).
struct Outbox<'a> {
    tx: &'a mut ClipTx,
    live: watch::Receiver<Control>,
    /// [`Control::pauses`] as last handled by the loop.
    seen_pauses: u64,
    /// Where [`SyncEvent`]s go, if anyone listens.
    events: Option<mpsc::UnboundedSender<SyncEvent>>,
}

impl Outbox<'_> {
    fn passwords(&self) -> bool {
        self.live.borrow().passwords
    }
    /// Paused right now (nothing is applied).
    fn paused(&self) -> bool {
        self.live.borrow().paused
    }
    /// Nothing may be sent: paused now, or paused since the loop last looked
    /// (it must reseed first, so a copy made while paused stays here).
    fn hold(&self) -> bool {
        let live = self.live.borrow();
        live.paused || live.pauses != self.seen_pauses
    }
    fn report(&self, event: SyncEvent) {
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
    }
}

/// What one look at the local clipboard found.
enum Seen {
    /// Nothing usable (empty, non-text, unreadable, or changed while reading).
    Nothing,
    /// Text marked sensitive by a password manager.
    Sensitive(String),
    /// Text with no sensitive marker, and the change token it was read with.
    Clean(String, Option<u64>),
}

/// One consistent look at the clipboard. Markers are checked before AND after
/// reading the text and the change token must match on both sides, so a marker
/// can never be paired with a different clip's text.
fn observe<C: Clipboard>(clip: &mut C, guard: &mut LoopGuard) -> Seen {
    let token_before = clip.change_token();
    let sensitive_before = clip.is_sensitive();
    let text = match clip.get_text() {
        Ok(Some(text)) => text,
        // Empty or non-text: the same text copied later counts as new again.
        Ok(None) => {
            guard.reset();
            return Seen::Nothing;
        }
        // Unreadable right now (e.g. locked by another app): try again later.
        Err(_) => return Seen::Nothing,
    };
    let sensitive_after = clip.is_sensitive();
    if token_before != clip.change_token() {
        return Seen::Nothing; // changed while reading: look again later
    }
    // The same text copied again counts as a new copy.
    guard.sync_token(&text, token_before);
    // A text sent or held back as a password stays one, even if a rewrite of
    // the clipboard dropped its marker (or, on macOS, another app was in front).
    if sensitive_before || sensitive_after || guard.was_secret(&text) {
        Seen::Sensitive(text)
    } else {
        Seen::Clean(text, token_before)
    }
}

/// Sends `text` and records it as seen (unless it is too large).
async fn send_now(
    text: &str,
    sensitive: bool,
    guard: &mut LoopGuard,
    out: &mut Outbox<'_>,
) -> anyhow::Result<()> {
    if out.hold() {
        return Ok(()); // paused meanwhile: not sent, and not marked seen either
    }
    if text.len() > MAX_CLIP {
        guard.local_change(text);
        eprintln!("skipped a clip larger than 1 MiB");
        return Ok(());
    }
    if sensitive {
        guard.handled_secret(text);
    } else {
        guard.sent(text);
    }
    out.tx.send_clip(text, sensitive).await
}

/// A new copy marked sensitive: sent as a password only if passwords are on and
/// the peer accepts them; otherwise recorded as seen, so it is never sent later.
/// While the peer has not answered yet (first moments of a session) it is left
/// unrecorded, so it goes out on a later tick once the answer is there.
async fn sensitive_copy(
    text: &str,
    guard: &mut LoopGuard,
    out: &mut Outbox<'_>,
) -> anyhow::Result<()> {
    if !guard.is_new(text) || out.hold() {
        return Ok(());
    }
    if out.passwords() && out.tx.peer_accepts_passwords() {
        eprintln!("sending a password (cleared on the other device after 30 s)");
        send_now(text, true, guard, out).await
    } else if out.passwords() && !out.tx.peer_answered() {
        Ok(()) // look again on the next tick
    } else if out.passwords() {
        // Held back: copying it again (e.g. once the peer turned passwords on)
        // tries again.
        guard.handled_secret(text);
        eprintln!(
            "did not send a password - the other device does not accept passwords \
             (start its sync with  --with-passwords )"
        );
        out.report(SyncEvent::PasswordHeldBack);
        Ok(())
    } else {
        guard.handled_secret(text);
        eprintln!("skipped sensitive clip");
        Ok(())
    }
}

/// Reads the local clipboard and sends a new copy once it is confirmed clean.
///
/// Some apps write the text first and add the "sensitive" marker a moment later,
/// so a new clip is only sent after a second clean look: on the next tick, or —
/// when `flush` is set because a peer clip is about to overwrite it — after a
/// short pause.
async fn send_local_change<C: Clipboard>(
    clip: &mut C,
    guard: &mut LoopGuard,
    pending: &mut Option<(String, Option<u64>)>,
    out: &mut Outbox<'_>,
    flush: bool,
) -> anyhow::Result<()> {
    match observe(clip, guard) {
        Seen::Nothing => Ok(()),
        Seen::Sensitive(text) => {
            *pending = None;
            sensitive_copy(&text, guard, out).await
        }
        Seen::Clean(text, _) if !guard.is_new(&text) => {
            *pending = None;
            Ok(())
        }
        // The same copy (text AND token) seen clean twice: send it. A newer copy
        // of the same text starts the check over (its marker may still come).
        Seen::Clean(text, token)
            if pending
                .as_ref()
                .is_some_and(|(t, k)| *t == text && *k == token) =>
        {
            *pending = None;
            send_now(&text, false, guard, out).await
        }
        Seen::Clean(text, token) if flush => {
            tokio::time::sleep(Duration::from_millis(30)).await;
            *pending = None;
            match observe(clip, guard) {
                Seen::Clean(again, again_token) if again == text && again_token == token => {
                    send_now(&text, false, guard, out).await
                }
                Seen::Sensitive(again) => sensitive_copy(&again, guard, out).await,
                _ => Ok(()),
            }
        }
        Seen::Clean(text, token) => {
            *pending = Some((text, token)); // confirm on the next tick
            Ok(())
        }
    }
}
