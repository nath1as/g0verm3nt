//! Relevance asks whether an observation could ever settle a valued goal.
//! Importance compares what would be displaced by using a turn on it now.
mod pivotal;
mod priority;
use super::*;
use std::collections::HashMap;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Focus {
    budget: usize,
    weights: [u32; TEST.len()],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review: Option<priority::Review>,
}

impl Default for Focus {
    fn default() -> Self {
        Self {
            budget: BUDGET,
            weights: [1; TEST.len()],
            review: None,
        }
    }
}

type Supports = BTreeMap<u16, BTreeSet<u8>>;

fn residual(task: &Task) -> Result<(Supports, u16)> {
    let mut menu = MENU.iter().fold(0u16, |m, x| m | (1 << x));
    let mut family = Basis::supports(&task.features);
    for &(x, y) in &task.rows {
        if x >= 16 || menu & (1 << x) == 0 {
            return Err("Expected distinct training inputs from the menu.".into());
        }
        menu &= !(1 << x);
        family.retain(|t, _| (t & (1 << x) != 0) == y);
    }
    Ok((family, menu))
}

#[derive(Serialize)]
pub(super) struct Selection {
    pub mask: u8,
    ties: Vec<u8>,
    full_bytes: usize,
    selected_bytes: usize,
}

impl Selection {
    pub fn features(&self, task: &Task) -> Vec<(String, u16)> {
        task.features
            .iter()
            .enumerate()
            .filter(|(i, _)| self.mask & (1 << i) != 0)
            .map(|(_, f)| f.clone())
            .collect()
    }
}

// One subset must regenerate the entire residual joint distribution (one
// vote per distinct complete table). Comparing just the next answer could
// erase rivals that become important when a later question is asked.
fn cheapest(features: &[(String, u16)], family: &Supports) -> Selection {
    let prices = features
        .iter()
        .map(|(name, t)| {
            // ": No\n" is five bytes. Each "Yes" adds one.
            16 * (name.len() + 5) + t.count_ones() as usize
        })
        .collect::<Vec<_>>();
    let full_bytes = prices.iter().sum();
    let mut best = full_bytes;
    let mut ties = Vec::new();
    for mask in 0..(1u16 << features.len()) {
        let mask = mask as u8;
        let price = prices
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, p)| p)
            .sum();
        if price > best
            || !family
                .values()
                .all(|ways| ways.iter().any(|need| need & !mask == 0))
        {
            continue;
        }
        if price < best {
            ties.clear();
            best = price;
        }
        ties.push(mask);
    }
    Selection {
        mask: ties[0],
        ties,
        full_bytes,
        selected_bytes: best,
    }
}

pub(super) fn select(task: &Task) -> Result<Selection> {
    let (tables, _) = residual(task)?;
    if tables.is_empty() {
        return Err("The replies refute the composition grammar.".into());
    }
    Ok(cheapest(&task.features, &tables))
}

// Exact totals over surviving tables and profile masses. Longer
// horizons check their integer capacity before planning.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
struct Cost {
    unsettled: u64,
    calls: u64,
}

struct Planner {
    weights: [u64; 6],
    mass: u64,
    review: Option<Box<priority::Branches>>,
    copies: u64,
    future: Cost,
    memo: HashMap<(u16, u16, usize), Cost>,
}

impl Planner {
    fn new(weights: [u32; 6]) -> Self {
        Self {
            weights: weights.map(u64::from),
            mass: 1,
            review: None,
            copies: 1,
            future: Cost {
                unsettled: 0,
                calls: 0,
            },
            memo: HashMap::new(),
        }
    }

    fn stop(&self, tables: &[u16]) -> Cost {
        let open = tables.iter().fold(0, |m, t| m | (t ^ tables[0]));
        let weight = TEST
            .into_iter()
            .zip(self.weights)
            .filter(|(x, _)| open & (1 << x) != 0)
            .map(|(_, w)| w)
            .sum::<u64>();
        Cost {
            unsettled: (weight * self.copies + self.future.unsettled) * tables.len() as u64,
            calls: self.future.calls * tables.len() as u64,
        }
    }

    fn forced(&mut self, tables: &[u16], menu: u16, yes: u16, left: usize, x: u64) -> Cost {
        let bit = 1 << x;
        let (on, off): (Vec<_>, Vec<_>) = tables.iter().copied().partition(|t| t & bit != 0);
        let mut cost = Cost {
            unsettled: 0,
            calls: tables.len() as u64 * self.mass * self.copies,
        };
        for (answers, branch) in [(yes, &off), (yes | bit, &on)] {
            if !branch.is_empty() {
                let next = self.best(branch, menu & !bit, answers, left - 1);
                cost.unsettled += next.unsettled;
                cost.calls += next.calls;
            }
        }
        cost
    }

    fn best(&mut self, tables: &[u16], menu: u16, yes: u16, left: usize) -> Cost {
        if let Some(&v) = self.memo.get(&(menu, yes, left)) {
            return v;
        }
        let mut best = self.stop(tables);
        if left > 0 && (best.unsettled > 0 || best.calls > 0) {
            if let Some(cost) = self.check(tables, menu, yes, left) {
                best = best.min(cost);
            }
            for x in MENU {
                if menu & (1 << x) != 0 {
                    best = best.min(self.forced(tables, menu, yes, left, x));
                }
            }
        }
        self.memo.insert((menu, yes, left), best);
        best
    }

