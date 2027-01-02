//! Rebuild features from their reviewed receipts. A parent table describes
//! an argument to the target, never an observation of the target itself.
pub(super) mod attention;
mod paired;
use super::*;
use aessence_agent::learning::requirements::{Concept, LawFeature, Laws};
use std::collections::{BTreeMap, BTreeSet};

type Row = (u64, bool);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    question: String,
    fields: [String; 4],
    sources: Vec<String>,
    answers: Vec<Row>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focus: Option<attention::Focus>,
}

struct Task {
    lesson: Lesson,
    features: Vec<(String, u16)>,
    rows: Vec<Row>,
    snapshot: Value,
    focus: Option<attention::Focus>,
}

fn read(file: &Path) -> Result<Value> {
    let bytes = fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

impl Task {
    fn load(file: &Path) -> Result<Self> {
        let spec: Spec = serde_json::from_value(read(file)?).map_err(|e| e.to_string())?;
        if !(1..=8).contains(&spec.sources.len()) {
            return Err("Supply one to eight reviewed sources.".into());
        }
        let lesson = Lesson {
            question: spec.question.clone(),
            fields: spec.fields.clone(),
            teacher_context: String::new(),
        };
        lesson.check()?;
        let mut names = BTreeSet::from([lesson.question.trim().to_lowercase()]);
        names.extend(lesson.fields.iter().map(|f| f.trim().to_lowercase()));
        let mut features = Vec::new();
        let mut reviews = Vec::new();
        for path in &spec.sources {
            let source = read(&file.parent().unwrap_or(Path::new(".")).join(path))?;
            let (parent, table) = local::review::complete(&source)?;
            if !names.insert(parent.question.trim().to_lowercase()) {
                return Err(
                    "Each reviewed question must be distinct from the target and its fields."
                        .into(),
                );
            }
            let order = parent
                .fields
                .iter()
                .map(|field| {
                    lesson
                        .fields
                        .iter()
                        .position(|f| f == field)
                        .ok_or("Parent and target must have the same four named fields.")
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut aligned = 0u16;
            for x in 0u16..16 {
                let input = order
                    .iter()
                    .enumerate()
                    .fold(0u16, |v, (i, j)| v | (((x >> j) & 1) << i));
                aligned |= ((table >> input) & 1) << x;
            }
            features.push((parent.question, aligned));
            reviews.push(source);
        }
        Ok(Self {
            snapshot: json!({"lesson":spec,"reviews":reviews}),
            lesson,
            features,
            rows: spec.answers,
            focus: spec.focus,
        })
    }

    fn study(&self) -> Result<Value> {
        if self.focus.is_some() {
            return Err("Use --focus-teaching for a weighted inquiry.".into());
        }
        let basis = Basis::new(&self.features)?;
        let mut known = 0u16;
        let mut yes = 0u16;
        for (i, &(x, y)) in self.rows.iter().enumerate() {
            let expected = if i < BUDGET {
                basis.schedule.next(known, yes)
            } else {
                basis.challenge(&self.rows[..i])?.map(|(x, _)| x)
            };
            if expected != Some(x) {
                return Err(format!(
                    "Unexpected row {x}. Replay the requested questions in order."
                ));
            }
            known |= 1 << x;
            if y {
                yes |= 1 << x;
            }
        }
        let next = basis.schedule.next(known, yes);
        let mut report = basis.assess(&self.rows)?;
        report["next"] = json!(next);
        report["prompt"] = json!(next.map(|x| self.lesson.prompt(x)));
        report["training"] = json!(self.rows);
        report["features"] = json!(self.features);
        if next.is_none() {
            if let Some((x, kind)) = basis.challenge(&self.rows)? {
                report["challenge"] = json!({"input":x,"kind":kind,"prompt":self.lesson.prompt(x)});
            }
            report["review"] = json!({"question":self.lesson.question,"fields":self.lesson.fields,"direct_answers":self.rows});
        }
        Ok(report)
    }
}

/// Aessence Laws provides the conditional judgments and their grounds.
/// Count equivalent compositions just once when pricing questions.
struct Basis {
    laws: Laws,
    schedule: local::Schedule,
    family: Vec<u16>,
}

impl Basis {
    fn new(features: &[(String, u16)]) -> Result<Self> {
        let mut concepts = Concept::bits(4)?;
        for &(_, t) in features {
            let values = (0..16).map(|x| t & (1 << x) != 0).collect();
            concepts.push(LawFeature::from_column(4, values)?.concept);
        }
        let family = Self::supports(features).into_keys().collect::<Vec<_>>();
        let schedule = local::Schedule::new(&family);
        Ok(Self {
            laws: Laws::new(&concepts, 2)?,
            schedule,
            family,
        })
    }

    /// Each entry lists the parent sets that can express the same table.
    /// Raw inputs are always present. Keep interchangeable parents distinct.
    fn supports(features: &[(String, u16)]) -> BTreeMap<u16, BTreeSet<u8>> {
        let mut columns = vec![0xaaaa_u16, 0xcccc, 0xf0f0, 0xff00];
        columns.extend(features.iter().map(|f| f.1));
        let mut family = BTreeMap::new();
        let bit = |i: usize| if i < 4 { 0u8 } else { 1 << (i - 4) };
        for (i, &a) in columns.iter().enumerate() {
            for (j, &b) in columns[..i].iter().enumerate() {
                let cells = [!a & !b, a & !b, !a & b, a & b];
                for op in 0..16 {
                    let t = cells
                        .iter()
                        .enumerate()
                        .filter(|(j, _)| op & (1 << j) != 0)
                        .fold(0, |t, (_, cell)| t | cell);
                    family
                        .entry(t)
                        .or_insert_with(BTreeSet::new)
                        .insert(bit(i) | bit(j));
                }
            }
        }
        family
    }

    /// Optional extra observations are charged separately. Try to split
    /// the remaining explanations before testing a unanimous prediction.
    fn challenge(&self, rows: &[Row]) -> Result<Option<(u64, &'static str)>> {
        let mut laws = self.laws.clone();
        if rows.iter().any(|&(x, y)| laws.observe(x, y).is_err()) {
            return Ok(None);
        }
        let menu = MENU
            .into_iter()
            .filter(|x| !rows.iter().any(|r| r.0 == *x))
            .collect::<Vec<_>>();
        if let Some(q) = laws.seek_from(&menu)? {
            return Ok(Some((q.input, "split")));
        }
        // Prefer a change of one fact, with many direct comparisons.
        let x = menu
            .into_iter()
            .max_by_key(|x| rows.iter().filter(|r| (x ^ r.0).count_ones() == 1).count());
        Ok(x.map(|x| (x, "check")))
    }

    fn assess(&self, rows: &[Row]) -> Result<Value> {
        let mut laws = self.laws.clone();
        let refuted = rows.iter().any(|&(x, y)| laws.observe(x, y).is_err());
        let tables = self
            .family
            .iter()
            .filter(|&&t| rows.iter().all(|&(x, y)| (t & (1 << x) != 0) == y))
            .copied()
            .collect::<Vec<_>>();
        let surviving = tables.len();
        if refuted != (surviving == 0) {
            return Err("Inconsistent composition family.".into());
        }
        let mut answers = [None; 16];
        let mut grounds = Vec::new();
        if !refuted {
            for (x, y) in answers.iter_mut().enumerate() {
                if let Some((value, ids)) = laws.grounds(x as u64)? {
                    *y = Some(value);
                    grounds.push(json!({"input":x,"receipts":ids}));
                }
            }
        }
        // Even exhausting the menu cannot guarantee an answer when
        // two surviving tables agree there and disagree at the goal.
        let menu = MENU.iter().fold(0u16, |m, x| m | (1 << x));
        let mut representatives = std::collections::BTreeMap::new();
        let mut blocked = std::collections::BTreeMap::new();
        for t in tables {
            let first = *representatives.entry(t & menu).or_insert(t);
            for x in TEST {
                if (first ^ t) & (1 << x) != 0 {
                    blocked.entry(x).or_insert([first, t]);
                }
            }
        }
        Ok(
            json!({"survivors":surviving,"refuted":refuted,"conditional":answers,"grounds":grounds,
            "menu_obstructions":blocked}),
        )
    }
}

pub(super) fn run(file: &Path, out: Option<&str>) -> Result<()> {
    let task = Task::load(file)?;
    let mut study = task.study()?;
    if let Some(dir) = out {
        if task.rows.len() != BUDGET {
            return Err("Finish the six questions before fitting.".into());
        }
        let out = new_output(dir)?;
        save(out, "review.json", &study["review"])?;
        let base = identity(&model::weights()?)?;
        let results = paired::fit(&task.lesson, &task.features, &task.rows, out)?;
        if base != identity(&model::weights()?)? || Task::load(file)?.snapshot != task.snapshot {
            return Err("The model or its teaching sources changed during fitting.".into());
        }
        let replay = score(&task.rows, |x| results["featured"]["edited"][x].as_bool());
        study["neural"] = results;
        study["test_inputs"] = json!(TEST);
        save(out, "comparison.json", &study)?;
        if replay["correct"] != BUDGET {
            return Err(
                "Feature adapter failed replay. Comparison saved without activation.".into(),
            );
        }
        save(
            out,
            "composed.json",
            &json!({"snapshot":task.snapshot,"base":base,
            "adapter":identity(&out.join("featured.gguf"))?}),
        )?;
    }
    println!("{study}");
    Ok(())
}

pub(super) fn apply(file: &Path, out: &Path, index: &str) -> Result<()> {
    let x = index
        .parse::<u64>()
        .ok()
        .filter(|&x| x < 16)
        .ok_or("expected an input number from 0 to 15")?;
    let task = Task::load(file)?;
    let saved = read(&out.join("composed.json"))?;
    if saved["snapshot"] != task.snapshot {
        return Err("The lesson or a parent review changed. Refit before applying.".into());
    }
    let (features, adapter) = if let Some(mask) = saved.get("focus_mask") {
        let selected = attention::select(&task)?;
        if *mask != selected.mask {
            return Err("Attention selection changed. Refit before applying.".into());
        }
        (selected.features(&task), out.join("focused.gguf"))
    } else {
        (task.features.clone(), out.join("featured.gguf"))
    };
    if saved["base"] != identity(&model::weights()?)? || saved["adapter"] != identity(&adapter)? {
        return Err("The model or adapter changed.".into());
    }
    let prompt = paired::prompt(&task.lesson, &features, x);
    let server = Server::start(Mode::Adapted(&adapter))?;
    let predicted = adapt::predict_binary(&server, &prompt, 1.0)?;
    println!(
        "{prompt} {} (model prediction)",
        if predicted { "Yes" } else { "No" }
    );
    Ok(())
}

#[cfg(test)]
mod tests;
