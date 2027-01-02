//! Teacher labels belong to one local experiment. They never enter chat memory.
mod grounds;
mod teach;
use super::{
    adapt,
    model::{self, Mode, Server},
    Result,
};
use agi_model::synthesis::{Access, Inquiry, Mind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

const MENU: [u64; 10] = [0, 15, 3, 12, 5, 10, 6, 9, 4, 11];
const TEST: [u64; 6] = [1, 2, 7, 8, 13, 14];
const BUDGET: usize = 6;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Lesson {
    question: String,
    fields: [String; 4],
    #[serde(default)]
    teacher_context: String,
}

impl Lesson {
    fn propose(question: &str, out: &Path) -> Result<Self> {
        if question.trim().is_empty()
            || question.len() > 256
            || question.chars().any(char::is_control)
        {
            return Err("Supply a yes/no question up to 256 bytes.".into());
        }
        let student = Server::start(Mode::Chat)?;
        Self::formulate(question, out, |messages, schema| {
            student.reply(messages, schema)
        })
    }

    fn formulate(
        question: &str,
        out: &Path,
        mut ask: impl FnMut(&[Value], Value) -> Result<String>,
    ) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Proposal {
            fields: [String; 4],
        }
        #[derive(Deserialize, Serialize)]
        #[serde(deny_unknown_fields)]
        struct Review {
            impossible: String,
            reason: String,
        }
        let mut attempts = Vec::new();
        for _ in 0..3 {
            let input = json!({"question":question,"rejected":attempts});
            let messages = [
                json!({"role":"system","content":"Design a small experiment. Choose four DIFFERENT factors that can affect this decision. Use one short positive yes/no statement per factor. Vary different dimensions such as benefit, resource, cost and environment. Never list several values of the same attribute. All sixteen combinations must make sense. Avoid rejected proposals. No answer or rule."}),
                json!({"role":"user","content":input.to_string()}),
            ];
            let schema = json!({"type":"object","properties":{"fields":{"type":"array","items":{"type":"string"},"minItems":4,"maxItems":4}},"required":["fields"],"additionalProperties":false});
            let proposed: Proposal = serde_json::from_str(&ask(&messages, schema)?)
                .map_err(|e| format!("Invalid student proposal: {e}"))?;
            let lesson = Self {
                question: question.into(),
                fields: proposed.fields,
                teacher_context: String::new(),
            };
            lesson.check()?;
            let review = [
                json!({"role":"system","content":"Find a logically impossible combination of four yes/no answers, if any. A shared topic, influence or an unlikely combination is fine. If you can prove a contradiction, return its four answer bits in list order (1=yes, 0=no) and explain why those answers cannot coexist in one situation. For example, a door cannot be fully open and fully closed at the same time. If there is no contradiction return impossible=none. Keep reason short."}),
                json!({"role":"user","content":json!({"conditions":lesson.fields}).to_string()}),
            ];
            let cases: Vec<_> = std::iter::once("none".to_owned())
                .chain((0..16).map(|x| format!("{x:04b}")))
                .collect();
            let schema = json!({"type":"object","properties":{"impossible":{"type":"string","enum":cases},"reason":{"type":"string"}},"required":["impossible","reason"],"additionalProperties":false});
            let verdict: Review = serde_json::from_str(&ask(&review, schema)?)
                .map_err(|e| format!("Invalid design review: {e}"))?;
            attempts.push(json!({"fields":lesson.fields,"review":verdict}));
            save(out, "formulation.json", &attempts)?;
            if verdict.impossible == "none" {
                return Ok(lesson);
            }
        }
        Err("No coherent set of conditions in three proposals. No training was performed.".into())
    }

    fn check(&self) -> Result<()> {
        let valid = |s: &str, max| {
            !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control)
        };
        if !valid(&self.question, 256)
            || self.teacher_context.len() > 2048
            || self.fields.iter().any(|f| !valid(f, 96))
            || self
                .fields
                .iter()
                .map(|f| f.trim().to_lowercase())
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != 4
        {
            return Err("Supply a short question and four distinct yes/no conditions.".into());
        }
        Ok(())
    }

    fn prompt(&self, x: u64) -> String {
        self.render(x, [0, 1, 2, 3], ["No", "Yes"])
    }

    fn render(&self, x: u64, order: [usize; 4], values: [&str; 2]) -> String {
        let mut s = format!("{}\n", self.question);
        for i in order {
            s.push_str(&format!(
                "{}: {}\n",
                self.fields[i],
                values[((x >> i) & 1) as usize]
            ));
        }
        s.push_str("Answer:");
        s
    }

    fn label(&self, teacher: &Server, x: u64) -> Result<bool> {
        let messages = [
            json!({"role":"system","content":"Decide this case. Treat each stated condition as true when Yes and false when No. Apply the supplied policy exactly if given. Otherwise use ordinary judgment. Return one Boolean answer."}),
            json!({"role":"user","content":format!("{}\n{}",self.teacher_context,self.prompt(x))}),
        ];
        let schema = json!({"type":"object","properties":{"answer":{"type":"boolean"}},"required":["answer"],"additionalProperties":false});
        let raw = teacher.reply(&messages, schema)?;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Decision {
            answer: bool,
        }
        serde_json::from_str::<Decision>(&raw)
            .map(|d| d.answer)
            .map_err(|e| format!("Invalid teacher answer at row {x}: {e}"))
    }
}

