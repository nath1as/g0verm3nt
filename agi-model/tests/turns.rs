use agi_model::{Agent, Body, Goal, Intention, Policy, Window};

fn body(available: u32, capacity: u32, reserve: u32, recovery: u32) -> Body {
    Body {
        available,
        capacity,
        reserve,
        recovery,
    }
}

fn intention(deadline: u64) -> Intention {
    Intention {
        goal: Goal { input: 0, stake: 7 },
        deadline,
    }
}

fn window(input: u64, opens: u64, closes: u64) -> Window {
    Window {
        offer: agi_model::Offer {
            input,
            cost: 1,
            ticks: 2,
        },
        opens,
        closes,
    }
}

fn agent() -> Agent {
    Agent::new(
        2,
        1,
        &[(1, false), (2, false)],
        body(5, 5, 0, 1),
        &[intention(30)],
    )
    .unwrap()
}

fn proposal(a: &Agent, windows: &[Window]) -> agi_model::Proposal {
    a.plan(Policy::Inquiry, windows).unwrap().unwrap()
}

#[test]
fn preview_is_read_only_and_start_commits_only_when_due() {
    let mut a = agent();
    let windows = [window(0, 2, 8)];
    let evidence = a.model().evidence().to_vec();
    let before_body = a.body();
    let p = a.plan(Policy::Deliberate, &windows).unwrap().unwrap();
    assert_eq!(a.now(), 0);
    assert_eq!(a.body(), before_body);
    assert_eq!(a.model().evidence(), evidence);
    assert_eq!(p.starts_at(), 2);
    assert!(a.start(&p, &windows).is_err());
    assert_eq!(a.body(), before_body);

    a.advance(2).unwrap();
    let due = proposal(&a, &windows);
    assert_eq!(due.starts_at(), 2);
    let ticket = a.start(&due, &windows).unwrap();
    assert_eq!(a.body().available, before_body.available - due.offer().cost);
    assert!(a.resolve(&ticket, true).is_err()); // offer lasts two ticks
    a.advance(2).unwrap();
    let update = a.resolve(&ticket, true).unwrap();
    assert!(update.new_observation);
    assert_eq!(a.model().observed(0).unwrap(), Some(true));
    assert!(a.resolve(&ticket, true).is_err());
}

#[test]
fn proposals_are_bound_to_time_and_the_exact_window_menu() {
    let mut a = agent();
    let windows = [window(3, 0, 8)];
    let p = proposal(&a, &windows);
    assert!(a.start(&p, &[window(3, 0, 7)]).is_err());
    assert!(a.start(&p, &[window(0, 0, 8)]).is_err());
    a.advance(1).unwrap();
    assert!(a.start(&p, &windows).is_err());

    let fresh = proposal(&a, &windows);
    let evidence = a.model().evidence().to_vec();
    a.withdraw(1).unwrap();
    assert_ne!(a.model().evidence(), evidence);
    assert!(a.start(&fresh, &windows).is_err());
}

#[test]
fn pending_ticket_blocks_actions_and_rejects_receipts_before_end() {
    let mut a = agent();
    let windows = [window(3, 0, 8)];
    let p = proposal(&a, &windows);
    let ticket = a.start(&p, &windows).unwrap();
    assert!(a.plan(Policy::First, &windows).is_err());
    a.advance(1).unwrap();
    a.withdraw(1).unwrap();
    assert!(a.resolve(&ticket, false).is_err());
    a.advance(1).unwrap();
    a.abandon(&ticket).unwrap();
    assert!(a.abandon(&ticket).is_err());
    assert!(a.resolve(&ticket, true).is_err());
}

#[test]
fn recovery_caps_resources_and_clock_overflow_is_atomic() {
    let mut a = Agent::new(
        2,
        1,
        &[(1, false), (2, false)],
        body(4, 5, 0, 3),
        &[intention(30)],
    )
    .unwrap();
    a.advance(1).unwrap();
    assert_eq!(a.body().available, 5);
    let before_now = a.now();
    let before_body = a.body();
    assert!(a.advance(u64::MAX).is_err());
    assert_eq!(a.now(), before_now);
    assert_eq!(a.body(), before_body);
}

#[test]
fn expired_windows_and_goals_do_not_create_opportunities() {
    let mut a = Agent::new(
        2,
        1,
        &[(1, false), (2, false)],
        body(5, 5, 0, 1),
        &[intention(1)],
    )
    .unwrap();
    assert!(a
        .plan(Policy::Inquiry, &[window(3, 0, 1)])
        .unwrap()
        .is_none());
    a.advance(2).unwrap();
    assert!(a
        .plan(Policy::Inquiry, &[window(3, 0, 1)])
        .unwrap()
        .is_none());
    assert!(a.plan(Policy::First, &[window(3, 3, 5)]).unwrap().is_none());
}

#[test]
fn constructor_rejects_duplicate_or_invalid_evidence_and_deadlines() {
    assert!(Agent::new(
        2,
        1,
        &[(1, false), (1, true)],
        body(5, 5, 0, 1),
        &[intention(5)]
    )
    .is_err());
    assert!(Agent::new(2, 1, &[], body(6, 5, 0, 1), &[intention(5)]).is_err());
    assert!(Agent::new(2, 1, &[], body(5, 5, 6, 1), &[intention(5)]).is_err());
    assert!(Agent::new(2, 1, &[], body(5, 5, 0, 1), &[intention(u64::MAX)]).is_err());
}

