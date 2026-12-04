//! Two-way clip channel: one QUIC bi-directional stream per connection,
//! carrying framed clipboard text in both directions.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use anyhow::{Context, anyhow, bail};
use iroh::endpoint::{Connection, RecvStream, SendStream, VarInt};
use iroh::{EndpointAddr, EndpointId};
use tokio::time::timeout;

use crate::frame;
use crate::node::{
    Accepted, CLOSE_OK, CLOSE_REFUSED, HANDSHAKE_TIMEOUT, IO_TIMEOUT, Node, Pending,
};

/// Application protocol identifier for clipboard sync.
/// `/1`: every clip carries a kind tag (normal text or password).
pub const CLIP_ALPN: &[u8] = b"clipmesh/clip/1";

/// First frame the connecting side sends. QUIC only announces a stream on its first
/// write, so this lets the accepting side start without waiting for a real copy.
const HELLO: &str = "clipmesh-clip-hello/1";

/// Kind tags: the first character of every clip frame.
const KIND_TEXT: char = 't';
const KIND_PASSWORD: char = 'p';
/// Settings frame: `a1` = "I accept passwords", `a0` = "I do not".
const KIND_ACCEPTS: char = 'a';

/// What the peer said about passwords.
const PEER_UNKNOWN: u8 = 0;
const PEER_NO: u8 = 1;
const PEER_YES: u8 = 2;

/// The largest clip text that fits in one frame (after its kind tag).
pub const MAX_CLIP: usize = crate::frame::MAX_FRAME - 1;

/// One clip received from the peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clip {
    pub text: String,
    /// Copied from a password manager on the other device.
    pub sensitive: bool,
}

/// Sending half of a clip channel.
pub struct ClipTx {
    conn: Connection,
    send: SendStream,
    /// Set by the receiving half when the peer says it accepts passwords.
    peer_accepts: Arc<AtomicU8>,
    /// The peer refused us as not paired (kept: our own close replaces the
    /// connection's close reason).
    refused: Arc<AtomicBool>,
}

/// A handle to a clip connection, kept to learn how it ended.
#[derive(Clone)]
pub struct ClipLink {
    conn: Connection,
    peer_accepts: Arc<AtomicU8>,
    refused: Arc<AtomicBool>,
}

impl ClipLink {
    /// True once the other device has said anything about passwords - i.e. it
    /// really runs a session with us (and did not merely let the connection in).
    pub fn answered(&self) -> bool {
        self.peer_accepts.load(Ordering::SeqCst) != PEER_UNKNOWN
    }

    /// What the other device said about passwords: `None` until it answered,
    /// then whether it accepts them (follows its live announcements).
    pub fn peer_passwords(&self) -> Option<bool> {
        match self.peer_accepts.load(Ordering::SeqCst) {
            PEER_YES => Some(true),
            PEER_NO => Some(false),
            _ => None,
        }
    }

    /// True if the other device closed the connection because we are not
    /// paired. Also after [`ClipTx::close`]: closing it ourselves afterwards
    /// does not hide the refusal.
    pub fn was_refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst) || closed_as_refused(&self.conn)
    }
}

fn closed_as_refused(conn: &Connection) -> bool {
    matches!(
        conn.close_reason(),
        Some(iroh::endpoint::ConnectionError::ApplicationClosed(c))
            if c.error_code == VarInt::from_u32(CLOSE_REFUSED)
    )
}

/// A dial was refused because the other device does not know us any more
/// (it forgot this device): the two must pair again. See [`is_refusal`].
#[derive(Debug)]
pub struct RefusedByPeer;

impl std::fmt::Display for RefusedByPeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the other device refused us as not paired")
    }
}

impl std::error::Error for RefusedByPeer {}

/// True if `e` (from [`Node::connect_clip`]) says the other device refused us
/// as not paired, as opposed to being unreachable or busy.
pub fn is_refusal(e: &anyhow::Error) -> bool {
    e.downcast_ref::<RefusedByPeer>().is_some()
}

/// Receiving half of a clip channel.
pub struct ClipRx {
    recv: RecvStream,
    peer_accepts: Arc<AtomicU8>,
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
            let greet = async {
                let (mut send, recv) = conn.open_bi().await.context("could not open stream")?;
                send.write_all(&frame::encode(HELLO)?)
                    .await
                    .context("could not greet peer")?;
                anyhow::Ok((send, recv))
            };
            match greet.await {
                Ok((send, recv)) => Ok(halves(conn, send, recv)),
                // Refused while we were still greeting: say so, so the caller
                // counts it like a refusal during the session.
                Err(_) if closed_as_refused(&conn) => Err(anyhow::Error::new(RefusedByPeer)),
                Err(e) => Err(e),
            }
        })
        .await
        .map_err(|_| anyhow!("connecting timed out after {HANDSHAKE_TIMEOUT:?}"))?
    }
}

impl Pending {
    /// Completes an incoming clipboard-sync connection from any device (bounded).
    pub async fn clip_channel(self) -> anyhow::Result<(ClipTx, ClipRx)> {
        self.clip_channel_from(|_| true).await
    }

    /// Completes an incoming clipboard-sync connection, but only from a device for
    /// which `allow` returns true; others are closed before any clip is exchanged.
    pub async fn clip_channel_from(
        self,
        allow: impl Fn(&EndpointId) -> bool,
    ) -> anyhow::Result<(ClipTx, ClipRx)> {
        timeout(HANDSHAKE_TIMEOUT, async {
            let conn = self.incoming.await.context("incoming connection failed")?;
            Accepted { conn }.clip_channel_from(allow).await
        })
        .await
        .map_err(|_| anyhow!("handshake timed out after {HANDSHAKE_TIMEOUT:?}"))?
    }
}