fn acquire(
    adaptive: bool,
    mut label: impl FnMut(u64) -> Result<bool>,
) -> Result<(Inquiry, Vec<Value>)> {
    let mut inquiry = Mind::default().trial(Access::Fresh, BUDGET as u8)?;
    let mut steps = Vec::new();
    for &fixed in &MENU[..BUDGET] {
        let q = inquiry
            .ask_among(&MENU)?
            .ok_or("no remaining training question")?;
        let x = if adaptive { q.input } else { fixed };
        let prior = inquiry.assess()?.forecasts[x as usize];
        let value = label(x)?;
        inquiry.observe(x, value)?;
        steps.push(json!({"input":x,"prior":prior,"answer":value,"recommended":q}));
    }
    Ok((inquiry, steps))
}

fn save(out: &Path, file: &str, value: &impl Serialize) -> Result<()> {
    let data = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    fs::write(out.join(file), data).map_err(|e| e.to_string())
}

fn score(rows: &[(u64, bool)], predict: impl Fn(usize) -> Option<bool>) -> Value {
    let (mut correct, mut open) = (0, 0);
    for &(x, y) in rows {
        match predict(x as usize) {
            None => open += 1,
            Some(p) if p == y => correct += 1,
            _ => (),
        }
    }
    json!({"correct":correct,"wrong":rows.len()-correct-open,"open":open})
}

struct Student {
    trial: Inquiry,
    base: [bool; 16],
    edited: [bool; 16],
}

impl Student {
    fn fit(out: &Path, name: &str, prompts: &[String; 16], trial: Inquiry) -> Result<Self> {
        let (base, edited) =
            adapt::distill_binary(prompts, trial.evidence(), &out.join(format!("{name}.gguf")))?;
        let assessment = trial.assess()?;
        let grounds = TEST
            .iter()
            .map(|&x| trial.grounds(x))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        save(
            out,
            &format!("{name}.json"),
            &json!({"training":trial.evidence(),"assessment":assessment,"test_grounds":grounds,"base":base,"edited":edited}),
        )?;
        Ok(Self {
            trial,
            base,
            edited,
        })
    }
    fn evaluate(&self, test: &[(u64, bool)]) -> Result<Value> {
        let a = self.trial.assess()?;
        Ok(json!({
            "training_replay":score(self.trial.evidence(),|x| Some(self.edited[x])),
            "base":score(test,|x| Some(self.base[x])),
            "edited":score(test,|x| Some(self.edited[x])),
            "conditional":score(test,|x| a.forecasts[x].conditional),
            "classifier":score(test,|x| a.forecasts[x].anticipated),
            "combined":score(test,|x| a.forecasts[x].best()),
        }))
    }
}

fn identity(path: &Path) -> Result<Value> {
    let m = fs::metadata(path).map_err(|e| e.to_string())?;
    Ok(json!([
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec()
    ]))
}
fn train(lesson: Lesson, out: &Path) -> Result<()> {
    lesson.check()?;
    let teacher_id = identity(&model::teacher_weights()?)?;
    let student_id = identity(&model::weights()?)?;
    if student_id == teacher_id {
        return Err("select distinct teacher and student GGUF files".into());
    }

    eprintln!("Asking the local teacher about {}", lesson.question);
    for (i, key) in lesson.fields.iter().enumerate() {
        eprintln!("Bit {i}  {key}");
    }
    let teacher = Server::teacher()?;
    let mut labels = [None; 16];
    let mut ask = |x: u64| -> Result<bool> {
        if let Some(y) = labels[x as usize] {
            return Ok(y);
        }
        let y = lesson.label(&teacher, x)?;
        labels[x as usize] = Some(y);
        eprintln!("Teacher {x:04b}  {y}");
        Ok(y)
    };
    let (active, steps) = acquire(true, &mut ask)?;
    let (fixed, control) = acquire(false, ask)?;
    drop(teacher);
    save(
        out,
        "questions.json",
        &json!({"lesson":lesson,"adaptive":steps,"fixed":control}),
    )?;
    let prompts = std::array::from_fn(|i| lesson.prompt(i as u64));
    eprintln!("Fitting and testing the two local adapters");
    let active = Student::fit(out, "adaptive", &prompts, active)?;
    let fixed = Student::fit(out, "fixed", &prompts, fixed)?;
    if teacher_id != identity(&model::teacher_weights()?)?
        || student_id != identity(&model::weights()?)?
    {
        return Err("the teacher or student changed during the experiment".into());
    }
    // Both predictions have been saved. Only now obtain the test labels.
    let teacher = Server::teacher()?;
    let mut test = Vec::new();
    for x in TEST {
        test.push((x, lesson.label(&teacher, x)?));
    }
    drop(teacher);
    let report = json!({"question":lesson.question,"test":test,
        "teacher_training_calls":labels.iter().flatten().count(),"calls_per_policy":BUDGET,
        "teacher_test_calls":test.len(),"same_base":active.base==fixed.base,
        "adaptive":active.evaluate(&test)?,"fixed":fixed.evaluate(&test)?});
    save(out, "report.json", &report)?;
    save(
        out,
        "student.json",
        &json!({"question":lesson.question,"fields":lesson.fields,
        "base":student_id,"adapter":identity(&out.join("adaptive.gguf"))?}),
    )?;
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    Ok(())
}

