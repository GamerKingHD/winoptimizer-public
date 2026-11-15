//! Fixed-length hexadecimal decoding shared by the signature verifiers.

/// Decode exactly `expected_bytes` bytes from a hex string of `2 * expected_bytes`
/// ASCII hex digits (either case). Any other length or a non-hex character
/// yields `None`.
pub(crate) fn decode_hex(value: &str, expected_bytes: usize) -> Option<Vec<u8>> {
    if value.len() != expected_bytes * 2 {
        return None;
    }
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16)? as u8;
            let low = (pair[1] as char).to_digit(16)? as u8;
            Some((high << 4) | low)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_mixed_case_digits() {
        assert_eq!(
            decode_hex("00ff10Ab", 4),
            Some(vec![0x00, 0xff, 0x10, 0xab])
        );
        assert_eq!(decode_hex("", 0), Some(Vec::new()));
    }

    #[test]
    fn rejects_wrong_length_in_either_direction() {
        assert_eq!(decode_hex("00ff", 3), None);
        assert_eq!(decode_hex("00ff", 1), None);
        assert_eq!(decode_hex("0", 1), None);
    }

    #[test]
    fn rejects_non_hex_and_non_ascii_input_without_panicking() {
        assert_eq!(decode_hex("0g", 1), None);
        assert_eq!(decode_hex("+1", 1), None);
        // U+00E9 is two UTF-8 bytes, so the length matches but the bytes are not hex.
        assert_eq!(decode_hex("\u{e9}", 1), None);
    }
}
