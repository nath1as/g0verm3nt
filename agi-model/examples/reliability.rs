//! Frozen-stream checks in studies/reliability-protocol.md.
#[path = "reflection/common.rs"]
mod common;
#[path = "reliability/streams.rs"]
mod streams;
#[path = "reflection/tasks.rs"]
mod tasks;

use agi_model::{Reflection, Reliability};
use common::{agent, setup, train, truth, window};
use std::fmt::Write;
use streams::Middle;

const NAMES: [&str; 5] = ["fixed", "pooled", "local", "retest", "abstain"];

#[derive(Default, Copy, Clone)]
struct Score {
    correct: i64,
    wrong: i64,
    withheld: i64,
}

impl Score {
    fn record(&mut self, forecast: Option<bool>, answer: bool) {
        match forecast {
            Some(y) if y == answer => self.correct += 1,
            Some(_) => self.wrong += 1,
            None => self.withheld += 1,
        }
    }

    fn utility(&self) -> i64 {
        self.correct - 2 * self.wrong
    }
}

#[derive(Default)]
struct Group {
    scores: [Score; 5],
    checks: usize,
    empty: usize,
    changed: usize,
}

#[derive(Default)]
struct Events {
    first: Option<usize>,
    recovered: Option<usize>,
    active: [usize; 3],
    end: bool,
}

impl Events {
    fn update(&mut self, index: usize, suspended: bool) {
        let phase = index / 96;
        if suspended {
            self.active[phase] += 1;
            if phase == 1 {
                self.first.get_or_insert(index % 96);
            }
        } else if phase == 2 && self.first.is_some() {
            self.recovered.get_or_insert(index % 96);
        }
        self.end = suspended;
    }
}

#[derive(Default)]
struct Summary {
    groups: [Group; 4],
    pairs: [[usize; 3]; 5],
    events: [Vec<Events>; 3],
}

impl Summary {
    fn run(&mut self, memory: &Reflection, seed: u64, middle: Middle) {
        let mut common = Reliability::new(memory);
        let mut retest = Reliability::new(memory);
        let mut events: [Events; 3] = Default::default();
        let mut stream_scores = [Score::default(); 5];

        for (index, (table, order, n)) in streams::stream(seed, middle).into_iter().enumerate() {
            let model = setup(5, table, &order, n);
            let menu: Vec<_> = order[n..]
                .iter()
                .copied()
                .filter(|&x| {
                    memory
                        .assess(&model, x)
                        .unwrap()
                        .is_some_and(|a| a.risk == Some(false))
                })
                .take(16)
                .collect();
            let phase = index / 96;
            if menu.is_empty() {
                self.groups[phase].empty += 1;
                self.groups[3].empty += 1;
            } else {
                // Commit forecasts and both paid choices before looking at any answer.
                let predictions: Vec<_> = menu
                    .iter()
                    .map(|&x| {
                        let fixed = model.predict(x).unwrap();
                        let pooled = if common.pooled().suspended {
                            None
                        } else {
                            fixed
                        };
                        [
                            fixed,
                            pooled,
                            common.predict(&model, x).unwrap(),
                            retest.predict(&model, x).unwrap(),
                            None,
                        ]
                    })
                    .collect();
                let windows: Vec<_> = menu.iter().copied().map(window).collect();
                let dispatch = |monitor: &Reliability, prioritize| {
                    let mut a = agent(5, &model, &menu);
                    let p = monitor.plan(&a, &windows, prioritize).unwrap().unwrap();
                    let t = a.start(&p, &windows).unwrap();
                    a.advance(1).unwrap();
                    (a, t)
                };
                let (mut a, t) = dispatch(&common, false);
                let (mut b, u) = dispatch(&retest, true);
                assert_eq!(t.offer().input, menu[0]);
                for group in [phase, 3] {
                    self.groups[group].checks += 1;
                    self.groups[group].changed += usize::from(t.offer() != u.offer());
                }
                for (&x, row) in menu.iter().zip(predictions) {
                    let answer = truth(table, x);
                    for (i, p) in row.into_iter().enumerate() {
                        stream_scores[i].record(p, answer);
                        self.groups[phase].scores[i].record(p, answer);
                        self.groups[3].scores[i].record(p, answer);
                    }
                }
                common
                    .resolve(&mut a, &t, truth(table, t.offer().input))
                    .unwrap();
                retest
                    .resolve(&mut b, &u, truth(table, u.offer().input))
                    .unwrap();
            }
            events[0].update(index, common.pooled().suspended);
            events[1].update(index, common.statuses().any(|(_, s)| s.suspended));
            events[2].update(index, retest.statuses().any(|(_, s)| s.suspended));
        }
        for (i, s) in stream_scores.iter().enumerate() {
            use std::cmp::Ordering::*;
            self.pairs[i][match s.utility().cmp(&stream_scores[0].utility()) {
                Greater => 0,
                Equal => 1,
                Less => 2,
            }] += 1;
        }
        for (bucket, event) in self.events.iter_mut().zip(events) {
            bucket.push(event);
        }
    }

