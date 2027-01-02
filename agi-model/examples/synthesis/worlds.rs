#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Curriculum {
    pub taught: [u16; 2],
    pub control: [u16; 2],
    pub related: [u16; 10],
    pub shifted: [u16; 10],
    pub unrelated: [u16; 10],
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn shuffle<T>(&mut self, values: &mut [T]) {
        for i in (1..values.len()).rev() {
            values.swap(i, self.below(i + 1));
        }
    }
}

// A two-input truth table uses the low two input bits as its arguments;
// output bit x is the value at row x.
fn essential_binary_tables() -> [u8; 10] {
    let mut result = [0; 10];
    let mut at = 0;
    for table in 0..16u8 {
        let left = (0..4).any(|x| ((table >> x) & 1) != ((table >> (x ^ 1)) & 1));
        let right = (0..4).any(|x| ((table >> x) & 1) != ((table >> (x ^ 2)) & 1));
        if left && right {
            result[at] = table;
            at += 1;
        }
    }
    result
}

fn binary_at(table: u8, left: bool, right: bool) -> bool {
    ((table >> ((left as usize) | ((right as usize) << 1))) & 1) != 0
}

fn pair_function(op: u8, axes: [usize; 2]) -> u16 {
    let mut table = 0u16;
    for row in 0..16usize {
        let a = ((row >> axes[0]) & 1) != 0;
        let b = ((row >> axes[1]) & 1) != 0;
        if binary_at(op, a, b) {
            table |= 1 << row;
        }
    }
    table
}

fn compose(op: u8, left: u16, right: u16) -> u16 {
    let mut table = 0u16;
    for row in 0..16 {
        if binary_at(op, ((left >> row) & 1) != 0, ((right >> row) & 1) != 0) {
            table |= 1 << row;
        }
    }
    table
}

fn essential_four(table: u16) -> bool {
    (0..4).all(|axis| {
        (0..16).any(|row| {
            let other = row ^ (1 << axis);
            ((table >> row) & 1) != ((table >> other) & 1)
        })
    })
}

fn family(ops: &[u8; 10], left: u16, right: u16) -> [u16; 10] {
    let mut result = [0; 10];
    for (out, op) in result.iter_mut().zip(ops) {
        *out = compose(*op, left, right);
    }
    result
}

pub(super) fn curriculum(seed: u64) -> Curriculum {
    let mut rng = SplitMix64(seed);
    let mut axes = [0usize, 1, 2, 3];
    rng.shuffle(&mut axes);

    // Swapping the middle axes produces the alternate disjoint pairing.
    let first_pairs = [[axes[0], axes[1]], [axes[2], axes[3]]];
    let second_pairs = [[axes[0], axes[2]], [axes[1], axes[3]]];

    let mut ops = essential_binary_tables();
    rng.shuffle(&mut ops);
    let selected = [ops[0], ops[1]];
    let all_ops = essential_binary_tables();

    let taught = [
        pair_function(selected[0], first_pairs[0]),
        pair_function(selected[1], first_pairs[1]),
    ];
    let control = [
        pair_function(selected[0], second_pairs[0]),
        pair_function(selected[1], second_pairs[1]),
    ];
    let related = family(&all_ops, taught[0], taught[1]);
    let shifted = family(&all_ops, control[0], control[1]);

    let mut excluded = Vec::with_capacity(24);
    excluded.extend(taught);
    excluded.extend(control);
    excluded.extend(related);
    excluded.extend(shifted);
    let mut unrelated = Vec::with_capacity(10);
    while unrelated.len() < 10 {
        let candidate = rng.next() as u16;
        if essential_four(candidate)
            && !excluded.contains(&candidate)
            && !unrelated.contains(&candidate)
        {
            unrelated.push(candidate);
        }
    }

    Curriculum {
        taught,
        control,
        related,
        shifted,
        unrelated: unrelated.try_into().expect("ten unrelated tables"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curricula_follow_synthesis_protocol() {
        for seed in 1..=128 {
            let c = curriculum(seed);
            assert_eq!(c, curriculum(seed));
            assert_ne!(c.taught[0], c.taught[1]);
            assert_ne!(c.control[0], c.control[1]);
            assert!(c.taught.into_iter().all(essential_four_or_two));
            assert!(c.control.into_iter().all(essential_four_or_two));
            assert!(c.related.iter().all(|t| essential_four(*t)));
            assert!(c.shifted.iter().all(|t| essential_four(*t)));
            assert!(c.unrelated.iter().all(|t| essential_four(*t)));
            assert_eq!(
                c.related
                    .iter()
                    .copied()
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                10
            );
            assert_eq!(
                c.shifted
                    .iter()
                    .copied()
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                10
            );
            assert_eq!(
                c.unrelated
                    .iter()
                    .copied()
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                10
            );
            assert!(c.related.iter().all(|t| !c.taught.contains(t)));
            assert!(c.shifted.iter().all(|t| !c.control.contains(t)));
            assert!(c
                .unrelated
                .iter()
                .all(|t| !c.taught.contains(t) && !c.control.contains(t)));
            assert!(c
                .unrelated
                .iter()
                .all(|t| !c.related.contains(t) && !c.shifted.contains(t)));
        }
    }

    fn essential_four_or_two(table: u16) -> bool {
        (0..4)
            .filter(|axis| {
                (0..16).any(|row| ((table >> row) & 1) != ((table >> (row ^ (1 << *axis))) & 1))
            })
            .count()
            == 2
    }
}
