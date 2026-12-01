use core_net::Node;

#[tokio::test]
async fn lines_arrive_in_order() -> anyhow::Result<()> {
    let receiver = Node::bind(false).await?;
    let sender = Node::bind(false).await?;
    let addr = receiver.addr();

    let send_task = tokio::spawn(async move {
        let mut tx = sender.connect(addr).await?;
        for line in ["hello", "wörld", ""] {
            tx.send(line).await?;
        }
        tx.finish().await?;
        sender.close().await;
        anyhow::Ok(())
    });

    let pending = receiver.accept().await.expect("endpoint is open");
    let mut rx = pending.receiver().await?;
    let mut got = Vec::new();
    while let Some(line) = rx.next().await? {
        got.push(line);
    }
    send_task.await??;
    receiver.close().await;
    assert_eq!(got, ["hello", "wörld", ""]);
    Ok(())
}

#[tokio::test]
async fn finish_fails_if_receiver_drops_without_confirming() -> anyhow::Result<()> {
    let receiver = Node::bind(false).await?;
    let sender = Node::bind(false).await?;
    let addr = receiver.addr();

    let recv_task = tokio::spawn(async move {
        let pending = receiver.accept().await.expect("endpoint is open");
        let mut rx = pending.receiver().await?;
        let _first = rx.next().await?;
        drop(rx); // crash-like: no clean "done" confirmation
        receiver.close().await;
        anyhow::Ok(())
    });

    let mut tx = sender.connect(addr).await?;
    tx.send("one").await?;
    let result = tx.finish().await;
    recv_task.await??;
    sender.close().await;
    assert!(
        result.is_err(),
        "a dropped receiver must not count as confirmed delivery"
    );
    Ok(())
}
