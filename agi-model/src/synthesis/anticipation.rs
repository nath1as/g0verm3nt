use crate::Concept;

const MAX_EPOCHS: usize = 64;

/// A deterministic linear classifier over basis responses and their pairwise products.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Anticipation {
    features: [Vec<i64>; super::SIZE],
    weights: Vec<i64>,
    updates: usize,
}

impl Anticipation {
    pub(super) fn fit(rows: &[(u64, bool)], basis: &[Concept]) -> Self {
        let feature_count = 1 + basis.len() + basis.len() * basis.len().saturating_sub(1) / 2;
        let mut model = Self {
            features: std::array::from_fn(|i| Self::features(i as u64, basis)),
            weights: vec![0; feature_count],
            updates: 0,
        };

        for _ in 0..MAX_EPOCHS {
            let mut changed = false;
            for &(input, answer) in rows {
                let features = &model.features[input as usize];
                let margin = model
                    .weights
                    .iter()
                    .zip(features)
                    .map(|(weight, feature)| weight * feature)
                    .sum::<i64>();
                let label = if answer { 1 } else { -1 };
                if label * margin <= 0 {
                    for (weight, feature) in model.weights.iter_mut().zip(features) {
                        *weight += label * feature;
                    }
                    model.updates += 1;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        model
    }

    pub(super) fn predict(&self, input: u64) -> Option<bool> {
        let features = self.features.get(input as usize)?;
        let margin = self
            .weights
            .iter()
            .zip(features)
            .map(|(weight, feature)| weight * feature)
            .sum::<i64>();
        match margin.cmp(&0) {
            std::cmp::Ordering::Less => Some(false),
            std::cmp::Ordering::Greater => Some(true),
            std::cmp::Ordering::Equal => None,
        }
    }

    pub(super) fn updates(&self) -> usize {
        self.updates
    }

    fn features(input: u64, basis: &[Concept]) -> Vec<i64> {
        let responses = basis
            .iter()
            .map(|concept| {
                if concept.eval(input).expect("aligned four-bit concept") {
                    1
                } else {
                    -1
                }
            })
            .collect::<Vec<_>>();
        let mut features =
            Vec::with_capacity(1 + responses.len() + responses.len() * responses.len() / 2);
        features.push(1);
        features.extend_from_slice(&responses);
        for left in 0..responses.len() {
            for right in left + 1..responses.len() {
                features.push(responses[left] * responses[right]);
            }
        }
        features
    }
}

#[cfg(test)]
mod tests {
    use super::Anticipation;
    use crate::Concept;

    #[test]
    fn open_for_zero_margin_and_predicts_both_polarities() {
        let basis = Concept::bits(4).unwrap();
        let empty = Anticipation::fit(&[], &basis);
        assert_eq!(empty.predict(0), None);

        let negative = Anticipation::fit(&[(0, false)], &basis);
        let positive = Anticipation::fit(&[(0, true)], &basis);
        assert_eq!(negative.predict(0), Some(false));
        assert_eq!(positive.predict(0), Some(true));
    }

    #[test]
    fn fits_two_input_xor() {
        let basis = Concept::bits(4).unwrap();
        let rows = [(0, false), (1, true), (2, true), (3, false)];
        let model = Anticipation::fit(&rows, &basis);
        for (input, answer) in rows {
            assert_eq!(model.predict(input), Some(answer));
        }
        assert!(model.updates() > 0);
    }

    #[test]
    fn fitting_is_deterministic() {
        let basis = Concept::bits(4).unwrap();
        let rows = [(0, false), (1, true), (2, true), (3, false)];
        assert_eq!(
            Anticipation::fit(&rows, &basis),
            Anticipation::fit(&rows, &basis)
        );
    }
}
