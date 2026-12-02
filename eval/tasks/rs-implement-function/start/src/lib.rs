//! Run-length encoding.

/// Encode `s` as runs: "aaabcc" becomes "3a1b2c". The empty string encodes to the empty string.
/// The input contains no digits.
pub fn rle_encode(s: &str) -> String {
    todo!()
}

/// Decode what `rle_encode` produced. Return `None` if `s` is not a valid encoding
/// (a count without a character, a character without a count, or a zero count).
pub fn rle_decode(s: &str) -> Option<String> {
    todo!()
}
