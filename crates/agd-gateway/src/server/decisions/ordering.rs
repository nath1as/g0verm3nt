//! Ordering and batch advice for independent records. Scores never
//! become observations.
use super::{
    BTreeMap, Digest, Failure, GatewayState, INVALID, Input, RequiredSlot, ThresholdPolicy,
    classifier_payload,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;

// Keep the last eight complete trials separately for each forecast
// polarity and for single-record versus multi-record openings.
#[derive(Clone, Copy, Default)]
struct Window {
    settled: u8,
    trials: u8,
}

impl Window {
    fn record(&mut self, settled: bool) {
        self.settled = (self.settled << 1) | u8::from(settled);
        self.trials = (self.trials + 1).min(u8::BITS as u8);
    }

    fn split(self, saved: u64, overhead: u64) -> bool {
        let hits = u64::from(self.settled.count_ones());
        let misses = u64::from(self.trials) - hits;
        // Try an unseen opening. Thereafter charge every miss the entire
        // second envelope, even when some later rows might drop out.
        self.trials == 0 || hits * saved > misses * overhead
    }
}

#[test]
fn decision_window_matches_repriced_trial_costs_and_prefers_one_call_on_ties() {
    // Cover every history through eight outcomes and the first eviction.
    for history in 0..512u16 {
        let mut recent = Window::default();
        assert!(recent.split(1, 392));
        for i in 0usize..9 {
            recent.record(history & (1 << i) != 0);
            for saved in [1, 49, 56, 391, 392, 393, 2744, 65536] {
                let mut split = 0;
                let mut full = 0;
                for j in (i + 1).saturating_sub(8usize)..=i {
                    full += 500 + saved;
                    split += if history & (1 << j) != 0 {
                        500
                    } else {
                        500 + saved + 392
                    };
                }
                assert_eq!(recent.split(saved, 392), split < full);
            }
        }
    }
}

#[derive(Default)]
struct Counts {
    totals: [i32; 2],
    terms: BTreeMap<Digest, [i32; 2]>,
    windows: [Window; 4],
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
    windows: [Window; 4],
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
            windows: self.0.get(&question).map(|c| c.windows).unwrap_or_default(),
        })
    }

    /// Called only after the history accepts a whole request. Cache hits and
    /// duplicate positions must never increase the support for a word.
    pub(super) fn learn(
        &mut self,
        rank: Ranking,
        observations: &[(usize, bool)],
        trial: Option<(&Opening, bool)>,
    ) {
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
        } else if let Some((plan, settled)) = trial {
            counts.windows[plan.group].record(settled);
        }
        for &(i, b) in observations {
            counts.totals[b as usize] += 1;
            for term in &rank.terms[i] {
                counts.terms.entry(*term).or_default()[b as usize] += 1;
            }
        }
    }
}

pub(super) struct Opening {
    pub(super) slots: Vec<usize>,
    group: usize,
    recent: Window,
    overhead: u64,
    candidate: u64,
    full: u64,
}

impl Opening {
    fn split(&self) -> bool {
        self.recent.split(self.full - self.candidate, self.overhead)
    }

    pub(super) fn preview(&self, names: &[&str]) -> Value {
        json!({
            "candidate": self.slots.iter().map(|&i| names[i]).collect::<Vec<_>>(),
            "candidate_bytes": self.candidate,
            "one_batch_bytes": self.full,
            "max_split_bytes": self.full + self.overhead,
            "recent_settled": self.recent.settled.count_ones(),
            "recent_trials": self.recent.trials,
            "split": self.split(),
        })
    }

    pub(super) fn apply(&self, batch: &mut [RequiredSlot]) -> (usize, bool) {
        if !self.split() {
            return (batch.len(), false);
        }
        let changed = batch
            .iter()
            .take(self.slots.len())
            .map(|w| w.slot)
            .ne(self.slots.iter().copied());
        if changed {
            batch.sort_by_key(|w| !self.slots.contains(&w.slot));
        }
        (self.slots.len(), changed)
    }
}

impl Ranking {
    /// Ask for one forecast proof, or the full residual if no proof can
    /// be proposed. Never offer an irrelevant slot or guess a zero score.
    pub(super) fn opening(
        &self,
        state: &GatewayState,
        batch: &[RequiredSlot],
        inputs: &BTreeMap<String, Input>,
        policy: &ThresholdPolicy,
        facts: &[(usize, bool)],
    ) -> Result<Option<Opening>, Failure> {
        if batch.iter().all(|w| self.scores[w.slot] == 0) {
            return Ok(None);
        }
        let records: Vec<_> = inputs.values().collect();
        let mut prices = [0u64; ThresholdPolicy::MAX_VOTES];
        let mut offers = Vec::new();
        for w in batch.iter() {
            let score = self.scores[w.slot];
            let Input::Ask(p) = records[w.slot] else {
                return Err(INVALID);
            };
            // Pairs are serialized inside a JSON string. Count both layers
            // of escaping, subtract the outer quotes and charge one comma.
            // All nonempty batches share the same remaining overhead.
            let pair = serde_json::to_string(&(&p.criterion, &p.text)).map_err(|_| INVALID)?;
            let price = serde_json::to_vec(&pair).map_err(|_| INVALID)?.len() - 1;
            prices[w.slot] = price as u64;
            if score != 0 {
                offers.push((w.slot, score > 0, price as u64));
            }
        }
        let Some(slots) = policy.forecast_batch(facts, &offers).map_err(|_| INVALID)? else {
            return Ok(None);
        };
        if slots.is_empty() {
            return Err(INVALID);
        }
        if slots.len() == batch.len() {
            return Ok(None);
        }
        // A nonempty array uses one fewer comma than the sum of prices.
        // Use the real envelope so model and privacy options are priced too.
        let empty = classifier_payload(state, &[])?;
        let overhead = serde_json::to_vec(&empty).map_err(|_| INVALID)?.len() as u64 - 1;
        let group = 2 * usize::from(self.scores[slots[0]] > 0) + usize::from(slots.len() > 1);
        Ok(Some(Opening {
            candidate: overhead + slots.iter().map(|&i| prices[i]).sum::<u64>(),
            full: overhead + prices.iter().sum::<u64>(),
            slots,
            group,
            recent: self.windows[group],
            overhead,
        }))
    }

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
