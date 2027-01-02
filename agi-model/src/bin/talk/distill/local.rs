//! Counterfactual inquiry under a local bound on sufficient reasons.
//! Each table may use different fields in each setting. Only replies
//! actually supplied by the teacher filter the family.
mod family;
pub(super) mod review;
use super::*;
use family::{family, reasons};
use std::collections::HashMap;
use std::sync::OnceLock;

type Plan = HashMap<(u16, u16), Choice>;

#[derive(Clone, Copy, Debug)]
struct Choice {
    // Numbers of unresolved (table, input) pairs at the six-question horizon.
    open: [usize; 2],
    next: Option<u64>,
}

fn solve(known: u16, yes: u16, tables: &[u16], cache: &mut Plan) -> Choice {
    if let Some(&choice) = cache.get(&(known, yes)) {
        return choice;
    }
    let choice = if known.count_ones() as usize == BUDGET {
        let disagree = tables.iter().fold(0, |diff, t| diff | (t ^ tables[0]));
        let targets = TEST.iter().fold(0u16, |m, x| m | (1 << x));
        Choice {
            open: [disagree & targets, disagree].map(|d| d.count_ones() as usize * tables.len()),
            next: None,
        }
    } else {
        MENU.into_iter()
            .filter(|x| known & (1 << x) == 0)
            .map(|x| {
                let bit = 1u16 << x;
                let (on, off): (Vec<_>, Vec<_>) =
                    tables.iter().copied().partition(|t| t & bit != 0);
                let mut open = [0; 2];
                for (answers, branch) in [(yes, &off), (yes | bit, &on)] {
                    if !branch.is_empty() {
                        let child = solve(known | bit, answers, branch, cache);
                        open[0] += child.open[0];
                        open[1] += child.open[1];
                    }
                }
                (
                    Choice {
                        open,
                        next: Some(x),
                    },
                    on.len().abs_diff(off.len()),
                )
            })
            .min_by_key(|(c, imbalance)| (c.open, *imbalance))
            .unwrap()
            .0
    };
    cache.insert((known, yes), choice);
    choice
}

fn plan() -> &'static Plan {
    static PLAN: OnceLock<Plan> = OnceLock::new();
    PLAN.get_or_init(|| {
        let mut cache = Plan::new();
        solve(0, 0, family(), &mut cache);
        cache
    })
}

/// Reuse exactly the same finite-horizon objective with another family.
/// A refuted family can no longer guide inquiry, so finish in menu order.
pub(super) struct Schedule(Plan);

impl Schedule {
    pub fn new(tables: &[u16]) -> Self {
        let mut plan = Plan::new();
        solve(0, 0, tables, &mut plan);
        Self(plan)
    }

    pub fn next(&self, known: u16, yes: u16) -> Option<u64> {
        if known.count_ones() as usize >= BUDGET {
            return None;
        }
        self.0
            .get(&(known, yes))
            .and_then(|c| c.next)
            .or_else(|| MENU.into_iter().find(|x| known & (1 << x) == 0))
    }
}

pub(super) struct State {
    pub next: Option<u64>,
    pub tables: Vec<u16>,
}

impl State {
    pub fn replay(rows: &[(u64, bool)]) -> Result<Self> {
        let (mut known, mut yes) = (0, 0);
        let mut next = plan()[&(known, yes)].next;
        for &(x, y) in rows {
            if Some(x) != next {
                return Err(format!(
                    "Unexpected row {x}. Replay the requested questions in order."
                ));
            }
            known |= 1 << x;
            if y {
                yes |= 1 << x;
            }
            let choice = plan().get(&(known, yes)).ok_or(
                "The replies refute the local two-field assumption. No inferred answers are valid.",
            )?;
            next = choice.next;
        }
        let tables = family()
            .iter()
            .copied()
            .filter(|t| t & known == yes)
            .collect();
        Ok(Self { next, tables })
    }

    pub fn answer(&self, x: u64) -> Option<bool> {
        if x >= 16 {
            return None;
        }
        let bit = 1u16 << x;
        let y = self.tables.first()? & bit;
        self.tables.iter().all(|t| t & bit == y).then_some(y != 0)
    }

    pub fn masks(&self, x: u64) -> Vec<u8> {
        reasons(&self.tables, x)
    }

    pub fn expand(&self, rows: &[(u64, bool)]) -> Vec<(u64, bool)> {
        let mut expanded = rows.to_vec();
        for x in MENU {
            if !rows.iter().any(|r| r.0 == x) {
                if let Some(y) = self.answer(x) {
                    expanded.push((x, y));
                }
            }
        }
        expanded
    }
}

#[cfg(test)]
mod tests;
