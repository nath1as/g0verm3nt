use super::*;
use std::path::PathBuf;

fn studies() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("studies/composition")
}
fn load(name: &str) -> Task {
    Task::load(&studies().join(format!("{name}.json"))).unwrap()
}

// Every table in a leaf has exactly these six direct observations.
// Cross-check each prediction and its deletion-minimal proof against
// direct enumeration, independently of Aessence Laws.
fn leaf(basis: &Basis, rows: &[Row]) -> [Option<bool>; 16] {
    let report = basis.assess(rows).unwrap();
    let predictions: [Option<bool>; 16] =
        serde_json::from_value(report["conditional"].clone()).unwrap();
    let check = |x: usize, ids: &[usize]| {
        let mut y = None;
        for &t in &basis.family {
            if ids.iter().any(|&i| {
                let (q, b) = rows[i];
                (t & (1 << q) != 0) != b
            }) {
                continue;
            }
            let b = t & (1 << x) != 0;
            if y.is_some_and(|v| v != b) {
                return None;
            }
            y = Some(b);
        }
        y
    };
    let all = (0..BUDGET).collect::<Vec<_>>();
    for (x, &p) in predictions.iter().enumerate() {
        assert_eq!(p, check(x, &all));
    }
    let grounds = report["grounds"].as_array().unwrap();
    assert_eq!(grounds.len(), predictions.iter().flatten().count());
    for proof in grounds {
        let x = proof["input"].as_u64().unwrap() as usize;
        let ids: Vec<usize> = serde_json::from_value(proof["receipts"].clone()).unwrap();
        assert_eq!(check(x, &ids), predictions[x]);
        for i in 0..ids.len() {
            let mut fewer = ids.clone();
            fewer.remove(i);
            assert_eq!(check(x, &fewer), None);
        }
    }
    predictions
}

// Per partition: table count, refuted tables, correct, wrong, open goals.
fn measure(raw: &Basis, extended: &Basis, planner: &Basis, learner: &Basis) -> [[usize; 5]; 3] {
    let mut scores = [[0; 5]; 3];
    let mut seen = vec![false; 65536];
    for code in 0..64 {
        let mut known = 0u16;
        let mut yes = 0u16;
        let mut rows = Vec::new();
        for i in 0..BUDGET {
            let x = planner.schedule.next(known, yes).unwrap();
            assert!(MENU.contains(&x));
            assert_eq!(known & (1 << x), 0);
            let b = code & (1 << i) != 0;
            known |= 1 << x;
            if b {
                yes |= 1 << x;
            }
            rows.push((x, b));
        }
        let predictions = leaf(learner, &rows);
        let refuted = predictions.iter().all(Option::is_none);
        for t in 0..=u16::MAX {
            if t & known != yes {
                continue;
            }
            assert!(!std::mem::replace(&mut seen[t as usize], true));
            let group = if raw.family.contains(&t) {
                0
            } else if extended.family.contains(&t) {
                1
            } else {
                2
            };
            let s = &mut scores[group];
            s[0] += 1;
            s[1] += usize::from(refuted);
            for x in TEST {
                match predictions[x as usize] {
                    Some(y) if y == (t & (1 << x) != 0) => s[2] += 1,
                    Some(_) => s[3] += 1,
                    None => s[4] += 1,
                }
            }
        }
    }
    assert!(seen.into_iter().all(|v| v));
    scores
}

#[test]
fn transfer_all_tables() {
    let raw = Basis::new(&[]).unwrap();
    for lesson in ["dispatch", "reserve"] {
        let full = Basis::new(&load(lesson).features).unwrap();
        let scores = [
            measure(&raw, &full, &raw, &raw),
            measure(&raw, &full, &raw, &full),
            measure(&raw, &full, &full, &full),
        ];
        for groups in &scores[1..] {
            for s in &groups[..2] {
                assert_eq!(s[1] + s[3], 0);
            }
        }
        println!("{lesson} {scores:?}");
        let expected = match lesson {
            "dispatch" => [
                [
                    [70, 0, 408, 0, 12],
                    [42, 0, 192, 48, 12],
                    [65424, 0, 192936, 193488, 6120],
                ],
                [
                    [70, 0, 364, 0, 56],
                    [42, 0, 170, 0, 82],
                    [65424, 0, 175594, 176128, 40822],
                ],
                [
                    [70, 0, 372, 0, 48],
                    [42, 0, 218, 0, 34],
                    [65424, 0, 181682, 182272, 28590],
                ],
            ],
            _ => [
                [
                    [70, 0, 408, 0, 12],
                    [42, 0, 194, 50, 8],
                    [65424, 0, 192934, 193486, 6124],
                ],
                [
                    [70, 0, 358, 0, 62],
                    [42, 0, 184, 0, 68],
                    [65424, 0, 170466, 171008, 51070],
                ],
                [
                    [70, 0, 380, 0, 40],
                    [42, 0, 234, 0, 18],
                    [65424, 0, 185754, 186368, 20422],
                ],
            ],
        };
        assert_eq!(scores, expected);
    }
}

fn key(name: &str, x: u64) -> bool {
    match name {
        "dispatch" => x & 4 != 0 && (x & 3 == 3 || x & 12 == 12),
        "reserve" => x & 8 == 0 && (x & 7).count_ones() >= 2,
        "credentials" => x & 10 == 10,
        "odd" => x.count_ones() % 2 == 1,
        "inspection" => key("dispatch", x) && key("credentials", x),
        _ => panic!("missing key"),
    }
}

