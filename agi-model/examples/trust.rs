//! Prequential evaluation on new streams. See studies/trust-protocol.md.
#[path = "reflection/common.rs"]
mod common;
#[path = "reliability/streams.rs"]
mod streams;
#[path = "reflection/tasks.rs"]
mod tasks;

use agi_model::{Audit, Model, Reflection, Reliability, Trust};
use common::{agent, setup, train, truth, window};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use streams::Middle;

const CONDITIONS: [Middle; 3] = [Middle::Stable, Middle::Triple, Middle::Random];
const NAMES: [&str; 7] = [
    "fixed", "pooled", "local", "abstain", "arity", "lookup", "learned",
];

fn candidates(memory: &Reflection, model: &Model, remaining: &[u64]) -> Vec<u64> {
    remaining
        .iter()
        .copied()
        .filter(|&x| {
            memory
                .assess(model, x)
                .unwrap()
                .is_some_and(|a| a.risk == Some(false))
        })
        .take(16)
        .collect()
}

fn check(monitor: &mut Reliability, model: &Model, menu: &[u64], table: u64) -> Audit {
    let mut a = agent(5, model, menu);
    let windows: Vec<_> = menu.iter().copied().map(window).collect();
    let p = monitor.plan(&a, &windows, false).unwrap().unwrap();
    let ticket = a.start(&p, &windows).unwrap();
    assert_eq!(ticket.offer().input, menu[0]);
    a.advance(1).unwrap();
    monitor
        .resolve(&mut a, &ticket, truth(table, menu[0]))
        .unwrap()
}

fn collect(memory: &Reflection) -> Vec<Audit> {
    let mut rows = Vec::new();
    for middle in CONDITIONS {
        for seed in 101..=116 {
            let mut monitor = Reliability::new(memory);
            for (table, order, n) in streams::stream(seed, middle) {
                let model = setup(5, table, &order, n);
                let menu = candidates(memory, &model, &order[n..]);
                if !menu.is_empty() {
                    rows.push(check(&mut monitor, &model, &menu, table));
                }
            }
        }
    }
    rows
}

#[derive(Default)]
struct Group {
    checks: usize,
    // correct, wrong, withheld
    counts: [[i64; 3]; 7],
    // context source, count / changes / delta
    sources: [[i64; 3]; 3],
}

impl Group {
    fn record(&mut self, source: usize, hold: [bool; 7], error: bool) {
        for (c, &withheld) in self.counts.iter_mut().zip(&hold) {
            c[if withheld { 2 } else { usize::from(error) }] += 1;
        }
        let row = &mut self.sources[source];
        row[0] += 1;
        row[1] += i64::from(hold[6] != hold[5]);
        row[2] += (i64::from(hold[5]) - i64::from(hold[6])) * if error { -2 } else { 1 };
    }

    fn scores(&self) -> [i64; 7] {
        self.counts.map(|[c, w, _]| c - 2 * w)
    }

    fn print(&self, out: &mut String, label: &str) {
        let scores = self.scores();
        assert_eq!(
            self.sources.iter().map(|s| s[2]).sum::<i64>(),
            scores[6] - scores[5]
        );
        writeln!(out,"{label} checks={} contexts [total, changes, delta vs lookup] labeled/inferred/open {:?}",self.checks,self.sources).unwrap();
        writeln!(out, "policy    correct wrong withheld utility").unwrap();
        for (i, [c, w, h]) in self.counts.iter().enumerate() {
            writeln!(
                out,
                "{:<9} {:7} {:5} {:8} {:7}",
                NAMES[i], c, w, h, scores[i]
            )
            .unwrap();
        }
    }
}

