//! Percentages.

/// `part` as a percentage of `total`, rounded to the nearest whole percent (halves round up).
/// An empty total is 0 percent.
pub fn percent_of(part: u32, total: u32) -> u32 {
    if total == 0 {
        return 0;
    }
    (part * 100 + total / 2) / total
}

/// Clamp any integer to 0..=100.
pub fn clamp_percent(v: i32) -> u8 {
    v.clamp(0, 100) as u8
}
