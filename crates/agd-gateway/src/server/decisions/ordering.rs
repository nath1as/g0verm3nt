//! Ordering advice for independent records. The only output to the planner
//! is a permutation of the exact residual. Scores never become observations.
use super::{BTreeMap, Digest, Input, RequiredSlot};
use std::collections::BTreeSet;

#[derive(Default)]
struct Counts {
    totals: [i32; 2],
    terms: BTreeMap<Digest, [i32; 2]>,
}

impl Counts {
    fn score(&self, terms: &BTreeSet<Digest>) -> i32 {
        let [no, yes] = self.totals;
        if no < 2 || yes < 2 {
            return 0;
        }
        // Compare class-conditional frequencies with a common denominator.
        // Terms present in every document cancel. Ignore single occurrences.
        terms
            .iter()
            .filter_map(|t| self.terms.get(t))
            .filter(|[n, y]| n + y >= 2)
            .map(|[n, y]| y * no - n * yes)
            .sum()
    }
}

/// Scoped and evicted with the observation history. At most 256 distinct
/// accepted rows per session and at most 24 keyed word counts per row.
#[derive(Default)]
pub(super) struct Hints(BTreeMap<Digest, Counts>);

pub(super) struct Ranking {
    question: Digest,
    terms: Vec<BTreeSet<Digest>>,
    scores: Vec<i32>,
}

impl Hints {
    pub(super) fn prepare(
        &self,
        scope: &Digest,
        inputs: &BTreeMap<String, Input>,
    ) -> Option<Ranking> {
        let Input::Ask(first) = inputs.values().next()? else {
            return None;
        };
        let identity = (&first.source, &first.revision, &first.criterion);
        let question = *blake3::keyed_hash(scope, &serde_json::to_vec(&identity).ok()?).as_bytes();
        let mut terms = Vec::with_capacity(inputs.len());
        let mut scores = Vec::with_capacity(inputs.len());
        for input in inputs.values() {
            let Input::Ask(p) = input else { return None };
            if (&p.source, &p.revision, &p.criterion) != identity {
                return None;
            }
            let mut words = BTreeSet::new();
            for word in p
                .text
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .take(64)
            {
                if word.len() <= 48 {
                    words.insert(
                        *blake3::keyed_hash(&question, word.to_lowercase().as_bytes()).as_bytes(),
                    );
                    if words.len() == 24 {
                        break;
                    }
                }
            }
            scores.push(
                self.0
                    .get(&question)
                    .map_or(0, |counts| counts.score(&words)),
            );
            terms.push(words);
        }
        Some(Ranking {
            question,
            terms,
            scores,
        })
    }

    /// Called only after the history accepts a whole request. Cache hits and
    /// duplicate positions must never increase the support for a word.
    pub(super) fn learn(&mut self, rank: Ranking, observations: &[(usize, bool)]) {
        let counts = self.0.entry(rank.question).or_default();
        let mut totals = [0i64; 2];
        let mut sums = [0i64; 2];
        for &(i, b) in observations {
            totals[b as usize] += 1;
            sums[b as usize] += i64::from(rank.scores[i]);
        }
        // A mixed batch that ranks negatives above positives on average
        // contradicts the old direction. Reset this question's hints only.
        if sums[1] * totals[0] < sums[0] * totals[1] {
            *counts = Counts::default();
        }
        for &(i, b) in observations {
            counts.totals[b as usize] += 1;
            for term in &rank.terms[i] {
                counts.terms.entry(*term).or_default()[b as usize] += 1;
            }
        }
    }
}

impl Ranking {
    /// Prefer the polarity with fewer votes still needed. Multiplicity
    /// remains the primary order. Preserve original order on all ties.
    pub(super) fn order(
        &self,
        batch: &mut [RequiredSlot],
        size: usize,
        weights: &[usize],
        needed: usize,
        facts: &[(usize, bool)],
    ) -> bool {
        let mut remaining = [
            (weights.iter().sum::<usize>() + 1).saturating_sub(needed),
            needed,
        ];
        for &(slot, b) in facts {
            remaining[b as usize] = remaining[b as usize].saturating_sub(weights[slot]);
        }
        let sign = match remaining[1].cmp(&remaining[0]) {
            std::cmp::Ordering::Less => 1,
            std::cmp::Ordering::Greater => -1,
            std::cmp::Ordering::Equal => return false,
        };
        let key = |w: &RequiredSlot| (weights[w.slot], sign * self.scores[w.slot]);
        let original = batch[..size].to_vec();
        batch.sort_by_key(|w| std::cmp::Reverse(key(w)));
        batch[..size] != original
    }
}
