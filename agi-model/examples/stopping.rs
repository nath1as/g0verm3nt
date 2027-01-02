#[path = "trust/audits.rs"]
mod audits;
#[path = "reflection/common.rs"]
mod common;
#[path = "reliability/streams.rs"]
mod streams;
#[path = "reflection/tasks.rs"]
mod tasks;
#[path = "stopping/timing.rs"]
mod timing;

use agi_model::{Model, Reflection, Reliability, StopMode, Stopping};
use common::{setup, train, truth};
use std::fmt::Write;

const NAMES: [&str; 8] = [
    "step1", "step2", "step3", "final", "selected", "adaptive", "uniform", "eager",
];
const FINAL: usize = 3;
const SELECTED: usize = 4;
const ADAPTIVE: usize = 5;

#[derive(Default, Copy, Clone)]
struct Score {
    counts: [i64; 3],
    reads: u64,
    changes: usize,
    paid: i64,
    paid_changes: usize,
}
impl Score {
    fn utility(self) -> i64 {
        self.counts[0] - 2 * self.counts[1]
    }
}

#[derive(Default)]
struct Group {
    checks: usize,
    empty: usize,
    scores: [Score; 8],
}

type Decisions = [(bool, u32); 8];

impl Group {
    fn record(&mut self, answers: &Decisions, wrong: bool, paid: bool) {
        for (i, &(hold, reads)) in answers.iter().enumerate() {
            let slot = if hold { 2 } else { usize::from(wrong) };
            let s = &mut self.scores[i];
            s.counts[slot] += 1;
            s.reads += u64::from(reads);
            let changed = usize::from(hold != answers[ADAPTIVE].0);
            s.changes += changed;
            if paid {
                s.paid_changes += changed;
                s.paid += [1, -2, 0][slot];
            }
        }
    }

    fn print(&self, out: &mut String, label: &str) {
        writeln!(out, "{label} checks={} empty={}", self.checks, self.empty).unwrap();
        writeln!(
            out,
            "policy   correct wrong withheld utility   reads changes delta   paid changes delta"
        )
        .unwrap();
        let a = self.scores[ADAPTIVE];
        for (name, &s) in NAMES.iter().zip(&self.scores) {
            let [c, w, h] = s.counts;
            writeln!(
                out,
                "{name:<8} {c:7} {w:5} {h:8} {:7} {:7} {:7} {:+5} {:6} {:7} {:+5}",
                s.utility(),
                s.reads,
                s.changes,
                a.utility() - s.utility(),
                s.paid,
                s.paid_changes,
                a.paid - s.paid
            )
            .unwrap();
        }
    }
}

fn decide(rule: &Stopping, monitor: &Reliability, model: &Model, x: u64) -> Decisions {
    let program = rule.program();
    let trace = program.trace(monitor, model, x).unwrap().unwrap();
    let mut row = [(false, 0); 8];
    use StopMode::*;
    for (i, mode) in [
        Step(0),
        Step(1),
        Step(2),
        Final,
        Selected,
        Adaptive,
        Uniform,
    ]
    .into_iter()
    .enumerate()
    {
        let d = rule.inspect(mode, monitor, model, x).unwrap().unwrap();
        row[i] = (d.withhold, d.mask.count_ones());
    }
    for (i, &hold) in trace.iter().enumerate() {
        assert_eq!(row[i].0, hold);
    }
    row[7] = (
        program.predict(monitor, model, x).unwrap().is_none(),
        program.compiled().unwrap().questions().len() as u32,
    );
    assert_eq!(row[SELECTED], row[rule.selected_step()]);
    assert_eq!(row[6].0, row[FINAL].0);
    assert_eq!(row[7].0, row[FINAL].0);
    row
}

type Pairs = [[[usize; 3]; 2]; 2];

fn compare(pairs: &mut Pairs, stream: &Group) {
    let a = stream.scores[ADAPTIVE];
    for (pair, i) in pairs.iter_mut().zip([FINAL, SELECTED]) {
        let s = stream.scores[i];
        for (row, delta) in pair
            .iter_mut()
            .zip([a.utility() - s.utility(), a.paid - s.paid])
        {
            row[(1 - delta.signum()) as usize] += 1;
        }
    }
}

