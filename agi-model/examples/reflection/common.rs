use super::tasks;
use agi_model::{Agent, Body, Goal, Intention, Model, Offer, Policy, Reflection, Window};
use std::fmt::Write;

pub(super) fn truth(table: u64, input: u64) -> bool {
    table & (1 << input) != 0
}

pub(super) fn setup(width: usize, table: u64, order: &[u64], n: usize) -> Model {
    Model::replay(width, 1, order[..n].iter().map(|&x| (x, truth(table, x)))).unwrap()
}

pub(super) fn agent(width: usize, m: &Model, menu: &[u64]) -> Agent {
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

pub(super) fn window(input: u64) -> Window {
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

pub(super) fn train(out: &mut String) -> Reflection {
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
