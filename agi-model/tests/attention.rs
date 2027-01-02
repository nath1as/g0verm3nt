use agi_model::{Budget, Goal, Model, Offer};

const ROOM: Budget = Budget {
    available: 7,
    reserve: 2,
    ticks: 4,
};
fn offer(input: u64, cost: u32) -> Offer {
    Offer {
        input,
        cost,
        ticks: 2,
    }
}
fn goal(input: u64, stake: u32) -> Goal {
    Goal { input, stake }
}

#[test]
fn pressure_changes_attention_without_changing_beliefs() {
    let model = Model::new(2, 2).unwrap();
    let before = model.clone();
    let offers = [offer(2, 1), offer(1, 5)];
    let goals = [goal(1, 9), goal(2, 2)];
    let selected = |budget, goals: &[Goal]| {
        model
            .focus(budget, &offers, goals)
            .unwrap()
            .map(|p| p.offer.input)
    };
    assert_eq!(selected(ROOM, &goals), Some(1));
    assert_eq!(selected(ROOM, &[goal(1, 1), goal(2, 2)]), Some(2));
    assert_eq!(selected(Budget { reserve: 3, ..ROOM }, &goals), Some(2));
    assert_eq!(selected(Budget { ticks: 1, ..ROOM }, &goals), None);
    assert_eq!(
        selected(
            Budget {
                available: 2,
                ..ROOM
            },
            &goals
        ),
        None
    );
    assert_eq!(model, before);
}

#[test]
fn a_rival_can_reopen_a_different_forecast() {
    let mut model = Model::replay(2, 1, [(1, false), (2, false)]).unwrap();
    let before = model.clone();
    let plan = model
        .focus(ROOM, &[offer(3, 3)], &[goal(0, 7)])
        .unwrap()
        .unwrap();
    assert_eq!(model, before);
    assert_eq!(plan.prior, Some(false));
    assert_eq!(plan.distinguishing_stake, 7);
    assert_eq!((plan.arity_if_yes, plan.arity_if_no), (2, 1));
    let effect = &plan.effects[0];
    assert_eq!(
        (effect.current, effect.if_yes, effect.if_no),
        (Some(false), None, Some(false))
    );
    let update = model.observe(3, true).unwrap();
    assert!(update.new_observation);
    assert_eq!(update.prior, Some(false));
    assert_eq!(model.predict(0), Ok(None));
    assert_eq!(model.observed(0), Ok(None));
    assert!(!model.observe(3, true).unwrap().new_observation);
    assert_eq!(
        model.focus(ROOM, &[offer(3, 3)], &[goal(0, 7)]).unwrap(),
        None
    );
    let after = model.clone();
    assert!(model.observe(3, false).is_err());
    assert_eq!(model, after);
}

#[test]
fn invalid_options_and_duplicate_goals_cannot_distort_the_plan() {
    let m = Model::new(2, 2).unwrap();
    assert!(m
        .focus(ROOM, &[offer(1, 0), offer(4, 99)], &[goal(1, 1)])
        .is_err());
    assert!(m.focus(ROOM, &[], &[goal(1, 1), goal(1, 7)]).is_err());
    assert!(m.focus(Budget { reserve: 9, ..ROOM }, &[], &[]).is_err());
    assert!(m.focus(ROOM, &[], &[goal(4, 0)]).is_err());
    assert_eq!(m.focus(ROOM, &[offer(1, 1)], &[goal(3, 10)]).unwrap(), None);
    let mut offers = [offer(3, 2), offer(2, 2), offer(1, 3)];
    let goals = [goal(3, 9), goal(2, 9), goal(1, 9)];
    let chosen = m.focus(ROOM, &offers, &goals).unwrap().unwrap();
    assert_eq!(chosen.offer.input, 2);
    offers.reverse();
    assert_eq!(m.focus(ROOM, &offers, &goals).unwrap(), Some(chosen));
}

// Independently replay each possible measurement from the original history.
// Check the complete ranking and counterfactual report for all partial tables.
#[test]
fn three_field_replay_oracle() {
    let offers: Vec<_> = (0..8).rev().map(|r| offer(r, (r % 3) as u32)).collect();
    let goals = [goal(0, 7), goal(3, 13), goal(5, 2)];
    for mut ternary in 0..3usize.pow(8) {
        let mut rows = Vec::new();
        for r in 0..8 {
            if ternary % 3 != 0 {
                rows.push((r, ternary % 3 == 2));
            }
            ternary /= 3;
        }
        let model = Model::replay(3, 1, rows.iter().copied()).unwrap();
        let original = model.clone();
        let plan = model.focus(ROOM, &offers, &goals).unwrap();
        let mut candidates = Vec::new();
        for &option in &offers {
            let r = option.input;
            if rows.iter().any(|&(raw, _)| raw == r) {
                continue;
            }
            let [no, yes] = [false, true]
                .map(|y| Model::replay(3, 1, rows.iter().copied().chain([(r, y)])).unwrap());
            let mut score = 0u64;
            let mut decisive = 0u64;
            for goal in &goals {
                let left = no.predict(goal.input).unwrap();
                let right = yes.predict(goal.input).unwrap();
                if left != right {
                    score += u64::from(goal.stake);
                    if left.is_some() && right.is_some() {
                        decisive += u64::from(goal.stake);
                    }
                }
                if let Some(selected) = plan.as_ref().filter(|p| p.offer == option) {
                    let prior = model.predict(goal.input).unwrap();
                    let effect = selected.effects.iter().find(|e| e.goal == *goal);
                    assert_eq!(
                        effect.map(|e| (e.current, e.if_no, e.if_yes)),
                        (left != prior || right != prior).then_some((prior, left, right))
                    );
                }
            }
            if score > 0 {
                candidates.push((u64::MAX - score, u64::MAX - decisive, option.cost, r));
            }
        }
        assert_eq!(
            plan.map(|p| (
                u64::MAX - p.distinguishing_stake,
                u64::MAX - p.decisive_stake,
                p.offer.cost,
                p.offer.input
            )),
            candidates.into_iter().min()
        );
        assert_eq!(model, original);
    }
}
