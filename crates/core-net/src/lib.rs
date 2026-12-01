//! core-net — clipmesh networking: framing and peer-to-peer connections over iroh.

pub mod frame;
pub mod node;

pub use node::{ALPN, LineReceiver, LineSender, Node, Pending};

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
