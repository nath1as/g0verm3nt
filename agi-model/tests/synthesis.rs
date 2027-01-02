use agi_model::synthesis::{Access, Argument, Event, Mind};
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

fn begin(m: &mut Mind, id: u64, budget: u8) {
    m.apply(Event::Begin { id, budget }).unwrap();
}
fn answer(m: &mut Mind, rule: impl Fn(u64) -> bool) {
    let before = m.status().unwrap();
    let input = before.next.unwrap().input;
    m.apply(Event::Answer {
        revision: before.revision,
        input,
        value: rule(input),
    })
    .unwrap();
    assert_eq!(m.status().unwrap().remaining, before.remaining - 1);
}
fn teach(m: &mut Mind, id: u64, rule: fn(u64) -> bool) {
    begin(m, id, 16);
    for _ in 0..16 {
        answer(m, rule);
    }
}
fn left(x: u64) -> bool {
    x & 3 == 3
}
fn right(x: u64) -> bool {
    x & 12 == 12
}
fn combined(x: u64) -> bool {
    left(x) ^ right(x)
}

#[test]
fn inquiry_never_substitutes_a_guess_for_a_receipt() {
    let mut m = Mind::default();
    begin(&mut m, 1, 16);
    let status = m.status().unwrap();
    for event in [
        Event::Begin { id: 2, budget: 2 },
        Event::Answer {
            revision: 0,
            input: 0,
            value: true,
        },
        Event::Answer {
            revision: 1,
            input: 16,
            value: true,
        },
        Event::Withdraw { id: 1, input: 0 },
    ] {
        assert!(m.apply(event).is_err());
        assert_eq!(m.status().unwrap(), status);
    }
    for _ in 0..11 {
        answer(&mut m, left);
    }
    assert_eq!(m.proposal(1).unwrap(), None);
    answer(&mut m, left);
    let frozen = *m.proposal(1).unwrap().unwrap();
    for _ in 0..3 {
        answer(&mut m, left);
        assert!(m.definitions().is_empty());
        assert_eq!(m.proposal(1).unwrap(), Some(&frozen));
    }
    // Deliberately refute any settled forecast on the final row.
    let x = m.status().unwrap().next.unwrap().input;
    let q = m.current().unwrap();
    let f = q.assess().unwrap().forecasts[x as usize];
    assert_eq!(f.observed, None);
    assert_eq!(f.conditional, Some(left(x)));
    let proof = q.grounds(x).unwrap().unwrap();
    let mut branch = m.trial(Access::Fresh, 16).unwrap();
    for &(r, y) in &proof {
        branch.observe(r, y).unwrap();
    }
    assert_eq!(
        branch.assess().unwrap().forecasts[x as usize].conditional,
        f.conditional
    );
    assert_eq!(m.evidence(1).unwrap().len(), 15);
    answer(&mut m, |x| !left(x));
    assert_eq!(m.definitions().len(), 1);
    assert_eq!(m.definitions()[0].concept().eval(x).unwrap(), !left(x));
    assert_eq!(m.current().unwrap().assess().unwrap().explanations, 0);
    assert!(m.status().unwrap().next.is_none());
    assert!(m.apply(Event::Begin { id: 1, budget: 16 }).is_err());
    begin(&mut m, 2, 1);
    assert!(m.current().unwrap().evidence().is_empty());
    assert!(m
        .current()
        .unwrap()
        .assess()
        .unwrap()
        .forecasts
        .iter()
        .all(|f| f.best().is_none()));
}

#[test]
fn withdrawal_invalidates_a_composition_and_preserves_independent_grounds() {
    let mut m = Mind::default();
    teach(&mut m, 1, left);
    teach(&mut m, 2, right);
    teach(&mut m, 3, combined);
    let learned = &m.definitions()[2];
    let args = learned.arguments.as_ref().unwrap();
    assert_eq!(args.len(), 2);
    for id in 1..=2 {
        assert!(args.contains(&Argument::Question(id)));
    }
    assert_eq!(learned.operation, Some(0b0110));
    // With field zero false, left is already false. The simpler
    // explanation using right alone is also valid for this conjunction.
    let mut simple = m.clone();
    teach(&mut simple, 4, |x| combined(x) && (x & 1 == 0));
    assert!(simple.definitions()[3].alternatives >= 2);
    // XOR keeps both cases relevant and requires the learned argument.
    teach(&mut m, 4, |x| combined(x) ^ (x & 1 == 0));
    assert!(m.definitions()[3]
        .arguments
        .as_ref()
        .unwrap()
        .contains(&Argument::Question(3)));
    begin(&mut m, 5, 8);
    answer(&mut m, combined);
    let pending = m.status().unwrap();
    m.apply(Event::Withdraw { id: 1, input: 0 }).unwrap();
    assert_eq!(m.definitions().len(), 3);
    assert_eq!(m.definitions()[1].id, 3);
    assert_eq!(m.definitions()[1].arguments, None);
    for x in 0..16 {
        assert_eq!(m.definitions()[1].concept().eval(x).unwrap(), combined(x));
    }
    assert!(m.definitions().iter().all(|d| !d
        .arguments
        .iter()
        .flatten()
        .any(|a| *a == Argument::Question(1))));
    let event = Event::Answer {
        revision: pending.revision,
        input: pending.next.unwrap().input,
        value: false,
    };
    assert!(m.apply(event).is_err());
    m.apply(Event::Withdraw { id: 5, input: 0 }).unwrap();
    assert_eq!(m.status().unwrap().remaining, 7);
    assert_eq!(m.evidence(5), Some([].as_slice()));
    assert!(m.apply(Event::Withdraw { id: 5, input: 0 }).is_err());
}

