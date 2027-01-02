//! Reuse of learned judgments under the fixed recursion protocol.
#[path = "trust/audits.rs"]
mod audits;
#[path = "reflection/common.rs"]
mod common;
#[path = "reliability/streams.rs"]
mod streams;
#[path = "reflection/tasks.rs"]
mod tasks;

use agi_model::{Invention, RecursiveInvention, Reflection, Reliability, SearchSpace};
use common::{setup, train, truth};
use std::fmt::Write;

const NAMES: [&str; 7] = [
    "fixed",
    "pooled",
    "original",
    "refit",
    "flat32",
    "narrow",
    "recursive",
];
const ROOT: usize = 6;

#[derive(Default)]
struct Group {
    checks: usize,
    empty: usize,
    counts: [[i64; 3]; 7],
    changes: [usize; 7],
    paid: [i64; 7],
}

impl Group {
    fn record(&mut self, answers: [Option<bool>; 7], answer: bool, paid: bool) {
        for (i, p) in answers.iter().enumerate() {
            let slot = match p {
                None => 2,
                Some(y) => usize::from(*y != answer),
            };
            self.counts[i][slot] += 1;
            self.changes[i] += usize::from(*p != answers[ROOT]);
            if paid {
                self.paid[i] += [1, -2, 0][slot];
            }
        }
    }

    fn scores(&self) -> [i64; 7] {
        self.counts.map(|[c, w, _]| c - 2 * w)
    }

    fn print(&self, out: &mut String, label: &str) {
        writeln!(out, "{label} checks={} empty={}", self.checks, self.empty).unwrap();
        writeln!(
            out,
            "policy      correct wrong withheld utility  changes delta   paid delta"
        )
        .unwrap();
        let scores = self.scores();
        for (i, &[c, w, h]) in self.counts.iter().enumerate() {
            writeln!(
                out,
                "{:<11} {c:7} {w:5} {h:8} {:7} {:8} {:+5} {:6} {:+5}",
                NAMES[i],
                scores[i],
                self.changes[i],
                scores[ROOT] - scores[i],
                self.paid[i],
                self.paid[ROOT] - self.paid[i]
            )
            .unwrap();
        }
    }
}

fn evaluate(
    out: &mut String,
    memory: &Reflection,
    plain: &[Invention; 2],
    programs: &[RecursiveInvention; 3],
    fields: usize,
    short: bool,
) {
    let seeds = if short { 801..=832 } else { 701..=732 };
    let shifted = |i: usize| {
        fields > 2
            && if short {
                (32..64).contains(&(i % 96))
            } else {
                (96..192).contains(&i)
            }
    };
    let mut groups: [Group; 3] = Default::default();
    let mut pairs = [[0; 3]; ROOT];
    let mut steps = programs.each_ref().map(|p| vec![0i64; p.program().len()]);
    for seed in seeds {
        let mut monitor = Reliability::new(memory);
        let mut stream = Group::default();
        for (index, (table, order, n)) in
            streams::with_fields(seed, |i| if shifted(i) { fields } else { 2 })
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
                    let mut answers = [None; 7];
                    answers[0] = model.predict(x).unwrap();
                    if !held {
                        answers[1] = answers[0];
                    }
                    for (i, p) in plain.iter().enumerate() {
                        answers[2 + i] = p.predict(&monitor, &model, x).unwrap();
                    }
                    for (i, p) in programs.iter().enumerate() {
                        answers[4 + i] = p.predict(&monitor, &model, x).unwrap();
                    }
                    assert!(answers.iter().all(|&y| y.is_none() || y == answers[0]));
                    let traces = programs
                        .each_ref()
                        .map(|p| p.trace(&monitor, &model, x).unwrap().unwrap());
                    for (i, t) in traces.iter().enumerate() {
                        assert_eq!(t.last().copied(), Some(answers[i + 4].is_none()));
                    }
                    (answers, traces)
                })
                .collect();
            // The chosen reply is the only one delivered to the monitor.
            let audit = audits::check(&mut monitor, &model, &menu, table);
            assert_eq!(
                audit.error(),
                decisions[0].0[0] != Some(truth(table, menu[0]))
            );
            for (j, (&x, (row, traces))) in menu.iter().zip(decisions).enumerate() {
                let y = truth(table, x);
                for (s, t) in steps.iter_mut().zip(traces) {
                    for (score, hold) in s.iter_mut().zip(t) {
                        if !hold {
                            *score += if row[0] == Some(y) { 1 } else { -2 };
                        }
                    }
                }
                for i in [phase, 2] {
                    groups[i].record(row, y, j == 0);
                }
                stream.record(row, y, j == 0);
            }
        }
        let scores = stream.scores();
        for (i, row) in pairs.iter_mut().enumerate() {
            use std::cmp::Ordering::*;
            row[match scores[ROOT].cmp(&scores[i]) {
                Greater => 0,
                Equal => 1,
                Less => 2,
            }] += 1;
        }
    }
    for (i, s) in steps.iter().enumerate() {
        assert_eq!(s.last().copied(), Some(groups[2].scores()[4 + i]));
    }
    writeln!(out, "\nfields={fields} short={short}").unwrap();
    writeln!(out, "step utilities [flat32, narrow, recursive] {steps:?}").unwrap();
    for (group, name) in groups.iter().zip(["normal", "shift", "all"]) {
        group.print(out, name);
    }
    writeln!(out, "recursive W/T/L vs first six policies {pairs:?}").unwrap();
}

