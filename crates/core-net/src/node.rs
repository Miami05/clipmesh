//! A clipmesh peer: an iroh endpoint that sends or receives framed text lines.

use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use iroh::address_lookup::MemoryLookup;
use iroh::endpoint::{
    ApplicationClose, Connection, ConnectionError, Incoming, RecvStream, SendStream, VarInt,
    presets,
};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey};
use tokio::time::timeout;

use crate::frame;

/// Application protocol identifier for the Phase 1 text channel.
pub const ALPN: &[u8] = b"clipmesh/text/0";

/// Max time for a connection handshake plus opening the text stream.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// Max time to write one frame, or for the receiver to confirm the end.
pub const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Max time to reach the relay network at startup.
pub const ONLINE_TIMEOUT: Duration = Duration::from_secs(30);

/// Close code: receiver read everything and the stream ended cleanly.
/// Nonzero on purpose: 0 is what QUIC sends when a connection is merely dropped.
pub(crate) const CLOSE_OK: u32 = 1;
/// Close code: receiver hit an error (bad frame and similar).
const CLOSE_ERROR: u32 = 2;
/// Close code: the other device is not paired with us.
pub(crate) const CLOSE_REFUSED: u32 = 3;
/// Close code: the request cannot be answered now (e.g. a pairing attempt while
/// no code is shown, or too many attempts at once). Not "unknown device".
pub(crate) const CLOSE_BUSY: u32 = 4;

/// A local clipmesh peer.
pub struct Node {
    pub(crate) ep: Endpoint,
    /// Addresses learnt outside the network lookup (see [`Node::add_addr`]).
    known: MemoryLookup,
}

impl Node {
    /// Starts a peer. `relay = false` keeps it to direct connections (used in tests).
    pub async fn bind(relay: bool) -> anyhow::Result<Node> {
        Self::bind_with(None, relay).await
    }

    /// Starts a peer with a fixed device key (`None` = a fresh random one), so the
    /// device keeps the same identity across restarts.
    pub async fn bind_with(key: Option<SecretKey>, relay: bool) -> anyhow::Result<Node> {
        let mut builder = Endpoint::builder(presets::N0).alpns(vec![
            ALPN.to_vec(),
            crate::clipchan::CLIP_ALPN.to_vec(),
            crate::pairchan::PAIR_ALPN.to_vec(),
        ]);
        if let Some(key) = key {
            builder = builder.secret_key(key);
        }
        if !relay {
            builder = builder.relay_mode(RelayMode::Disabled);
        }
        let ep = builder
            .bind()
            .await
            .context("failed to start network endpoint")?;
        let known = MemoryLookup::new();
        ep.address_lookup()
            .context("failed to start network endpoint")?
            .add(known.clone());
        Ok(Node { ep, known })
    }

    /// This peer's connection code (its public key).
    pub fn id(&self) -> String {
        self.ep.id().to_string()
    }

    /// This peer's device key.
    pub fn endpoint_id(&self) -> EndpointId {
        self.ep.id()
    }

    /// Full address (key plus current direct addresses), for direct connections.
    pub fn addr(&self) -> EndpointAddr {
        self.ep.addr()
    }

    /// Waits (bounded) until the peer is reachable through its relay.
    pub async fn online(&self) -> anyhow::Result<()> {
        timeout(ONLINE_TIMEOUT, self.ep.online())
            .await
            .map_err(|_| anyhow!("could not reach the network within {ONLINE_TIMEOUT:?}"))
    }

    /// Remembers where a device can be reached (its direct addresses), for
    /// later connections by device key alone. Used when the address is known
    /// from elsewhere, e.g. a pairing by full address or tests without relay.
    pub fn add_addr(&self, addr: EndpointAddr) {
        self.known.add_endpoint_info(addr);
    }

    /// Waits until the peer is reachable through its relay, however long that takes.
    pub async fn wait_online(&self) {
        self.ep.online().await
    }

    /// Waits for the next incoming connection attempt. `None` means the endpoint shut down.
    pub async fn accept(&self) -> Option<Pending> {
        self.ep.accept().await.map(|incoming| Pending { incoming })
    }

