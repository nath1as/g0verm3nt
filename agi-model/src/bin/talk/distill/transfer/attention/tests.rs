use super::*;

fn lesson(study: &str, name: &str) -> Task {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("studies/{study}/{name}.json"));
    Task::load(&file).unwrap()
}

// Grade each policy on the same true interests, while allowing it to
// acquire its own observations. Counts are sums over all target tables.
fn grade(
    planner: &mut Planner,
    first: bool,
    tables: &[u16],
    menu: u16,
    yes: u16,
    left: usize,
    truth: [u32; 6],
) -> Cost {
    let best = planner.best(tables, menu, yes, left);
    if left == 0 || (!first && best.calls == 0) {
        let unsettled = TEST
            .into_iter()
            .zip(truth)
            .filter(|(x, _)| {
                let bit = 1 << x;
                tables.iter().any(|t| t & bit != 0) && tables.iter().any(|t| t & bit == 0)
            })
            .map(|(_, w)| u64::from(w))
            .sum::<u64>();
        return Cost {
            unsettled: unsettled * tables.len() as u64,
            calls: 0,
        };
    }
    let x = MENU
        .into_iter()
        .find(|&x| {
            menu & (1 << x) != 0 && (first || planner.forced(tables, menu, yes, left, x) == best)
        })
        .unwrap();
    let mut result = Cost {
        unsettled: 0,
        calls: tables.len() as u64,
    };
    for y in [0, 1 << x] {
        let branch = tables
            .iter()
            .copied()
            .filter(|t| t & (1 << x) == y)
            .collect::<Vec<_>>();
        if branch.is_empty() {
            continue;
        }
        let child = grade(
            planner,
            first,
            &branch,
            menu ^ (1 << x),
            yes | y,
            left - 1,
            truth,
        );
        result.calls += child.calls;
        result.unsettled += child.unsettled;
    }
    result
}

#[test]
fn priority_study() {
    for single in [false, true] {
        let mut totals = [[0u64; 2]; 4];
        for name in ["detour", "captain"] {
            let mut task = lesson("attention", name);
            task.rows.clear();
            let (remaining, menu) = residual(&task).unwrap();
            let tables = remaining.into_keys().collect::<Vec<_>>();
            assert_eq!(tables.len(), 112);
            for priority in 0..6 {
                let mut truth = [u32::from(!single); 6];
                truth[priority] = if single { 1 } else { 10 };
                let mut wrong = truth;
                wrong.rotate_right(1);
                for (i, weights) in [truth, [1; 6], wrong, [1; 6]].into_iter().enumerate() {
                    let mut planner = Planner::new(weights);
                    let cost = grade(&mut planner, i == 3, &tables, menu, 0, 3, truth);
                    if i == 0 {
                        assert_eq!(cost, planner.best(&tables, menu, 0, 3));
                    }
                    totals[i][0] += cost.unsettled;
                    totals[i][1] += cost.calls;
                }
            }
        }
        println!("single={single} [unsettled,calls] {totals:?}");
        let expected = if single {
            [706, 1146, 1326, 1204]
        } else {
            [13528, 17190, 19108, 18060]
        };
        assert_eq!(totals, expected.map(|loss| [loss, 4032]));
    }
}

// Exhaust the inquiry tree without memoization. Compare every forced
// opening, including pointless purchases and both branches of a tie.
fn oracle(tables: &[u16], menu: u16, left: usize, weights: [u32; 6], forced: Option<u64>) -> Cost {
    let open = TEST
        .into_iter()
        .zip(weights)
        .filter(|&(x, _)| tables.iter().any(|t| (t ^ tables[0]) & (1 << x) != 0))
        .map(|(_, w)| u64::from(w))
        .sum::<u64>();
    let mut best = Cost {
        unsettled: open * tables.len() as u64,
        calls: 0,
    };
    if left == 0 {
        return best;
    }
    for x in 0..16 {
        let bit = 1 << x;
        if menu & bit == 0 || forced.is_some_and(|q| q != x) {
            continue;
        }
        let mut total = Cost {
            unsettled: 0,
            calls: tables.len() as u64,
        };
        for answer in [0, bit] {
            let group = tables
                .iter()
                .copied()
                .filter(|t| t & bit == answer)
                .collect::<Vec<_>>();
            if group.is_empty() {
                continue;
            }
            let sub = oracle(&group, menu ^ bit, left - 1, weights, None);
            total.unsettled += sub.unsettled;
            total.calls += sub.calls;
        }
        if forced.is_some() {
            return total;
        }
        best = best.min(total);
    }
    best
}

#[test]
fn every_first_menu_matches_full_history_search() {
    let mut task = lesson("attention", "detour");
    task.rows.clear();
    let (family, menu) = residual(&task).unwrap();
    let tables = family.into_keys().collect::<Vec<_>>();
    for weights in [[1; 6], [0; 6], [u32::MAX, 0, 0, 1, 1, 0]] {
        for depth in 0..=3 {
            let mut planner = Planner::new(weights);
            assert_eq!(
                planner.best(&tables, menu, 0, depth),
                oracle(&tables, menu, depth, weights, None)
            );
            if depth > 0 {
                for x in MENU {
                    assert_eq!(
                        planner.forced(&tables, menu, 0, depth, x),
                        oracle(&tables, menu, depth, weights, Some(x))
                    );
                }
            }
        }
    }
}

