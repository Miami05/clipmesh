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
