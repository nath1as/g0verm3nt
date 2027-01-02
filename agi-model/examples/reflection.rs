//! See studies/reflection-protocol.md. Only the host reads the hidden table.
#[path = "reflection/tasks.rs"]
mod tasks;

use agi_model::{
    Agent, Assessment, Body, Goal, Intention, Model, Offer, Policy, Reflection, Window,
};
use std::fmt::Write;

fn truth(table: u64, input: u64) -> bool {
    table & (1 << input) != 0
}

fn setup(width: usize, table: u64, order: &[u64], n: usize) -> Model {
    Model::replay(width, 1, order[..n].iter().map(|&x| (x, truth(table, x)))).unwrap()
}

fn agent(width: usize, m: &Model, menu: &[u64]) -> Agent {
    let goals: Vec<_> = menu
        .iter()
        .map(|&input| Intention {
            goal: Goal { input, stake: 1 },
            deadline: 1,
        })
        .collect();
    Agent::new(
        width,
        1,
        m.evidence(),
        Body {
            capacity: 1,
            available: 1,
            reserve: 0,
            recovery: 0,
        },
        &goals,
    )
    .unwrap()
}

fn window(input: u64) -> Window {
    Window {
        offer: Offer {
            input,
            cost: 1,
            ticks: 1,
        },
        opens: 0,
        closes: 0,
    }
}

fn train(out: &mut String) -> Reflection {
    let mut memory = Reflection::new();
    let mut rows = 0;
    let mut checks = 0;
    let mut misses = 0;
    for (table, order) in tasks::tasks(4) {
        for n in [4, 6, 8] {
            let model = setup(4, table, &order, n);
            rows += n;
            for &x in &order[n..] {
                if model.predict(x).unwrap().is_none() {
                    continue;
                }
                let mut a = agent(4, &model, &[x]);
                let menu = [window(x)];
                let p = a.plan(Policy::First, &menu).unwrap().unwrap();
                let t = a.start(&p, &menu).unwrap();
                a.advance(1).unwrap();
                let answer = truth(table, x);
                let (_, receipt) = memory.resolve(&mut a, &t, answer).unwrap();
                assert!(receipt.is_some());
                checks += 1;
                misses += usize::from(t.prior() != Some(answer));
            }
        }
    }
    writeln!(
        out,
        "train setup={rows} checks={checks} misses={misses} arity={} labels={:?}",
        memory.model().arity(),
        memory.model().evidence()
    )
    .unwrap();
    memory
}

const POLICIES: [&str; 5] = ["first", "inquiry", "rate", "reflection", "reverse"];

fn choices(m: &Model, memory: &Reflection, menu: &[u64], scores: &[Assessment]) -> [u64; 5] {
    let a = agent(5, m, menu);
    let windows: Vec<_> = menu.iter().copied().map(window).collect();
    let selected = a
        .plan_review(memory, &windows)
        .unwrap()
        .unwrap()
        .offer()
        .input;
    let inquiry = a
        .plan(Policy::Inquiry, &windows)
        .unwrap()
        .unwrap()
        .offer()
        .input;
    let mut rate = 0;
    let mut low = 0;
    let mut high = 0;
    let risk = |x: &Assessment| match x.risk {
        Some(true) => 2,
        None => 1,
        Some(false) => 0,
    };
    for (i, s) in scores.iter().enumerate() {
        let r = scores[rate];
        if (s.errors + 1) * (r.checks + 2) > (r.errors + 1) * (s.checks + 2) {
            rate = i;
        }
        if risk(s) < risk(&scores[low]) {
            low = i;
        }
        if risk(s) > risk(&scores[high]) {
            high = i;
        }
    }
    assert_eq!(selected, menu[high]);
    [menu[0], inquiry, menu[rate], selected, menu[low]]
}

#[derive(Default, Clone, Copy)]
struct Score {
    hit: usize,
    correct: usize,
    wrong: usize,
    open: usize,
}

fn score(model: &Model, table: u64, menu: &[u64], choice: u64) -> Score {
    let mut after = model.clone();
    let answer = truth(table, choice);
    let update = after.observe(choice, answer).unwrap();
    assert!(update.new_observation);
    let mut score = Score {
        hit: usize::from(update.prior.unwrap() != answer),
        ..Score::default()
    };
    for &x in menu {
        match after.predict(x).unwrap() {
            None => score.open += 1,
            Some(y) if y == truth(table, x) => score.correct += 1,
            Some(_) => score.wrong += 1,
        }
    }
    score
}

#[derive(Default)]
struct Group {
    empty: usize,
    single: usize,
    paid: usize,
    before: [usize; 2],
    // Each entry counts misses and total predictions.
    risk: [[usize; 2]; 5],
    scores: [Score; 5],
    hit_pairs: [[usize; 3]; 5],
    correct_pairs: [[usize; 3]; 5],
}

