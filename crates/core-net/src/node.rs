//! A clipmesh peer: an iroh endpoint that sends or receives framed text lines.

use anyhow::{Context, anyhow};
use iroh::endpoint::{Connection, RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointAddr, RelayMode};

use crate::frame;

/// Application protocol identifier for the Phase 1 text channel.
pub const ALPN: &[u8] = b"clipmesh/text/0";

/// A local clipmesh peer.
pub struct Node {
    ep: Endpoint,
}

impl Node {
    /// Starts a peer. `relay = false` keeps it to direct connections (used in tests).
    pub async fn bind(relay: bool) -> anyhow::Result<Node> {
        let mut builder = Endpoint::builder(presets::N0).alpns(vec![ALPN.to_vec()]);
        if !relay {
            builder = builder.relay_mode(RelayMode::Disabled);
        }
        let ep = builder
            .bind()
            .await
            .context("failed to start network endpoint")?;
        Ok(Node { ep })
    }

    /// This peer's connection code (its public key).
    pub fn id(&self) -> String {
        self.ep.id().to_string()
    }

    /// Full address (key + current direct addresses), for direct connections.
    pub fn addr(&self) -> EndpointAddr {
        self.ep.addr()
    }

    /// Waits until the peer is reachable through its relay (needed before sharing the code).
    pub async fn online(&self) {
        self.ep.online().await;
    }

    /// Waits for the next incoming connection and its text stream.
    pub async fn accept(&self) -> anyhow::Result<LineReceiver> {
        let incoming = self
            .ep
            .accept()
            .await
            .ok_or_else(|| anyhow!("endpoint closed"))?;
        let conn = incoming.await.context("incoming connection failed")?;
        let recv = conn.accept_uni().await.context("peer opened no stream")?;
        Ok(LineReceiver { conn, recv })
    }

    /// Connects to a peer and opens a text stream to it.
    pub async fn connect(&self, addr: impl Into<EndpointAddr>) -> anyhow::Result<LineSender> {
        let conn = self
            .ep
            .connect(addr, ALPN)
            .await
            .context("could not connect to peer")?;
        let send = conn.open_uni().await.context("could not open stream")?;
        Ok(LineSender { conn, send })
    }

    /// Shuts the peer down cleanly.
    pub async fn close(self) {
        self.ep.close().await;
    }
}

/// Sending half: one text line per frame.
pub struct LineSender {
    conn: Connection,
    send: SendStream,
}

impl LineSender {
    /// Sends one line.
    pub async fn send(&mut self, text: &str) -> anyhow::Result<()> {
        let bytes = frame::encode(text)?;
        self.send.write_all(&bytes).await.context("send failed")?;
        Ok(())
    }

    /// Ends the stream and waits until the receiver has read everything and closed.
    pub async fn finish(mut self) -> anyhow::Result<()> {
        self.send.finish().context("could not finish stream")?;
        self.conn.closed().await;
        Ok(())
    }
}

/// Receiving half.
pub struct LineReceiver {
    conn: Connection,
    recv: RecvStream,
}

impl LineReceiver {
    /// Who is sending (their connection code).
    pub fn peer(&self) -> String {
        self.conn.remote_id().to_string()
    }

    /// Next line, or `None` when the sender finished. Closes the connection at the end.
    pub async fn next(&mut self) -> anyhow::Result<Option<String>> {
        let line = frame::read_frame(&mut self.recv).await;
        if !matches!(line, Ok(Some(_))) {
            self.conn.close(0u32.into(), b"done");
        }
        line
    }
}
