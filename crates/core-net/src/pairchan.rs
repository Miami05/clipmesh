//! Pairing channel: two devices check they typed the same 6-digit code (SPAKE2 in
//! `core-crypto`) and swap device names. Afterwards each stores the other as trusted.
//!
//! Order (J = joining device, H = device showing the code):
//! 1. both send their SPAKE2 message and read the other's
//! 2. J sends its confirmation; H checks it (wrong → H sends `wrong-code`, ends)
//! 3. H sends its confirmation; J checks it
//! 4. J sends its name, H reads it, H sends its name, J reads it
//! 5. J closes; H waits for that close

use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use core_crypto::pairing::{Pairing, from_hex, to_hex};
use iroh::endpoint::{Connection, RecvStream, SendStream, VarInt};
use iroh::{EndpointAddr, EndpointId};
use tokio::time::timeout;

use crate::frame;
use crate::node::{CLOSE_OK, Node, Pending};

/// Application protocol identifier for pairing.
pub const PAIR_ALPN: &[u8] = b"clipmesh/pair/0";

/// Max time for one whole pairing exchange.
pub const PAIR_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest device name kept (in characters).
pub const MAX_NAME: usize = 64;

const WRONG_CODE: &str = "wrong-code";

/// The device on the other end of a successful pairing.
#[derive(Debug, Clone)]
pub struct Paired {
    /// Its device key (connection code).
    pub id: EndpointId,
    /// The name it gave itself, cleaned up for display.
    pub name: String,
}

impl Node {
    /// Pairs with the device at `addr`, which must be showing `pin` (bounded).
    pub async fn pair_join(
        &self,
        addr: impl Into<EndpointAddr>,
        pin: &str,
        my_name: &str,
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
            let result = exchange(&conn, &mut send, &mut recv, my_id, pin, my_name, true).await;
            // Joiner closes in every case; on success H has everything it needs.
            conn.close(VarInt::from_u32(CLOSE_OK), b"done");
            result
        })
        .await
        .map_err(|_| anyhow!("pairing timed out after {PAIR_TIMEOUT:?}"))?
    }

    /// Answers an incoming pairing attempt with `pin` (bounded). `Err` if the other
    /// device used a different code or broke off.
    pub async fn pair_host(
        &self,
        pending: Pending,
        pin: &str,
        my_name: &str,
    ) -> anyhow::Result<Paired> {
        let my_id = self.endpoint_id();
        timeout(PAIR_TIMEOUT, async {
            let conn = pending
                .incoming
                .await
                .context("incoming connection failed")?;
            if conn.alpn() != PAIR_ALPN {
                bail!("not a pairing request");
            }
            let (mut send, mut recv) = conn.accept_bi().await.context("peer opened no stream")?;
            let result = exchange(&conn, &mut send, &mut recv, my_id, pin, my_name, false).await;
            // Let the joiner read our last frame and close first.
            let _ = send.finish();
            let _ = timeout(Duration::from_secs(5), conn.closed()).await;
            result
        })
        .await
        .map_err(|_| anyhow!("pairing timed out after {PAIR_TIMEOUT:?}"))?
    }
}

async fn exchange(
    conn: &Connection,
    send: &mut SendStream,
    recv: &mut RecvStream,
    my_id: EndpointId,
    pin: &str,
    my_name: &str,
    joiner: bool,
) -> anyhow::Result<Paired> {
    let peer = conn.remote_id();
    let (state, msg) = Pairing::start(pin, *my_id.as_bytes(), *peer.as_bytes());
    write(send, &to_hex(&msg)).await?;
    let peer_msg = from_hex(&read(recv).await?).ok_or_else(|| anyhow!("bad pairing message"))?;
    let confirm = state.finish(&peer_msg)?;

    if joiner {
        write(send, &confirm.mine_hex()).await?;
        let theirs = read(recv).await?;
        if theirs == WRONG_CODE || !confirm.check(&theirs) {
            bail!("wrong pairing code");
        }
        write(send, &clean_name(my_name)).await?;
        let name = clean_name(&read(recv).await?);
        Ok(Paired { id: peer, name })
    } else {
        let theirs = read(recv).await?;
        if !confirm.check(&theirs) {
            write(send, WRONG_CODE).await?;
            bail!("the other device typed a wrong pairing code");
        }
        write(send, &confirm.mine_hex()).await?;
        let name = clean_name(&read(recv).await?);
        write(send, &clean_name(my_name)).await?;
        Ok(Paired { id: peer, name })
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