    /// Connects to a peer and opens a text stream to it (bounded).
    pub async fn connect(&self, addr: impl Into<EndpointAddr>) -> anyhow::Result<LineSender> {
        let addr = addr.into();
        let (conn, send) = timeout(HANDSHAKE_TIMEOUT, async {
            let conn = self
                .ep
                .connect(addr, ALPN)
                .await
                .context("could not connect to peer")?;
            let send = conn.open_uni().await.context("could not open stream")?;
            anyhow::Ok((conn, send))
        })
        .await
        .map_err(|_| anyhow!("connecting timed out after {HANDSHAKE_TIMEOUT:?}"))??;
        Ok(LineSender { conn, send })
    }

    /// Shuts the peer down cleanly.
    pub async fn close(&self) {
        self.ep.close().await;
    }
}

/// An incoming connection attempt whose handshake has not finished yet.
pub struct Pending {
    pub(crate) incoming: Incoming,
}

impl Pending {
    /// Completes the handshake (bounded), whatever the peer asked for. The
    /// caller then looks at [`Accepted::alpn`] to decide how to answer.
    pub async fn accept(self) -> anyhow::Result<Accepted> {
        let conn = timeout(HANDSHAKE_TIMEOUT, self.incoming)
            .await
            .map_err(|_| anyhow!("handshake timed out after {HANDSHAKE_TIMEOUT:?}"))?
            .context("incoming connection failed")?;
        Ok(Accepted { conn })
    }

    /// Completes the handshake (bounded) and waits for the text stream.
    ///
    /// Only the handshake has a deadline: QUIC announces a stream on its first write,
    /// so waiting for the stream means waiting for the user to type. Dead peers are
    /// caught by QUIC's idle timeout instead.
    pub async fn receiver(self) -> anyhow::Result<LineReceiver> {
        let conn = timeout(HANDSHAKE_TIMEOUT, self.incoming)
            .await
            .map_err(|_| anyhow!("handshake timed out after {HANDSHAKE_TIMEOUT:?}"))?
            .context("incoming connection failed")?;
        if conn.alpn() != ALPN {
            bail!("peer did not ask for the text channel");
        }
        let recv = conn.accept_uni().await.context("peer opened no stream")?;
        Ok(LineReceiver { conn, recv })
    }
}

/// An incoming connection whose handshake is done; nothing was exchanged yet.
pub struct Accepted {
    pub(crate) conn: Connection,
}

impl Accepted {
    /// The protocol the peer asked for ([`ALPN`], [`crate::CLIP_ALPN`] or
    /// [`crate::PAIR_ALPN`]).
    pub fn alpn(&self) -> &[u8] {
        self.conn.alpn()
    }

    /// The peer's device key.
    pub fn remote_id(&self) -> EndpointId {
        self.conn.remote_id()
    }

    /// Turns the connection away without calling the peer unknown: "not now".
    pub fn turn_away(self, why: &str) {
        self.conn
            .close(VarInt::from_u32(CLOSE_BUSY), why.as_bytes());
    }
}

/// Sending half: one text line per frame.
pub struct LineSender {
    conn: Connection,
    send: SendStream,
}

impl LineSender {
    /// Sends one line (bounded, so a peer that stops reading cannot stall us forever).
    pub async fn send(&mut self, text: &str) -> anyhow::Result<()> {
        let bytes = frame::encode(text)?;
        timeout(IO_TIMEOUT, self.send.write_all(&bytes))
            .await
            .map_err(|_| anyhow!("send timed out after {IO_TIMEOUT:?}"))?
            .context("send failed")?;
        Ok(())
    }

    /// Ends the stream and waits until the receiver confirms it read everything.
    pub async fn finish(mut self) -> anyhow::Result<()> {
        self.send.finish().context("could not finish stream")?;
        let closed = timeout(IO_TIMEOUT, self.conn.closed())
            .await
            .map_err(|_| anyhow!("receiver did not confirm within {IO_TIMEOUT:?}"))?;
        match closed {
            ConnectionError::ApplicationClosed(ApplicationClose { error_code, .. })
                if error_code == VarInt::from_u32(CLOSE_OK) =>
            {
                Ok(())
            }
            other => bail!("receiver did not confirm delivery: {other}"),
        }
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

    /// Next line, or `None` when the sender finished. At the end it closes the
    /// connection and tells the sender whether everything arrived cleanly.
    pub async fn next(&mut self) -> anyhow::Result<Option<String>> {
        let line = frame::read_frame(&mut self.recv).await;
        match &line {
            Ok(Some(_)) => {}
            Ok(None) => self.conn.close(VarInt::from_u32(CLOSE_OK), b"done"),
            Err(_) => self.conn.close(VarInt::from_u32(CLOSE_ERROR), b"bad frame"),
        }
        line
    }
}
