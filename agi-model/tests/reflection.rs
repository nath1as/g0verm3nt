use agi_model::{Agent, Body, Goal, Intention, Model, Offer, Policy, Reflection, Window};

fn agent(history: &[(u64, bool)]) -> Agent {
    Agent::new(
        2,
        1,
        history,
        Body {
            capacity: 20,
            available: 20,
            reserve: 0,
            recovery: 0,
        },
        &[Intention {
            goal: Goal { input: 0, stake: 1 },
            deadline: 100,
        }],
    )
    .unwrap()
}

fn offer(input: u64) -> Window {
    Window {
        offer: Offer {
            input,
            cost: 1,
            ticks: 1,
        },
        opens: 0,
        closes: 99,
    }
}

fn ticket(a: &mut Agent, input: u64) -> agi_model::Ticket {
    let menu = [offer(input)];
    let proposal = a.plan(Policy::First, &menu).unwrap().unwrap();
    a.start(&proposal, &menu).unwrap()
}

#[test]
fn assessment_is_read_only_and_reflection_is_separate_from_the_agent_model() {
    let a = agent(&[(1, false), (2, false)]);
    let reflection = Reflection::new();
    let evidence = a.model().evidence().to_vec();
    let body = a.body();
    let result = reflection.assess(a.model(), 0).unwrap().unwrap();
    assert!(!result.forecast);
    assert_eq!(result.checks, 0);
    assert_eq!(result.errors, 0);
    assert_eq!(result.risk, None);
    assert_eq!(a.model().evidence(), evidence);
    assert_eq!(a.body(), body);
    assert_eq!(reflection.model().evidence(), &[]);
    assert!(reflection.assess(a.model(), 1).unwrap().is_none()); // observed
    assert!(reflection.assess(a.model(), u64::MAX).is_err());
}

#[test]
fn only_definite_dispatch_priors_are_learned_and_forecast_is_frozen_at_dispatch() {
    let mut a = agent(&[(1, false), (2, false)]);
    let mut reflection = Reflection::new();
    let t = ticket(&mut a, 0);
    assert_eq!(t.prior(), Some(false));
    a.withdraw(1).unwrap();
    a.advance(1).unwrap();
    let (update, receipt) = reflection.resolve(&mut a, &t, true).unwrap();
    assert_eq!(update.prior, None); // live model at arrival has changed
    assert!(receipt.is_some()); // reflection still records the definite dispatch prior

    let mut check = agent(&[(1, false), (2, false)]);
    check.withdraw(1).unwrap();
    let open = ticket(&mut check, 0);
    check.advance(1).unwrap();
    let before = reflection.model().evidence().to_vec();
    assert!(reflection
        .resolve(&mut check, &open, true)
        .unwrap()
        .1
        .is_none());
    assert_eq!(check.model().observed(0).unwrap(), Some(true));
    assert_eq!(reflection.model().evidence(), before);
}

#[test]
fn rejected_early_duplicate_and_foreign_replies_do_not_train() {
    let mut a = agent(&[(1, false), (2, false)]);
    let mut b = agent(&[(1, false), (2, false)]);
    let mut reflection = Reflection::new();
    let t = ticket(&mut a, 0);
    let evidence = reflection.model().evidence().to_vec();
    assert!(reflection.resolve(&mut a, &t, true).is_err()); // too early
    assert_eq!(reflection.model().evidence(), evidence);
    b.advance(1).unwrap();
    assert!(reflection.resolve(&mut b, &t, true).is_err()); // foreign
    assert_eq!(reflection.model().evidence(), evidence);
    a.advance(1).unwrap();
    let (_, receipt) = reflection.resolve(&mut a, &t, true).unwrap();
    assert!(receipt.is_some());
    assert!(reflection.resolve(&mut a, &t, false).is_err()); // duplicate
    assert_eq!(reflection.assess(b.model(), 0).unwrap().unwrap().checks, 1);
}

#[test]
fn receipts_are_single_use_and_scoped_to_their_reflection() {
    let mut a = agent(&[(1, false), (2, false)]);
    let mut first = Reflection::new();
    let mut other = Reflection::new();
    let t = ticket(&mut a, 0);
    a.advance(1).unwrap();
    let (_, receipt) = first.resolve(&mut a, &t, true).unwrap();
    let receipt = receipt.unwrap();
    assert!(other.forget(&receipt).is_err());
    assert!(first.forget(&receipt).is_ok());
    assert!(first.forget(&receipt).is_err());
    assert!(first.model().evidence().is_empty());
}