#[test]
fn deadline_reply_counts_but_a_late_reply_only_changes_the_live_model() {
    for arrival in [2, 3] {
        let mut a = Agent::new(
            2,
            1,
            &[(1, false), (2, false)],
            body(5, 5, 0, 0),
            &[intention(2)],
        )
        .unwrap();
        let windows = [window(0, 0, 0)];
        let ticket = a.start(&proposal(&a, &windows), &windows).unwrap();
        assert_eq!(ticket.prior(), Some(false));
        a.advance(arrival).unwrap();
        a.resolve(&ticket, true).unwrap();
        a.advance(1).unwrap();
        assert_eq!(a.decisions().len(), 1);
        assert_eq!(a.decisions()[0].answer, Some(arrival == 2));
        assert_eq!(a.decisions()[0].observed, arrival == 2);
        assert_eq!(a.model().observed(0).unwrap(), Some(true));
        a.withdraw(0).unwrap();
        assert_eq!(a.decisions()[0].answer, Some(arrival == 2));
    }
}

#[test]
fn withdrawal_during_measurement_preserves_the_original_forecast() {
    let mut a = agent();
    let windows = [window(3, 0, 8)];
    let ticket = a.start(&proposal(&a, &windows), &windows).unwrap();
    a.withdraw(1).unwrap();
    a.advance(2).unwrap();
    let update = a.resolve(&ticket, true).unwrap();
    assert_eq!(ticket.prior(), Some(false));
    assert_eq!(update.prior, None);
    assert_eq!(a.model().evidence(), &[(2, false), (3, true)]);
}

#[test]
fn identical_agents_cannot_exchange_proposals_or_receipts() {
    let mut a = agent();
    let mut b = agent();
    let menu = [window(3, 0, 8)];
    let p = proposal(&a, &menu);
    assert!(b.start(&p, &menu).is_err());
    let t = a.start(&p, &menu).unwrap();
    let other = b.start(&proposal(&b, &menu), &menu).unwrap();
    b.advance(2).unwrap();
    assert!(b.abandon(&t).is_err());
    assert!(b.resolve(&t, true).is_err());
    b.resolve(&other, false).unwrap();
    a.abandon(&t).unwrap();
    assert_eq!(a.body().available, 4);
    assert_eq!(a.model().observed(3).unwrap(), None);
    assert!(a.start(&p, &menu).is_err());
}

#[test]
fn hypothetical_recovery_cannot_spend_the_reserve() {
    let mut a = Agent::new(2, 1, &[], body(1, 2, 1, 0), &[intention(3)]).unwrap();
    let menu = [window(0, 0, 2)];
    assert!(a.plan(Policy::Deliberate, &menu).unwrap().is_none());
    let p = a.plan(Policy::AssumeRecovery(1), &menu).unwrap().unwrap();
    assert_eq!(p.starts_at(), 1);
    a.advance(1).unwrap();
    assert!(a.start(&p, &menu).is_err());
    assert!(a.plan(Policy::AssumeRecovery(1), &menu).unwrap().is_none());
    assert_eq!(a.body().available, 1);
}

#[test]
fn two_steps_can_protect_an_early_deadline_before_the_larger_goal() {
    let mut a = Agent::new(
        2,
        2,
        &[],
        body(2, 2, 0, 0),
        &[
            Intention {
                goal: Goal {
                    input: 3,
                    stake: 10,
                },
                deadline: 4,
            },
            intention(2),
        ],
    )
    .unwrap();
    let menu = [window(3, 0, 2), window(0, 0, 0)];
    assert_eq!(
        a.plan(Policy::Focus, &menu).unwrap().unwrap().offer().input,
        3
    );
    for input in [0, 3] {
        let p = a.plan(Policy::Deliberate, &menu).unwrap().unwrap();
        assert_eq!(p.offer().input, input);
        let t = a.start(&p, &menu).unwrap();
        a.advance(2).unwrap();
        a.resolve(&t, input == 0).unwrap();
    }
    a.advance(1).unwrap();
    assert_eq!(a.decisions().len(), 2);
    assert!(a.decisions().iter().all(|d| d.observed));
}

#[test]
fn reject_invalid_menus_and_stale_goal_sets() {
    let mut a = agent();
    let w = window(3, 0, 1);
    assert!(a.plan(Policy::First, &[w; 17]).is_err());
    assert!(a.plan(Policy::First, &[w, window(4, 50, 60)]).is_err());
    assert!(a.plan(Policy::First, &[window(0, 3, 1)]).is_err());
    let mut zero = w;
    zero.offer.ticks = 0;
    assert!(a.plan(Policy::First, &[zero]).is_err());
    let p = proposal(&a, &[w]);
    assert!(a.intend(intention(50)).is_err());
    a.intend(Intention {
        goal: Goal { input: 3, stake: 2 },
        deadline: 0,
    })
    .unwrap();
    assert!(a.start(&p, &[w]).is_err());
    a.advance(1).unwrap();
    assert_eq!(a.decisions().len(), 1);
}

#[test]
fn the_second_question_depends_on_the_first_reply() {
    // At arity one, 1=false and 0=true force dependence on the low bit.
    // If both are false, measuring 2 settles 3 either way.
    let menu = [window(0, 0, 0), window(2, 2, 2)];
    for reply in [false, true] {
        let later = Intention {
            goal: Goal { input: 3, stake: 5 },
            deadline: 4,
        };
        let mut a = Agent::new(
            2,
            1,
            &[(1, false)],
            body(2, 2, 0, 0),
            &[intention(2), later],
        )
        .unwrap();
        let p = a.plan(Policy::Deliberate, &menu).unwrap().unwrap();
        assert_eq!(p.offer().input, 0);
        let t = a.start(&p, &menu).unwrap();
        a.advance(2).unwrap();
        a.resolve(&t, reply).unwrap();
        let next = a.plan(Policy::Deliberate, &menu).unwrap();
        assert_eq!(a.model().predict(3).unwrap(), reply.then_some(false));
        assert_eq!(next.map(|p| p.offer().input), (!reply).then_some(2));
    }
}
