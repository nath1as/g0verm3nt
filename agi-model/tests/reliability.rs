use agi_model::{
    Agent, Body, Goal, Intention, Model, Offer, Reflection, Reliability, Ticket, Window,
};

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

fn trained_reflection() -> Reflection {
    let mut reflection = Reflection::new();
    for input in [0, 3, 0, 3] {
        let mut a = agent(&[(1, false), (2, false)]);
        let menu = [offer(input)];
        let proposal = a.plan(agi_model::Policy::First, &menu).unwrap().unwrap();
        let ticket = a.start(&proposal, &menu).unwrap();
        a.advance(1).unwrap();
        let (_, receipt) = reflection.resolve(&mut a, &ticket, false).unwrap();
        assert!(receipt.is_some());
    }
    reflection
}

fn ready_ticket(monitor: &mut Reliability, answer: bool) -> (Agent, Ticket) {
    let mut a = agent(&[(1, false), (2, false)]);
    let menu = [offer(0)];
    let proposal = monitor.plan(&a, &menu, false).unwrap().unwrap();
    let ticket = a.start(&proposal, &menu).unwrap();
    a.advance(1).unwrap();
    monitor.resolve(&mut a, &ticket, answer).unwrap();
    (a, ticket)
}

#[test]
fn monitor_starts_trusted_and_suspends_at_the_eight_check_threshold() {
    let reflection = trained_reflection();
    let mut monitor = Reliability::new(&reflection);
    assert_eq!(monitor.pooled().checks, 0);
    assert_eq!(monitor.pooled().errors, 0);
    assert!(!monitor.pooled().suspended);

    for index in 0..7 {
        ready_ticket(&mut monitor, index < 2);
        assert_eq!(monitor.pooled().checks, index + 1);
        assert!(!monitor.pooled().suspended);
    }
    ready_ticket(&mut monitor, false);
    assert_eq!(monitor.pooled().checks, 8);
    assert_eq!(monitor.pooled().errors, 2);
    assert!(monitor.pooled().suspended);
}

#[test]
fn rolling_history_ages_out_old_errors_and_trust_recovers() {
    let reflection = trained_reflection();
    let mut monitor = Reliability::new(&reflection);
    for index in 0..8 {
        ready_ticket(&mut monitor, index < 2);
    }
    assert!(monitor.pooled().suspended);
    for _ in 0..8 {
        ready_ticket(&mut monitor, false);
    }
    assert_eq!(monitor.pooled().checks, 16);
    assert_eq!(monitor.pooled().errors, 2);
    assert!(!monitor.pooled().suspended);
    ready_ticket(&mut monitor, false);
    assert_eq!(monitor.pooled().checks, 16);
    assert_eq!(monitor.pooled().errors, 1);
    assert!(!monitor.pooled().suspended);
}

#[test]
fn own_tickets_resolve_once_and_early_foreign_and_ordinary_tickets_do_not_count() {
    let reflection = trained_reflection();
    let mut monitor = Reliability::new(&reflection);
    let menu = [offer(0)];

    let mut own_agent = agent(&[(1, false), (2, false)]);
    let own_proposal = monitor.plan(&own_agent, &menu, false).unwrap().unwrap();
    let own = own_agent.start(&own_proposal, &menu).unwrap();
    assert!(monitor.resolve(&mut own_agent, &own, false).is_err());
    assert_eq!(monitor.pooled().checks, 0);

    let mut foreign_agent = agent(&[(1, false), (2, false)]);
    let other = Reliability::new(&reflection);
    let foreign_proposal = other.plan(&foreign_agent, &menu, false).unwrap().unwrap();
    let foreign = foreign_agent.start(&foreign_proposal, &menu).unwrap();
    foreign_agent.advance(1).unwrap();
    assert!(monitor
        .resolve(&mut foreign_agent, &foreign, false)
        .is_err());
    assert_eq!(monitor.pooled().checks, 0);

    own_agent.advance(1).unwrap();
    monitor.resolve(&mut own_agent, &own, false).unwrap();
    assert_eq!(monitor.pooled().checks, 1);
    assert!(monitor.resolve(&mut own_agent, &own, true).is_err());
    assert_eq!(monitor.pooled().checks, 1);

    let mut ordinary_agent = agent(&[(1, false), (2, false)]);
    let ordinary_proposal = ordinary_agent
        .plan(agi_model::Policy::First, &menu)
        .unwrap()
        .unwrap();
    let ordinary = ordinary_agent.start(&ordinary_proposal, &menu).unwrap();
    ordinary_agent.advance(1).unwrap();
    assert!(monitor
        .resolve(&mut ordinary_agent, &ordinary, false)
        .is_err());
    assert_eq!(monitor.pooled().checks, 1);
}

