//! An author can teach without a teacher model. Keep the six observations,
//! their asserted scope, and the student's independent guesses separate.
use super::{
    grounds::{self, Example},
    *,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Teaching {
    question: String,
    fields: [String; 4],
    examples: Vec<Example>,
}

pub(super) fn run(input: Value, output: &str) -> Result<()> {
    let lesson: Teaching = serde_json::from_value(input).map_err(|e| e.to_string())?;
    let Teaching {
        question,
        fields,
        examples,
    } = lesson;
    let task = Lesson {
        question,
        fields,
        teacher_context: String::new(),
    };
    task.check()?;
    let expanded = grounds::expand(&examples)?;
    let observed = &expanded[..BUDGET];
    let out = new_output(output)?;
    let base_id = identity(&model::weights()?)?;
    let prompts = std::array::from_fn(|x| task.prompt(x as u64));

    // This learner has access to the labels alone. Save its conditional
    // predictions to distinguish a representation error from an open case.
    let mut trial = Mind::default().trial(Access::Fresh, BUDGET as u8)?;
    for &(x, y) in observed {
        trial.observe(x, y)?;
    }
    let assessment = trial.assess()?;
    let conditional = assessment.forecasts.map(|f| f.observed.or(f.conditional));

    eprintln!("Fitting six supplied answers for {}", task.question);
    let (base, direct) = adapt::distill_binary(&prompts, observed, &out.join("direct.gguf"))?;
    eprintln!(
        "Fitting with {} additional cases justified by the supplied reasons",
        expanded.len() - BUDGET
    );
    let adapter = out.join("adaptive.gguf");
    let (control, edited) = adapt::distill_binary(&prompts, &expanded, &adapter)?;
    if base_id != identity(&model::weights()?)? || base != control {
        return Err("Base model changed between the two fits.".into());
    }
    let reasons: [_; 16] = std::array::from_fn(|x| grounds::reason(&examples, x as u64));
    let grounded: [bool; 16] = std::array::from_fn(|x| reasons[x].map_or(edited[x], |(_, y)| y));
    let replay = score(&expanded, |x| Some(edited[x]));
    let report = json!({
        "question":task.question,"fields":task.fields,"examples":examples,
        "training":observed,"derived":expanded[BUDGET..],"test_inputs":TEST,
        "base":base,"direct":direct,"edited":edited,"conditional":conditional,
        "reasons":reasons,"grounded":grounded,
        "direct_replay":score(observed, |x|Some(direct[x])),
        "expanded_replay":replay,
    });
    save(out, "teaching.json", &report)?;
    for x in TEST {
        let Some((index, answer)) = reasons[x as usize] else {
            continue;
        };
        if edited[x as usize] != answer {
            let source = examples[index].input;
            let changed = task
                .fields
                .iter()
                .enumerate()
                .filter(|(i, _)| (source ^ x) & (1 << i) != 0)
                .map(|(_, field)| field.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            eprintln!("Input {x} conflicts with the supplied rule for row {source}. Changed fields: {changed}.");
        }
    }
    if replay["wrong"] != 0 {
        return Err(
            "Expanded edit failed training replay. Saved diagnostics without activating it.".into(),
        );
    }
    save(
        out,
        "student.json",
        &json!({
            "question":task.question,"fields":task.fields,"examples":examples,
            "base":base_id,"adapter":identity(&adapter)?,
        }),
    )?;
    let covered = TEST
        .iter()
        .filter(|&&x| reasons[x as usize].is_some())
        .count();
    println!("{} cases fit. Supplied reasons cover {covered} of {} held-out inputs. Accuracy needs separate grading.", expanded.len(), TEST.len());
    Ok(())
}

/// Replay the neural predictions without the reason override. Vary only the
/// presentation. Each variant keeps the original bits and output vocabulary.
pub(super) fn audit(out: &Path) -> Result<()> {
    let (task, examples) = load_student(out)?;
    let examples = examples.ok_or("expected an author-taught student")?;
    let saved: Value =
        serde_json::from_slice(&fs::read(out.join("teaching.json")).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    if saved["examples"] != json!(examples)
        || saved["fields"] != json!(task.fields)
        || saved["question"] != task.question
    {
        return Err("teaching records do not match this student".into());
    }
    let mut result = json!({"question":task.question,"inputs":TEST});
    for (name, file) in [("direct", "direct.gguf"), ("edited", "adaptive.gguf")] {
        let server = Server::start(Mode::Adapted(&out.join(file)))?;
        for (arm, scale) in [("base", 0.0), (name, 1.0)] {
            if arm == "base" && name == "edited" {
                continue;
            }
            for (variant, order, values) in [
                ("original", [0, 1, 2, 3], ["No", "Yes"]),
                ("reversed", [3, 2, 1, 0], ["No", "Yes"]),
                ("truth_words", [0, 1, 2, 3], ["False", "True"]),
            ] {
                let mut answers = Vec::new();
                for x in TEST {
                    let prompt = task.render(x, order, values);
                    let value = adapt::predict_binary(&server, &prompt, scale)?;
                    if variant == "original" && saved[arm][x as usize] != value {
                        return Err(format!("could not reproduce {arm} on input {x}"));
                    }
                    answers.push(value);
                }
                result[arm][variant] = json!(answers);
            }
        }
    }
    println!("{result}");
    Ok(())
}
