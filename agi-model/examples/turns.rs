//! Frozen study in studies/turns-protocol.md. Only the host sees the truth table.
use agi_model::{Agent, Body, Goal, Intention, Offer, Policy, Window};
use std::fmt::Write;

fn calendar(mask: u8) -> Vec<Window> {
    let sensor = |input, opens, closes, cost, ticks| Window {
        offer: Offer { input, cost, ticks },
        opens,
        closes,
    };
    let mut menu = vec![
        sensor(3, 0, 2, 1, 1),
        sensor(4, 0, 1, 2, 2),
        sensor(5, 1, 4, 2, 1),
        sensor(6, 3, 5, 1, 1),
    ];
    if mask & 1 != 0 {
        menu.push(sensor(0, 1, 1, 4, 2));
    }
    if mask & 2 != 0 {
        menu.push(sensor(7, 3, 4, 4, 2));
    }
    menu
}

#[derive(Default)]
struct Counts {
    correct: u32,
    wrong: u32,
    open: u32,
}

impl Counts {
    fn record(&mut self, answer: Option<bool>, truth: bool) {
        match answer {
            Some(x) if x == truth => self.correct += 1,
            Some(_) => self.wrong += 1,
            None => self.open += 1,
        }
    }
}

#[derive(Default)]
struct Stats {
    targets: Counts,
    direct: u32,
    stake: u32,
    energy: u32,
    queries: u32,
    waits: u32,
    dispatch: Counts,
    unseen: Counts,
}

fn episode(menu: &[Window], rate: u32, table: u8, policy: Policy) -> Stats {
    let truth = |input: u64| table & (1 << input) != 0;
    let mut agent = Agent::new(
        3,
        1,
        &[(1, truth(1)), (2, truth(2))],
        Body {
            available: 4,
            capacity: 6,
            reserve: 1,
            recovery: rate,
        },
        &[
            Intention {
                goal: Goal { input: 0, stake: 3 },
                deadline: 3,
            },
            Intention {
                goal: Goal { input: 7, stake: 5 },
                deadline: 6,
            },
        ],
    )
    .unwrap();
    let mut s = Stats::default();
    for tick in 0..=6 {
        assert_eq!(agent.now(), tick);
        if let Some(ticket) = agent.pending().filter(|t| t.ready_at() == tick).cloned() {
            let answer = truth(ticket.offer().input);
            s.dispatch.record(ticket.prior(), answer);
            let update = agent.resolve(&ticket, answer).unwrap();
            assert!(update.new_observation);
            assert_eq!(update.prior, ticket.prior());
        }
        if agent.pending().is_none() {
            if let Some(p) = agent.plan(policy, menu).unwrap() {
                if p.starts_at() == tick {
                    let ticket = agent.start(&p, menu).unwrap();
                    s.queries += 1;
                    s.energy += ticket.offer().cost;
                    assert!(agent.body().available >= agent.body().reserve);
                } else {
                    assert!(p.starts_at() > tick);
                    s.waits += 1;
                }
            }
        }
        agent.advance(1).unwrap();
    }
    assert!(agent.pending().is_none());
    assert_eq!(agent.model().evidence().len(), 2 + s.queries as usize);
    assert_eq!(agent.decisions().len(), 2);
    for d in agent.decisions() {
        let goal = d.intention.goal;
        let actual = truth(goal.input);
        s.targets.record(d.answer, actual);
        if d.answer == Some(actual) {
            s.stake += goal.stake;
        }
        if d.observed {
            assert_eq!(d.answer, Some(actual));
            s.direct += 1;
        }
    }
    for input in 3..=6 {
        if agent.model().observed(input).unwrap().is_none() {
            s.unseen
                .record(agent.model().predict(input).unwrap(), truth(input));
        }
    }
    s
}

const NAMES: [&str; 5] = ["first", "inquiry", "focus", "deliberate", "rotated"];

#[derive(Default)]
struct Group {
    totals: [Stats; 5],
    pairs: [[usize; 3]; 2],
    episodes: usize,
}

impl Group {
    fn record(&mut self, row: &[Stats; 5]) {
        self.episodes += 1;
        for (pairs, other) in self.pairs.iter_mut().zip([2, 4]) {
            use std::cmp::Ordering::*;
            pairs[match row[3].stake.cmp(&row[other].stake) {
                Greater => 0,
                Equal => 1,
                Less => 2,
            }] += 1;
        }
        for (t, s) in self.totals.iter_mut().zip(row) {
            for (dst, src) in [
                (&mut t.targets, &s.targets),
                (&mut t.dispatch, &s.dispatch),
                (&mut t.unseen, &s.unseen),
            ] {
                dst.correct += src.correct;
                dst.wrong += src.wrong;
                dst.open += src.open;
            }
            t.direct += s.direct;
            t.stake += s.stake;
            t.energy += s.energy;
            t.queries += s.queries;
            t.waits += s.waits;
        }
    }

