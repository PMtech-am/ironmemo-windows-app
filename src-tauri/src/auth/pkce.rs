//! PKCE (RFC 7636, method S256) and the OAuth `state` value.
//!
//! verifier = BASE64URL(32 random bytes) without padding (43 characters); challenge =
//! BASE64URL(SHA256(ASCII(verifier))); state = BASE64URL(32 random bytes). All live only in process memory.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use sha2::{Digest, Sha256};

/// Random bytes behind a verifier or a state value.
pub const RANDOM_BYTES: usize = 32;

/// A fresh verifier with its S256 challenge.
pub struct PkcePair {
    /// Sent to the token endpoint only.
    pub verifier: String,
    /// Sent in the authorization request.
    pub challenge: String,
}

/// 32 bytes from the OS generator.
pub fn random_bytes() -> Result<[u8; RANDOM_BYTES], getrandom::Error> {
    let mut bytes = [0u8; RANDOM_BYTES];
    getrandom::fill(&mut bytes)?;
    Ok(bytes)
}

/// BASE64URL without padding.
pub fn encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// S256 challenge of a verifier.
pub fn challenge_s256(verifier: &str) -> String {
    encode(&Sha256::digest(verifier.as_bytes()))
}

/// Verifier and challenge from given random bytes.
pub fn pair_from_bytes(bytes: &[u8; RANDOM_BYTES]) -> PkcePair {
    let verifier = encode(bytes);
    let challenge = challenge_s256(&verifier);
    PkcePair { verifier, challenge }
}

/// A new random verifier and its challenge.
pub fn new_pair() -> Result<PkcePair, getrandom::Error> {
    Ok(pair_from_bytes(&random_bytes()?))
}

/// A new random `state`.
pub fn new_state() -> Result<String, getrandom::Error> {
    Ok(encode(&random_bytes()?))
}

/// Compare without an early exit on the first differing byte.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_s256_of_verifier() {
        // RFC 7636 appendix B.
        let bytes: [u8; 32] = [
            116, 24, 223, 180, 151, 153, 224, 37, 79, 250, 96, 125, 216, 173, 187, 186, 22, 212, 37, 77, 105, 214, 191, 240, 91, 88, 5, 88,
            83, 132, 141, 121,
        ];
        let pair = pair_from_bytes(&bytes);
        assert_eq!(pair.verifier, "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert_eq!(pair.challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_eq!(challenge_s256(&pair.verifier), pair.challenge);

        let fresh = new_pair().unwrap();
        assert_eq!(fresh.verifier.len(), 43);
        assert!(fresh.verifier.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert_eq!(fresh.challenge, challenge_s256(&fresh.verifier));
        assert_ne!(new_pair().unwrap().verifier, fresh.verifier);
    }

    #[test]
    fn state_is_random_and_comparison_is_exact() {
        let a = new_state().unwrap();
        let b = new_state().unwrap();
        assert_eq!(a.len(), 43);
        assert_ne!(a, b);
        assert!(constant_time_eq(&a, &a));
        assert!(!constant_time_eq(&a, &b));
        assert!(!constant_time_eq("abc", "abcd"));
        assert!(constant_time_eq("", ""));
    }
}