#[derive(Default)]
struct Results {
    groups: [Group; 3],
    pairs: Pairs,
}
impl Results {
    fn print(&self, out: &mut String, label: &str) {
        writeln!(out, "\n{label}").unwrap();
        for (g, l) in self.groups.iter().zip(["normal", "shift", "all"]) {
            g.print(out, l);
        }
        writeln!(
            out,
            "adaptive W/T/L [[all, paid] vs final, vs selected] {:?}",
            self.pairs
        )
        .unwrap();
    }
}

fn evaluate(
    out: &mut String,
    memory: &Reflection,
    programs: &[Stopping; 2],
    fields: usize,
    short: bool,
    overall: &mut [Results; 2],
) {
    let seeds = if short { 1101..=1132 } else { 1001..=1032 };
    let shifted = |i: usize| {
        fields > 2
            && if short {
                (32..64).contains(&(i % 96))
            } else {
                (96..192).contains(&i)
            }
    };
    let mut results: [Results; 2] = Default::default();
    for seed in seeds {
        let mut monitor = Reliability::new(memory);
        let mut streams: [Group; 2] = Default::default();
        for (index, (table, order, n)) in
            streams::with_fields(seed, |i| if shifted(i) { fields } else { 2 })
                .into_iter()
                .enumerate()
        {
            let model = setup(5, table, &order, n);
            let menu = audits::candidates(memory, &model, &order[n..]);
            let phase = usize::from(shifted(index));
            let decisions: Vec<_> = menu
                .iter()
                .map(|&x| {
                    let forecast = model.predict(x).unwrap().unwrap();
                    (
                        forecast,
                        programs.each_ref().map(|p| decide(p, &monitor, &model, x)),
                    )
                })
                .collect();
            if !menu.is_empty() {
                let audit = audits::check(&mut monitor, &model, &menu, table);
                assert_eq!(audit.error(), decisions[0].0 != truth(table, menu[0]));
            }
            for k in 0..2 {
                for result in [&mut results[k], &mut overall[k]] {
                    for i in [phase, 2] {
                        let g = &mut result.groups[i];
                        if menu.is_empty() {
                            g.empty += 1;
                        } else {
                            g.checks += 1;
                        }
                    }
                }
            }
            for (j, (&x, (forecast, rows))) in menu.iter().zip(decisions).enumerate() {
                let wrong = forecast != truth(table, x);
                for (k, row) in rows.iter().enumerate() {
                    streams[k].record(row, wrong, j == 0);
                    for result in [&mut results[k], &mut overall[k]] {
                        for i in [phase, 2] {
                            result.groups[i].record(row, wrong, j == 0);
                        }
                    }
                }
            }
        }
        for (k, stream) in streams.iter().enumerate() {
            compare(&mut results[k].pairs, stream);
            compare(&mut overall[k].pairs, stream);
        }
    }
    for (result, width) in results.iter().zip([1, 8]) {
        result.print(out, &format!("width={width} fields={fields} short={short}"));
    }
}

fn run(timing: bool) -> String {
    let mut out = String::new();
    let memory = train(&mut out);
    let training = audits::collect(&memory);
    let validation = audits::collect_range(&memory, 601..=608);
    let calibration = audits::collect_range(&memory, 901..=916);
    writeln!(
        out,
        "training={} validation={} calibration={}",
        training.len(),
        validation.len(),
        calibration.len()
    )
    .unwrap();
    let programs = [1, 8].map(|width| {
        let p = Stopping::fit(&memory, &training, &validation, &calibration, 4, width).unwrap();
        assert_eq!(p.program().program().len(), 4);
        writeln!(
            out,
            "width={width} calibration={:?} selected={} exits by code (one-based) {:?}",
            p.calibration_scores(),
            p.selected_step() + 1,
            p.adaptive_steps().iter().map(|s| s + 1).collect::<Vec<_>>()
        )
        .unwrap();
        p
    });
    if timing {
        return timing::measure(&memory, &training, &validation, &programs);
    }
    let mut overall = Default::default();
    for fields in 2..=5 {
        evaluate(&mut out, &memory, &programs, fields, false, &mut overall);
    }
    for fields in 3..=5 {
        evaluate(&mut out, &memory, &programs, fields, true, &mut overall);
    }
    for (result, width) in overall.iter().zip([1, 8]) {
        result.print(&mut out, &format!("overall width={width}"));
    }
    out
}

fn main() {
    print!(
        "{}",
        run(std::env::args().nth(1).as_deref() == Some("--timing"))
    );
}

#[test]
fn replay() {
    assert_eq!(run(false), include_str!("../studies/stopping.txt"));
}