#[test]
fn repeated_signatures_allow_conflicting_checks_and_rebuild_after_forget() {
    let mut a = agent(&[(1, false), (2, false)]);
    let mut reflection = Reflection::new();
    let mut receipts = Vec::new();
    let mut signature = None;
    let host_model = Model::replay(2, 1, [(1, false), (2, false)]).unwrap();
    for (input, answer) in [(0, true), (3, false), (0, true), (3, false)] {
        let assessment = reflection.assess(&host_model, input).unwrap().unwrap();
        if let Some(expected) = signature {
            assert_eq!(assessment.signature, expected);
        } else {
            signature = Some(assessment.signature);
        }
        let t = ticket(&mut a, input);
        a.advance(1).unwrap();
        let (_, receipt) = reflection.resolve(&mut a, &t, answer).unwrap();
        receipts.push(receipt.unwrap());
        a.withdraw(input).unwrap();
    }
    let assessment = reflection.assess(&host_model, 0).unwrap().unwrap();
    assert_eq!(assessment.signature, signature.unwrap());
    assert_eq!(assessment.checks, 4);
    assert_eq!(assessment.errors, 2);
    assert_eq!(assessment.risk, Some(true)); // two misses in four checks
    assert_eq!(
        reflection.model().observed(assessment.signature).unwrap(),
        Some(true)
    );

    reflection.forget(&receipts[0]).unwrap();
    let after_one_forget = reflection.assess(&host_model, 0).unwrap().unwrap();
    assert_eq!(after_one_forget.checks, 3);
    assert_eq!(after_one_forget.errors, 1);
    assert_eq!(after_one_forget.risk, None); // fewer than four checks
    assert!(reflection.model().evidence().is_empty());

    for receipt in receipts.iter().skip(1) {
        reflection.forget(receipt).unwrap();
    }
    assert_eq!(
        reflection.assess(&host_model, 0).unwrap().unwrap().checks,
        0
    );
    assert_eq!(reflection.model().predict(0).unwrap(), None);
}

#[test]
fn the_threshold_can_reverse_and_stale_review_proposals_expire() {
    let mut memory = Reflection::new();
    let mut a = agent(&[(1, false), (2, false)]);
    let host = a.model().clone();
    let mut other = agent(host.evidence());
    let windows = [offer(0)];
    let plan = other.plan_review(&memory, &windows).unwrap().unwrap();
    let mut last = None;
    for answer in [true, false, false, false, false] {
        let t = ticket(&mut a, 0);
        a.advance(1).unwrap();
        last = memory.resolve(&mut a, &t, answer).unwrap().1;
        a.withdraw(0).unwrap();
        let assessment = memory.assess(&host, 0).unwrap().unwrap();
        if assessment.checks == 4 {
            assert_eq!(assessment.risk, Some(true));
        }
    }
    assert!(other.start(&plan, &windows).is_err());
    let fresh = other.plan_review(&memory, &windows).unwrap().unwrap();
    assert_eq!(memory.assess(&host, 0).unwrap().unwrap().risk, Some(false));
    memory.forget(&last.unwrap()).unwrap();
    assert_eq!(memory.assess(&host, 0).unwrap().unwrap().risk, Some(true));
    assert!(other.start(&fresh, &windows).is_err());
    assert_eq!(other.model(), &host);
}

#[test]
fn reasons_exclude_even_open_rivals() {
    let mut memory = Reflection::new();
    let mut a = agent(&[(1, false), (2, false)]);
    let signature = memory.assess(a.model(), 0).unwrap().unwrap().signature;
    assert_eq!(memory.reasons(signature).unwrap(), None);
    assert!(memory.reasons(64).is_err());
    for _ in 0..4 {
        let t = ticket(&mut a, 0);
        a.advance(1).unwrap();
        memory.resolve(&mut a, &t, false).unwrap();
        a.withdraw(0).unwrap();
    }
    // With only one known signature every single-bit change is open.
    assert_eq!(memory.reasons(signature).unwrap(), Some(vec![63]));
    for bit in 0..6 {
        assert_eq!(memory.reasons(signature ^ (1 << bit)).unwrap(), None);
    }
}