fn load_student(out: &Path) -> Result<(Lesson, Option<Vec<grounds::Example>>)> {
    let mut data: Value =
        serde_json::from_slice(&fs::read(out.join("student.json")).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let path = out.join("adaptive.gguf");
    if data["base"].take() != identity(&model::weights()?)?
        || data["adapter"].take() != identity(&path)?
    {
        return Err("model or adapter has changed".into());
    }
    let lesson = Lesson {
        question: serde_json::from_value(data["question"].take()).map_err(|e| e.to_string())?,
        fields: serde_json::from_value(data["fields"].take()).map_err(|e| e.to_string())?,
        teacher_context: String::new(),
    };
    lesson.check()?;
    let rows = data
        .get("examples")
        .map(|examples| serde_json::from_value::<Vec<grounds::Example>>(examples.clone()))
        .transpose()
        .map_err(|e| e.to_string())?;
    if let Some(examples) = &rows {
        grounds::expand(examples)?;
    }
    Ok((lesson, rows))
}

fn apply(out: &Path, index: &str) -> Result<()> {
    let x = index
        .parse::<u64>()
        .ok()
        .filter(|&x| x < 16)
        .ok_or("expected an input number from 0 to 15")?;
    let (lesson, rows) = load_student(out)?;
    let path = out.join("adaptive.gguf");
    let prompt = lesson.prompt(x);
    if let Some(rows) = rows {
        if let Some((index, answer)) = grounds::reason(&rows, x) {
            let source = &rows[index];
            let conditions = source
                .requires
                .iter()
                .map(|&bit| {
                    format!(
                        "{} = {}",
                        lesson.fields[bit],
                        if x & (1 << bit) != 0 { "yes" } else { "no" }
                    )
                })
                .collect::<Vec<_>>();
            let why = if conditions.is_empty() {
                "all settings".into()
            } else {
                conditions.join(", ")
            };
            println!(
                "{prompt} {}\nUnder the supplied rule for row {} ({why}).",
                if answer { "Yes" } else { "No" },
                source.input
            );
            return Ok(());
        }
        eprintln!("No supplied reason covers this case. Using the model's prediction.");
    }
    let student = Server::start(Mode::Adapted(&path))?;
    let y = adapt::predict_binary(&student, &prompt, 1.0)?;
    println!("{prompt} {}", if y { "Yes" } else { "No" });
    Ok(())
}

fn new_output(out: &str) -> Result<&Path> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(out)
        .map_err(|e| format!("Choose a new output directory: {e}"))?;
    Ok(Path::new(out))
}

pub(super) fn run(args: Vec<String>) -> Result<()> {
    match args.as_slice() {
        [cmd, file, flag, out] if cmd == "--distill" && flag == "--state" => {
            let input: Value = serde_json::from_slice(&fs::read(file).map_err(|e|e.to_string())?).map_err(|e|e.to_string())?;
            if input.get("examples").is_some() {
                return teach::run(input, out);
            }
            let lesson: Lesson = serde_json::from_value(input).map_err(|e| e.to_string())?;
            lesson.check()?;
            train(lesson, new_output(out)?)
        }
        [cmd, question, flag, out] if cmd == "--distill-question" && flag == "--state" => {
            let out = new_output(out)?;
            train(Lesson::propose(question, out)?, out)
        }
        [cmd, out, x] if cmd == "--apply-distilled" => apply(Path::new(out), x),
        [cmd, out] if cmd == "--audit-teaching" => teach::audit(Path::new(out)),
        _ => Err(
            "talk (--distill LESSON.json | --distill-question QUESTION) --state NEW_DIR  or  talk --apply-distilled DIR INPUT  or  talk --audit-teaching DIR"
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests;
