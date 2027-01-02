use super::*;
fn key(name: &str, x: u64) -> bool {
    match name {
        "gallery" => x & (if x & 4 != 0 { 1 } else { 8 }) != 0,
        "crossing" => x & 3 == 3 || x & 12 == 12,
        "relay" => (x & 7).count_ones() >= 2,
        _ => panic!("missing key"),
    }
}

#[test]
fn replay_frozen_students_then_charge_the_extra_reviews() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("studies/local-reasons");
    let archive = fs::read_to_string(dir.join("runs.ndjson")).unwrap();
    let mut scores = [[0usize; 4]; 3];
    let mut totals = [0; 6];
    assert_eq!(archive.lines().count(), 3);
    for line in archive.lines() {
        let run: Value = serde_json::from_str(line).unwrap();
        let name = run["name"].as_str().unwrap();
        let r = &run["report"];
        let audit = &run["audit"];
        let read = |suffix: &str| {
            serde_json::from_slice::<Transcript>(
                &fs::read(dir.join(format!("{name}{suffix}.json"))).unwrap(),
            )
            .unwrap()
        };
        let lesson = read("");
        let rows = &lesson.local_answers;
        assert_eq!(lesson.question, r["question"]);
        assert_eq!(json!(lesson.fields), r["fields"]);
        assert_eq!(audit["question"], r["question"]);
        assert_eq!(json!(rows), r["training"]);
        assert_eq!(json!(rows), r["local_answers"]);
        assert!(rows.iter().all(|&(x, y)| y == key(name, x)));
        let state = State::replay(rows).unwrap();
        assert!(state.next.is_none());
        assert_eq!(state.tables.len(), r["survivors"]);
        assert_eq!(audit["inputs"], json!(TEST));
        assert_eq!(r["test_inputs"], json!(TEST));
        let expanded = state.expand(rows);
        assert_eq!(json!(expanded[BUDGET..]), r["derived"]);
        for &(x, y) in &expanded {
            assert!(MENU.contains(&x));
            assert_eq!(r["edited"][x as usize], y);
            assert_eq!(key(name, x), y);
        }
        for x in 0..16 {
            assert_eq!(json!(state.answer(x)), r["local"][x as usize]);
            assert_eq!(json!(state.masks(x)), r["masks"][x as usize]);
        }
        for (j, x) in TEST.into_iter().enumerate() {
            let correct = key(name, x);
            if let Some(y) = state.answer(x) {
                assert_eq!(correct, y);
                totals[0] += 1;
            }
            let prediction = state
                .answer(x)
                .unwrap_or_else(|| r["edited"][x as usize].as_bool().unwrap());
            assert_eq!(prediction, r["grounded"][x as usize]);
            totals[1] += usize::from(prediction == correct);
            for (i, arm) in ["base", "direct", "edited"].into_iter().enumerate() {
                let mut robust = true;
                for (k, v) in ["original", "reversed", "truth_words"]
                    .into_iter()
                    .enumerate()
                {
                    let y = audit[arm][v][j].as_bool().unwrap();
                    if k == 0 {
                        assert_eq!(r[arm][x as usize], y);
                    }
                    robust &= y == correct;
                    scores[i][k] += usize::from(y == correct);
                }
                scores[i][3] += usize::from(robust);
            }
        }

        let transcript = read("-review");
        assert_eq!(transcript.local_answers, *rows);
        assert_eq!(transcript.fields, lesson.fields);
        assert_eq!(transcript.question, lesson.question);
        for review in &transcript.reviews {
            let holds = (0..16)
                .filter(|x| (x ^ review.input) & u64::from(review.mask) == 0)
                .all(|x| key(name, x) == key(name, review.input));
            assert_eq!(review.sufficient, holds);
            totals[2] += 1;
            totals[3] += usize::from(!holds);
        }
        let reviewed = evaluate(transcript).unwrap();
        let report = reviewed.report();
        assert!(report["next"].is_null());
        for x in 0..16 {
            if let Some(y) = report["answers"][x as usize].as_bool() {
                assert_eq!(y, key(name, x));
                totals[4] += usize::from(!rows.iter().any(|r| r.0 == x));
                totals[5] += usize::from(TEST.contains(&x));
            } else {
                assert!(reviewed.apply(x).contains("Open"));
            }
        }
        let mut stale = read("-review");
        stale.reviews[0].mask = 15;
        assert!(evaluate(stale).is_err());
    }
    assert_eq!(scores, [[14, 15, 13, 11], [11, 14, 9, 4], [11, 13, 9, 4]]);
    assert_eq!(totals, [8, 11, 17, 3, 29, 17]);
}
