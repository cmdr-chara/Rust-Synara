//! Operating-system randomness for tokens, credentials, and identifiers.
//! Uses the platform CSPRNG through `rand_core::OsRng` (`BCryptGenRandom` on
//! Windows, `getrandom`/`/dev/urandom` on Unix) instead of Unix-only paths.

use rand_core::RngCore;

pub(crate) fn fill_bytes(bytes: &mut [u8]) {
    RngCore::fill_bytes(&mut rand_core::OsRng, bytes);
}

pub(crate) fn random_bytes(length: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; length];
    fill_bytes(&mut bytes);
    bytes
}

pub(crate) fn random_hex(length: usize) -> String {
    random_bytes(length)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    fill_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_bytes_has_requested_length_and_changes() {
        let first = random_bytes(32);
        let second = random_bytes(32);
        assert_eq!(first.len(), 32);
        assert_eq!(second.len(), 32);
        assert_ne!(first, second);
    }

    #[test]
    fn random_hex_uses_two_chars_per_byte() {
        let value = random_hex(16);
        assert_eq!(value.len(), 32);
        assert!(value.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn uuid_v4_has_version_variant_and_shape() {
        let value = uuid_v4();
        assert_eq!(value.len(), 36);
        assert_eq!(value.chars().filter(|c| *c == '-').count(), 4);
        assert_eq!(value.as_bytes()[14], b'4');
        assert!(matches!(value.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    }
}
