//! Pairing channel: two devices check they typed the same 6-digit code (SPAKE2 in
//! `core-crypto`), swap device names, and store each other as trusted only once
//! the other side said it stored too.
//!
//! Order (J = joining device, H = device showing the code):
//! 1. both send their SPAKE2 message and read the other's
//! 2. J sends its confirmation; H checks it (wrong → H sends `wrong-code`, ends)
//! 3. H sends its confirmation and its name; J checks the confirmation
//! 4. J sends its name
//! 5. H stores J, then sends `saved` (or `failed`)
//! 6. J stores H only after H's `saved`, then sends `saved` (or `failed`)
//! 7. H closes (`CLOSE_OK`); if J's `saved` never came, H takes its entry back.
//!    If H closes any other way (cancelled, quit), J takes its entry back too.
//!
//! Between its save and the end (H: J's `saved`; J: H's close) an entry is
//! provisional: [`PairStore::keep`] marks it final. Stores must not trust a
//! provisional entry for sync, so an attempt that is taken back never synced.
//!
//! One case is left, as in any two-party handshake: J stored, but its last
//! `saved` was lost on the way. Then only J lists H, and their sync is refused
//! ("pair again"). Never the reverse: a device trusted although the other side
//! never got that far.
//!
//! `/1`: steps 5–7 are new (`/0` stored on both sides without asking).

use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use core_crypto::pairing::{Pairing, from_hex, to_hex};
use iroh::endpoint::{
    ApplicationClose, Connection, ConnectionError, RecvStream, SendStream, VarInt,
};
use iroh::{EndpointAddr, EndpointId};
use tokio::time::timeout;

use crate::frame;
use crate::node::{Accepted, CLOSE_OK, Node};

/// Application protocol identifier for pairing.
pub const PAIR_ALPN: &[u8] = b"clipmesh/pair/1";

/// Max time for one whole pairing exchange.
pub const PAIR_TIMEOUT: Duration = Duration::from_secs(30);

/// Max time from the handshake until the joiner's confirmation (its one guess
/// at the code) has arrived. An attempt that stalls before that has not guessed:
/// it is dropped after this time and costs nothing.
pub const GUESS_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest device name kept (in characters).
pub const MAX_NAME: usize = 64;

const WRONG_CODE: &str = "wrong-code";
const SAVED: &str = "saved";
const FAILED: &str = "failed";

/// The device on the other end of a successful pairing.
#[derive(Debug, Clone)]
pub struct Paired {
    /// Its device key (connection code).
    pub id: EndpointId,
    /// The name it gave itself, cleaned up for display.
    pub name: String,
}

/// Where a pairing is stored. Called at most once per attempt, at the step the
/// protocol allows it (see the module docs).
pub trait PairStore {
    /// Stores `peer` as paired. The receipt names this save for its
    /// [`PairStore::keep`] or [`PairStore::undo`], so a store can tell saves
    /// of the same device apart (e.g. across a forget in between).
    fn save(&self, peer: &Paired) -> anyhow::Result<Receipt>;
    /// Takes back the save with `receipt`: the other device did not confirm
    /// that it stored us too. Must restore what was there before (a device
    /// that was already paired stays paired).
    fn undo(&self, peer: &Paired, receipt: Receipt);
    /// The pairing of the save with `receipt` is final: the other device
    /// confirmed it stored us too. Until then (or an [`PairStore::undo`]) the
    /// entry must not be trusted for anything else, e.g. clipboard sync.
    fn keep(&self, _peer: &Paired, _receipt: Receipt) {}
}

/// Names one [`PairStore::save`] (its meaning is up to the store).
pub type Receipt = u64;

impl Node {
    /// Pairs with the device at `addr`, which must be showing `pin` (bounded).
    /// `store` is called only after the other device said it stored us.
    pub async fn pair_join(
        &self,
        addr: impl Into<EndpointAddr>,
        pin: &str,
        my_name: &str,
        store: &impl PairStore,
    ) -> anyhow::Result<Paired> {
        let addr = addr.into();
        let my_id = self.endpoint_id();
        timeout(PAIR_TIMEOUT, async {
            let conn = self
                .ep
                .connect(addr, PAIR_ALPN)
                .await
                .context("could not reach the other device")?;
            let (mut send, mut recv) = conn.open_bi().await.context("could not open stream")?;
            let result =
                join_exchange(&conn, &mut send, &mut recv, my_id, pin, my_name, store).await;
            conn.close(VarInt::from_u32(CLOSE_OK), b"done");
            result
        })
        .await
        .map_err(|_| anyhow!("pairing timed out after {PAIR_TIMEOUT:?}"))?
    }

