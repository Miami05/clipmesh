use std::time::Duration;

use core_net::Node;

const LIMIT: Duration = Duration::from_secs(20);

type PairResults = (
    anyhow::Result<core_net::Paired>,
    anyhow::Result<core_net::Paired>,
    String,
    String,
);

/// Runs one pairing: B shows `host_pin`, A types `join_pin`.
async fn pair(host_pin: &'static str, join_pin: &'static str) -> anyhow::Result<PairResults> {
    let b = Node::bind(false).await?;
    let a = Node::bind(false).await?;
    let (a_id, b_id) = (a.id(), b.id());
    let addr = b.addr();
    let host = tokio::spawn(async move {
        let pending = b.accept().await.expect("endpoint is open");
        let r = b.pair_host(pending, host_pin, "Windows PC").await;
        b.close().await;
        r
    });
    let joined = a.pair_join(addr, join_pin, "MacBook").await;
    let hosted = tokio::time::timeout(LIMIT, host).await??;
    a.close().await;
    Ok((joined, hosted, a_id, b_id))
}

#[tokio::test]
async fn same_code_pairs_and_swaps_names() -> anyhow::Result<()> {
    let (joined, hosted, a_id, b_id) = pair("482913", "482913").await?;
    let joined = joined?;
    let hosted = hosted?;
    assert_eq!(joined.id.to_string(), b_id);
    assert_eq!(joined.name, "Windows PC");
    assert_eq!(hosted.id.to_string(), a_id);
    assert_eq!(hosted.name, "MacBook");
    Ok(())
}

#[tokio::test]
async fn wrong_code_fails_on_both_sides() -> anyhow::Result<()> {
    let (joined, hosted, _, _) = pair("482913", "482914").await?;
    let err = format!("{:#}", joined.expect_err("joiner must fail"));
    assert!(err.contains("wrong pairing code"), "{err}");
    assert!(hosted.is_err(), "host must not trust a wrong code");
    Ok(())
}

#[tokio::test]
async fn unpaired_device_is_refused_for_sync() -> anyhow::Result<()> {
    let b = Node::bind(false).await?;
    let a = Node::bind(false).await?;
    let addr = b.addr();
    let b_task = tokio::spawn(async move {
        let pending = b.accept().await.expect("endpoint is open");
        let r = pending.clip_channel_from(|_| false).await;
        let refused = matches!(&r, Err(e) if e.to_string().contains("not paired"));
        // Keep the endpoint up until A has seen the refusal.
        tokio::time::sleep(Duration::from_millis(500)).await;
        b.close().await;
        refused
    });
    let (tx, mut rx) = a.connect_clip(addr).await?;
    // The refused side gets no clips, only the end of the connection.
    let got = tokio::time::timeout(LIMIT, rx.recv()).await?;
    assert!(got.is_err() || got.as_ref().is_ok_and(|g| g.is_none()));
    assert!(
        tx.link().was_refused(),
        "A must learn it was refused as unpaired"
    );
    assert!(tokio::time::timeout(LIMIT, b_task).await??);
    a.close().await;
    Ok(())
}
