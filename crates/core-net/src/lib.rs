//! core-net — clipmesh networking: framing and peer-to-peer connections over iroh.

pub mod clipchan;
pub mod frame;
pub mod nearby;
pub mod node;
pub mod pairchan;

pub use clipchan::{
    CLIP_ALPN, Clip, ClipLink, ClipRx, ClipTx, MAX_CLIP, RefusedByPeer, is_refusal,
};

pub use nearby::Nearby;
pub use node::{ALPN, Accepted, LineReceiver, LineSender, Node, Pending};
pub use pairchan::{PAIR_ALPN, PairStore, Paired, Receipt};

/// Name of this crate.
pub const CRATE_NAME: &str = "core-net";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_name_matches() {
        assert_eq!(CRATE_NAME, "core-net");
    }
}
