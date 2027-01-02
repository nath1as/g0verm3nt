//! Frozen search and controls in studies/invention-protocol.md.
#[path = "trust/audits.rs"]
mod audits;
#[path = "reflection/common.rs"]
mod common;
#[path = "reliability/streams.rs"]
mod streams;
#[path = "reflection/tasks.rs"]
mod tasks;

use agi_model::{Invention, Reflection, Reliability, SearchSpace, Trust};
use common::{setup, train, truth};
use std::fmt::Write;
use streams::Middle;

const NAMES: [&str; 7] = [
    "fixed", "pooled", "trust", "current", "errors", "single", "pairs",
];

#[derive(Default)]
struct Group {
    checks: usize,
    empty: usize,
    counts: [[i64; 3]; 7],
    changes: [usize; 7],
    // Bit 0 records a release, bit 1 a withheld forecast in the same context.
    decisions: std::collections::BTreeMap<u64, u8>,
    release_by_context: std::collections::BTreeMap<u64, [i64; 2]>,
}

impl Group {
    fn record(&mut self, context: u64, held: [bool; 7], error: bool) {
        self.release_by_context.entry(context).or_default()[usize::from(held[6])] +=
            if error { -2 } else { 1 };
        *self.decisions.entry(context).or_default() |= 1 << usize::from(held[6]);
        for (i, &hold) in held.iter().enumerate() {
            self.counts[i][if hold { 2 } else { usize::from(error) }] += 1;
            self.changes[i] += usize::from(hold != held[6]);
        }
    }

    fn scores(&self) -> [i64; 7] {
        self.counts.map(|[c, w, _]| c - 2 * w)
    }

    fn print(&self, out: &mut String, label: &str) {
        let splits = self.decisions.values().filter(|&&bits| bits == 3).count();
        let scores = self.scores();
        // Post-run diagnostic. An oracle knows all evaluation labels but must
        // take one action per old context. No score goes back into fitting.
        let mut old = 0;
        let mut refined = 0;
        let mut strict = 0;
        for &[release, withhold] in self.release_by_context.values() {
            let prior = (release + withhold).max(0);
            let extra = release.max(0) + withhold.max(0);
            old += prior;
            refined += extra;
            strict += usize::from(extra > prior);
        }
        assert!(refined >= old && refined >= scores[6]);
        writeln!(
            out,
            "{label} checks={} empty={} split_contexts={splits}/{}",
            self.checks,
            self.empty,
            self.decisions.len()
        )
        .unwrap();
        writeln!(
            out,
            "hindsight old={old} refined={refined} strict={strict} pairs_minus_old={:+}",
            scores[6] - old
        )
        .unwrap();
        writeln!(
            out,
            "policy    correct wrong withheld utility  pair changes / delta"
        )
        .unwrap();
        for (i, [c, w, h]) in self.counts.iter().enumerate() {
            writeln!(
                out,
                "{:<9} {:7} {:5} {:8} {:7}  {:6} {:+7}",
                NAMES[i],
                c,
                w,
                h,
                scores[i],
                self.changes[i],
                scores[6] - scores[i]
            )
            .unwrap();
        }
    }
}

fn evaluate(
    out: &mut String,
    memory: &Reflection,
    trust: &Trust,
    rules: &[Invention; 4],
    middle: Middle,
    short: bool,
) {
    let seeds = if short { 501..=532 } else { 401..=432 };
    let shifted = |i: usize| {
        middle != Middle::Stable
            && if short {
                (32..64).contains(&(i % 96))
            } else {
                (96..192).contains(&i)
            }
    };
    let mut groups: [Group; 3] = Default::default();
    let mut pairs = [[0; 3]; 6];
    for seed in seeds {
        let mut monitor = Reliability::new(memory);
        let mut stream = Group::default();
        for (index, (table, order, n)) in streams::with_schedule(seed, middle, shifted)
            .into_iter()
            .enumerate()
        {
            let model = setup(5, table, &order, n);
            let menu = audits::candidates(memory, &model, &order[n..]);
            let phase = usize::from(shifted(index));
            for i in [phase, 2] {
                if menu.is_empty() {
                    groups[i].empty += 1;
                } else {
                    groups[i].checks += 1;
                }
            }
            if menu.is_empty() {
                continue;
            }
            let held = monitor.pooled().suspended;
            let decisions: Vec<_> = menu
                .iter()
                .map(|&x| {
                    let d = trust.assess(&monitor, &model, x).unwrap().unwrap();
                    let mut holds = [false; 7];
                    holds[1] = held;
                    holds[2] = d.withhold;
                    for (i, rule) in rules.iter().enumerate() {
                        let forecast = rule.predict(&monitor, &model, x).unwrap();
                        assert!(forecast.is_none() || forecast == Some(d.forecast));
                        holds[i + 3] = forecast.is_none();
                    }
                    (d, holds)
                })
                .collect();
            // The chosen audit is shared, and is the only feedback paid for.
            let audit = audits::check(&mut monitor, &model, &menu, table);
            assert_eq!(audit.context(), decisions[0].0.context);
            for (&x, (d, holds)) in menu.iter().zip(decisions) {
                let error = d.forecast != truth(table, x);
                for i in [phase, 2] {
                    groups[i].record(d.context, holds, error);
                }
                stream.record(d.context, holds, error);
            }
        }
        let scores = stream.scores();
        for (i, row) in pairs.iter_mut().enumerate() {
            use std::cmp::Ordering::*;
            row[match scores[6].cmp(&scores[i]) {
                Greater => 0,
                Equal => 1,
                Less => 2,
            }] += 1;
        }
    }
    writeln!(out, "\n{middle:?} short={short}").unwrap();
    for (group, name) in groups.iter().zip(["normal", "shift", "all"]) {
        group.print(out, name);
    }
    writeln!(out, "pairs W/T/L vs first six policies {pairs:?}").unwrap();
}

fn run() -> String {
    let mut out = String::new();
    let memory = train(&mut out);
    let rows = audits::collect(&memory);
    let trust = Trust::fit(&memory, &rows).unwrap();
    writeln!(out, "training audits={}", rows.len()).unwrap();
    use SearchSpace::*;
    let rules = [Current, Errors, Single, Pairs].map(|space| {
        let rule = Invention::fit(&memory, &rows, space).unwrap();
        writeln!(
            out,
            "{space:?} score={} questions={:?} withhold={:04b}",
            rule.training_utility(),
            rule.questions(),
            rule.table()
        )
        .unwrap();
        rule
    });
    for middle in audits::CONDITIONS {
        evaluate(&mut out, &memory, &trust, &rules, middle, false);
    }
    for middle in [Middle::Triple, Middle::Random] {
        evaluate(&mut out, &memory, &trust, &rules, middle, true);
    }
    out
}

fn main() {
    print!("{}", run());
}

#[test]
fn replay() {
    assert_eq!(run(), include_str!("../studies/invention.txt"));
}

#[test]
fn short_shifts_only_change_the_declared_episodes() {
    let base = streams::stream(501, Middle::Stable);
    for middle in [Middle::Triple, Middle::Random] {
        let shifted = streams::with_schedule(501, middle, |i| (32..64).contains(&(i % 96)));
        let mut changes = [0; 3];
        for (i, (a, b)) in base.iter().zip(shifted).enumerate() {
            assert_eq!(a.1, b.1);
            assert_eq!(a.2, b.2);
            if a.0 != b.0 {
                assert!((32..64).contains(&(i % 96)));
                changes[i / 96] += 1;
            }
        }
        assert!(changes.iter().all(|n| *n > 0));
    }
}
