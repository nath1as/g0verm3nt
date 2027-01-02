use super::*;
use std::collections::BTreeMap;

#[test]
fn acquisition_is_disjoint_and_reacts_to_answers() {
    let mut domain = MENU.to_vec();
    domain.extend(TEST);
    domain.sort();
    assert_eq!(domain, (0..16).collect::<Vec<_>>());
    let mut orders = std::collections::BTreeSet::new();
    for mask in 0..64 {
        let mut i = 0;
        let (trial, _) = acquire(true, |x| {
            assert!(MENU.contains(&x));
            let value = mask & (1 << i) != 0;
            i += 1;
            Ok(value)
        })
        .unwrap();
        assert_eq!(trial.remaining(), 0);
        let order: Vec<_> = trial.evidence().iter().map(|r| r.0).collect();
        orders.insert(order);
    }
    assert!(orders.len() > 1);
    let mut q = Mind::default().trial(Access::Fresh, 6).unwrap();
    assert!(q.ask_among(&[2, 16]).is_err());
    assert_eq!(q.ask_among(&[2, 2]).unwrap().unwrap().input, 2);
    q.observe(2, true).unwrap();
    assert!(q.ask_among(&[2]).unwrap().is_none());
}

#[test]
fn teacher_instructions_never_enter_a_student_prompt() {
    let mut lesson: Lesson =
        serde_json::from_str(include_str!("../../../../studies/distill/dock.json")).unwrap();
    let prompts: Vec<_> = (0..16).map(|x| lesson.prompt(x)).collect();
    lesson.teacher_context = "Other private criterion".into();
    for (x, prompt) in prompts.iter().enumerate() {
        assert_eq!(prompt, &lesson.prompt(x as u64));
    }
    lesson.fields[1] = lesson.fields[0].to_uppercase();
    assert!(lesson.check().is_err());
}

#[test]
fn a_contradiction_reopens_the_choice_of_fields_before_learning() {
    let out = std::env::temp_dir().join(format!("synth-formulation-{}", std::process::id()));
    fs::create_dir(&out).unwrap();
    let mut replies = [
        r#"{"fields":["Open","Closed","Red","Wide"]}"#,
        r#"{"impossible":"1100","reason":"Open conflicts with closed."}"#,
        r#"{"fields":["Open","Metal","Red","Wide"]}"#,
        r#"{"impossible":"none","reason":"No conflict."}"#,
    ]
    .into_iter();
    let got = Lesson::formulate("Is this door suitable?", &out, |_, _| {
        Ok(replies.next().unwrap().into())
    })
    .unwrap();
    assert_eq!(got.fields[1], "Metal");
    assert!(replies.next().is_none());
    assert!(!out.join("student.json").exists());
    fs::remove_dir_all(out).unwrap();
}

