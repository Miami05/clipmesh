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

    let result = loop {
        tokio::select! {
            msg = incoming.recv() => match msg {
                Some(Ok(Some(text))) => {
                    if let Err(e) = clip.set_text(&text) {
                        eprintln!("could not write clipboard: {e:#}");
                        continue;
                    }
                    guard.applied_remote(&text);
                }
                Some(Ok(None)) | None => break Ok(()),
                Some(Err(e)) => break Err(e),
            },
            _ = tick.tick() => {
                // Unreadable or non-text clipboard: skip quietly, try next tick.
                let Ok(Some(text)) = clip.get_text() else { continue };
                if !guard.local_change(&text) {
                    continue;
                }
                if text.len() > MAX_FRAME {
                    eprintln!("skipped a clip larger than 1 MiB");
                    continue;
                }
                if let Err(e) = tx.send(&text).await {
                    break Err(e);
                }
            }
        }
    };
    reader.abort();
    tx.close();
    result
}
