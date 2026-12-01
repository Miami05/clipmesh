use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use core_clip::sync::run_sync;
use core_clip::{Clipboard, MemClipboard};
use core_net::Node;

/// MemClipboard that counts how often a peer wrote to it.
#[derive(Clone, Default)]
struct Counting {
    mem: MemClipboard,
    sets: Arc<AtomicUsize>,
}

impl Clipboard for Counting {
    fn get_text(&mut self) -> anyhow::Result<Option<String>> {
        self.mem.get_text()
    }
    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.sets.fetch_add(1, Ordering::SeqCst);
        self.mem.set_text(text)
    }
}

async fn wait_for(clip: &mut MemClipboard, want: &str) -> bool {
    for _ in 0..40 {
        if clip.get_text().unwrap().as_deref() == Some(want) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
async fn copy_on_a_appears_on_b_and_not_back() -> anyhow::Result<()> {
    let poll = Duration::from_millis(50);
    let node_b = Node::bind(false).await?;
    let node_a = Node::bind(false).await?;
    let addr = node_b.addr();

    let clip_a = Counting::default();
    let clip_b = Counting::default();
    // Something already on A before sync starts must not be sent.
    clip_a.mem.clone().set_text("old")?;

    let b_clip = clip_b.clone();
    let b_task = tokio::spawn(async move {
        let pending = node_b.accept().await.expect("endpoint is open");
        let (tx, rx) = pending.clip_channel().await?;
        run_sync(b_clip, tx, rx, poll).await
    });
    let (tx, rx) = node_a.connect_clip(addr).await?;
    let a_task = tokio::spawn(run_sync(clip_a.clone(), tx, rx, poll));

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        clip_b.mem.clone().get_text()?,
        None,
        "existing clip must not be sent"
    );

    clip_a.mem.clone().set_text("x")?;
    assert!(
        wait_for(&mut clip_b.mem.clone(), "x").await,
        "copy on A must reach B"
    );

    // Give an echo time to come back, then check A was never written by B.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        clip_a.sets.load(Ordering::SeqCst),
        0,
        "B must not echo A's clip back"
    );

    clip_b.mem.clone().set_text("y")?;
    assert!(
        wait_for(&mut clip_a.mem.clone(), "y").await,
        "copy on B must reach A"
    );
    assert_eq!(
        clip_b.sets.load(Ordering::SeqCst),
        1,
        "B was written exactly once (x)"
    );

    a_task.abort();
    b_task.abort();
    node_a.close().await;
    Ok(())
}

#[tokio::test]
async fn sensitive_clip_is_never_sent() -> anyhow::Result<()> {
    let poll = Duration::from_millis(50);
    let node_b = Node::bind(false).await?;
    let node_a = Node::bind(false).await?;
    let addr = node_b.addr();
    let clip_a = MemClipboard::default();
    let counting_b = Counting::default();
    let clip_b = counting_b.mem.clone();

    let b_clip = counting_b.clone();
    let b_task = tokio::spawn(async move {
        let pending = node_b.accept().await.expect("endpoint is open");
        let (tx, rx) = pending.clip_channel().await?;
        run_sync(b_clip, tx, rx, poll).await
    });
    let (tx, rx) = node_a.connect_clip(addr).await?;
    let a_task = tokio::spawn(run_sync(clip_a.clone(), tx, rx, poll));
    tokio::time::sleep(Duration::from_millis(300)).await;

    // A password manager copies a secret: flagged sensitive.
    clip_a.set_sensitive(true);
    clip_a.clone().set_text("hunter2")?;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(
        clip_b.clone().get_text()?,
        None,
        "a sensitive clip must never be sent"
    );

    // A normal copy afterwards still goes through.
    // Flag off first: "hunter2" is already marked seen, so it still is not sent.
    clip_a.set_sensitive(false);
    clip_a.clone().set_text("x")?;
    assert!(
        wait_for(&mut clip_b.clone(), "x").await,
        "normal copies still sync"
    );
    // B must have been written exactly once (with "x"): the secret never arrived,
    // not even late.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(counting_b.sets.load(Ordering::SeqCst), 1);
    assert_eq!(clip_b.clone().get_text()?.as_deref(), Some("x"));

    a_task.abort();
    b_task.abort();
    node_a.close().await;
    Ok(())
}

#[tokio::test]
async fn marker_added_after_text_still_blocks() -> anyhow::Result<()> {
    // Some password managers write the text first and the marker a moment later.
    let poll = Duration::from_millis(50);
    let node_b = Node::bind(false).await?;
    let node_a = Node::bind(false).await?;
    let addr = node_b.addr();
    let clip_a = MemClipboard::default();
    let counting_b = Counting::default();

    let b_clip = counting_b.clone();
    let b_task = tokio::spawn(async move {
        let pending = node_b.accept().await.expect("endpoint is open");
        let (tx, rx) = pending.clip_channel().await?;
        run_sync(b_clip, tx, rx, poll).await
    });
    let (tx, rx) = node_a.connect_clip(addr).await?;
    let a_task = tokio::spawn(run_sync(clip_a.clone(), tx, rx, poll));
    tokio::time::sleep(Duration::from_millis(300)).await;

    clip_a.clone().set_text("late-marked-secret")?;
    tokio::time::sleep(Duration::from_millis(10)).await;
    clip_a.set_sensitive(true);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        counting_b.sets.load(Ordering::SeqCst),
        0,
        "a clip whose marker arrives shortly after the text must not be sent"
    );

    a_task.abort();
    b_task.abort();
    node_a.close().await;
    Ok(())
}
