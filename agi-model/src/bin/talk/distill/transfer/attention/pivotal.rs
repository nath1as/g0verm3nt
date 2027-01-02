use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(super) struct Witness {
    pub goal: u64,
    pub prior: u16,
    pub yes_table: u16,
    pub no_table: u16,
}

/// Find observations that can finish a still-open goal distinction.
///
/// A goal bit selects an input row whose answer is the fact to settle. The
/// returned witness is bound to the exact table family, menu, and goal mask
/// passed to this call. Histories use only the other menu positions.
pub(super) fn pivotal(tables: &[u16], menu: u16, goals: u16) -> [Option<Witness>; 16] {
    let mut result = [None; 16];
    let mut missing = menu;
    for &table in tables {
        if missing == 0 {
            break;
        }
        for goal in 0..16 {
            let goal_bit = 1u16 << goal;
            if goals & goal_bit == 0 {
                continue;
            }

            // A rival is still possible after prior exactly when prior avoids
            // its differing menu mask. Keep one stable rival per mask.
            let mut rival_by_mask = BTreeMap::<u16, u16>::new();
            for &rival in tables {
                if (rival & goal_bit) == (table & goal_bit) {
                    continue;
                }
                let differing = (table ^ rival) & menu;
                rival_by_mask.entry(differing).or_insert(rival);
            }
            let mut rivals: Vec<_> = rival_by_mask.into_iter().collect();
            rivals.sort_by_key(|&(mask, _)| (mask.count_ones(), mask));

            // Inclusion-minimal rival masks are precisely the residual rival
            // classes for which observing any set bit settles this goal.
            let mut minimal = Vec::<u16>::new();
            for (differing, rival) in rivals {
                if minimal.iter().any(|&m| m & !differing == 0) {
                    continue;
                }
                minimal.push(differing);
                for (x, slot) in result.iter_mut().enumerate() {
                    let bit = 1u16 << x;
                    if differing & bit == 0 || slot.is_some() {
                        continue;
                    }
                    let (yes_table, no_table) = if table & bit != 0 {
                        (table, rival)
                    } else {
                        (rival, table)
                    };
                    *slot = Some(Witness {
                        goal: goal as u64,
                        prior: menu & !differing,
                        yes_table,
                        no_table,
                    });
                    missing &= !bit;
                }
            }
        }
    }
    result
}

#[cfg(test)]
fn subsets(mask: u16) -> Vec<u16> {
    let mut result = Vec::with_capacity(1usize << mask.count_ones());
    let mut subset = mask;
    loop {
        result.push(subset);
        if subset == 0 {
            break;
        }
        subset = (subset - 1) & mask;
    }
    result.sort_by_key(|subset| (subset.count_ones(), *subset));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brute(tables: &[u16], menu: u16, goals: u16) -> [bool; 16] {
        let mut found = [false; 16];
        for (x, slot) in found.iter_mut().enumerate() {
            let bit = 1u16 << x;
            if menu & bit == 0 {
                continue;
            }
            for prior in subsets(menu & !bit) {
                for &table in tables {
                    for goal in 0..16 {
                        let gb = 1u16 << goal;
                        if goals & gb == 0 {
                            continue;
                        }
                        let value = table & gb;
                        let active: Vec<_> = tables
                            .iter()
                            .copied()
                            .filter(|other| (table ^ other) & prior == 0)
                            .collect();
                        if active.iter().all(|other| other & gb == value) {
                            continue;
                        }
                        let reply = table & bit;
                        let after: Vec<_> = active
                            .into_iter()
                            .filter(|other| other & bit == reply)
                            .collect();
                        if !after.is_empty() && after.iter().all(|other| other & gb == value) {
                            *slot = true;
                        }
                    }
                }
            }
        }
        found
    }

    fn validate(tables: &[u16], menu: u16, goals: u16, answer: &[Option<Witness>; 16]) {
        for (x, entry) in answer.iter().enumerate() {
            let Some(w) = *entry else { continue };
            let bit = 1u16 << x;
            assert_ne!(menu & bit, 0);
            assert_eq!(w.prior & !menu, 0);
            assert_eq!(w.prior & bit, 0);
            assert!(tables.contains(&w.yes_table));
            assert!(tables.contains(&w.no_table));
            assert_ne!(w.yes_table & bit, 0);
            assert_eq!(w.no_table & bit, 0);
            assert_ne!(goals & (1u16 << w.goal), 0);
            let gb = 1u16 << w.goal;
            let replays = [w.yes_table, w.no_table].into_iter().any(|actual| {
                let goal_value = actual & gb;
                let active: Vec<_> = tables
                    .iter()
                    .copied()
                    .filter(|t| (t ^ actual) & w.prior == 0)
                    .collect();
                let after: Vec<_> = active
                    .iter()
                    .copied()
                    .filter(|t| t & bit == actual & bit)
                    .collect();
                !after.is_empty()
                    && active.iter().any(|t| t & gb != goal_value)
                    && after.iter().all(|t| t & gb == goal_value)
            });
            assert!(replays);
        }
        assert_eq!(answer.map(|w| w.is_some()), brute(tables, menu, goals));
    }

    #[test]
    fn histories_match_enumeration_and_witnesses_replay() {
        for family in 0u16..256 {
            let tables = (0..8)
                .filter(|x| family & (1 << x) != 0)
                .collect::<Vec<_>>();
            for menu in 0u16..8 {
                let goals = 7 ^ menu;
                validate(&tables, menu, goals, &pivotal(&tables, menu, goals));
            }
        }
        let cases = [
            (vec![0x0000, 0xffff], 0b11, 0b1),
            (vec![0x0000, 0b10, 0b11], 0b11, 0b1),
            (vec![0x0000, 0xffff, 0xaaaa, 0x5555], 0b1111, 0b101),
            (vec![0x0000, 0x0000, 0xffff, 0xffff], 0b1011, 0b1001),
            (vec![0x0000, 0b1, 0b10, 0b11], 0b11, 0b1),
        ];
        for (tables, menu, goals) in cases {
            let answer = pivotal(&tables, menu, goals);
            validate(&tables, menu, goals, &answer);
        }
    }

    #[test]
    fn duplicate_tables_and_obstructions_are_handled() {
        let duplicates = vec![0x0000, 0x0000, 0xffff, 0xffff];
        validate(&duplicates, 0b11, 0b1, &pivotal(&duplicates, 0b11, 0b1));

        // A rival already matching every available observation cannot be
        // removed by asking a candidate outside that menu.
        let blocked = vec![0x0000, 0x0001, 0x0002, 0x0003];
        validate(&blocked, 0b10, 0b1, &pivotal(&blocked, 0b10, 0b1));
        assert!(pivotal(&blocked, 0b10, 1).iter().all(Option::is_none));
        assert!(pivotal(&blocked, 0, 1).iter().all(Option::is_none));
    }
}
