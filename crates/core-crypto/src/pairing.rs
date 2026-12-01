//! Pairing: two devices prove to each other that they know the same 6-digit code
//! (SPAKE2), without sending the code, and bind the proof to both device keys.
//!
//! An attacker who does not know the code gets exactly one guess per attempt
//! (1 in 1,000,000) and learns nothing that helps with a second guess.

use anyhow::anyhow;
use spake2::{Ed25519Group, Identity, Password, Spake2};

/// Number of digits in a pairing code.
pub const PIN_LEN: usize = 6;

/// A fresh random 6-digit pairing code.
pub fn new_pin() -> anyhow::Result<String> {
    // Rejection sampling so every code is equally likely.
    const LIMIT: u32 = u32::MAX - (u32::MAX % 1_000_000);
    loop {
        let mut b = [0u8; 4];
        getrandom::fill(&mut b).map_err(|e| anyhow!("no system randomness: {e}"))?;
        let n = u32::from_le_bytes(b);
        if n < LIMIT {
            return Ok(format!("{:06}", n % 1_000_000));
        }
    }
}

/// True if `pin` is exactly 6 ASCII digits.
pub fn is_pin(pin: &str) -> bool {
    pin.len() == PIN_LEN && pin.bytes().all(|b| b.is_ascii_digit())
}

/// One side of a pairing exchange.
pub struct Pairing {
    state: Spake2<Ed25519Group>,
    my_id: [u8; 32],
    peer_id: [u8; 32],
}

/// The key-confirmation step: each side sends `mine` and checks the peer's.
pub struct Confirm {
    mine: blake3::Hash,
    theirs: blake3::Hash,
}

impl Pairing {
    /// Starts pairing with the peer whose device key is `peer_id`. Returns the state
    /// and the message to send to the peer. Both sides call this the same way.
    pub fn start(pin: &str, my_id: [u8; 32], peer_id: [u8; 32]) -> (Self, Vec<u8>) {
        // Same identity on both sides: protocol label + both keys in sorted order.
        let (lo, hi) = if my_id <= peer_id {
            (my_id, peer_id)
        } else {
            (peer_id, my_id)
        };
        let mut ident = b"clipmesh-pair/0".to_vec();
        ident.extend_from_slice(&lo);
        ident.extend_from_slice(&hi);
        let (state, msg) = Spake2::<Ed25519Group>::start_symmetric(
            &Password::new(pin.as_bytes()),
            &Identity::new(&ident),
        );
        (
            Self {
                state,
                my_id,
                peer_id,
            },
            msg,
        )
    }

    /// Takes the peer's message. Fails only if the message is malformed; a wrong
    /// code shows up later, when [`Confirm::check`] fails.
    pub fn finish(self, peer_msg: &[u8]) -> anyhow::Result<Confirm> {
        let key = self
            .state
            .finish(peer_msg)
            .map_err(|e| anyhow!("bad pairing message: {e:?}"))?;
        let k = blake3::derive_key("clipmesh pairing confirm v0", &key);
        Ok(Confirm {
            mine: blake3::keyed_hash(&k, &self.my_id),
            theirs: blake3::keyed_hash(&k, &self.peer_id),
        })
    }
}

impl Confirm {
    /// The confirmation to send to the peer (hex).
    pub fn mine_hex(&self) -> String {
        self.mine.to_hex().to_string()
    }

    /// True if the peer's confirmation proves it used the same code (constant time).
    pub fn check(&self, peer_hex: &str) -> bool {
        blake3::Hash::from_hex(peer_hex).is_ok_and(|h| h == self.theirs)
    }
}

/// Lower-case hex encoding.
pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Decodes hex; `None` if it is not valid hex.
pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: [u8; 32] = [1; 32];
    const B: [u8; 32] = [2; 32];

    fn run(pin_a: &str, pin_b: &str) -> (bool, bool) {
        let (pa, ma) = Pairing::start(pin_a, A, B);
        let (pb, mb) = Pairing::start(pin_b, B, A);
        let ca = pa.finish(&mb).unwrap();
        let cb = pb.finish(&ma).unwrap();
        (ca.check(&cb.mine_hex()), cb.check(&ca.mine_hex()))
    }

    #[test]
    fn same_code_pairs() {
        assert_eq!(run("123456", "123456"), (true, true));
    }

    #[test]
    fn wrong_code_fails_on_both_sides() {
        assert_eq!(run("123456", "123457"), (false, false));
    }

    #[test]
    fn confirmation_is_bound_to_the_device_keys() {
        let (pa, ma) = Pairing::start("111111", A, B);
        let (pb, mb) = Pairing::start("111111", B, A);
        let ca = pa.finish(&mb).unwrap();
        let cb = pb.finish(&ma).unwrap();
        // B's own confirmation reflected back is not accepted as A's.
        assert!(!cb.check(&cb.mine_hex()));
        assert!(cb.check(&ca.mine_hex()));
    }

    #[test]
    fn garbage_message_is_an_error_not_a_panic() {
        let (pa, _) = Pairing::start("123456", A, B);
        assert!(pa.finish(&[0u8; 5]).is_err());
    }

    #[test]
    fn pins_are_six_digits() {
        for _ in 0..100 {
            let p = new_pin().unwrap();
            assert!(is_pin(&p), "{p}");
        }
        assert!(!is_pin("12345"));
        assert!(!is_pin("12345a"));
        assert!(!is_pin("1234567"));
    }

    #[test]
    fn hex_round_trip() {
        let b = [0u8, 1, 0xab, 0xff];
        assert_eq!(from_hex(&to_hex(&b)).unwrap(), b);
        assert!(from_hex("abc").is_none());
        assert!(from_hex("zz").is_none());
        assert!(from_hex("é1").is_none());
    }
}
