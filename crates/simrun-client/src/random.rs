//! Random names of temporary files, as python's `secrets.token_hex` makes them.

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
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).expect("the random source of the system is available");
    hex(&buf)
}
