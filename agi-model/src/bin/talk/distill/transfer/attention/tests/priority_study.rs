use super::*;

fn archived(odds: [u8; 2], turns: usize, tasks: u8) -> Value {
    let rows = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/studies/priority-review/results.ndjson"
    ));
    assert_eq!(rows.lines().count(), 10);
    let mut matching = rows
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["odds"] == json!(odds) && row["turns"] == turns && row["tasks"] == tasks);
    let row = matching.next().unwrap();
    assert!(matching.next().is_none());
    row
}

// Walk only branches on which the priority has not yet been checked.
// A check consumes all mass at its node and is impossible downstream.
fn checks(p: &mut Planner, tables: &[u16], menu: u16, yes: u16, left: usize) -> u64 {
    let best = p.best(tables, menu, yes, left);
    if best.calls == 0 {
        return 0;
    }
    for x in MENU {
        let bit = 1 << x;
        if menu & bit == 0 || p.forced(tables, menu, yes, left, x) != best {
            continue;
        }
        let mut count = 0;
        for reply in [0, bit] {
            let branch = tables
                .iter()
                .copied()
                .filter(|t| t & bit == reply)
                .collect::<Vec<_>>();
            if !branch.is_empty() {
                count += checks(p, &branch, menu ^ bit, yes | reply, left - 1);
            }
        }
        return count;
    }
    assert_eq!(p.check(tables, menu, yes, left), Some(best));
    p.mass * tables.len() as u64
}

#[test]
fn when_to_check() {
    for odds in [[1u8, 1], [3, 1]] {
        for budget in 3..=5 {
            let mut scores = [[0u64; 2]; 6];
            let mut paid = 0;
            let mut deferred = 0;
            let mut population = 0;
            for name in ["detour", "captain"] {
                let mut task = lesson("attention", name);
                task.rows.clear();
                let (family, menu) = residual(&task).unwrap();
                let tables = family.into_keys().collect::<Vec<_>>();
                assert_eq!(tables.len(), 112);
                for i in 0..6 {
                    let mut a = [0; 6];
                    a[i] = 1;
                    let mut b = [0; 6];
                    b[(i + 1) % 6] = 1;
                    let mut p = Planner::reviewing(a, b, odds);
                    let cases = p.mass * tables.len() as u64;
                    population += cases;
                    let optimal = p.best(&tables, menu, 0, budget);
                    let check = p.check(&tables, menu, 0, budget).unwrap();
                    let n = checks(&mut p, &tables, menu, 0, budget);
                    paid += n;
                    let asks_first = optimal == check
                        && MENU
                            .iter()
                            .all(|&x| p.forced(&tables, menu, 0, budget, x) != optimal);
                    if !asks_first {
                        deferred += n;
                    }
                    let mut blind = Planner::reviewing(a, b, odds);
                    blind.review = None;
                    let never = blind.best(&tables, menu, 0, budget);
                    let mut known = Cost {
                        unsettled: 0,
                        calls: 0,
                    };
                    let mut commit = known;
                    for (truth, weight) in [a, b].into_iter().zip(odds) {
                        let weight = u64::from(weight);
                        let free = Planner::new(truth).best(&tables, menu, 0, budget);
                        known.unsettled += weight * free.unsettled;
                        known.calls += weight * free.calls;
                        let fixed =
                            grade(&mut Planner::new(a), false, &tables, menu, 0, budget, truth);
                        commit.unsettled += weight * fixed.unsettled;
                        commit.calls += weight * fixed.calls;
                    }
                    assert!(known <= optimal && optimal <= check.min(never) && never <= commit);
                    for (score, cost) in scores.iter_mut().zip([
                        commit,
                        never,
                        check,
                        never.min(check),
                        optimal,
                        known,
                    ]) {
                        score[0] += cases - cost.unsettled;
                        score[1] += cost.calls;
                    }
                }
            }
            assert_eq!(
                archived(odds, budget, 1),
                json!({
                    "odds": odds, "turns": budget, "tasks": 1, "population": population,
                    "scores": scores, "checks": paid, "deferred": deferred
                })
            );
            println!("{odds:?} {budget} {population} {scores:?} paid={paid} deferred={deferred}");
        }
    }
}