    fn print(&self, out: &mut String, middle: Middle) {
        writeln!(out, "\n{middle:?}").unwrap();
        for (i, (g, name)) in self
            .groups
            .iter()
            .zip(["initial", "middle", "return", "all"])
            .enumerate()
        {
            writeln!(
                out,
                "{name} checks={} empty={} different_audits={}",
                g.checks, g.empty, g.changed
            )
            .unwrap();
            writeln!(out, "policy   correct wrong withheld utility").unwrap();
            for (p, s) in g.scores.iter().enumerate() {
                write!(
                    out,
                    "{:<8} {:7} {:5} {:8} {:7}",
                    NAMES[p],
                    s.correct,
                    s.wrong,
                    s.withheld,
                    s.utility()
                )
                .unwrap();
                if i == 3 {
                    write!(out, "   W/T/L {:?}", self.pairs[p]).unwrap();
                }
                writeln!(out).unwrap();
            }
        }
        for (events, name) in self.events.iter().zip(&NAMES[1..4]) {
            let offsets = |f: fn(&Events) -> Option<usize>| {
                events
                    .iter()
                    .map(|e| f(e).map_or("-".to_owned(), |n| n.to_string()))
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let active: [usize; 3] =
                std::array::from_fn(|i| events.iter().map(|e| e.active[i]).sum());
            writeln!(
                out,
                "{name} suspended ticks {active:?} still suspended at end {}",
                events.iter().filter(|e| e.end).count()
            )
            .unwrap();
            writeln!(out, "  first suspension [{}]", offsets(|e| e.first)).unwrap();
            writeln!(out, "  return clear     [{}]", offsets(|e| e.recovered)).unwrap();
        }
    }
}

fn run() -> String {
    let mut out = String::new();
    let memory = train(&mut out);
    for middle in [Middle::Stable, Middle::Triple, Middle::Random] {
        let mut summary = Summary::default();
        for seed in 1..=16 {
            summary.run(&memory, seed, middle);
        }
        summary.print(&mut out, middle);
    }
    out
}

fn main() {
    print!("{}", run());
}

#[test]
fn replay() {
    assert_eq!(run(), include_str!("../studies/reliability.txt"));
}

#[test]
fn a_shared_check_counts_once_in_each_history_and_retracts_everywhere() {
    let memory = train(&mut String::new());
    let mut monitor = Reliability::new(&memory);
    // Find an actual dispatch whose inference has both sufficient reasons.
    for (table, order, n) in streams::stream(1, Middle::Stable) {
        let model = setup(5, table, &order, n);
        for &x in &order[n..] {
            let Some(a) = memory.assess(&model, x).unwrap() else {
                continue;
            };
            if monitor.reasons(a.signature).unwrap().len() != 2 {
                continue;
            }
            let mut receiver = agent(5, &model, &[x]);
            let menu = [window(x)];
            let p = monitor.plan(&receiver, &menu, false).unwrap().unwrap();
            let t = receiver.start(&p, &menu).unwrap();
            receiver.advance(1).unwrap();
            monitor.resolve(&mut receiver, &t, !a.forecast).unwrap();
            assert_eq!(monitor.pooled().errors, 1);
            assert_eq!(monitor.statuses().filter(|(_, s)| s.errors == 1).count(), 2);
            monitor.forget(&t).unwrap();
            assert_eq!(monitor.pooled().checks, 0);
            assert!(monitor.statuses().all(|(_, s)| s.checks == 0));
            return;
        }
    }
    panic!("expected a forecast with two reasons");
}