impl Accepted {
    /// Like [`Pending::clip_channel_from`], for a connection whose handshake is
    /// already done (bounded: the greeting must arrive in time).
    pub async fn clip_channel_from(
        self,
        allow: impl Fn(&EndpointId) -> bool,
    ) -> anyhow::Result<(ClipTx, ClipRx)> {
        let conn = self.conn;
        timeout(HANDSHAKE_TIMEOUT, async {
            if conn.alpn() != CLIP_ALPN {
                bail!("peer did not ask for clipboard sync");
            }
            let peer = conn.remote_id();
            if !allow(&peer) {
                conn.close(VarInt::from_u32(CLOSE_REFUSED), b"not paired");
                bail!("refused a device that is not paired: {peer}");
            }
            let (send, mut recv) = conn.accept_bi().await.context("peer opened no stream")?;
            match frame::read_frame(&mut recv).await? {
                Some(h) if h == HELLO => {}
                _ => bail!("peer sent an unexpected greeting"),
            }
            anyhow::Ok(halves(conn, send, recv))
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

    /// The other end's device key.
    pub fn peer_id(&self) -> EndpointId {
        self.conn.remote_id()
    }

    /// A handle that outlives this sender, to ask how the connection ended.
    pub fn link(&self) -> ClipLink {
        ClipLink {
            conn: self.conn.clone(),
            peer_accepts: self.peer_accepts.clone(),
            refused: self.refused.clone(),
        }
    }

    /// Sends one normal clip (bounded).
    pub async fn send(&mut self, text: &str) -> anyhow::Result<()> {
        self.send_clip(text, false).await
    }

    /// Tells the peer whether this device accepts passwords. Until the peer has
    /// said yes, [`ClipTx::send_clip`] refuses to send it one.
    pub async fn announce(&mut self, accept_passwords: bool) -> anyhow::Result<()> {
        let flag = if accept_passwords { '1' } else { '0' };
        self.write(&format!("{KIND_ACCEPTS}{flag}")).await
    }

    /// True once the peer announced that it accepts passwords.
    pub fn peer_accepts_passwords(&self) -> bool {
        self.peer_accepts.load(Ordering::SeqCst) == PEER_YES
    }

    /// True once the peer said whether it accepts passwords (yes or no).
    pub fn peer_answered(&self) -> bool {
        self.peer_accepts.load(Ordering::SeqCst) != PEER_UNKNOWN
    }

    /// Sends one clip; `sensitive` marks it as a password (bounded). A password is
    /// refused (error, nothing sent) unless the peer said it accepts passwords.
    pub async fn send_clip(&mut self, text: &str, sensitive: bool) -> anyhow::Result<()> {
        if sensitive && !self.peer_accepts_passwords() {
            bail!("the other device does not accept passwords");
        }
        let kind = if sensitive { KIND_PASSWORD } else { KIND_TEXT };
        self.write(&format!("{kind}{text}")).await
    }

    async fn write(&mut self, frame_text: &str) -> anyhow::Result<()> {
        let bytes = frame::encode(frame_text)?;
        timeout(IO_TIMEOUT, self.send.write_all(&bytes))
            .await
            .map_err(|_| anyhow!("send timed out after {IO_TIMEOUT:?}"))?
            .context("send failed")?;
        Ok(())
    }

    /// Ends the channel and the connection.
    pub fn close(mut self) {
        if closed_as_refused(&self.conn) {
            self.refused.store(true, Ordering::SeqCst);
        }
        let _ = self.send.finish();
        self.conn.close(VarInt::from_u32(CLOSE_OK), b"bye");
    }
}

impl ClipRx {
    /// Next clip from the peer; `None` when the peer finished its stream.
    /// An error means the connection broke (or the peer sent a bad frame).
    /// Not cancel-safe: drive it from its own task.
    pub async fn recv(&mut self) -> anyhow::Result<Option<Clip>> {
        loop {
            let Some(frame) = frame::read_frame(&mut self.recv).await? else {
                return Ok(None);
            };
            if let Some(flag) = frame.strip_prefix(KIND_ACCEPTS) {
                let v = if flag == "1" { PEER_YES } else { PEER_NO };
                self.peer_accepts.store(v, Ordering::SeqCst);
                continue;
            }
            return parse_clip(frame).map(Some);
        }
    }
}

fn halves(conn: Connection, send: SendStream, recv: RecvStream) -> (ClipTx, ClipRx) {
    let peer_accepts = Arc::new(AtomicU8::new(PEER_UNKNOWN));
    (
        ClipTx {
            conn,
            send,
            peer_accepts: peer_accepts.clone(),
            refused: Arc::new(AtomicBool::new(false)),
        },
        ClipRx { recv, peer_accepts },
    )
}

fn parse_clip(mut frame: String) -> anyhow::Result<Clip> {
    let sensitive = match frame.chars().next() {
        Some(KIND_TEXT) => false,
        Some(KIND_PASSWORD) => true,
        _ => bail!("peer sent a clip of unknown kind"),
    };
    frame.remove(0);
    Ok(Clip {
        text: frame,
        sensitive,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_kinds_parse() {
        let c = parse_clip("tabc".into()).unwrap();
        assert_eq!((c.text.as_str(), c.sensitive), ("abc", false));
        let c = parse_clip("pé".into()).unwrap();
        assert_eq!((c.text.as_str(), c.sensitive), ("é", true));
        assert_eq!(parse_clip("t".into()).unwrap().text, "");
        assert!(parse_clip(String::new()).is_err());
        assert!(parse_clip("xabc".into()).is_err());
    }
}