    /// Answers an incoming pairing attempt with `pin` (bounded). `Err` if the other
    /// device used a different code, broke off, or did not confirm it stored us.
    ///
    /// `reserve_guess` is called once the joiner's confirmation (its one guess at
    /// the code) has fully arrived, before it is checked: return `false` when no
    /// guesses are left, and the attempt ends unanswered. An attempt that never
    /// gets that far has not guessed and does not call it.
    pub async fn pair_host(
        &self,
        conn: Accepted,
        pin: &str,
        my_name: &str,
        reserve_guess: impl FnOnce() -> bool,
        store: &impl PairStore,
    ) -> anyhow::Result<Paired> {
        let my_id = self.endpoint_id();
        let conn = conn.conn;
        if conn.alpn() != PAIR_ALPN {
            bail!("not a pairing request");
        }
        timeout(PAIR_TIMEOUT, async {
            let (mut send, mut recv) = timeout(GUESS_TIMEOUT, conn.accept_bi())
                .await
                .map_err(|_| anyhow!("the other device sent nothing"))?
                .context("peer opened no stream")?;
            let result = host_exchange(
                &conn,
                (&mut send, &mut recv),
                my_id,
                pin,
                my_name,
                reserve_guess,
                store,
            )
            .await;
            let _ = send.finish();
            if result.is_ok() {
                // The joiner waits for this close after its last frame.
                conn.close(VarInt::from_u32(CLOSE_OK), b"done");
            } else {
                // Let the joiner read our last frame and close first.
                let _ = timeout(Duration::from_secs(5), conn.closed()).await;
            }
            result
        })
        .await
        .map_err(|_| anyhow!("pairing timed out after {PAIR_TIMEOUT:?}"))?
    }
}

async fn join_exchange(
    conn: &Connection,
    send: &mut SendStream,
    recv: &mut RecvStream,
    my_id: EndpointId,
    pin: &str,
    my_name: &str,
    store: &impl PairStore,
) -> anyhow::Result<Paired> {
    let peer = conn.remote_id();
    let (state, msg) = Pairing::start(pin, *my_id.as_bytes(), *peer.as_bytes());
    write(send, &to_hex(&msg)).await?;
    let peer_msg = from_hex(&read(recv).await?).ok_or_else(|| anyhow!("bad pairing message"))?;
    let confirm = state.finish(&peer_msg)?;
    write(send, &confirm.mine_hex()).await?;
    let theirs = read(recv).await?;
    if theirs == WRONG_CODE || !confirm.check(&theirs) {
        bail!("wrong pairing code");
    }
    let paired = Paired {
        id: peer,
        name: clean_name(&read(recv).await?),
    };
    write(send, &clean_name(my_name)).await?;
    if read(recv).await? != SAVED {
        bail!("the other device could not save the pairing - try again");
    }
    let receipt = match store.save(&paired) {
        Ok(r) => r,
        Err(e) => {
            let _ = write(send, FAILED).await;
            return Err(e.context("could not save the pairing"));
        }
    };
    // From here every way out (also this future being dropped: cancelled,
    // replaced by a new pairing) either keeps or takes back the save, so it
    // never stays provisional.
    let mut guard = JoinGuard {
        store,
        paired: Some((paired, receipt)),
        sent: false,
    };
    if let Err(e) = write(send, SAVED).await {
        // H is gone (cancelled, quit) and cannot have read it: H takes its
        // entry back, so we do too (the guard).
        return Err(e.context("the other device stopped pairing - try again"));
    }
    guard.sent = true;
    let _ = send.finish();
    // Wait (bounded) until H has read it and closes, so our own close does not
    // cut the frame off. H closes with CLOSE_OK only after it read our `saved`
    // and kept its entry; any other close from H (cancelled, quit) means it
    // took its entry back. Silence (a lost close) keeps ours: that is the
    // documented "only J lists H" case, never the reverse.
    match timeout(Duration::from_secs(5), conn.closed()).await {
        Ok(ConnectionError::ApplicationClosed(ApplicationClose { error_code, .. }))
            if error_code != VarInt::from_u32(CLOSE_OK) =>
        {
            guard.undo();
            bail!("the other device stopped pairing - try again");
        }
        _ => Ok(guard.keep()),
    }
}