#[test]
fn forgetting_removes_a_retained_check_once_and_rejects_expired_or_foreign_tickets() {
    let reflection = trained_reflection();
    let mut monitor = Reliability::new(&reflection);
    let mut a = agent(&[(1, false), (2, false)]);
    let menu = [offer(0)];
    let proposal = monitor.plan(&a, &menu, false).unwrap().unwrap();
    let ticket = a.start(&proposal, &menu).unwrap();
    a.advance(1).unwrap();
    monitor.resolve(&mut a, &ticket, false).unwrap();
    assert_eq!(monitor.pooled().checks, 1);
    monitor.forget(&ticket).unwrap();
    assert_eq!(monitor.pooled().checks, 0);
    assert!(monitor.forget(&ticket).is_err());

    let mut expired = Vec::new();
    for _ in 0..17 {
        let (_, ticket) = ready_ticket(&mut monitor, true);
        expired.push(ticket);
    }
    assert!(monitor.forget(&expired[0]).is_err());
}

#[test]
fn plan_is_bound_to_the_reflection_snapshot_and_retest_prioritizes_suspension() {
    let reflection = trained_reflection();
    let mut monitor = Reliability::new(&reflection);
    let windows = [offer(0), offer(3)];
    let mut receiver = agent(&[(1, false), (2, false)]);
    let stale = monitor.plan(&receiver, &windows, false).unwrap().unwrap();
    // A monitor feedback changes its retained history and invalidates earlier proposals.
    ready_ticket(&mut monitor, false);
    assert!(receiver.start(&stale, &windows).is_err());

    for index in 0..8 {
        ready_ticket(&mut monitor, index < 3);
    }
    assert!(monitor.pooled().suspended);
    let retest = monitor.plan(&receiver, &windows, true).unwrap().unwrap();
    assert_eq!(retest.offer().input, 0);
}

#[test]
fn predictions_keep_observations_factual_and_withhold_untrusted_or_open_results() {
    let reflection = trained_reflection();
    let mut monitor = Reliability::new(&reflection);
    let model = Model::replay(2, 1, [(1, false), (2, false)]).unwrap();
    assert_eq!(monitor.predict(&model, 0).unwrap(), Some(false));
    assert_eq!(monitor.predict(&model, 3).unwrap(), Some(false));
    assert!(monitor.predict(&model, 5).is_err());
    assert_eq!(
        monitor.predict(&Model::new(2, 1).unwrap(), 0).unwrap(),
        None
    );

    let observed = Model::replay(2, 1, [(1, false), (2, false), (0, true)]).unwrap();
    assert_eq!(monitor.predict(&observed, 0).unwrap(), Some(true));

    for index in 0..8 {
        ready_ticket(&mut monitor, index < 2);
    }
    assert!(monitor.pooled().suspended);
    assert_eq!(monitor.predict(&model, 0).unwrap(), None);
}

#[test]
fn trust_fit_checks_provenance_and_replays_active_audits() {
    use agi_model::Trust;
    let reflection = trained_reflection();
    let other = trained_reflection();
    let menu = [offer(0)];
    let mut rows = Vec::new();
    for index in 0..8 {
        let mut monitor = Reliability::new(&reflection);
        let mut a = agent(&[(1, false), (2, false)]);
        let p = monitor.plan(&a, &menu, false).unwrap().unwrap();
        let t = a.start(&p, &menu).unwrap();
        a.advance(1).unwrap();
        let audit = monitor.resolve(&mut a, &t, index < 3).unwrap();
        assert_eq!(audit.error(), index < 3);
        assert!(Trust::fit(&other, std::slice::from_ref(&audit)).is_err());
        assert!(Trust::fit(&reflection, &[audit.clone(), audit.clone()]).is_err());
        rows.push(audit);
        if index == 7 {
            let rule = Trust::fit(&reflection, &rows).unwrap();
            let m = Reliability::new(&reflection);
            let world = agent(&[(1, false), (2, false)]);
            let d = rule.assess(&m, world.model(), 0).unwrap().unwrap();
            assert_eq!(d.label, Some(true));
            assert_eq!(rule.predict(&m, world.model(), 0).unwrap(), None);
            assert_eq!(rule.predict(&m, world.model(), 1).unwrap(), Some(false));
            assert!(rule
                .assess(&Reliability::new(&other), world.model(), 0)
                .is_err());
            monitor.forget(&t).unwrap();
            assert!(Trust::fit(&reflection, &rows).is_err());
            rows.pop();
            let reduced = Trust::fit(&reflection, &rows).unwrap();
            assert!(reduced.model().evidence().is_empty());
            assert_eq!(reduced.predict(&m, world.model(), 0).unwrap(), Some(false));
        }
    }
}