fn evaluate(
    out: &mut String,
    memory: &Reflection,
    rule: &Trust,
    middle: Middle,
    folds: Option<&BTreeMap<u64, Trust>>,
) {
    let mut groups: [Group; 4] = Default::default();
    let mut pairs = [[0; 3]; 2];
    let seeds = if folds.is_some() {
        301..=332
    } else {
        201..=232
    };
    for seed in seeds {
        let mut monitor = Reliability::new(memory);
        let mut stream = Group::default();
        for (index, (table, order, n)) in streams::stream(seed, middle).into_iter().enumerate() {
            let model = setup(5, table, &order, n);
            let menu = candidates(memory, &model, &order[n..]);
            if menu.is_empty() {
                continue;
            }
            let held = monitor.pooled().suspended;
            let decisions: Vec<_> = menu
                .iter()
                .map(|&x| {
                    let active = if let Some(folds) = folds {
                        let key = monitor.context(&model, x).unwrap().unwrap();
                        // No fold is necessary for a key absent from all training checks.
                        folds.get(&key).unwrap_or(rule)
                    } else {
                        rule
                    };
                    let d = active.assess(&monitor, &model, x).unwrap().unwrap();
                    if folds.is_some() {
                        assert!(d.label.is_none());
                    }
                    let source = if d.label.is_some() {
                        0
                    } else if d.judgment.is_some() {
                        1
                    } else {
                        2
                    };
                    let local = monitor.predict(&model, x).unwrap().is_none();
                    (
                        d,
                        source,
                        [
                            false,
                            held,
                            local,
                            true,
                            model.arity() > 2,
                            d.label.unwrap_or(held),
                            d.withhold,
                        ],
                    )
                })
                .collect();
            // The one shared check affects only later episodes.
            let audit = check(&mut monitor, &model, &menu, table);
            assert_eq!(decisions[0].0.context, audit.context());
            let phase = index / 96;
            groups[phase].checks += 1;
            groups[3].checks += 1;
            for (&x, (d, source, withheld)) in menu.iter().zip(decisions) {
                let error = d.forecast != truth(table, x);
                for group in [phase, 3] {
                    groups[group].record(source, withheld, error);
                }
                stream.record(source, withheld, error);
            }
        }
        let scores = stream.scores();
        for (row, rival) in pairs.iter_mut().zip([1, 5]) {
            use std::cmp::Ordering::*;
            row[match scores[6].cmp(&scores[rival]) {
                Greater => 0,
                Equal => 1,
                Less => 2,
            }] += 1;
        }
    }
    writeln!(out, "\n{middle:?}").unwrap();
    for (group, name) in groups.iter().zip(["initial", "middle", "return", "all"]) {
        group.print(out, name);
    }
    writeln!(
        out,
        "learned W/T/L vs pooled {:?} vs lookup {:?}",
        pairs[0], pairs[1]
    )
    .unwrap();
}

fn run(holdout: bool) -> String {
    let mut out = String::new();
    let memory = train(&mut out);
    let audits = collect(&memory);
    let rule = Trust::fit(&memory, &audits).unwrap();
    writeln!(
        out,
        "train checks={} arity={} labels={:?}",
        audits.len(),
        rule.model().arity(),
        rule.model().evidence()
    )
    .unwrap();
    let folds = holdout.then(|| {
        let keys: BTreeSet<_> = audits.iter().map(Audit::context).collect();
        writeln!(out, "holdout seeds 301..=332 folds={}", keys.len()).unwrap();
        keys.into_iter()
            .map(|key| {
                let other: Vec<_> = audits
                    .iter()
                    .filter(|a| a.context() != key)
                    .cloned()
                    .collect();
                (key, Trust::fit(&memory, &other).unwrap())
            })
            .collect()
    });
    for middle in CONDITIONS {
        evaluate(&mut out, &memory, &rule, middle, folds.as_ref());
    }
    out
}

fn main() {
    print!(
        "{}",
        run(std::env::args().nth(1).as_deref() == Some("--holdout"))
    );
}

#[test]
fn replay() {
    assert_eq!(run(false), include_str!("../studies/trust.txt"));
}

#[test]
fn holdout_replay() {
    assert_eq!(run(true), include_str!("../studies/trust-holdout.txt"));
}