#[test]
fn an_instrumental_question_can_be_pivotal_and_still_waste_the_last_turn() {
    // Two observations jointly reveal parity at goal 1. Neither alone can
    // resolve it. Goal 2 copies one observation and can be settled now.
    let tables = (0u16..4)
        .map(|t| {
            let a = t & 1;
            let b = t >> 1;
            a | (b << 3) | ((a ^ b) << 1) | (a << 2)
        })
        .collect::<Vec<_>>();
    let menu = 1 | (1 << 3);
    let mut planner = Planner::new([10, 1, 0, 0, 0, 0]);
    let advice = planner.advice(&tables, menu, 1);
    assert_eq!(advice["optimal"], json!([0]));
    let displaced = &advice["options"][1];
    assert_eq!(displaced["input"], 3);
    assert!(displaced["pivotal"].is_object());
    assert_eq!(displaced["lost_weight"], 4);
    let mut later = Planner::new([10, 1, 0, 0, 0, 0]);
    assert_eq!(later.advice(&tables, menu, 2)["optimal"], json!([0, 3]));
    let mut parity = Planner::new([1, 0, 0, 0, 0, 0]);
    let stop = parity.advice(&tables, menu, 1);
    assert!(stop["next"].is_null());
    assert_eq!(stop["options"][0]["excess_calls"], 4);
}

#[test]
fn least_context_preserves_every_table_including_interchangeable_supports() {
    let mut task = lesson("composition", "inspection");
    let t = task.features[0].1;
    task.features.push(("Equivalent variant".into(), t));
    task.features.push(("Equivalent synonym".into(), t));
    let history = task.rows.clone();
    for i in 0..=history.len() {
        task.rows = history[..i].to_vec();
        let selection = select(&task).unwrap();
        let all = residual(&task).unwrap().0.into_keys().collect::<Vec<_>>();
        let mut feasible = Vec::new();
        for mask in 0..1u16 << task.features.len() {
            let features = task
                .features
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, f)| f.clone())
                .collect::<Vec<_>>();
            let mut columns = Concept::bits(4).unwrap();
            for (_, t) in &features {
                columns.push(
                    LawFeature::from_column(4, (0..16).map(|x| t & (1 << x) != 0).collect())
                        .unwrap()
                        .concept,
                );
            }
            // Regenerate full tables independently by matching equal feature
            // projections. No two identical projections may disagree.
            let fits = all.iter().all(|t| {
                (0..columns.len()).any(|a| {
                    (0..a).any(|b| {
                        let mut values = [None; 4];
                        (0..16).all(|x| {
                            let j = usize::from(columns[a].eval(x).unwrap())
                                + 2 * usize::from(columns[b].eval(x).unwrap());
                            let y = t & (1 << x) != 0;
                            *values[j].get_or_insert(y) == y
                        })
                    })
                })
            });
            if fits {
                let bytes = (0..16)
                    .map(|x| {
                        paired::prompt(&task.lesson, &features, x).len()
                            - task.lesson.prompt(x).len()
                    })
                    .sum::<usize>();
                feasible.push((bytes, mask as u8));
            }
        }
        let price = feasible.iter().min().unwrap().0;
        assert_eq!(price, selection.selected_bytes);
        assert_eq!(
            selection.ties,
            feasible
                .into_iter()
                .filter(|&(p, _)| p == price)
                .map(|(_, m)| m)
                .collect::<Vec<_>>()
        );
        if i == 0 {
            assert_eq!(selection.ties.len(), 2);
        }
    }
}

fn key(name: &str, x: u64) -> bool {
    match name {
        "detour" => x & 1 == 0 && (x & 3 == 3 || x & 12 == 12),
        "captain" => x & 1 != 0 && (x & 7).count_ones() >= 2,
        "sail" => x & 12 == 12,
        "pair" => (x & 6).count_ones() == 1,
        _ => panic!("missing key"),
    }
}

#[test]
fn archive_routes_without_access_to_neural_predictions() {
    let archive = include_str!("../../../../../../studies/attention/runs.ndjson");
    let mut scores = [[0usize; 5]; 3];
    let mut bytes = [0, 0];
    assert_eq!(archive.lines().count(), 4);
    for line in archive.lines() {
        let run: Value = serde_json::from_str(line).unwrap();
        let name = run["name"].as_str().unwrap();
        let task = lesson("attention", name);
        let selected = select(&task).unwrap();
        assert_eq!(task.study().unwrap()["training"], run["training"]);
        assert_eq!(run["inputs"], json!(TEST));
        assert_eq!(json!(selected), run["context"]);
        bytes[0] += selected.full_bytes;
        bytes[1] += selected.selected_bytes;
        let choice = if selected.mask == 0 {
            "raw"
        } else {
            "featured"
        };
        for (total, arm) in scores.iter_mut().zip(["raw", "featured", choice]) {
            let a = &run["neural"][arm];
            for &(x, y) in &task.rows {
                assert!(MENU.contains(&x));
                assert_eq!(key(name, x), y);
                assert_eq!(a["edited"][x as usize], y);
            }
            for (j, x) in TEST.into_iter().enumerate() {
                let views = [
                    &a["base"][x as usize],
                    &a["edited"][x as usize],
                    &a["reversed"][j],
                    &a["truth_words"][j],
                ]
                .map(|v| v.as_bool().unwrap() == key(name, x));
                for (n, v) in total.iter_mut().zip(views) {
                    *n += usize::from(v);
                }
                total[4] += usize::from(views[1..].iter().all(|v| *v));
            }
        }
    }
    assert_eq!(bytes, [2398, 1798]);
    assert_eq!(
        scores,
        [
            [16, 22, 14, 19, 10],
            [17, 20, 21, 17, 14],
            [19, 20, 17, 18, 12]
        ]
    );
}

#[test]
fn refuted_or_malformed_input_cannot_trigger_selection() {
    let mut task = lesson("composition", "odd-checks");
    assert!(select(&task).is_err());
    for x in [TEST[0], MENU[0], 16, u64::MAX] {
        task.rows = vec![(MENU[0], true), (x, true)];
        assert!(residual(&task).is_err());
    }
}

mod priority_study;
