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
    let mut tick = tokio::time::interval(poll);
    // After sleep/wake, do not fire a burst of missed ticks.
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let result = loop {
        tokio::select! {
            msg = incoming.recv() => match msg {
                Some(Ok(Some(text))) => {
                    // A local copy made since the last poll must go out first,
                    // or the incoming clip would overwrite it unseen.
                    if let Err(e) = send_local_change(&mut clip, &mut guard, &mut tx).await {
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
                if let Err(e) = send_local_change(&mut clip, &mut guard, &mut tx).await {
                    break Err(e);
                }
            }
        }
    };
    reader.abort();
    tx.close();
    result
}

/// Reads the local clipboard and sends it if it is a new copy.
async fn send_local_change<C: Clipboard>(
    clip: &mut C,
    guard: &mut LoopGuard,
    tx: &mut ClipTx,
) -> anyhow::Result<()> {
    // Markers are checked before AND after reading the text, and the change token
    // must be the same on both sides: a secret replaced (or arriving) mid-read can
    // never be paired with the "not sensitive" answer of a different clip.
    let token_before = clip.change_token();
    let sensitive_before = clip.is_sensitive();
    let text = match clip.get_text() {
        Ok(Some(text)) => text,
        // Empty or non-text: the same text copied later counts as new again.
        Ok(None) => {
            guard.reset();
            return Ok(());
        }
        // Unreadable right now (e.g. locked by another app): try next tick.
        Err(_) => return Ok(()),
    };
    let sensitive_after = clip.is_sensitive();
    if token_before != clip.change_token() {
        return Ok(()); // clipboard changed while reading: look again next tick
    }
    if !guard.local_change(&text) {
        return Ok(());
    }
    if sensitive_before || sensitive_after {
        // Marked by a password manager: never leaves this device. Already recorded
        // as seen above, so it will not be sent on a later tick either.
        eprintln!("skipped sensitive clip");
        return Ok(());
    }
    if text.len() > MAX_FRAME {
        eprintln!("skipped a clip larger than 1 MiB");
        return Ok(());
    }
    tx.send(&text).await
}