#[test]
fn grade_gpu_archive_and_replay_reviews() {
    let mut scores = [[0usize; 5]; 2];
    let mut symbolic = [0; 3];
    let mut count = 0;
    for line in include_str!("../../../../../studies/composition/runs.ndjson").lines() {
        let run: Value = serde_json::from_str(line).unwrap();
        let name = run["name"].as_str().unwrap();
        let task = load(name);
        let study = task.study().unwrap();
        let r = &run["report"];
        for field in [
            "features",
            "training",
            "survivors",
            "conditional",
            "grounds",
            "refuted",
        ] {
            assert_eq!(study[field], r[field]);
        }
        assert_eq!(r["test_inputs"], json!(TEST));
        for &(x, y) in &task.rows {
            assert_eq!(key(name, x), y);
            for arm in ["raw", "featured"] {
                assert_eq!(r["neural"][arm]["edited"][x as usize], y);
            }
        }
        for (i, x) in TEST.into_iter().enumerate() {
            let y = key(name, x);
            let j = match r["conditional"][x as usize].as_bool() {
                Some(z) if z == y => 0,
                Some(_) => 1,
                None => 2,
            };
            symbolic[j] += 1;
            for (s, arm) in scores.iter_mut().zip(["raw", "featured"]) {
                let a = &r["neural"][arm];
                let results = [
                    &a["base"][x as usize],
                    &a["edited"][x as usize],
                    &a["reversed"][i],
                    &a["truth_words"][i],
                ]
                .map(|v| v.as_bool().unwrap() == y);
                for (n, b) in s.iter_mut().zip(results) {
                    *n += usize::from(b);
                }
                s[4] += usize::from(results[1..].iter().all(|b| *b));
            }
        }
        let mut transcript = read(&studies().join(format!("{name}-review.json"))).unwrap();
        let reviews = transcript
            .as_object_mut()
            .unwrap()
            .remove("reviews")
            .unwrap();
        for review in reviews.as_array().unwrap() {
            let input = review["input"].as_u64().unwrap();
            let mask = review["mask"].as_u64().unwrap();
            let sufficient = (0..16)
                .filter(|x| (x ^ input) & mask == 0)
                .all(|x| key(name, x) == key(name, input));
            assert_eq!(review["sufficient"], sufficient);
        }
        assert_eq!(study["review"], transcript);
        transcript["reviews"] = reviews;
        let parent = local::review::complete(&transcript);
        if matches!(name, "dispatch" | "credentials") {
            let (_, t) = parent.unwrap();
            for x in 0..16 {
                assert_eq!(t & (1 << x) != 0, key(name, x));
            }
        } else {
            assert!(parent.err().unwrap().contains("open settings"));
        }
        count += 1;
    }
    assert_eq!(count, 4);
    assert_eq!(scores, [[12, 13, 7, 9, 4], [15, 13, 11, 12, 7]]);
    assert_eq!(symbolic, [17, 6, 1]);
}

#[test]
fn extra_challenges_keep_holdouts_hidden_and_expose_failed_assumptions() {
    for (name, expected) in [
        ("dispatch", 2),
        ("reserve", 1),
        ("credentials", 1),
        ("odd", 0),
        ("inspection", 3),
    ] {
        let first = load(name);
        let task = load(&format!("{name}-checks"));
        assert_eq!(task.rows[..BUDGET], first.rows);
        for &(x, y) in &task.rows {
            assert!(MENU.contains(&x));
            assert_eq!(key(name, x), y);
        }
        let study = task.study().unwrap();
        assert_eq!(study["survivors"], expected);
        assert!(study["challenge"].is_null());
        if expected == 0 {
            assert!(study["grounds"].as_array().unwrap().is_empty());
            assert!(study["conditional"]
                .as_array()
                .unwrap()
                .iter()
                .all(Value::is_null));
        } else {
            let blocked = study["menu_obstructions"].as_object().unwrap();
            for x in TEST {
                if let Some(y) = study["conditional"][x as usize].as_bool() {
                    assert_eq!(key(name, x), y);
                } else {
                    let [a, b]: [u16; 2] =
                        serde_json::from_value(blocked[&x.to_string()].clone()).unwrap();
                    assert_ne!((a ^ b) & (1 << x), 0);
                    for i in MENU {
                        assert_eq!((a ^ b) & (1 << i), 0);
                    }
                }
            }
        }
    }
}

#[test]
fn reject_stale_review_or_misaligned_parent_before_inference() {
    let dir = std::env::temp_dir().join(format!("synth-compose-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let mut spec = read(&studies().join("dispatch.json")).unwrap();
    let mut source = read(&studies().join("../local-reasons/crossing-review.json")).unwrap();
    let file = dir.join("task.json");
    spec["sources"] = json!(["parent.json"]);
    save(&dir, "task.json", &spec).unwrap();
    save(&dir, "parent.json", &source).unwrap();
    let task = Task::load(&file).unwrap();
    assert_eq!(task.features, load("dispatch").features);
    save(&dir, "composed.json", &json!({"snapshot":task.snapshot})).unwrap();
    source["question"] = json!("Can the parcel cross?");
    save(&dir, "parent.json", &source).unwrap();
    assert!(apply(&file, &dir, "7").unwrap_err().contains("changed"));
    spec["fields"].as_array_mut().unwrap().swap(0, 2);
    save(&dir, "task.json", &spec).unwrap();
    let aligned = Task::load(&file).unwrap();
    for x in 0..16 {
        assert_eq!(
            aligned.features[0].1 & (1 << x) != 0,
            x & 6 == 6 || x & 9 == 9
        );
    }
    spec["fields"][0] = json!("Some other fact");
    save(&dir, "task.json", &spec).unwrap();
    assert!(Task::load(&file).is_err());
    let partial = read(&studies().join("../local-reasons/gallery-review.json")).unwrap();
    assert!(local::review::complete(&partial).is_err());
    fs::remove_dir_all(dir).unwrap();
}