    fn print(&self, out: &mut String, name: &str) {
        writeln!(out, "{name} episodes={}", self.episodes).unwrap();
        writeln!(out, "policy      correct wrong open direct stake energy queries waits   dispatch C/W/O   unseen C/W/O").unwrap();
        for (label, s) in NAMES.iter().zip(&self.totals) {
            assert_eq!(s.targets.correct - s.direct, s.targets.wrong);
            assert_eq!(s.unseen.correct, s.unseen.wrong);
            assert_eq!(s.dispatch.correct, s.dispatch.wrong);
            writeln!(
                out,
                "{label:11} {:7} {:5} {:4} {:6} {:5} {:6} {:7} {:5}   {}/{}/{}   {}/{}/{}",
                s.targets.correct,
                s.targets.wrong,
                s.targets.open,
                s.direct,
                s.stake,
                s.energy,
                s.queries,
                s.waits,
                s.dispatch.correct,
                s.dispatch.wrong,
                s.dispatch.open,
                s.unseen.correct,
                s.unseen.wrong,
                s.unseen.open
            )
            .unwrap();
        }
        writeln!(
            out,
            "deliberate stake [win, tie, loss] vs focus {:?} vs rotated {:?}\n",
            self.pairs[0], self.pairs[1]
        )
        .unwrap();
    }
}

fn run() -> String {
    let mut groups: [Group; 8] = Default::default();
    for mask in 0..4 {
        let menu = calendar(mask);
        for rate in 0..3 {
            for table in 0..=u8::MAX {
                let row = [
                    Policy::First,
                    Policy::Inquiry,
                    Policy::Focus,
                    Policy::Deliberate,
                    Policy::AssumeRecovery((rate + 1) % 3),
                ]
                .map(|p| episode(&menu, rate, table, p));
                for idx in [0, 1 + mask as usize, 5 + rate as usize] {
                    groups[idx].record(&row);
                }
            }
        }
    }
    let mut out = String::new();
    for (group, label) in groups.iter().zip([
        "all",
        "neither",
        "only 0",
        "only 7",
        "both",
        "recovery 0",
        "recovery 1",
        "recovery 2",
    ]) {
        group.print(&mut out, label);
    }
    out.pop();
    out
}

fn main() {
    print!("{}", run());
}

#[test]
fn replay() {
    assert_eq!(run(), include_str!("../studies/turns.txt"));
}

// Post-run diagnostic, separate from the five frozen policies. Enumerate
// physical schedules from scratch, including arbitrary waits. This oracle
// sees only the calendar. No rule learner, forecasts or simulated replies.
#[cfg(test)]
fn direct_bound(menu: &[Window], rate: u32, now: u64, energy: u32, used: u64) -> u32 {
    if now >= 6 {
        return 0;
    }
    let mut best = direct_bound(menu, rate, now + 1, (energy + rate).min(6), used);
    for w in menu {
        let o = w.offer;
        let bit = 1 << o.input;
        if used & bit != 0 || o.cost >= energy || !(w.opens..=w.closes).contains(&now) {
            continue;
        }
        let end = now + u64::from(o.ticks);
        let stake = match o.input {
            0 if end <= 3 => 3,
            7 if end <= 6 => 5,
            _ => 0,
        };
        let next = (energy - o.cost + rate * o.ticks).min(6);
        best = best.max(stake + direct_bound(menu, rate, end, next, used | bit));
    }
    best
}

#[test]
fn separate_grounded_gain_from_guessing() {
    let mut bound = 0;
    for mask in 0..4 {
        let menu = calendar(mask);
        let direct: Vec<_> = menu
            .iter()
            .copied()
            .filter(|w| matches!(w.offer.input, 0 | 7))
            .collect();
        for rate in 0..3 {
            let stake = direct_bound(&menu, rate, 0, 4, 0);
            assert_eq!(stake, direct_bound(&direct, rate, 0, 4, 0));
            bound += 256 * stake;
        }
    }
    assert_eq!(bound, 7424);
    // Each unmeasured target has two equiprobable answers, even on an
    // adaptive path. Always guessing false there attains this ceiling.
    assert_eq!(bound + (3072 * 8 - bound) / 2, 16000);
}
