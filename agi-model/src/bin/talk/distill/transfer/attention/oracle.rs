//! Independent enumeration. Include the priority as bit 16 of each world.
//! It can be observed just like a field, but never changes a target label.
use super::*;

const CHECK: u32 = 1 << 16;

#[derive(Clone, Copy)]
struct World {
    value: u32,
    mass: u64,
    weights: [u32; 6],
}

fn search(worlds: &[World], menu: u32, left: usize, forced: Option<u32>) -> Cost {
    enumerate(worlds, menu, left, forced, None)
}

fn enumerate(
    worlds: &[World],
    menu: u32,
    left: usize,
    forced: Option<u32>,
    second: Option<usize>,
) -> Cost {
    let mut best = Cost {
        unsettled: 0,
        calls: 0,
    };
    for world in worlds {
        for (x, w) in TEST.into_iter().zip(world.weights) {
            if worlds
                .iter()
                .any(|other| (world.value ^ other.value) & (1 << x) != 0)
            {
                best.unsettled += u64::from(w) * world.mass;
            }
        }
    }
    if let Some(budget) = second {
        // All pairs of tables were materialized before the first action.
        // At task change carry the profile bit and expose the second table.
        let later = worlds
            .iter()
            .map(|w| World {
                value: (w.value & CHECK) | (w.value >> 17),
                ..*w
            })
            .collect::<Vec<_>>();
        let extra = search(&later, 9 | (menu & CHECK), budget, None);
        best.calls += extra.calls;
        best.unsettled += extra.unsettled;
    }
    if left == 0 {
        return best;
    }
    for index in 0..=16 {
        let bit = 1 << index;
        if menu & bit == 0 || forced.is_some_and(|f| f != bit) {
            continue;
        }
        let mut cost = Cost {
            unsettled: 0,
            calls: worlds.iter().map(|w| w.mass).sum(),
        };
        for reply in [0, bit] {
            let branch = worlds
                .iter()
                .copied()
                .filter(|w| w.value & bit == reply)
                .collect::<Vec<_>>();
            if !branch.is_empty() {
                let next = enumerate(&branch, menu ^ bit, left - 1, None, second);
                cost.unsettled += next.unsettled;
                cost.calls += next.calls;
            }
        }
        if forced.is_some() {
            return cost;
        }
        best = best.min(cost);
    }
    best
}

#[test]
fn two_task_plans_match_explicit_table_pairs() {
    let a = [1, 0, 0, 0, 0, 0];
    let b = [0, 1, 0, 0, 0, 0];
    for tables in [vec![0u16, 3, 12, 15], vec![0, 15, 4, 9, 10], vec![8, 2, 7]] {
        for odds in [[1, 1], [3, 1]] {
            let mut worlds = Vec::new();
            for &t in &tables {
                for &u in &tables {
                    for (i, weights) in [a, b].into_iter().enumerate() {
                        worlds.push(World {
                            value: u32::from(t) | ((i as u32) << 16) | (u32::from(u) << 17),
                            mass: u64::from(odds[i]),
                            weights,
                        });
                    }
                }
            }
            for budget in 1..=3 {
                let mut planner = Planner::reviewing(a, b, odds);
                planner.extend(&tables, 9, budget, 1).unwrap();
                for forced in [None, Some(1), Some(8), Some(CHECK)] {
                    let cost = match forced {
                        None => planner.best(&tables, 9, 0, budget),
                        Some(CHECK) => planner.check(&tables, 9, 0, budget).unwrap(),
                        Some(bit) => {
                            planner.forced(&tables, 9, 0, budget, u64::from(bit.trailing_zeros()))
                        }
                    };
                    assert_eq!(
                        cost,
                        enumerate(&worlds, 9 | CHECK, budget, forced, Some(budget))
                    );
                }
            }
        }
    }
}

#[test]
fn priority_product_matches_exhaustive_reference() {
    // Inputs 0 and 3 probe two facts. Goals 1 and 2 can agree,
    // disagree or remain underdetermined after those probes.
    let pool = [0, 3, 12, 15, 2, 8, 7, 9];
    for mask in 1u16..256 {
        let tables = pool
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, t)| *t)
            .collect::<Vec<_>>();
        for (a, b, odds) in [
            ([1, 0, 0, 0, 0, 0], [0, 2, 0, 0, 0, 0], [1, 3]),
            ([u32::MAX; 6], [0; 6], [255, 254]),
            ([1; 6], [1; 6], [1, 1]),
            ([0; 6], [0; 6], [1, 1]),
        ] {
            let worlds = tables
                .iter()
                .flat_map(|&t| {
                    [a, b]
                        .into_iter()
                        .enumerate()
                        .map(move |(i, weights)| World {
                            value: u32::from(t) | (i as u32) << 16,
                            mass: u64::from(odds[i]),
                            weights,
                        })
                })
                .collect::<Vec<_>>();
            for left in 0..=3 {
                let mut planner = Planner::reviewing(a, b, odds);
                assert_eq!(
                    planner.best(&tables, 9, 0, left),
                    search(&worlds, 9 | CHECK, left, None)
                );
                assert_eq!(
                    planner.check(&tables, 9, 0, left),
                    (left > 0).then(|| search(&worlds, 9 | CHECK, left, Some(CHECK)))
                );
                if left > 0 {
                    for x in [0, 3] {
                        assert_eq!(
                            planner.forced(&tables, 9, 0, left, x),
                            search(&worlds, 9 | CHECK, left, Some(1 << x))
                        );
                    }
                }
            }
        }
    }
}