fn compare(a: usize, b: usize) -> usize {
    use std::cmp::Ordering::*;
    match a.cmp(&b) {
        Greater => 0,
        Equal => 1,
        Less => 2,
    }
}

impl Group {
    fn record(&mut self, scores: &[Score; 5], predictions: &[Assessment], wrong: &[bool]) {
        self.paid += 1;
        self.single += usize::from(predictions.len() == 1);
        for (s, &error) in predictions.iter().zip(wrong) {
            self.before[usize::from(error)] += 1;
            let index = match s.risk {
                None => 4,
                Some(y) => 2 * usize::from(s.checks < 4) + usize::from(y),
            };
            self.risk[index][0] += usize::from(error);
            self.risk[index][1] += 1;
        }
        for (i, s) in scores.iter().enumerate() {
            let total = &mut self.scores[i];
            total.hit += s.hit;
            total.correct += s.correct;
            total.wrong += s.wrong;
            total.open += s.open;
            self.hit_pairs[i][compare(scores[3].hit, s.hit)] += 1;
            self.correct_pairs[i][compare(scores[3].correct, s.correct)] += 1;
        }
    }

    fn print(&self, out: &mut String, name: &str) {
        writeln!(
            out,
            "{name} empty={} single={} paid={} before C/W={:?}",
            self.empty, self.single, self.paid, self.before
        )
        .unwrap();
        writeln!(
            out,
            "misses/total direct low,high inferred low,high unknown {:?}",
            self.risk
        )
        .unwrap();
        writeln!(
            out,
            "policy      hits correct wrong  open   reflection W/T/L hits and correct"
        )
        .unwrap();
        for (i, s) in self.scores.iter().enumerate() {
            assert_eq!(
                s.correct + s.wrong + s.open,
                self.before.iter().sum::<usize>()
            );
            writeln!(
                out,
                "{:10} {:5} {:7} {:5} {:5}   {:?} {:?}",
                POLICIES[i],
                s.hit,
                s.correct,
                s.wrong,
                s.open,
                self.hit_pairs[i],
                self.correct_pairs[i]
            )
            .unwrap();
        }
    }
}

fn evaluate(out: &mut String, memory: &Reflection, random: bool) {
    let mut groups: [Group; 4] = Default::default();
    let mut state = 12345;
    let mut random_table = 0;
    for (i, (structured, order)) in tasks::tasks(5).into_iter().enumerate() {
        if i % 8 == 0 {
            random_table = tasks::splitmix64(&mut state) & u64::from(u32::MAX);
        }
        let table = if random { random_table } else { structured };
        for (j, n) in [5, 8, 11].into_iter().enumerate() {
            let model = setup(5, table, &order, n);
            let (menu, predictions): (Vec<_>, Vec<_>) = order[n..]
                .iter()
                .filter_map(|&x| memory.assess(&model, x).unwrap().map(|s| (x, s)))
                .take(16)
                .unzip();
            if menu.is_empty() {
                groups[j].empty += 1;
                groups[3].empty += 1;
                continue;
            }
            // Commit all choices before revealing any further label.
            let choices = choices(&model, memory, &menu, &predictions);
            let scores = choices.map(|x| score(&model, table, &menu, x));
            let wrong: Vec<_> = menu
                .iter()
                .zip(&predictions)
                .map(|(&x, s)| s.forecast != truth(table, x))
                .collect();
            for index in [j, 3] {
                groups[index].record(&scores, &predictions, &wrong);
            }
        }
    }
    writeln!(
        out,
        "\n{}",
        if random { "unrestricted" } else { "structured" }
    )
    .unwrap();
    for (g, label) in groups
        .iter()
        .zip(["prefix 5", "prefix 8", "prefix 11", "all"])
    {
        g.print(out, label);
    }
}

fn run() -> String {
    let mut out = String::new();
    let memory = train(&mut out);
    evaluate(&mut out, &memory, false);
    evaluate(&mut out, &memory, true);
    out
}

fn main() {
    print!("{}", run());
}

#[test]
fn replay() {
    assert_eq!(run(), include_str!("../studies/reflection.txt"));
}

// Post-run interpretation. Never used to choose a measurement.
#[test]
fn inspect_learned_concept() {
    let memory = train(&mut String::new());
    let concept = memory.model().concept().unwrap();
    for key in 0..64 {
        assert_eq!(concept.eval(key).unwrap(), key & 0b010001 == 0);
        let expected = match key & 17 {
            0 => vec![17],
            17 => vec![1, 16],
            single => vec![single as u16],
        };
        assert_eq!(memory.reasons(key).unwrap().unwrap(), expected);
    }
}