#[test]
fn late_checks_keep_their_dispatch_context() {
    let reflection = trained_reflection();
    let mut monitor = Reliability::new(&reflection);
    let menu = [offer(0)];
    let mut a = agent(&[(1, false), (2, false)]);
    let t = a
        .start(&monitor.plan(&a, &menu, false).unwrap().unwrap(), &menu)
        .unwrap();
    let before = agi_model::Trust::fit(&reflection, &[]).unwrap();
    let key = before
        .assess(&monitor, a.model(), 0)
        .unwrap()
        .unwrap()
        .context;
    for _ in 0..8 {
        ready_ticket(&mut monitor, true);
    }
    assert_ne!(
        before
            .assess(&monitor, a.model(), 0)
            .unwrap()
            .unwrap()
            .context,
        key
    );
    a.withdraw(1).unwrap();
    a.advance(2).unwrap();
    let audit = monitor.resolve(&mut a, &t, true).unwrap();
    assert_eq!(audit.context(), key);
    assert_eq!(audit.update.prior, None);
    assert!(audit.error());
}

#[test]
fn learned_question_replays_from_the_live_prefix_only() {
    use agi_model::{Invention, SearchSpace};
    let memory = trained_reflection();
    let mut monitor = Reliability::new(&memory);
    let mut audits = Vec::new();
    let menu = [offer(0)];
    // Two misses then a hit. The world forecast stays false in every episode.
    for i in 0..96 {
        let mut a = agent(&[(1, false), (2, false)]);
        let p = monitor.plan(&a, &menu, false).unwrap().unwrap();
        let t = a.start(&p, &menu).unwrap();
        a.advance(1).unwrap();
        audits.push(monitor.resolve(&mut a, &t, i % 3 != 2).unwrap());
    }
    let rule = Invention::fit(&memory, &audits, SearchSpace::Pairs).unwrap();
    assert_eq!(rule.training_utility(), 32);
    assert_eq!(rule.questions().len(), 1);
    for code in 0..2 {
        assert_eq!(
            rule.concept().eval(code).unwrap(),
            rule.table() & (1 << code) != 0
        );
    }
    let mut replay = Reliability::new(&memory);
    for i in 0..96 {
        let a = agent(&[(1, false), (2, false)]);
        assert_eq!(
            rule.predict(&replay, a.model(), 0).unwrap(),
            (i % 3 == 2).then_some(false)
        );
        assert_eq!(rule.predict(&replay, a.model(), 1).unwrap(), Some(false));
        ready_ticket(&mut replay, i % 3 != 2);
    }
    let other = trained_reflection();
    let a = agent(&[(1, false), (2, false)]);
    assert!(rule
        .predict(&Reliability::new(&other), a.model(), 0)
        .is_err());
}

#[test]
fn training_snapshots_reject_withdrawn_history_and_repeated_audits() {
    use agi_model::{Invention, SearchSpace};
    let memory = trained_reflection();
    let mut monitor = Reliability::new(&memory);
    let (_, prior) = ready_ticket(&mut monitor, true);
    let mut a = agent(&[(1, false), (2, false)]);
    let menu = [offer(3)];
    let p = monitor.plan(&a, &menu, false).unwrap().unwrap();
    let t = a.start(&p, &menu).unwrap();
    a.advance(1).unwrap();
    let row = monitor.resolve(&mut a, &t, false).unwrap();
    let fit = |rows: &[agi_model::Audit]| Invention::fit(&memory, rows, SearchSpace::Single);
    assert!(fit(&[]).is_err());
    assert!(fit(&[row.clone(), row.clone()]).is_err());
    let active = std::slice::from_ref(&row);
    assert!(fit(active).is_ok());
    monitor.forget(&prior).unwrap();
    assert_eq!(fit(active).unwrap_err(), "withdrawn history in audit");
}

