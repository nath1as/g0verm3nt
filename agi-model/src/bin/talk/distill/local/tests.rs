use super::*;

#[derive(Debug, Default)]
struct Score {
    tables: usize,
    refuted: usize,
    correct: usize,
    wrong: usize,
    open: usize,
}

impl Score {
    fn add(&mut self, truth: u16, predictions: [Option<bool>; 6], refuted: bool) {
        self.tables += 1;
        self.refuted += usize::from(refuted);
        for (x, y) in TEST.into_iter().zip(predictions) {
            match y {
                Some(y) if y == (truth & (1 << x) != 0) => self.correct += 1,
                Some(_) => self.wrong += 1,
                None => self.open += 1,
            }
        }
    }
}

fn candidates(rows: &[(u64, bool)]) -> Vec<u16> {
    family()
        .iter()
        .copied()
        .filter(|t| rows.iter().all(|&(x, y)| (t & (1 << x) != 0) == y))
        .collect()
}

#[test]
fn rejects_stale_sequences_and_never_asks_an_exam_question() {
    let first = State::replay(&[]).unwrap().next.unwrap();
    for x in TEST.into_iter().chain([16, u64::MAX]) {
        assert!(State::replay(&[(x, true)]).is_err());
    }
    assert!(State::replay(&[(first, true), (first, true)]).is_err());
    for answers in 0..64 {
        let mut rows = Vec::new();
        for i in 0..=BUDGET {
            let expected = candidates(&rows);
            let state = State::replay(&rows);
            if expected.is_empty() {
                assert!(state.is_err());
                break;
            }
            let state = state.unwrap();
            assert_eq!(state.tables, expected);
            if i == BUDGET {
                assert!(state.next.is_none());
                for (x, y) in state.expand(&rows) {
                    assert!(MENU.contains(&x));
                    assert_eq!(state.answer(x), Some(y));
                }
                rows.push((first, true));
                assert!(State::replay(&rows).is_err());
                break;
            }
            let x = state.next.unwrap();
            assert!(MENU.contains(&x));
            assert!(!rows.iter().any(|r| r.0 == x));
            rows.push((x, answers & (1 << i) != 0));
        }
    }
}

#[test]
fn study_every_table() {
    // All tables with the same six replies reach the same leaf.
    // Partition the universe independently of the learner's candidate set.
    for policy in ["fixed", "previous", "local"] {
        let mut seen = vec![false; 65536];
        let mut scores = [Score::default(), Score::default()];
        let mut previous = [Score::default(), Score::default()];
        for answers in 0u8..64 {
            let rows = if policy == "local" {
                let mut rows = Vec::new();
                for i in 0..BUDGET {
                    let Ok(state) = State::replay(&rows) else {
                        break;
                    };
                    rows.push((state.next.unwrap(), answers & (1 << i) != 0));
                }
                // Refuted prefixes represent all their suffixes.
                if answers >> rows.len() != 0 {
                    continue;
                }
                rows
            } else {
                let mut i = 0;
                let (trial, _) = acquire(policy == "previous", |_| {
                    i += 1;
                    Ok(answers & (1 << (i - 1)) != 0)
                })
                .unwrap();
                trial.evidence().to_vec()
            };
            let tables = candidates(&rows);
            let state = State { tables, next: None };
            let refuted = state.tables.is_empty();
            let predictions = TEST.map(|x| state.answer(x));
            let mut other = Mind::default().trial(Access::Fresh, BUDGET as u8).unwrap();
            let mut mask = 0u16;
            let mut yes = 0u16;
            for &(x, y) in &rows {
                mask |= 1 << x;
                if y {
                    yes |= 1 << x;
                }
                other.observe(x, y).unwrap();
            }
            let forecast = other.assess().unwrap().forecasts;
            let global = TEST.map(|x| forecast[x as usize].conditional);
            for t in 0..=u16::MAX {
                if t & mask != yes {
                    continue;
                }
                assert!(!std::mem::replace(&mut seen[t as usize], true));
                let outside = usize::from(family().binary_search(&t).is_err());
                scores[outside].add(t, predictions, refuted);
                previous[outside].add(t, global, false);
            }
        }
        assert!(seen.into_iter().all(|b| b));
        assert_eq!(scores[0].tables, 678);
        assert_eq!(scores[0].wrong + scores[0].refuted, 0);
        let expected = match policy {
            "fixed" => [864, 0, 48288, 49152],
            "previous" => [822, 2048, 68810, 69632],
            "local" => [1558, 0, 95722, 97280],
            _ => unreachable!(),
        };
        assert_eq!(
            [
                scores[0].correct,
                scores[1].refuted,
                scores[1].correct,
                scores[1].wrong
            ],
            expected
        );
        if policy == "local" {
            assert_eq!(
                [
                    previous[0].correct,
                    previous[0].wrong,
                    previous[1].correct,
                    previous[1].wrong
                ],
                [1692, 546, 108900, 110046]
            );
            assert_eq!(scores[0].open, plan()[&(0, 0)].open[0]);
            println!("Global two-field learner on same questions {previous:?}");
        }
        println!("{policy} {scores:?}");
    }
}