/// The joiner's save: taken back if dropped before our `saved` went out,
/// kept (as on silence from H) if dropped after it.
struct JoinGuard<'a, S: PairStore> {
    store: &'a S,
    paired: Option<(Paired, Receipt)>,
    sent: bool,
}

impl<S: PairStore> JoinGuard<'_, S> {
    fn keep(&mut self) -> Paired {
        let (p, r) = self.paired.take().expect("ended once");
        self.store.keep(&p, r);
        p
    }

    fn undo(&mut self) {
        if let Some((p, r)) = self.paired.take() {
            self.store.undo(&p, r);
        }
    }
}

impl<S: PairStore> Drop for JoinGuard<'_, S> {
    fn drop(&mut self) {
        if self.paired.is_none() {
            return;
        }
        if self.sent {
            self.keep();
        } else {
            self.undo();
        }
    }
}

async fn host_exchange(
    conn: &Connection,
    (send, recv): (&mut SendStream, &mut RecvStream),
    my_id: EndpointId,
    pin: &str,
    my_name: &str,
    reserve_guess: impl FnOnce() -> bool,
    store: &impl PairStore,
) -> anyhow::Result<Paired> {
    let peer = conn.remote_id();
    let (state, msg) = Pairing::start(pin, *my_id.as_bytes(), *peer.as_bytes());
    // Until the guess has arrived, a stalled attempt is cut off early.
    let (confirm, theirs) = timeout(GUESS_TIMEOUT, async {
        write(send, &to_hex(&msg)).await?;
        let peer_msg =
            from_hex(&read(recv).await?).ok_or_else(|| anyhow!("bad pairing message"))?;
        let confirm = state.finish(&peer_msg)?;
        let theirs = read(recv).await?;
        anyhow::Ok((confirm, theirs))
    })
    .await
    .map_err(|_| anyhow!("the other device stopped before trying a code"))??;
    if !reserve_guess() {
        bail!("too many failed attempts");
    }
    if !confirm.check(&theirs) {
        write(send, WRONG_CODE).await?;
        bail!("the other device typed a wrong pairing code");
    }
    write(send, &confirm.mine_hex()).await?;
    write(send, &clean_name(my_name)).await?;
    let paired = Paired {
        id: peer,
        name: clean_name(&read(recv).await?),
    };
    let receipt = match store.save(&paired) {
        Ok(r) => r,
        Err(e) => {
            let _ = write(send, FAILED).await;
            return Err(e.context("could not save the pairing"));
        }
    };
    // From here on, every way out except J's "saved" takes the entry back:
    // an error, the timeout, or the attempt being cancelled (dropped).
    let mut guard = Undo {
        store,
        paired: Some((paired, receipt)),
    };
    write(send, SAVED).await?;
    match read(recv).await {
        Ok(answer) if answer == SAVED => Ok(guard.keep()),
        _ => bail!("the other device did not save the pairing - try again"),
    }
}

/// Takes back a host-side save unless [`Undo::keep`] is called.
struct Undo<'a, S: PairStore> {
    store: &'a S,
    paired: Option<(Paired, Receipt)>,
}

impl<S: PairStore> Undo<'_, S> {
    fn keep(&mut self) -> Paired {
        let (p, r) = self.paired.take().expect("kept once");
        self.store.keep(&p, r);
        p
    }
}

impl<S: PairStore> Drop for Undo<'_, S> {
    fn drop(&mut self) {
        if let Some((p, r)) = self.paired.take() {
            self.store.undo(&p, r);
        }
    }
}

async fn write(send: &mut SendStream, text: &str) -> anyhow::Result<()> {
    send.write_all(&frame::encode(text)?)
        .await
        .context("connection lost during pairing")
}

async fn read(recv: &mut RecvStream) -> anyhow::Result<String> {
    frame::read_frame(recv)
        .await?
        .ok_or_else(|| anyhow!("the other device ended pairing"))
}

/// Printable, single-line, at most [`MAX_NAME`] characters; "device" if empty.
pub fn clean_name(name: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME)
        .collect();
    let name = name.trim();
    if name.is_empty() {
        "device".to_owned()
    } else {
        name.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::clean_name;

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("  Mac\u{1b}[2J Book \n"), "Mac[2J Book");
        assert_eq!(clean_name(""), "device");
        assert_eq!(clean_name(&"x".repeat(100)).len(), 64);
    }
}
