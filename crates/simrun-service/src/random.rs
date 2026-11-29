//! Random tokens and ids from the random source of the system, as python's
//! `secrets` and `uuid` make them.

use base64::Engine;

fn bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).expect("the random source of the system is available");
    buf
}

fn random_vec(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).expect("the random source of the system is available");
    buf
}

/// The bytes as lower case hex digits.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(2 * bytes.len()), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// `secrets.token_hex(n)`: `n` random bytes as `2 n` hex digits.
pub fn token_hex(n: usize) -> String {
    hex(&random_vec(n))
}

/// `secrets.token_urlsafe(n)`: `n` random bytes in URL-safe base64 without padding.
pub fn token_urlsafe(n: usize) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_vec(n))
}

/// `uuid.uuid4().hex`: 32 hex digits of a random UUID of version 4.
pub fn uuid4_hex() -> String {
    let mut b: [u8; 16] = bytes();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    hex(&b)
}

/// Three random bytes, the end of a run id.
pub fn run_id_bytes() -> [u8; 3] {
    bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_and_alphabets() {
        assert_eq!(token_hex(4).len(), 8);
        let token = token_urlsafe(32);
        assert_eq!(token.len(), 43);
        assert!(
            token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        let id = uuid4_hex();
        assert_eq!(id.len(), 32);
        assert_eq!(&id[12..13], "4");
        assert_ne!(uuid4_hex(), id);
    }
}
