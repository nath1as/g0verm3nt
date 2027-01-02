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