    fn advice(&mut self, tables: &[u16], menu: u16, left: usize) -> Value {
        let goals = TEST
            .into_iter()
            .zip(self.weights)
            .filter(|(_, w)| *w > 0)
            .fold(0u16, |m, (x, _)| m | (1 << x));
        let pivotal = pivotal::pivotal(tables, menu, goals);
        let stop = self.stop(tables);
        let best = self.best(tables, menu, 0, left);
        let mut options = Vec::new();
        let mut ties = Vec::new();
        for x in MENU {
            if menu & (1 << x) == 0 {
                continue;
            }
            let mut item = json!({"input":x,"pivotal":pivotal[x as usize]});
            if left > 0 {
                let forced = self.forced(tables, menu, 0, left, x);
                if forced == best {
                    ties.push(x);
                }
                item["forced"] = json!(forced);
                item["lost_weight"] = json!(forced.unsettled - best.unsettled);
                if forced.unsettled == best.unsettled {
                    item["excess_calls"] = json!(forced.calls - best.calls);
                }
            }
            options.push(item);
        }
        let next = if best == stop { None } else { ties.first() };
        let mut report = json!({"tables":tables.len(),"remaining":left,"stop":stop,"best":best,"options":options,"optimal":ties,"next":next});
        if self.copies > 1 || self.review.is_some() {
            report["population"] = json!(tables.len() as u64 * self.mass * self.copies);
        }
        if self.review.is_some() {
            let check = self.check(tables, menu, 0, left);
            report["check"] = json!(check);
            report["check_optimal"] = json!(check == Some(best));
            if check == Some(best) {
                if ties.is_empty() && best != stop {
                    report["next"] = json!("review");
                }
                report["optimal"] = json!(ties
                    .into_iter()
                    .map(Value::from)
                    .chain([json!("review")])
                    .collect::<Vec<_>>());
            }
        }
        report
    }
}

pub(in crate::distill) fn run(file: &Path, out: Option<&str>) -> Result<()> {
    let task = Task::load(file)?;
    let focus = task.focus.unwrap_or_default();
    let (mut planner, left) = focus.planner(task.rows.len())?;
    let (family, menu) = residual(&task)?;
    if family.is_empty() {
        if out.is_some() {
            return Err("The replies refute the composition grammar. No adapter fitted.".into());
        }
        println!("{}", json!({"refuted":true,"next":null,"context":null}));
        return Ok(());
    }
    let tables = family.keys().copied().collect::<Vec<_>>();
    if focus.future_tasks() > 0 {
        let all = Basis::supports(&task.features)
            .into_keys()
            .collect::<Vec<_>>();
        let menu = MENU.iter().fold(0u16, |m, x| m | (1 << x));
        planner.extend(&all, menu, focus.budget, focus.future_tasks())?;
    }
    let mut advice = planner.advice(&tables, menu, left);
    let context = cheapest(&task.features, &family);
    advice["goals"] = json!(TEST.map(|x| {
        let value = tables[0] & (1 << x);
        let answer = tables
            .iter()
            .all(|t| t & (1 << x) == value)
            .then_some(value != 0);
        json!({"input":x,"conditional":answer})
    }));
    advice["selected"] = json!(context
        .features(&task)
        .into_iter()
        .map(|f| f.0)
        .collect::<Vec<_>>());
    advice["refuted"] = json!(false);
    advice["focus"] = json!(focus);
    if let Some(next) = focus.carry() {
        advice["next_task_focus"] = json!(next);
    }
    advice["context"] = json!(context);
    if let Some(x) = advice["next"].as_u64() {
        advice["prompt"] = json!(task.lesson.prompt(x));
    } else if advice["next"] == "review" {
        advice["prompt"] = json!(focus.question(&task.lesson));
    }
    if let Some(dir) = out {
        if task.rows.is_empty() {
            return Err("Supply at least one teacher reply before fitting.".into());
        }
        let selected = context.features(&task);
        let prompts = std::array::from_fn(|x| paired::prompt(&task.lesson, &selected, x as u64));
        let out = new_output(dir)?;
        let base = identity(&model::weights()?)?;
        let path = out.join("focused.gguf");
        let (before, after) = adapt::distill_binary(&prompts, &task.rows, &path)?;
        if base != identity(&model::weights()?)? || Task::load(file)?.snapshot != task.snapshot {
            return Err("Model or lesson changed during fitting.".into());
        }
        let replay = score(&task.rows, |x| Some(after[x]));
        save(
            out,
            "attention.json",
            &json!({"advice":advice,"base":before,"edited":after,"training_replay":replay}),
        )?;
        if replay["wrong"] != 0 {
            return Err("Focused adapter failed training replay.".into());
        }
        save(
            out,
            "composed.json",
            &json!({"snapshot":task.snapshot,"base":base,"focus_mask":context.mask,"adapter":identity(&path)?}),
        )?;
    }
    println!("{advice}");
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod oracle;