#[test]
fn replay_frozen_comparison_without_a_model_or_answer_key_in_the_learner() {
    let mut totals = [0; 3];
    let mut reference = [0; 3];
    let mut teacher_errors = vec![];
    for name in ["dock", "review", "umbrella"] {
        let data = fs::read(format!(
            "{}/studies/distill/{name}-run.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let run: Value = serde_json::from_slice(&data).unwrap();
        let report = &run["report"];
        let test: Vec<(u64, bool)> = serde_json::from_value(report["test"].clone()).unwrap();
        assert!(test.iter().map(|r| r.0).eq(TEST));
        assert_eq!(run["adaptive"]["base"], run["fixed"]["base"]);
        let mut acquired = BTreeMap::new();
        for policy in ["adaptive", "fixed"] {
            let train: Vec<(u64, bool)> =
                serde_json::from_value(run[policy]["training"].clone()).unwrap();
            let (trial, steps) = acquire(policy == "adaptive", |x| {
                assert!(!TEST.contains(&x));
                let y = train.iter().find(|r| r.0 == x).unwrap().1;
                if let Some(old) = acquired.insert(x, y) {
                    assert_eq!(old, y);
                }
                Ok(y)
            })
            .unwrap();
            assert_eq!(json!(steps), run["questions"][policy]);
            assert_eq!(trial.evidence(), train);
            for (i, x) in TEST.iter().enumerate() {
                assert_eq!(
                    json!(trial.grounds(*x).unwrap()),
                    run[policy]["test_grounds"][i]
                );
            }
            let student = Student {
                trial,
                base: serde_json::from_value(run[policy]["base"].clone()).unwrap(),
                edited: serde_json::from_value(run[policy]["edited"].clone()).unwrap(),
            };
            assert_eq!(student.evaluate(&test).unwrap(), report[policy]);
        }
        assert_eq!(
            acquired.len(),
            report["teacher_training_calls"].as_u64().unwrap() as usize
        );
        let rule = |x: u64| {
            if name == "dock" {
                x & 5 == 5
            } else {
                x & 10 != 0
            }
        };
        for &(x, y) in &test {
            for (i, answers) in [
                &run["adaptive"]["base"],
                &run["adaptive"]["edited"],
                &run["fixed"]["edited"],
            ]
            .iter()
            .enumerate()
            {
                let guess = answers[x as usize].as_bool().unwrap();
                totals[i] += usize::from(guess == y);
                if name != "umbrella" {
                    reference[i] += usize::from(guess == rule(x));
                }
            }
        }
        if name != "umbrella" {
            acquired.extend(test);
            for (x, y) in acquired {
                if y != rule(x) {
                    teacher_errors.push((name, x));
                }
            }
        }
    }
    assert_eq!(totals, [13, 13, 14]);
    assert_eq!(reference, [10, 7, 10]);
    assert_eq!(
        teacher_errors,
        [("review", 3), ("review", 9), ("review", 12), ("review", 13)]
    );
}

fn answer_key(name: &str, x: u64) -> bool {
    match name {
        "lantern" => (x & 6).count_ones() == 1,
        "stamp" => x & 9 == 1,
        "choir" => (x & 13).count_ones() >= 2,
        "dock" => x & 5 == 5,
        "review" => x & 10 != 0,
        _ => panic!("missing study key"),
    }
}

#[test]
fn matched_teaching_replays_the_same_questions_and_grades_independently() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("studies/teaching");
    let mut scores = [0; 6];
    let mut scored = 0;
    let mut mistakes = 0;
    for line in include_str!("../../../../studies/teaching/runs.ndjson").lines() {
        let run: Value = serde_json::from_str(line).unwrap();
        let name = run["name"].as_str().unwrap();
        let source: Value =
            serde_json::from_slice(&fs::read(dir.join(format!("{name}-taught.json"))).unwrap())
                .unwrap();
        let examples: Vec<grounds::Example> =
            serde_json::from_value(source["examples"].clone()).unwrap();
        let original: Vec<(u64, bool)> =
            serde_json::from_value(run["raw"]["training"].clone()).unwrap();
        let expanded = grounds::expand(&examples).unwrap();
        let taught = &run["teaching"];
        assert_eq!(json!(expanded[..BUDGET]), taught["training"]);
        assert_eq!(json!(expanded[BUDGET..]), taught["derived"]);
        assert_eq!(taught["test_inputs"], json!(TEST));
        assert_eq!(taught["base"], run["raw"]["base"]);
        assert_eq!(taught["base"], run["fixed"]["base"]);
        let fresh = matches!(name, "lantern" | "stamp" | "choir");
        let mut trial = Mind::default().trial(Access::Fresh, BUDGET as u8).unwrap();
        let mut raw = Mind::default().trial(Access::Fresh, BUDGET as u8).unwrap();
        for (i, &(x, y)) in expanded.iter().enumerate() {
            assert!(MENU.contains(&x));
            assert_eq!(answer_key(name, x), y);
            assert_eq!(taught["edited"][x as usize], y);
            if i < BUDGET {
                assert_eq!(taught["direct"][x as usize], y);
                assert_eq!(original[i].0, x);
                assert_eq!(raw.ask_among(&MENU).unwrap().unwrap().input, x);
                raw.observe(x, original[i].1).unwrap();
                trial.observe(x, y).unwrap();
                if fresh && original[i].1 != y {
                    mistakes += 1;
                }
            }
        }
        let conditional = trial
            .assess()
            .unwrap()
            .forecasts
            .map(|f| f.observed.or(f.conditional));
        assert_eq!(json!(conditional), taught["conditional"]);
        for x in 0..16 {
            let why = grounds::reason(&examples, x);
            assert_eq!(json!(why), taught["reasons"][x as usize]);
            assert_eq!(why.unwrap().1, answer_key(name, x));
            assert_eq!(taught["grounded"][x as usize], answer_key(name, x));
        }
        if fresh {
            scored += 1;
            for x in TEST {
                for (i, a) in [
                    &taught["base"],
                    &run["raw"]["edited"],
                    &run["fixed"]["edited"],
                    &taught["direct"],
                    &taught["edited"],
                    &taught["grounded"],
                ]
                .iter()
                .enumerate()
                {
                    scores[i] +=
                        usize::from(a[x as usize].as_bool().unwrap() == answer_key(name, x));
                }
            }
        }
    }
    assert_eq!(scored, 3);
    assert_eq!(mistakes, 6);
    assert_eq!(scores, [9, 10, 12, 13, 16, 18]);
}

#[test]
fn reordering_fields_preserves_their_meanings() {
    let lesson = Lesson {
        question: "Test?".into(),
        fields: ["A", "B", "C", "D"].map(str::to_owned),
        teacher_context: "unseen".into(),
    };
    assert_eq!(
        lesson.render(5, [3, 2, 1, 0], ["No", "Yes"]),
        "Test?\nD: No\nC: Yes\nB: No\nA: Yes\nAnswer:"
    );
    assert_eq!(
        lesson.render(5, [0, 1, 2, 3], ["False", "True"]),
        "Test?\nA: True\nB: False\nC: True\nD: False\nAnswer:"
    );
}

#[test]
fn presentation_audit_replays_original_predictions_and_grades_variants() {
    let runs = include_str!("../../../../studies/teaching/runs.ndjson");
    let variants = include_str!("../../../../studies/teaching/presentation.ndjson");
    let mut scores = [[0; 3]; 3];
    let mut robust = [0; 3];
    assert_eq!(variants.lines().count(), 3);
    for (run, audit) in runs.lines().zip(variants.lines()) {
        let run: Value = serde_json::from_str(run).unwrap();
        let audit: Value = serde_json::from_str(audit).unwrap();
        let name = run["name"].as_str().unwrap();
        let file = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("studies/teaching/{name}-taught.json"));
        let lesson: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(audit["question"], lesson["question"]);
        assert_eq!(audit["inputs"], json!(TEST));
        for (i, arm) in ["base", "direct", "edited"].into_iter().enumerate() {
            let mut consistent = [true; TEST.len()];
            for (j, variant) in ["original", "reversed", "truth_words"]
                .into_iter()
                .enumerate()
            {
                let answers: [bool; TEST.len()] =
                    serde_json::from_value(audit[arm][variant].clone()).unwrap();
                for (pos, (x, y)) in TEST.into_iter().zip(answers).enumerate() {
                    if j == 0 {
                        assert_eq!(run["teaching"][arm][x as usize], y);
                    }
                    scores[i][j] += usize::from(answer_key(name, x) == y);
                    consistent[pos] &= answer_key(name, x) == y;
                }
            }
            robust[i] += consistent.into_iter().filter(|v| *v).count();
        }
    }
    assert_eq!(scores, [[9, 13, 9], [13, 12, 12], [16, 13, 14]]);
    assert_eq!(robust, [7, 6, 10]);
}
