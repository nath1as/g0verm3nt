use std::sync::OnceLock;

/// Truth tables for which every point has a certificate using at most two
/// of the four input fields.
pub(super) fn family() -> &'static [u16] {
    static FAMILY: OnceLock<Vec<u16>> = OnceLock::new();
    FAMILY.get_or_init(|| {
        (0u32..=u16::MAX as u32)
            .filter(|&table| {
                (0u8..16).all(|input| {
                    (0u8..16).any(|mask| {
                        mask.count_ones() <= 2 && fixes_answer(table as u16, input, mask)
                    })
                })
            })
            .map(|table| table as u16)
            .collect()
    })
}

/// Return all smallest field masks that determine the answer at `input` for
/// every table and every matching input in `tables`.
pub(super) fn reasons(tables: &[u16], input: u64) -> Vec<u8> {
    if tables.is_empty() || input >= 16 {
        return Vec::new();
    }

    let input = input as u8;
    let mut best_size = u32::MAX;
    let mut best = Vec::new();

    for mask in 0u8..16 {
        let size = mask.count_ones();
        if size > best_size || !fixes_all(tables, input, mask) {
            continue;
        }
        if size < best_size {
            best_size = size;
            best.clear();
        }
        best.push(mask);
    }
    best
}

fn fixes_answer(table: u16, input: u8, mask: u8) -> bool {
    let answer = table & (1u16 << input) != 0;
    (0u8..16).all(|other| (input ^ other) & mask != 0 || (table & (1u16 << other) != 0) == answer)
}

fn fixes_all(tables: &[u16], input: u8, mask: u8) -> bool {
    let mut common = None;
    for &table in tables {
        for other in 0u8..16 {
            if (input ^ other) & mask != 0 {
                continue;
            }
            let answer = table & (1u16 << other) != 0;
            match common {
                None => common = Some(answer),
                Some(previous) if previous == answer => {}
                Some(_) => return false,
            }
        }
    }
    common.is_some()
}

#[cfg(test)]
mod tests {
    use super::{family, fixes_answer, reasons};

    fn independently_in_family(table: u16) -> bool {
        for input in 0u8..16 {
            let mut found = false;
            for mask in 0u8..16 {
                if mask.count_ones() <= 2 {
                    let answer = table & (1u16 << input) != 0;
                    let mut valid = true;
                    for other in 0u8..16 {
                        if (input ^ other) & mask == 0 && (table & (1u16 << other) != 0) != answer {
                            valid = false;
                            break;
                        }
                    }
                    if valid {
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                return false;
            }
        }
        true
    }

    #[test]
    fn family_matches_independent_definition_and_is_sorted() {
        let got = family();
        assert!(got.windows(2).all(|pair| pair[0] < pair[1]));
        for table in 0u32..=u16::MAX as u32 {
            let expected = independently_in_family(table as u16);
            assert_eq!(
                got.binary_search(&(table as u16)).is_ok(),
                expected,
                "table {table:#06x}"
            );
        }
        assert!(got.contains(&0x0000));
        assert!(got.contains(&0xffff));
        // Four-way parity has no certificate involving at most two fields.
        assert!(!got.contains(&0x6996));
    }

    #[test]
    fn reasons_returns_minimal_sorted_ties_across_tables() {
        // For constant zero, every mask works; empty is the unique smallest.
        assert_eq!(reasons(&[0], 7), vec![0]);

        // The first field determines these tables' answers at input zero.
        let first_field = 0xaaaa;
        assert_eq!(reasons(&[first_field], 0), vec![1]);

        // OR of the first two fields at input zero requires both. At input 3,
        // either field alone fixes the true answer, so both singleton masks tie.
        let or_first_two = 0xeeee;
        assert_eq!(reasons(&[or_first_two], 0), vec![3]);
        assert_eq!(reasons(&[or_first_two], 3), vec![1, 2]);

        // Combining opposite constants leaves no common answer, even with all
        // fields observed.
        assert!(reasons(&[0, u16::MAX], 0).is_empty());
        assert!(reasons(&[], 0).is_empty());
        assert!(reasons(&[0], 16).is_empty());
        assert!(reasons(&[0], u64::MAX).is_empty());
    }

    #[test]
    fn family_entries_have_local_two_field_witnesses() {
        for &table in family() {
            for input in 0u8..16 {
                assert!((0u8..16)
                    .any(|mask| { mask.count_ones() <= 2 && fixes_answer(table, input, mask) }));
            }
        }
    }
}
