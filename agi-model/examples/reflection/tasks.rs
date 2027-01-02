use std::collections::BTreeSet;

/// Build the deterministic reflection task set for a four- or five-bit input.
///
/// Each task pairs a truth table with one of eight full label permutations.
/// Truth table bit `i` is the output for input label `i`.
pub fn tasks(width: usize) -> Vec<(u64, Vec<u64>)> {
    assert!(
        matches!(width, 4 | 5),
        "reflection tasks support widths 4 and 5"
    );

    let input_count = 1usize << width;
    let mut tables = BTreeSet::new();
    for left in 0..width {
        for right in (left + 1)..width {
            for function in 0u8..16 {
                let mut table = 0u64;
                for input in 0..input_count {
                    let a = (input >> left) & 1;
                    let b = (input >> right) & 1;
                    let row = (a << 1) | b;
                    if (function >> row) & 1 != 0 {
                        table |= 1u64 << input;
                    }
                }
                tables.insert(table);
            }
        }
    }

    let permutations = label_permutations(input_count);
    let mut result = Vec::with_capacity(tables.len() * permutations.len());
    for table in tables {
        for permutation in &permutations {
            result.push((table, permutation.clone()));
        }
    }
    result
}

fn label_permutations(input_count: usize) -> Vec<Vec<u64>> {
    let mut state = 0u64;
    let mut permutations = Vec::with_capacity(8);
    for _ in 0..8 {
        let mut permutation: Vec<u64> = (0..input_count as u64).collect();
        for i in (1..input_count).rev() {
            let j = (splitmix64(&mut state) % (i as u64 + 1)) as usize;
            permutation.swap(i, j);
        }
        permutations.push(permutation);
    }
    permutations
}

pub(super) fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut value = *state;
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}

#[cfg(test)]
mod tests {
    use super::{label_permutations, tasks};
    use std::collections::BTreeSet;

    #[test]
    fn expected_distinct_table_counts_and_eight_tasks_per_table() {
        for (width, expected_tables) in [(4, 70), (5, 112)] {
            let generated = tasks(width);
            let tables: BTreeSet<_> = generated.iter().map(|(table, _)| *table).collect();
            assert_eq!(tables.len(), expected_tables);
            assert_eq!(generated.len(), expected_tables * 8);
            for table in tables {
                assert_eq!(
                    generated
                        .iter()
                        .filter(|(candidate, _)| *candidate == table)
                        .count(),
                    8
                );
            }
        }
    }

    #[test]
    fn tables_cover_every_input_label_and_are_sorted() {
        for width in [4, 5] {
            let generated = tasks(width);
            let tables: Vec<_> = generated
                .iter()
                .step_by(8)
                .map(|(table, _)| *table)
                .collect();
            assert!(tables.windows(2).all(|pair| pair[0] < pair[1]));
            for &table in &tables {
                assert!(table >> (1usize << width) == 0);
            }
        }
    }

    #[test]
    fn permutations_are_full_and_shared_across_tables() {
        for width in [4, 5] {
            let generated = tasks(width);
            let expected = label_permutations(1usize << width);
            for (table_index, chunk) in generated.chunks_exact(8).enumerate() {
                assert_eq!(
                    chunk.iter().map(|(_, p)| p).collect::<Vec<_>>(),
                    expected.iter().collect::<Vec<_>>()
                );
                assert_eq!(chunk[0].0, generated[table_index * 8].0);
            }
            for permutation in expected {
                let labels: BTreeSet<_> = permutation.iter().copied().collect();
                assert_eq!(labels.len(), 1usize << width);
                assert_eq!(labels.first(), Some(&0));
                assert_eq!(labels.last(), Some(&((1u64 << width) - 1)));
            }
        }
    }
}
