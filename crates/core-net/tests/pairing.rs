use std::sync::{Arc, Mutex};
use std::time::Duration;

use core_net::{Node, PairStore, Paired, Receipt};

const LIMIT: Duration = Duration::from_secs(20);

/// Records what pairing stored; can be told to fail.
#[derive(Default)]
struct Store {
    saved: Mutex<Vec<String>>,
    undone: Mutex<Vec<String>>,
    /// Saves marked final (`keep`): the other side confirmed.
    finals: Mutex<Vec<String>>,
    fail: bool,
}

impl PairStore for Store {
    fn save(&self, peer: &Paired) -> anyhow::Result<Receipt> {
        if self.fail {
            anyhow::bail!("disk full");
        }
        self.saved.lock().unwrap().push(peer.name.clone());
        Ok(0)
    }
    fn undo(&self, peer: &Paired, _: Receipt) {
        self.undone.lock().unwrap().push(peer.name.clone());
    }
    fn keep(&self, peer: &Paired, _: Receipt) {
        self.finals.lock().unwrap().push(peer.name.clone());
    }
}

impl Store {
    fn failing() -> Self {
        Self {
            fail: true,
            ..Self::default()
        }
    }
    /// Names stored and not taken back.
    fn kept(&self) -> Vec<String> {
        let undone = self.undone.lock().unwrap();
        self.saved
            .lock()
            .unwrap()
            .iter()
            .filter(|n| !undone.contains(n))
            .cloned()
            .collect()
    }
}

struct Outcome {
    joined: anyhow::Result<Paired>,
    hosted: anyhow::Result<Paired>,
    guesses: usize,
    a_id: String,
    b_id: String,
}

/// Runs one pairing: B shows `host_pin`, A types `join_pin`.
async fn pair(
    host_pin: &'static str,
    join_pin: &'static str,
    host_store: Arc<Store>,
    join_store: &Store,
) -> anyhow::Result<Outcome> {
    let b = Node::bind(false).await?;
    let a = Node::bind(false).await?;
    let (a_id, b_id) = (a.id(), b.id());
    let addr = b.addr();
    let host = tokio::spawn(async move {
        let pending = b.accept().await.expect("endpoint is open");
        let conn = pending.accept().await.expect("handshake");
        let mut guesses = 0;
        let r = b
            .pair_host(
                conn,
                host_pin,
                "Windows PC",
                || {
                    guesses += 1;
                    true
                },
                &*host_store,
            )
            .await;
        b.close().await;
        (r, guesses)
    });
    let joined = a.pair_join(addr, join_pin, "MacBook", join_store).await;
    let (hosted, guesses) = tokio::time::timeout(LIMIT, host).await??;
    a.close().await;
    Ok(Outcome {
        joined,
        hosted,
        guesses,
        a_id,
        b_id,
    })
}

#[tokio::test]
async fn same_code_pairs_swaps_names_and_both_store() -> anyhow::Result<()> {
    let host_store = Arc::new(Store::default());
    let join_store = Store::default();
    let o = pair("482913", "482913", host_store.clone(), &join_store).await?;
    let joined = o.joined?;
    let hosted = o.hosted?;
    assert_eq!(joined.id.to_string(), o.b_id);
    assert_eq!(joined.name, "Windows PC");
    assert_eq!(hosted.id.to_string(), o.a_id);
    assert_eq!(hosted.name, "MacBook");
    assert_eq!(o.guesses, 1);
    assert_eq!(host_store.kept(), ["MacBook"]);
    assert_eq!(join_store.kept(), ["Windows PC"]);
    // Both marked their save final only at the end (provisional until then).
    assert_eq!(*host_store.finals.lock().unwrap(), ["MacBook"]);
    assert_eq!(*join_store.finals.lock().unwrap(), ["Windows PC"]);
    Ok(())
}