#[test]
fn small_budgets_keep_partial_knowledge_local_and_the_active_basis_is_bounded() {
    let mut m = Mind::default();
    for budget in [0, 17] {
        assert!(m.apply(Event::Begin { id: 9, budget }).is_err());
    }
    begin(&mut m, 1, 8);
    for _ in 0..8 {
        answer(&mut m, left);
    }
    assert!(m.definitions().is_empty());
    for id in 2..12 {
        teach(&mut m, id, if id % 2 == 0 { left } else { right });
    }
    assert_eq!(m.definitions().len(), 10);
    assert_eq!(
        m.trial(Access::Full, 1)
            .unwrap()
            .assess()
            .unwrap()
            .initial_supports,
        66
    );
    assert_eq!(m.evidence(1).unwrap().len(), 8);
}

#[test]
fn cli_reopens_multiple_revisions_and_rejects_stale_answers() {
    let path = std::env::temp_dir().join(format!(
        "synth-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir(&path).unwrap();
    let run = |scope: &str, commands: Vec<Value>| {
        let mut p = Command::new(env!("CARGO_BIN_EXE_synth"))
            .arg(&path)
            .arg(scope)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut w = p.stdin.take().unwrap();
        for cmd in commands {
            writeln!(w, "{cmd}").unwrap();
        }
        drop(w);
        let output = p.wait_with_output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let mut m = Mind::default();
    begin(&mut m, 1, 16);
    let mut commands = vec![json!(Event::Begin { id: 1, budget: 16 })];
    for _ in 0..16 {
        let s = m.status().unwrap();
        let x = s.next.unwrap().input;
        commands.push(json!(Event::Answer {
            revision: s.revision,
            input: x,
            value: left(x)
        }));
        answer(&mut m, left);
    }
    let rest = commands.split_off(13);
    let result = run("a", commands);
    assert_eq!(result[12]["ok"]["revision"], 13);
    assert_eq!(
        run("ab", vec![json!({"op":"status"})])[0]["ok"]["revision"],
        0
    );
    let mut commands = vec![
        json!({"op":"proposal","id":1}),
        json!({"op":"answer","revision":1,"input":0,"value":true}),
    ];
    commands.extend(rest);
    let second = run("a", commands);
    assert_eq!(second[0]["ok"], json!(m.proposal(1).unwrap()));
    assert!(second[1]["error"].is_string());
    assert_eq!(second.last().unwrap()["ok"], json!(m.status().unwrap()));
    let final_state = run(
        "a",
        vec![
            json!({"op":"definitions"}),
            json!({"op":"withdraw","id":1,"input":0}),
        ],
    );
    assert_eq!(final_state[0]["ok"], json!(m.definitions()));
    assert_eq!(final_state[1]["ok"]["concepts"], 0);
    assert_eq!(run("a", vec![json!({"op":"status"})])[0], final_state[1]);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn human_lesson_resumes_without_repeating_a_paid_question() {
    let path = std::env::temp_dir().join(format!(
        "synth-lesson-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir(&path).unwrap();
    let lesson = |answers: &str| {
        let mut p = Command::new(env!("CARGO_BIN_EXE_synth"))
            .arg(&path)
            .args(["local", "--teach", "91"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        p.stdin
            .take()
            .unwrap()
            .write_all(answers.as_bytes())
            .unwrap();
        let r = p.wait_with_output().unwrap();
        assert!(r.status.success());
        String::from_utf8(r.stdout).unwrap()
    };
    let first = lesson("y\nq\n");
    assert!(first.contains("16 left"));
    let resumed = lesson(&"n\n".repeat(15));
    assert!(resumed.contains("15 left"));
    assert!(!resumed.contains("16 left"));
    assert!(resumed.contains("Question 91 verified"));
    assert!(!lesson("").contains("Does "));
    std::fs::remove_dir_all(path).unwrap();
}
