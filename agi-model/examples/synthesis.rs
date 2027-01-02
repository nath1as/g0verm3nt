//! Frozen transfer comparison. Only this host can see the target table.
#[path = "synthesis/worlds.rs"]
mod worlds;
use agi_model::synthesis::{Access, Assessment, Event, Mind};
use std::fmt::Write;

const NAMES: [&str; 5] = ["fresh", "features", "matched", "experienced", "control"];
const FULL: usize = 3;
fn read(table: u16, x: u64) -> bool {
    table & (1 << x) != 0
}

fn teach(tables: [u16; 2]) -> Mind {
    let mut mind = Mind::default();
    for (i, t) in tables.into_iter().enumerate() {
        mind.apply(Event::Begin {
            id: i as u64,
            budget: 16,
        })
        .unwrap();
        while let Some(q) = mind.status().unwrap().next {
            mind.apply(Event::Answer {
                revision: mind.revision(),
                input: q.input,
                value: read(t, q.input),
            })
            .unwrap();
        }
        let d = &mind.definitions()[i];
        for x in 0..16 {
            assert_eq!(d.concept().eval(x).unwrap(), read(t, x));
        }
    }
    mind
}

#[derive(Default)]
struct Score {
    counts: [[i64; 3]; 3],
    exact: [usize; 3],
    updates: usize,
    supports: usize,
    rejected: usize,
    pairs: [usize; 3],
    changed: usize,
}
fn utility([c, w, _]: [i64; 3]) -> i64 {
    c - 2 * w
}

impl Score {
    fn record(&mut self, table: u16, a: &Assessment, k: usize) -> i64 {
        assert!(a.initial_supports <= 66);
        self.supports += a.initial_supports;
        self.updates += a.updates;
        self.rejected += usize::from(a.explanations == 0);
        let mut counts = [[0; 3]; 3];
        for (x, &f) in a.forecasts.iter().enumerate() {
            let y = read(table, x as u64);
            if let Some(observed) = f.observed {
                assert_eq!(observed, y);
                continue;
            }
            for (row, v) in counts
                .iter_mut()
                .zip([f.best(), f.conditional, f.anticipated])
            {
                row[v.map_or(2, |p| usize::from(p != y))] += 1;
            }
        }
        for (i, row) in counts.iter().enumerate() {
            assert_eq!(row.iter().sum::<i64>(), 16 - k as i64);
            self.exact[i] += usize::from(row[0] == 16 - k as i64);
            for (total, n) in self.counts[i].iter_mut().zip(row) {
                *total += n;
            }
        }
        utility(counts[0])
    }
}
#[derive(Default)]
struct Report {
    scores: [[Score; 5]; 3],
    first: [usize; 13],
    unique: std::collections::BTreeSet<u16>,
}

fn trial(report: &mut Report, t: u16, m: &Mind, control: &Mind) {
    report.unique.insert(t);
    use Access::*;
    let mut policies = [
        m.trial(Fresh, 12).unwrap(),
        m.trial(Features, 12).unwrap(),
        m.trial(Full, 12).unwrap(),
        m.trial(Full, 12).unwrap(),
        control.trial(Full, 12).unwrap(),
    ];
    let mut changed = [false; 5];
    let mut first = 0;
    for k in 1..=12 {
        let mut inputs = policies.each_ref().map(|p| p.ask().unwrap().unwrap().input);
        assert_eq!(inputs[0], inputs[1]);
        inputs[2] = inputs[0];
        if inputs[FULL] != inputs[0] && first == 0 {
            first = k;
        }
        for (i, p) in policies.iter_mut().enumerate() {
            changed[i] |= inputs[i] != inputs[0];
            p.observe(inputs[i], read(t, inputs[i])).unwrap();
        }
        if k % 4 != 0 {
            continue;
        }
        let scores = &mut report.scores[k / 4 - 1];
        let assessments = policies.each_ref().map(|p| p.assess().unwrap());
        assert_eq!(policies[0].evidence(), policies[2].evidence());
        for i in 0..16 {
            assert_eq!(
                assessments[0].forecasts[i].conditional,
                assessments[1].forecasts[i].conditional
            );
            assert_eq!(
                assessments[1].forecasts[i].anticipated,
                assessments[2].forecasts[i].anticipated
            );
        }
        let utility: [i64; 5] = std::array::from_fn(|i| scores[i].record(t, &assessments[i], k));
        for (i, s) in scores.iter_mut().enumerate() {
            s.pairs[(1 - (utility[FULL] - utility[i]).signum()) as usize] += 1;
            s.changed += usize::from(changed[i]);
        }
    }
    report.first[first] += 1;
}

fn run() -> String {
    let mut out = String::new();
    let mut reports: [Report; 3] = Default::default();
    let mut confirmed = [0; 2];
    let mut overlaps = 0;
    for seed in 1..=128 {
        let c = worlds::curriculum(seed);
        let m = teach(c.taught);
        let control = teach(c.control);
        for (n, bank) in confirmed.iter_mut().zip([&m, &control]) {
            *n += bank.definitions().iter().filter(|d| d.anticipated).count();
        }
        overlaps += c.related.iter().filter(|t| c.shifted.contains(t)).count();
        for (r, tables) in reports.iter_mut().zip([c.related, c.shifted, c.unrelated]) {
            for t in tables {
                trial(r, t, &m, &control);
            }
        }
    }
    writeln!(out,"curricula=128 tasks_per_family=1280 teaching_checks_per_bank=4096 frozen_exact_of_256={confirmed:?} related_shifted_overlap={overlaps}").unwrap();
    for (family, r) in ["related", "shifted", "unrelated"].into_iter().zip(reports) {
        writeln!(
            out,
            "\n{family} first changed question vs fresh [same,1..12] {:?}",
            r.first
        )
        .unwrap();
        writeln!(
            out,
            "distinct target tables across curricula={}",
            r.unique.len()
        )
        .unwrap();
        for (k, scores) in [4, 8, 12].into_iter().zip(r.scores) {
            writeln!(out, "{family} checks={k} per task, paid={}", 1280 * k).unwrap();
            writeln!(out,"policy        [correct wrong open] utility exact | conditional counts utility exact | classifier counts utility exact | rejected updates supports changed experienced W/T/L").unwrap();
            for (name, s) in NAMES.iter().zip(scores) {
                write!(out, "{name:<12}").unwrap();
                for (counts, n) in s.counts.into_iter().zip(s.exact) {
                    write!(out, " {counts:?} {:6} {n:4} |", utility(counts)).unwrap();
                }
                writeln!(
                    out,
                    " {:4} {:6} {:5} {:4} {:?}",
                    s.rejected, s.updates, s.supports, s.changed, s.pairs
                )
                .unwrap();
            }
        }
    }
    out
}
fn main() {
    print!("{}", run());
}
#[test]
fn replay() {
    assert_eq!(run(), include_str!("../studies/synthesis.txt"));
}