fn run() -> String {
    let mut out = String::new();
    let memory = train(&mut out);
    let training = audits::collect(&memory);
    let validation = audits::collect_range(&memory, 601..=608);
    let union: Vec<_> = training.iter().chain(&validation).cloned().collect();
    writeln!(
        out,
        "training={} validation={}",
        training.len(),
        validation.len()
    )
    .unwrap();
    let plain =
        [&training, &union].map(|rows| Invention::fit(&memory, rows, SearchSpace::Pairs).unwrap());
    for (name, rule) in NAMES[2..].iter().zip(&plain) {
        writeln!(
            out,
            "{name} fit={} args={:?} table={:04b}",
            rule.training_utility(),
            rule.questions(),
            rule.table()
        )
        .unwrap();
    }
    let programs = [(1, 32), (4, 1), (4, 8)].map(|(depth, width)| {
        RecursiveInvention::fit(&memory, &training, &validation, depth, width).unwrap()
    });
    for (name, rule) in NAMES[4..].iter().zip(&programs) {
        writeln!(
            out,
            "{name} accepted={:?} winner={} fit={} validation={}",
            rule.layer_sizes(),
            rule.winner(),
            rule.training_utility(),
            rule.validation_utility()
        )
        .unwrap();
        for (i, s) in rule.program().iter().enumerate() {
            writeln!(out, "  {i} args={:?} table={:04b}", s.arguments, s.table).unwrap();
        }
    }
    for fields in 2..=5 {
        evaluate(&mut out, &memory, &plain, &programs, fields, false);
    }
    for fields in 3..=5 {
        evaluate(&mut out, &memory, &plain, &programs, fields, true);
    }
    out
}

fn main() {
    print!("{}", run());
}

#[test]
fn replay() {
    assert_eq!(run(), include_str!("../studies/recursion.txt"));
}

#[test]
fn four_field_controls_keep_the_same_inputs_and_order() {
    let stable = streams::stream(701, streams::Middle::Stable);
    let novel = streams::with_fields(701, |i| if (96..192).contains(&i) { 4 } else { 2 });
    let mut full = false;
    for (i, (a, b)) in stable.iter().zip(novel).enumerate() {
        assert_eq!(a.1, b.1);
        assert_eq!(a.2, b.2);
        if !(96..192).contains(&i) {
            assert_eq!(a.0, b.0);
            continue;
        }
        let support = (0..5)
            .filter(|bit| (0..32).any(|x| truth(b.0, x) != truth(b.0, x ^ (1 << bit))))
            .count();
        assert!(support <= 4);
        full |= support == 4;
    }
    assert!(full);
}