#[tokio::test]
async fn wrong_code_fails_on_both_sides_and_stores_nothing() -> anyhow::Result<()> {
    let host_store = Arc::new(Store::default());
    let join_store = Store::default();
    let o = pair("482913", "482914", host_store.clone(), &join_store).await?;
    let err = format!("{:#}", o.joined.expect_err("joiner must fail"));
    assert!(err.contains("wrong pairing code"), "{err}");
    assert!(o.hosted.is_err(), "host must not trust a wrong code");
    assert_eq!(o.guesses, 1, "a wrong code is one guess");
    assert!(host_store.saved.lock().unwrap().is_empty());
    assert!(join_store.saved.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn joiner_that_cannot_store_makes_the_host_take_it_back() -> anyhow::Result<()> {
    let host_store = Arc::new(Store::default());
    let join_store = Store::failing();
    let o = pair("111222", "111222", host_store.clone(), &join_store).await?;
    assert!(o.joined.is_err());
    let err = format!("{:#}", o.hosted.expect_err("host must fail"));
    assert!(err.contains("did not save"), "{err}");
    assert!(
        host_store.kept().is_empty(),
        "host keeps nothing the joiner did not confirm"
    );
    assert!(host_store.finals.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn host_that_cannot_store_means_the_joiner_stores_nothing() -> anyhow::Result<()> {
    let host_store = Arc::new(Store::failing());
    let join_store = Store::default();
    let o = pair("333444", "333444", host_store, &join_store).await?;
    let err = format!("{:#}", o.joined.expect_err("joiner must fail"));
    assert!(err.contains("could not save"), "{err}");
    assert!(o.hosted.is_err());
    assert!(
        join_store.saved.lock().unwrap().is_empty(),
        "joiner stores only after the host confirmed"
    );
    Ok(())
}

/// A store that takes its time (the joiner's disk is slow).
struct SlowStore(Store);

impl PairStore for SlowStore {
    fn save(&self, peer: &Paired) -> anyhow::Result<Receipt> {
        std::thread::sleep(Duration::from_secs(2));
        self.0.save(peer)
    }
    fn undo(&self, peer: &Paired, r: Receipt) {
        self.0.undo(peer, r)
    }
    fn keep(&self, peer: &Paired, r: Receipt) {
        self.0.keep(peer, r)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn host_cancelled_before_the_joiner_confirmed_keeps_nothing() -> anyhow::Result<()> {
    let b = Arc::new(Node::bind(false).await?);
    let a = Node::bind(false).await?;
    let addr = b.addr();
    let host_store = Arc::new(Store::default());
    let (hb, hs) = (b.clone(), host_store.clone());
    let host = tokio::spawn(async move {
        let conn = hb.accept().await.expect("open").accept().await?;
        hb.pair_host(conn, "777888", "PC", || true, &*hs).await
    });
    // The joiner runs on its own task: its slow save blocks that thread only.
    let join_store = Arc::new(SlowStore(Store::default()));
    let js = join_store.clone();
    let joiner = tokio::spawn(async move {
        let r = a.pair_join(addr, "777888", "Mac", &*js).await;
        a.close().await;
        r
    });
    // As soon as the host stored, cancel it (e.g. the user closed the code)
    // while the joiner is still saving.
    tokio::time::timeout(LIMIT, async {
        while host_store.saved.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    host.abort();
    let _ = host.await;
    let joined = tokio::time::timeout(LIMIT, joiner).await??;
    assert_eq!(host_store.saved.lock().unwrap().len(), 1);
    assert!(
        host_store.kept().is_empty(),
        "a cancelled host must take back what the joiner never confirmed"
    );
    assert!(host_store.finals.lock().unwrap().is_empty());
    assert!(join_store.0.finals.lock().unwrap().is_empty());
    // The joiner reports failure and does not keep the host either (Fable, 2d.3).
    assert!(joined.is_err(), "the joiner must not report success");
    assert_eq!(join_store.0.saved.lock().unwrap().len(), 1);
    assert!(
        join_store.0.kept().is_empty(),
        "a joiner whose host went away must take back its own save"
    );
    b.close().await;
    Ok(())
}

/// A host store whose `keep` takes its time, so the host closes late.
struct SlowKeep(Store);

impl PairStore for SlowKeep {
    fn save(&self, peer: &Paired) -> anyhow::Result<Receipt> {
        self.0.save(peer)
    }
    fn undo(&self, peer: &Paired, r: Receipt) {
        self.0.undo(peer, r)
    }
    fn keep(&self, peer: &Paired, r: Receipt) {
        std::thread::sleep(Duration::from_secs(3));
        self.0.keep(peer, r)
    }
}

/// Astra, 2d.3 review: a joiner cancelled after its save (while it waits for
/// the host to close) must still end the save - kept, as on silence - and
/// never leave it provisional (not trusted for sync until a restart).
#[tokio::test(flavor = "multi_thread")]
async fn joiner_cancelled_after_its_save_does_not_stay_provisional() -> anyhow::Result<()> {
    let b = Arc::new(Node::bind(false).await?);
    let a = Arc::new(Node::bind(false).await?);
    let addr = b.addr();
    let host_store = Arc::new(SlowKeep(Store::default()));
    let (hb, hs) = (b.clone(), host_store.clone());
    let host = tokio::spawn(async move {
        let conn = hb.accept().await.expect("open").accept().await?;
        hb.pair_host(conn, "112233", "PC", || true, &*hs).await
    });
    let join_store = Arc::new(Store::default());
    let (ja, js) = (a.clone(), join_store.clone());
    let joiner = tokio::spawn(async move { ja.pair_join(addr, "112233", "Mac", &*js).await });
    tokio::time::timeout(LIMIT, async {
        while join_store.saved.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    // Our `saved` went out; the host is still busy keeping. Cancel the join.
    tokio::time::sleep(Duration::from_millis(300)).await;
    joiner.abort();
    let _ = joiner.await;
    assert_eq!(
        *join_store.finals.lock().unwrap(),
        ["PC"],
        "a cancelled joiner must end its save, not leave it provisional"
    );
    assert!(join_store.undone.lock().unwrap().is_empty());
    let _ = tokio::time::timeout(LIMIT, host).await?;
    a.close().await;
    b.close().await;
    Ok(())
}

#[tokio::test]
async fn no_guess_left_means_no_answer() -> anyhow::Result<()> {
    let b = Node::bind(false).await?;
    let a = Node::bind(false).await?;
    let addr = b.addr();
    let host_store = Store::default();
    let host = async {
        let conn = b.accept().await.expect("open").accept().await?;
        b.pair_host(conn, "555666", "PC", || false, &host_store)
            .await
    };
    let join_store = Store::default();
    let (hosted, joined) = tokio::join!(host, a.pair_join(addr, "555666", "Mac", &join_store));
    let err = format!("{:#}", hosted.expect_err("no guesses left"));
    assert!(err.contains("too many failed attempts"), "{err}");
    let err = format!("{:#}", joined.expect_err("joiner gets no answer"));
    assert!(!err.contains("wrong pairing code"), "{err}");
    assert!(host_store.saved.lock().unwrap().is_empty());
    assert!(join_store.saved.lock().unwrap().is_empty());
    a.close().await;
    b.close().await;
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
    // The refusal can arrive while A is still greeting (connect_clip then
    // says so: `is_refusal`), or once the channel is up.
    match a.connect_clip(addr).await {
        Err(e) => assert!(core_net::is_refusal(&e), "refused, not {e:#}"),
        Ok((tx, mut rx)) => {
            // The refused side gets no clips, only the end of the connection.
            let got = tokio::time::timeout(LIMIT, rx.recv()).await?;
            assert!(got.is_err() || got.as_ref().is_ok_and(|g| g.is_none()));
            assert!(
                tx.link().was_refused(),
                "A must learn it was refused as unpaired"
            );
        }
    }
    assert!(tokio::time::timeout(LIMIT, b_task).await??);
    a.close().await;
    Ok(())
}