#[test]
fn recursive_selection_rejects_shared_or_withdrawn_evidence() {
    use agi_model::RecursiveInvention;
    let memory = trained_reflection();
    let mut m = Reliability::new(&memory);
    let mut independent = Reliability::new(&memory);
    let check = |monitor: &mut Reliability| {
        let mut a = agent(&[(1, false), (2, false)]);
        let menu = [offer(0)];
        let p = monitor.plan(&a, &menu, false).unwrap().unwrap();
        let t = a.start(&p, &menu).unwrap();
        a.advance(1).unwrap();
        let audit = monitor.resolve(&mut a, &t, false).unwrap();
        (audit, t)
    };
    let (a, t) = check(&mut m);
    let (b, _) = check(&mut m);
    let (c, _) = check(&mut m);
    let (d, _) = check(&mut independent);
    let fit = |x, y| RecursiveInvention::fit(&memory, &[x], &[y], 2, 2);
    assert!(fit(a.clone(), a.clone()).is_err());
    // Distinct checks, but the earlier one appears in the later history.
    assert!(fit(a.clone(), b.clone()).is_err());
    assert!(fit(c.clone(), b.clone()).is_err());
    let mut rule = fit(b.clone(), d.clone()).unwrap();
    rule.optimize().unwrap();
    rule.optimize().unwrap();
    assert_eq!(rule.layer_sizes(), &[1]);
    let compiled = rule.compiled().unwrap();
    assert_eq!(compiled.questions().len(), 0);
    assert_eq!(compiled.reasons(0).unwrap()[0].mask, 0);
    assert!(compiled.reasons(1).is_err());
    let world = agent(&[(1, false), (2, false)]);
    assert_eq!(
        rule.predict(&independent, world.model(), 0).unwrap(),
        Some(false)
    );
    assert_eq!(rule.trace(&independent, world.model(), 1).unwrap(), None);
    assert_eq!(
        rule.predict(&independent, world.model(), 1).unwrap(),
        Some(false)
    );
    let foreign = trained_reflection();
    assert!(rule
        .predict(&Reliability::new(&foreign), world.model(), 0)
        .is_err());
    m.forget(&t).unwrap();
    assert!(fit(a, d.clone()).is_err());
    assert!(fit(b, d).is_err());
}

#[test]
fn stopping_requires_independent_calibration_and_preserves_observations() {
    use agi_model::{StopMode, Stopping};
    let memory = trained_reflection();
    let check = |m: &mut Reliability| {
        let mut a = agent(&[(1, false), (2, false)]);
        let menu = [offer(0)];
        let p = m.plan(&a, &menu, false).unwrap().unwrap();
        let t = a.start(&p, &menu).unwrap();
        a.advance(1).unwrap();
        (m.resolve(&mut a, &t, true).unwrap(), t)
    };
    let mut m = Reliability::new(&memory);
    let mut v = Reliability::new(&memory);
    let mut c = Reliability::new(&memory);
    let training = [check(&mut m).0];
    let validation = [check(&mut v).0];
    let fit = |rows: &[_]| Stopping::fit(&memory, &training, &validation, rows, 2, 2);
    assert!(fit(&[]).is_err());
    assert!(fit(&training).is_err());
    assert!(fit(&validation).is_err());
    assert!(fit(&[check(&mut m).0]).is_err());
    assert!(fit(&[check(&mut v).0]).is_err());
    let (a, t) = check(&mut c);
    assert!(fit(&[a.clone(), a.clone()]).is_err());
    let rule = fit(&[a]).unwrap();
    let world = agent(&[(1, false), (2, false)]);
    let foreign = trained_reflection();
    for mode in [
        StopMode::Step(0),
        StopMode::Uniform,
        StopMode::Final,
        StopMode::Selected,
        StopMode::Adaptive,
    ] {
        let d = rule.inspect(mode, &c, world.model(), 0).unwrap().unwrap();
        assert_eq!((d.withhold, d.mask, d.values), (true, 0, 0));
        assert_eq!(rule.predict(mode, &c, world.model(), 0).unwrap(), None);
        assert_eq!(
            rule.predict(mode, &c, world.model(), 1).unwrap(),
            Some(false)
        );
        assert!(rule
            .predict(mode, &Reliability::new(&foreign), world.model(), 1)
            .is_err());
    }
    assert!(rule
        .inspect(StopMode::Step(1), &c, world.model(), 0)
        .is_err());
    let later = check(&mut c).0;
    c.forget(&t).unwrap();
    assert!(fit(&[later]).is_err());
}
