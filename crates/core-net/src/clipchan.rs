//! Two-way clip channel: one QUIC bi-directional stream per connection,
//! carrying framed clipboard text in both directions.

use anyhow::{Context, anyhow, bail};
use iroh::EndpointAddr;
use iroh::endpoint::{Connection, RecvStream, SendStream, VarInt};
use tokio::time::timeout;

use crate::frame;
use crate::node::{CLOSE_OK, HANDSHAKE_TIMEOUT, IO_TIMEOUT, Node, Pending};

/// Application protocol identifier for clipboard sync.
pub const CLIP_ALPN: &[u8] = b"clipmesh/clip/0";

/// First frame the connecting side sends. QUIC only announces a stream on its first
/// write, so this lets the accepting side start without waiting for a real copy.
const HELLO: &str = "clipmesh-clip-hello/0";

/// Sending half of a clip channel.
pub struct ClipTx {
    conn: Connection,
    send: SendStream,
}

/// Receiving half of a clip channel.
pub struct ClipRx {
    recv: RecvStream,
}

impl Node {
    /// Connects to a peer for clipboard sync (bounded).
    pub async fn connect_clip(
        &self,
        addr: impl Into<EndpointAddr>,
    ) -> anyhow::Result<(ClipTx, ClipRx)> {
        let addr = addr.into();
        timeout(HANDSHAKE_TIMEOUT, async {
            let conn = self
                .ep
                .connect(addr, CLIP_ALPN)
                .await
                .context("could not connect to peer")?;
            let (mut send, recv) = conn.open_bi().await.context("could not open stream")?;
            send.write_all(&frame::encode(HELLO)?)
                .await
                .context("could not greet peer")?;
            anyhow::Ok((ClipTx { conn, send }, ClipRx { recv }))
        })
        .await
        .map_err(|_| anyhow!("connecting timed out after {HANDSHAKE_TIMEOUT:?}"))?
    }
}

impl Pending {
    /// Completes an incoming clipboard-sync connection (bounded).
    pub async fn clip_channel(self) -> anyhow::Result<(ClipTx, ClipRx)> {
        timeout(HANDSHAKE_TIMEOUT, async {
            let conn = self.incoming.await.context("incoming connection failed")?;
            if conn.alpn() != CLIP_ALPN {
                bail!("peer did not ask for clipboard sync");
            }
            let (send, mut recv) = conn.accept_bi().await.context("peer opened no stream")?;
            match frame::read_frame(&mut recv).await? {
                Some(h) if h == HELLO => {}
                _ => bail!("peer sent an unexpected greeting"),
            }
            anyhow::Ok((ClipTx { conn, send }, ClipRx { recv }))
        })
        .await
        .map_err(|_| anyhow!("handshake timed out after {HANDSHAKE_TIMEOUT:?}"))?
    }
}

impl ClipTx {
    /// Who is on the other end (their connection code).
    pub fn peer(&self) -> String {
        self.conn.remote_id().to_string()
    }

    /// Sends one clip (bounded).
    pub async fn send(&mut self, text: &str) -> anyhow::Result<()> {
        let bytes = frame::encode(text)?;
        timeout(IO_TIMEOUT, self.send.write_all(&bytes))
            .await
            .map_err(|_| anyhow!("send timed out after {IO_TIMEOUT:?}"))?
            .context("send failed")?;
        Ok(())
    }

    /// Ends the channel and the connection.
    pub fn close(mut self) {
        let _ = self.send.finish();
        self.conn.close(VarInt::from_u32(CLOSE_OK), b"bye");
    }
}

impl ClipRx {
    /// Next clip from the peer; `None` when the peer finished its stream.
    /// An error means the connection broke (or the peer sent a bad frame).
    /// Not cancel-safe: drive it from its own task.
    pub async fn recv(&mut self) -> anyhow::Result<Option<String>> {
        frame::read_frame(&mut self.recv).await
    }
}
