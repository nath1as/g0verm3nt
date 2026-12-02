//! Run-length encoding.

/// Encode `s` as runs: "aaabcc" becomes "3a1b2c". The empty string encodes to the empty string.
/// The input contains no digits.
pub fn rle_encode(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        let mut n = 1;
        while chars.peek() == Some(&c) {
            chars.next();
            n += 1;
        }
        out.push_str(&n.to_string());
        out.push(c);
    }
    out
}

/// Decode what `rle_encode` produced. Return `None` if `s` is not a valid encoding
/// (a count without a character, a character without a count, or a zero count).
pub fn rle_decode(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut digits = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            let n: usize = digits.parse().ok()?;
            if n == 0 {
                return None;
            }
            out.extend(std::iter::repeat(c).take(n));
            digits.clear();
        }
    }
    if digits.is_empty() { Some(out) } else { None }
}
