//! The sync loop: watch the local clipboard, send new copies, apply peer copies.

use std::time::Duration;

use core_net::frame::MAX_FRAME;
use core_net::{ClipRx, ClipTx};
use tokio::sync::mpsc;

use crate::{Clipboard, LoopGuard};

/// How often the local clipboard is checked.
pub const DEFAULT_POLL: Duration = Duration::from_millis(300);

/// Runs until the peer closes the channel (`Ok`) or the connection breaks (`Err`).
///
/// Whatever is on the clipboard when sync starts is NOT sent — only new copies are.
pub async fn run_sync<C: Clipboard>(
    mut clip: C,
    mut tx: ClipTx,
    mut rx: ClipRx,
    poll: Duration,
) -> anyhow::Result<()> {
    // ClipRx::recv is not cancel-safe, so it gets its own task feeding a channel.
    let (incoming_tx, mut incoming) = mpsc::channel::<anyhow::Result<Option<String>>>(16);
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
    if let Ok(Some(current)) = clip.get_text() {
        guard.local_change(&current); // mark as seen, do not send
    }
    let mut pending: Option<String> = None;
    let mut tick = tokio::time::interval(poll);
    // After sleep/wake, do not fire a burst of missed ticks.
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let result = loop {
        tokio::select! {
            msg = incoming.recv() => match msg {
                Some(Ok(Some(text))) => {
                    // A local copy made since the last poll must go out first,
                    // or the incoming clip would overwrite it unseen.
                    if let Err(e) =
                        send_local_change(&mut clip, &mut guard, &mut pending, &mut tx, true).await
                    {
                        break Err(e);
                    }
                    if let Err(e) = clip.set_text(&text) {
                        eprintln!("could not write clipboard: {e:#}");
                        continue;
                    }
                    // Remember what the clipboard really holds now: the OS may have
                    // normalised it (line endings, NUL), and that must not echo back.
                    let readback = clip.get_text().ok().flatten();
                    guard.applied_remote(readback.as_deref().unwrap_or(&text));
                }
                Some(Ok(None)) | None => break Ok(()),
                Some(Err(e)) => break Err(e),
            },
            _ = tick.tick() => {
                if let Err(e) =
                    send_local_change(&mut clip, &mut guard, &mut pending, &mut tx, false).await
                {
                    break Err(e);
                }
            }
        }
    };
    reader.abort();
    tx.close();
    result
}

/// What one look at the local clipboard found.
enum Seen {
    /// Nothing usable (empty, non-text, unreadable, or changed while reading).
    Nothing,
    /// Text marked sensitive by a password manager.
    Sensitive(String),
    /// Text with no sensitive marker.
    Clean(String),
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
    if sensitive_before || sensitive_after {
        Seen::Sensitive(text)
    } else {
        Seen::Clean(text)
    }
}

/// Sends `text` and records it as seen (unless it is too large).
async fn send_now(text: &str, guard: &mut LoopGuard, tx: &mut ClipTx) -> anyhow::Result<()> {
    guard.local_change(text);
    if text.len() > MAX_FRAME {
        eprintln!("skipped a clip larger than 1 MiB");
        return Ok(());
    }
    tx.send(text).await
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
    pending: &mut Option<String>,
    tx: &mut ClipTx,
    flush: bool,
) -> anyhow::Result<()> {
    match observe(clip, guard) {
        Seen::Nothing => Ok(()),
        Seen::Sensitive(text) => {
            *pending = None;
            if guard.local_change(&text) {
                // Never leaves this device; recorded as seen so it is not sent later.
                eprintln!("skipped sensitive clip");
            }
            Ok(())
        }
        Seen::Clean(text) if !guard.is_new(&text) => {
            *pending = None;
            Ok(())
        }
        Seen::Clean(text) if pending.as_deref() == Some(text.as_str()) => {
            *pending = None;
            send_now(&text, guard, tx).await
        }
        Seen::Clean(text) if flush => {
            tokio::time::sleep(Duration::from_millis(30)).await;
            *pending = None;
            match observe(clip, guard) {
                Seen::Clean(again) if again == text => send_now(&text, guard, tx).await,
                Seen::Sensitive(again) => {
                    guard.local_change(&again);
                    eprintln!("skipped sensitive clip");
                    Ok(())
                }
                _ => Ok(()),
            }
        }
        Seen::Clean(text) => {
            *pending = Some(text); // confirm on the next tick
            Ok(())
        }
    }
}
