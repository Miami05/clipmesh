//! Local-network discovery. Needs multicast on the machine's network, which CI
//! runners do not reliably have: run with  cargo test -p core-net -- --ignored

use std::time::Duration;

use core_net::Node;

#[tokio::test]
#[ignore = "needs multicast on the local network"]
async fn two_devices_see_each_other_and_a_silent_one_stays_hidden() -> anyhow::Result<()> {
    let a = Node::bind(false).await?;
    let b = Node::bind(false).await?;
    let quiet = Node::bind(false).await?;
    let near_a = a.nearby(true)?;
    let near_b = b.nearby(true)?;
    let near_quiet = quiet.nearby(false)?;

    let mut wa = near_a.watch();
    let found = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if wa.borrow_and_update().contains(&b.endpoint_id()) {
                return;
            }
            wa.changed().await.expect("watch open");
        }
    })
    .await;
    assert!(found.is_ok(), "A must see B within 15 s");
    // The quiet one looks but does not announce itself.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!near_a.watch().borrow().contains(&quiet.endpoint_id()));
    assert!(near_quiet.watch().borrow().contains(&a.endpoint_id()));
    assert!(
        !near_b.watch().borrow().contains(&b.endpoint_id()),
        "never itself"
    );

    a.close().await;
    b.close().await;
    quiet.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "needs multicast on the local network; takes ~75 s"]
async fn devices_stay_visible_across_the_one_minute_rebuild() -> anyhow::Result<()> {
    let a = Node::bind(false).await?;
    let b = Node::bind(false).await?;
    let near_a = a.nearby(true)?;
    let _near_b = b.nearby(true)?;
    let mut wa = near_a.watch();
    let mut lost = false;
    let mut seen_once = false;
    let end = tokio::time::Instant::now() + Duration::from_secs(75);
    while tokio::time::Instant::now() < end {
        let here = wa.borrow_and_update().contains(&b.endpoint_id());
        seen_once |= here;
        if seen_once && !here {
            lost = true;
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), wa.changed()).await;
    }
    assert!(seen_once, "A must see B");
    assert!(
        !lost,
        "B must not disappear while both keep running (rebuild at 60 s)"
    );
    a.close().await;
    b.close().await;
    Ok(())
}
