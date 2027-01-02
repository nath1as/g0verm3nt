use super::tasks::splitmix64;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Middle {
    Stable,
    Triple,
    Random,
}

const EPISODES: usize = 288;
const PHASE_LEN: usize = 96;
const WIDTH: usize = 5;

/// Build a deterministic stream of five-bit Boolean table episodes.
///
/// Each tuple contains the packed output table, a shuffled list of raw inputs,
/// and the number of inputs in the cyclic observation prefix.
pub fn stream(seed: u64, middle: Middle) -> Vec<(u64, Vec<u64>, usize)> {
    with_schedule(seed, middle, |i| i / PHASE_LEN == 1)
}

pub(super) fn with_schedule(
    seed: u64,
    middle: Middle,
    shifted: impl Fn(usize) -> bool,
) -> Vec<(u64, Vec<u64>, usize)> {
    with_fields(seed, |i| match (shifted(i), middle) {
        (true, Middle::Triple) => 3,
        (true, Middle::Random) => WIDTH,
        _ => 2,
    })
}

pub(super) fn with_fields(
    seed: u64,
    count: impl Fn(usize) -> usize,
) -> Vec<(u64, Vec<u64>, usize)> {
    let mut state = seed;
    let mut episodes = Vec::with_capacity(EPISODES);

    for episode in 0..EPISODES {
        let mut fields = [0usize, 1, 2, 3, 4];
        for i in (1..WIDTH).rev() {
            let j = (splitmix64(&mut state) % (i as u64 + 1)) as usize;
            fields.swap(i, j);
        }

        let function = splitmix64(&mut state);
        let mut rows: Vec<usize> = (0..(1usize << WIDTH)).collect();
        for i in (1..rows.len()).rev() {
            let j = (splitmix64(&mut state) % (i as u64 + 1)) as usize;
            rows.swap(i, j);
        }

        let selected = count(episode);
        assert!((1..=WIDTH).contains(&selected));

        let mut table = 0u64;
        for x in 0..(1usize << WIDTH) {
            let mut projection = 0usize;
            for (bit, field) in fields.iter().take(selected).enumerate() {
                projection |= ((x >> field) & 1) << bit;
            }
            let label = (function >> projection) & 1;
            table |= label << x;
        }

        let prefix_len = [5, 8, 11][episode % 3];
        episodes.push((
            table,
            rows.into_iter().map(|x| x as u64).collect(),
            prefix_len,
        ));
    }

    episodes
}

#[cfg(test)]
mod tests {
    use super::{stream, Middle};

    #[test]
    fn stream_has_fixed_shape_and_is_seed_deterministic() {
        let a = stream(17, Middle::Stable);
        let b = stream(17, Middle::Stable);
        assert_eq!(a, b);
        assert_eq!(a.len(), 288);
        assert!(a.iter().all(|(_, inputs, _)| inputs.len() == 32));
        assert_eq!(
            a.iter()
                .map(|episode| episode.2)
                .take(6)
                .collect::<Vec<_>>(),
            [5, 8, 11, 5, 8, 11]
        );
        assert_ne!(a, stream(18, Middle::Stable));
    }

    #[test]
    fn stable_and_random_conditions_only_change_the_middle_phase() {
        let stable = stream(91, Middle::Stable);
        let random = stream(91, Middle::Random);
        assert_eq!(&stable[..96], &random[..96]);
        assert_eq!(&stable[192..], &random[192..]);
        assert!(stable[96..192]
            .iter()
            .zip(&random[96..192])
            .any(|(a, b)| a.0 != b.0));
    }

    #[test]
    fn triple_middle_uses_three_fields_and_keeps_other_phases_fixed() {
        let stable = stream(1234, Middle::Stable);
        let triple = stream(1234, Middle::Triple);
        assert_eq!(&stable[..96], &triple[..96]);
        assert_eq!(&stable[192..], &triple[192..]);
        assert!(stable[96..192]
            .iter()
            .zip(&triple[96..192])
            .any(|(a, b)| a.0 != b.0));

        for (table, _, _) in &triple[96..192] {
            let dependent_fields = (0..5)
                .filter(|field| {
                    (0..32).any(|x| {
                        let other = x ^ (1 << field);
                        ((table >> x) & 1) != ((table >> other) & 1)
                    })
                })
                .count();
            assert!(dependent_fields <= 3);
        }
    }

    #[test]
    fn returned_inputs_are_a_permutation_and_prefix_counts_that_permutation() {
        let episodes = stream(7, Middle::Random);
        for (_, inputs, prefix_len) in episodes {
            let mut sorted = inputs.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, (0u64..32).collect::<Vec<_>>());
            assert!(prefix_len <= inputs.len());
        }
    }
}
