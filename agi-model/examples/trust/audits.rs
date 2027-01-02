use super::{
    common::{agent, setup, truth, window},
    streams::{self, Middle},
};
use agi_model::{Audit, Model, Reflection, Reliability};
pub(super) const CONDITIONS: [Middle; 3] = [Middle::Stable, Middle::Triple, Middle::Random];
pub(super) fn candidates(memory: &Reflection, model: &Model, remaining: &[u64]) -> Vec<u64> {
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

pub(super) fn check(monitor: &mut Reliability, model: &Model, menu: &[u64], table: u64) -> Audit {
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

pub(super) fn collect(memory: &Reflection) -> Vec<Audit> {
    collect_range(memory, 101..=116)
}

pub(super) fn collect_range(
    memory: &Reflection,
    seeds: std::ops::RangeInclusive<u64>,
) -> Vec<Audit> {
    let mut rows = Vec::new();
    for middle in CONDITIONS {
        for seed in seeds.clone() {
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