#[test]
fn shared_interest() {
    for odds in [[1u8, 1], [3, 1]] {
        for episodes in [2u8, 4] {
            let mut totals = [[0u64; 2]; 6];
            let mut population = 0;
            for name in ["detour", "captain"] {
                let mut task = lesson("attention", name);
                task.rows.clear();
                let (family, menu) = residual(&task).unwrap();
                let tables = family.into_keys().collect::<Vec<_>>();
                let copies = (tables.len() as u64).pow(u32::from(episodes - 1));
                let later = u64::from(episodes - 1);
                for i in 0..6 {
                    let mut a = [0; 6];
                    a[i] = 1;
                    let mut b = [0; 6];
                    b[(i + 1) % 6] = 1;
                    let mut p = Planner::reviewing(a, b, odds);
                    p.extend(&tables, menu, 3, episodes - 1).unwrap();
                    let n = p.mass * tables.len() as u64 * copies * u64::from(episodes);
                    population += n;
                    let adaptive = p.best(&tables, menu, 0, 3);
                    let check = p.check(&tables, menu, 0, 3).unwrap();
                    let mut blind = Planner::reviewing(a, b, odds);
                    blind.review = None;
                    let baseline = blind.best(&tables, menu, 0, 3);
                    let never = Cost {
                        unsettled: baseline.unsettled * copies * (later + 1),
                        calls: baseline.calls * copies * (later + 1),
                    };
                    assert!(adaptive <= never.min(check));
                    let mut stale = Cost {
                        unsettled: 0,
                        calls: 0,
                    };
                    let mut equal = stale;
                    let mut upfront = stale;
                    let mut low = a;
                    low[(i + 1) % 6] = 1;
                    for (intended, changed, mass) in [(a, b, odds[0]), (b, a, odds[1])] {
                        let mut known = Planner::new(intended);
                        let mut first = known.best(&tables, menu, 0, 2);
                        first.calls += tables.len() as u64;
                        let after = known.best(&tables, menu, 0, 3);
                        let flipped = grade(&mut known, false, &tables, menu, 0, 3, changed);
                        let mut mean = Planner::new(low);
                        let before = grade(&mut mean, false, &tables, menu, 0, 3, intended);
                        let fallback = grade(&mut mean, false, &tables, menu, 0, 3, changed);
                        for (s, start, rest) in [
                            (&mut stale, first, flipped),
                            (&mut equal, before, fallback),
                            (&mut upfront, first, after),
                        ] {
                            s.unsettled += (start.unsettled + later * rest.unsettled)
                                * copies
                                * u64::from(mass);
                            s.calls +=
                                (start.calls + later * rest.calls) * copies * u64::from(mass);
                        }
                    }
                    assert_eq!(upfront, check);
                    for (score, cost) in totals.iter_mut().zip([
                        never,
                        check,
                        never.min(check),
                        adaptive,
                        stale,
                        equal,
                    ]) {
                        score[0] += n - cost.unsettled;
                        score[1] += cost.calls;
                    }
                }
            }
            assert_eq!(
                archived(odds, 3, episodes),
                json!({
                    "odds": odds, "turns": 3, "tasks": episodes, "population": population,
                    "scores": totals
                })
            );
            println!("reuse {odds:?} {episodes} {population} {totals:?}");
        }
    }
}

#[test]
fn different_replies_change_when_to_check_without_treating_priority_as_evidence() {
    fn replay(task: &Task) -> Value {
        let focus = task.focus.unwrap();
        let (mut planner, left) = focus.planner(task.rows.len()).unwrap();
        let (family, menu) = residual(task).unwrap();
        let all = Basis::supports(&task.features)
            .into_keys()
            .collect::<Vec<_>>();
        let full_menu = MENU.iter().fold(0u16, |m, x| m | (1 << x));
        planner
            .extend(&all, full_menu, focus.budget, focus.future_tasks())
            .unwrap();
        planner.advice(&family.into_keys().collect::<Vec<_>>(), menu, left)
    }
    let mut task = lesson("priority-review", "prefix");
    let known = lesson("priority-review", "confirmed");
    let report = replay(&task);
    assert_eq!(report["next"], "review");
    assert_eq!(report["remaining"], 1);
    assert_eq!(report["tables"], 43);
    assert_eq!(residual(&task).unwrap(), residual(&known).unwrap());
    assert_eq!(replay(&known)["remaining"], 0);
    let next = known.focus.unwrap().carry().unwrap();
    assert_eq!(next.weights, [0, 1, 0, 0, 0, 0]);
    assert!(next.review.is_none());
    assert_eq!(next.planner(0).unwrap().1, 3);
    task.rows[1].1 = true;
    assert_eq!(replay(&task)["next"], 3);
    task.rows.pop();
    assert_eq!(replay(&task)["next"], 4);
    task.rows.clear();
    assert_eq!(replay(&task)["next"], 0);
}

#[test]
fn prefer_stopping_to_an_equally_good_early_check() {
    // Both goals are already settled here. Next task can settle both in
    // two probes, or just the intended goal in one after a paid review.
    let mut p = Planner::reviewing([1, 0, 0, 0, 0, 0], [0, 1, 0, 0, 0, 0], [1, 1]);
    p.extend(&[0, 3, 12, 15], 9, 3, 1).unwrap();
    let advice = p.advice(&[0], 0, 1);
    assert_eq!(advice["stop"], advice["check"]);
    assert_eq!(advice["check_optimal"], true);
    assert!(advice["next"].is_null());
}

#[test]
fn charge_and_bound_the_confirmation() {
    let mut config = json!({"budget":1,"weights":([0;6]),"review":{"alternative":([0;6]),"odds":[1,2],"confirmed":"current"}});
    let parse = |v: &Value| serde_json::from_value::<Focus>(v.clone()).unwrap();
    assert!(parse(&config).planner(1).is_err());
    let (mut known, left) = parse(&config).planner(0).unwrap();
    assert_eq!(left, 0);
    assert!(known.check(&[0, 1], 1, 0, 1).is_none());
    config["review"]["odds"] = json!([0, 2]);
    assert!(parse(&config).planner(0).is_err());
    let mut p = Planner::reviewing([u32::MAX; 6], [1; 6], [255, 255]);
    assert!(p.extend(&[0, 1, 2, 3], 9, 3, 255).is_err());
}
