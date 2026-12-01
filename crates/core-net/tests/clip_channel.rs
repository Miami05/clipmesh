use core_net::Node;

#[tokio::test]
async fn both_directions() -> anyhow::Result<()> {
    let b = Node::bind(false).await?;
    let a = Node::bind(false).await?;
    let addr = b.addr();

    let b_task = tokio::spawn(async move {
        let pending = b.accept().await.expect("endpoint is open");
        let (mut tx, mut rx) = pending.clip_channel().await?;
        tx.send("b1").await?;
        let got = rx.recv().await?.map(|c| c.text);
        anyhow::Ok((b, tx, got))
    });

    let (mut tx, mut rx) = a.connect_clip(addr).await?;
    tx.send("a1").await?;
    let got_a = rx.recv().await?.map(|c| c.text);
    let (b, b_tx, got_b) = b_task.await??;

    assert_eq!(got_a.as_deref(), Some("b1"));
    assert_eq!(got_b.as_deref(), Some("a1"));
    tx.close();
    b_tx.close();
    a.close().await;
    b.close().await;
    Ok(())
}

#[tokio::test]
async fn text_receiver_rejects_clip_connections() -> anyhow::Result<()> {
    let b = Node::bind(false).await?;
    let a = Node::bind(false).await?;
    let addr = b.addr();
    let b_task = tokio::spawn(async move {
        let pending = b.accept().await.expect("endpoint is open");
        let r = pending.receiver().await;
        b.close().await;
        r.is_err()
    });
    let _ = a.connect_clip(addr).await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(10), b_task).await??,
        "a text receiver must refuse a clip-sync connection"
    );
    a.close().await;
    Ok(())
}

#[tokio::test]
async fn password_only_goes_to_a_peer_that_accepts_them() -> anyhow::Result<()> {
    let b = Node::bind(false).await?;
    let a = Node::bind(false).await?;
    let addr = b.addr();
    let b_task = tokio::spawn(async move {
        let pending = b.accept().await.expect("endpoint is open");
        let (mut tx, mut rx) = pending.clip_channel().await?;
        tx.announce(false).await?;
        let first = rx.recv().await?;
        tx.announce(true).await?;
        let second = rx.recv().await?;
        anyhow::Ok((b, tx, first, second))
    });
    let (mut tx, mut rx) = a.connect_clip(addr).await?;
    tx.announce(false).await?;
    // B has not said yes: the password is refused before anything is sent.
    assert!(tx.send_clip("hunter2", true).await.is_err());
    tx.send("plain").await?;
    // Wait until B's "yes" arrives (the reader sees it on the next recv).
    let waiting = tokio::spawn(async move {
        let r = rx.recv().await;
        (rx, r)
    });
    for _ in 0..50 {
        if tx.peer_accepts_passwords() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(tx.peer_accepts_passwords());
    tx.send_clip("pw", true).await?;
    let (b, b_tx, first, second) = b_task.await??;
    waiting.abort();
    assert_eq!(
        first.map(|c| (c.text, c.sensitive)),
        Some(("plain".into(), false))
    );
    assert_eq!(
        second.map(|c| (c.text, c.sensitive)),
        Some(("pw".into(), true))
    );
    tx.close();
    b_tx.close();
    a.close().await;
    b.close().await;
    Ok(())
}
