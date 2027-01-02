//! An author can teach without a teacher model. Keep the six observations,
//! their asserted or inferred scope, and the student's independent guesses separate.
use super::{grounds::Example, *};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Teaching {
    question: String,
    fields: [String; 4],
    examples: Option<Vec<Example>>,
    local_answers: Option<Vec<(u64, bool)>>,
}

pub(super) enum Evidence {
    Supplied(Vec<Example>),
    Local(Vec<(u64, bool)>, local::State),
}

impl Evidence {
    fn new(examples: Option<Vec<Example>>, rows: Option<Vec<(u64, bool)>>) -> Result<Self> {
        match (examples, rows) {
            (Some(examples), None) => {
                grounds::expand(&examples)?;
                Ok(Self::Supplied(examples))
            }
            (None, Some(rows)) => {
                let state = local::State::replay(&rows)?;
                Ok(Self::Local(rows, state))
            }
            _ => Err("Supply either examples or local_answers.".into()),
        }
    }

    pub fn load(data: &Value) -> Result<Option<Self>> {
        let field = |key: &str| data.get(key).cloned().unwrap_or(Value::Null);
        if data.get("examples").is_none() && data.get("local_answers").is_none() {
            return Ok(None);
        }
        let evidence = Self::new(
            serde_json::from_value(field("examples")).map_err(|e| e.to_string())?,
            serde_json::from_value(field("local_answers")).map_err(|e| e.to_string())?,
        )?;
        if matches!(&evidence, Self::Local(_,s) if s.next.is_some()) {
            return Err("Incomplete local question record.".into());
        }
        Ok(Some(evidence))
    }

    fn source(&self) -> (&'static str, Value) {
        match self {
            Self::Supplied(examples) => ("examples", json!(examples)),
            Self::Local(rows, _) => ("local_answers", json!(rows)),
        }
    }

    fn answer(&self, x: u64) -> Option<bool> {
        match self {
            Self::Supplied(examples) => grounds::reason(examples, x).map(|p| p.1),
            Self::Local(_, s) => s.answer(x),
        }
    }

    pub fn explain(&self, task: &Lesson, x: u64) -> Option<(bool, String)> {
        let answer = self.answer(x)?;
        let (origin, bits) = match self {
            Self::Supplied(examples) => {
                let source = &examples[grounds::reason(examples, x)?.0];
                (
                    format!("Under the supplied rule for row {}", source.input),
                    source.requires.clone(),
                )
            }
            Self::Local(rows, s) => {
                if rows.iter().any(|r| r.0 == x) {
                    return Some((answer, format!("The teacher answered row {x} directly.")));
                }
                let mask = s.masks(x)[0];
                let count = s.tables.len();
                let origin = format!(
                    "If each setting has a reason of at most two fields, all {count} surviving rules agree"
                );
                (origin, (0..4).filter(|i| mask & (1 << i) != 0).collect())
            }
        };
        let why = if bits.is_empty() {
            "all settings".into()
        } else {
            bits.into_iter()
                .map(|bit| {
                    format!(
                        "{} = {}",
                        task.fields[bit],
                        if x & (1 << bit) != 0 { "yes" } else { "no" }
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        Some((answer, format!("{origin} ({why}).")))
    }
}

pub(super) fn run(input: Value, output: &str) -> Result<()> {
    let lesson: Teaching = serde_json::from_value(input).map_err(|e| e.to_string())?;
    let task = Lesson {
        question: lesson.question,
        fields: lesson.fields,
        teacher_context: String::new(),
    };
    task.check()?;
    let evidence = Evidence::new(lesson.examples, lesson.local_answers)?;
    let expanded = match &evidence {
        Evidence::Supplied(examples) => grounds::expand(examples)?,
        Evidence::Local(rows, state) => {
            if let Some(x) = state.next {
                println!(
                    "{}",
                    json!({"next":x,"prompt":task.prompt(x),"survivors":state.tables.len(),"remaining":BUDGET-rows.len()})
                );
                return Ok(());
            }
            state.expand(rows)
        }
    };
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
        "Fitting with {} additional cases justified by the reasons",
        expanded.len() - BUDGET
    );
    let adapter = out.join("adaptive.gguf");
    let (control, edited) = adapt::distill_binary(&prompts, &expanded, &adapter)?;
    if base_id != identity(&model::weights()?)? || base != control {
        return Err("Base model changed between the two fits.".into());
    }
    let grounded: [bool; 16] =
        std::array::from_fn(|x| evidence.answer(x as u64).unwrap_or(edited[x]));
    let replay = score(&expanded, |x| Some(edited[x]));
    let (key, source) = evidence.source();
    let mut report = json!({
        "question":task.question,"fields":task.fields,(key):source,
        "training":observed,"derived":expanded[BUDGET..],"test_inputs":TEST,
        "base":base,"direct":direct,"edited":edited,"conditional":conditional,
        "grounded":grounded,
        "direct_replay":score(observed, |x|Some(direct[x])),
        "expanded_replay":replay,
    });
    match &evidence {
        Evidence::Supplied(examples) => {
            report["reasons"] = json!((0..16)
                .map(|x| grounds::reason(examples, x))
                .collect::<Vec<_>>())
        }
        Evidence::Local(_, s) => {
            report["survivors"] = json!(s.tables.len());
            report["masks"] = json!((0..16).map(|x| s.masks(x)).collect::<Vec<_>>());
            report["local"] = json!((0..16).map(|x| s.answer(x)).collect::<Vec<_>>());
        }
    }
    save(out, "teaching.json", &report)?;
    for x in TEST {
        if let Some((answer, why)) = evidence.explain(&task, x) {
            if edited[x as usize] != answer {
                eprintln!("Model disagrees on input {x}. {why}");
                if let Evidence::Supplied(examples) = &evidence {
                    let source = examples[grounds::reason(examples, x).unwrap().0].input;
                    let changed = task
                        .fields
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| (source ^ x) & (1 << i) != 0)
                        .map(|(_, field)| field.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    eprintln!("Changed fields: {changed}.");
                }
            }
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
            "question":task.question,"fields":task.fields,(key):source,
            "base":base_id,"adapter":identity(&adapter)?,
        }),
    )?;
    let covered = TEST
        .iter()
        .filter(|&&x| evidence.answer(x).is_some())
        .count();
    println!("{} cases fit. Reasons cover {covered} of {} held-out inputs. Accuracy needs separate grading.", expanded.len(), TEST.len());
    Ok(())
}

/// Replay the neural predictions without the reason override. Vary only the
/// presentation. Each variant keeps the original bits and output vocabulary.
pub(super) fn audit(out: &Path) -> Result<()> {
    let (task, examples) = load_student(out)?;
    let (key, source) = examples
        .ok_or("expected an author-taught student")?
        .source();
    let saved: Value =
        serde_json::from_slice(&fs::read(out.join("teaching.json")).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    if saved[key] != source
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
