//! core-crypto — clipmesh cryptography: pairing two devices with a short code.

pub mod pairing;

/// Name of this crate.
pub const CRATE_NAME: &str = "core-crypto";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_name_matches() {
        assert_eq!(CRATE_NAME, "core-crypto");
    }
}
