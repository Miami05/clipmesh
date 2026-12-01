//! core-net — part of clipmesh. Placeholder until its phase starts.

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
