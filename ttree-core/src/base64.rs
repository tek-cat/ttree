//! Base64 encoding (RFC 4648, standard alphabet, padded).
//!
//! OSC 52 carries clipboard text as base64, and the kitty clipboard protocol
//! (OSC 5522) carries pasted text and images back the same way, so both
//! directions are a few lines here rather than a dependency.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode bytes as padded base64 on one line.
pub fn encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let byte = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let n = (byte(0) << 16) | (byte(1) << 8) | byte(2);
        // A chunk of k bytes fills k + 1 characters; the rest are padding.
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 0x3f) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Decode padded base64. `None` for anything else: a character outside the
/// alphabet, whitespace included (OSC 5522 forbids it), or a length or
/// padding that is not whole groups of four.
pub fn decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let groups = bytes.len() / 4;
    for (g, quad) in bytes.chunks(4).enumerate() {
        // Padding only at the very end, and at most two of it.
        let pad = quad.iter().rev().take_while(|c| **c == b'=').count();
        if pad > 2 || (pad > 0 && g + 1 != groups) {
            return None;
        }
        let mut n = 0u32;
        for &c in &quad[..4 - pad] {
            n = (n << 6) | value(c)?;
        }
        n <<= 6 * pad as u32;
        let take = 3 - pad;
        out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8][..take]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoding_inverts_encoding_and_refuses_what_is_not_base64() {
        for data in [&b""[..], b"f", b"fo", b"foo", b"foob", b"fooba", b"foobar", &[0, 255, 128, 7]]
        {
            assert_eq!(decode(&encode(data)).as_deref(), Some(data));
        }
        let every: Vec<u8> = (0..=255).collect();
        assert_eq!(decode(&encode(&every)), Some(every));
        assert_eq!(decode("dGV4dC9wbGFpbgo="), Some(b"text/plain\n".to_vec()));
        assert_eq!(decode("Zm9v YmFy"), None, "whitespace is not base64");
        assert_eq!(decode("Zm9"), None, "not whole groups");
        assert_eq!(decode("Zg==Zg=="), None, "padding in the middle");
        assert_eq!(decode("Z==="), None);
        assert_eq!(decode("Zm9v!mFy"), None);
    }

    #[test]
    fn the_rfc_4648_vectors_encode_exactly() {
        assert_eq!(encode(b""), "");
        assert_eq!(encode(b"f"), "Zg==");
        assert_eq!(encode(b"fo"), "Zm8=");
        assert_eq!(encode(b"foo"), "Zm9v");
        assert_eq!(encode(b"foob"), "Zm9vYg==");
        assert_eq!(encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn every_byte_value_and_the_high_alphabet_survive() {
        assert_eq!(encode(&[0x00, 0x10, 0x83]), "ABCD");
        assert_eq!(encode(&[0xfb, 0xff, 0xbf]), "+/+/");
        assert_eq!(encode(&[0xff]), "/w==");
        assert_eq!(encode("héllo\n".as_bytes()), "aMOpbGxvCg==");
        // One line however long: a line break inside OSC 52 would end up in
        // the clipboard or break the sequence.
        let long = encode(&[b'x'; 300]);
        assert_eq!(long.len(), 400);
        assert!(!long.contains('\n'));
    }
}
