//! Reuse a selected Aessence concept as a Boolean question in later layers.
use super::{
    enumerate, pack, total, training_data, validate, Audit, Concept, Event, Model, Question,
    Reflection, Reliability, Result, Rule, SearchSpace,
};
use crate::Reason;
use aessence_agent::learning::field_basis::Basis;
use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::sync::Arc;

mod stopping;
pub use stopping::{StopDecision, StopMode, Stopping};

#[cfg(test)]
mod oracle;

// One packed output per candidate, independent of validation data. The
// padding of a complemented column must not distinguish equivalent rules.
fn output(rule: &Rule, columns: &[Vec<u64>], rows: usize) -> Vec<u64> {
    let mut bits = vec![0; rows.div_ceil(64)];
    for code in 0..1 << rule.terms.len() {
        if rule.table & (1 << code) == 0 {
            continue;
        }
        for (i, word) in bits.iter_mut().enumerate() {
            let mut cell = u64::MAX;
            for (slot, &term) in rule.terms.iter().enumerate() {
                let column = columns[term][i];
                cell &= if code & (1 << slot) == 0 {
                    !column
                } else {
                    column
                };
            }
            *word |= cell;
        }
    }
    if !rows.is_multiple_of(64) {
        *bits.last_mut().expect("nonempty") &= (1u64 << (rows % 64)) - 1;
    }
    bits
}

fn grow(columns: &[Vec<bool>], errors: &[bool], depth: usize, width: usize) -> Vec<Rule> {
    if width == 0 {
        return Vec::new();
    }
    let mut columns: Vec<_> = columns.iter().map(|col| pack(col)).collect();
    let mut chosen = Vec::new();
    let mut seen = BTreeSet::new();
    let totals = total(errors);
    let packed = pack(errors);
    let mut first_new = 0;
    for _ in 0..depth {
        let mut candidates = Vec::new();
        enumerate(
            &columns,
            &packed,
            totals,
            first_new,
            2,
            |terms, table, utility| {
                candidates.push(Rule {
                    terms: terms.to_vec(),
                    table,
                    utility,
                });
            },
        );
        candidates.sort_unstable_by(|a, b| {
            (Reverse(a.utility), a.terms.len(), &a.terms, a.table).cmp(&(
                Reverse(b.utility),
                b.terms.len(),
                &b.terms,
                b.table,
            ))
        });
        // The entire candidate list was generated before appending any new
        // column. A learned question cannot depend on a sibling or itself.
        first_new = columns.len();
        for candidate in candidates {
            let bits = output(&candidate, &columns, errors.len());
            if !seen.insert(bits.clone()) {
                continue;
            }
            columns.push(bits);
            chosen.push(candidate);
            if columns.len() - first_new == width {
                break;
            }
        }
        if columns.len() - first_new < width {
            break;
        }
    }
    chosen
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Argument {
    Primitive(Question),
    /// Zero-based index of an earlier step in the same frozen program.
    Learned(usize),
}

#[derive(Debug)]
pub struct Step {
    pub arguments: Vec<Argument>,
    pub table: u8,
    pub concept: Concept,
}

/// Reusable concepts evaluated in dependency order. A true final answer
/// withholds the forecast. Earlier answers have no effect on evidence.
#[derive(Debug)]
pub struct RecursiveInvention<'a> {
    memory: &'a Reflection,
    program: Vec<Step>,
    compiled: Option<CompiledJudgment>,
    counts: Vec<usize>,
    winner: usize,
    training: i64,
    validation: i64,
}

fn evaluate<'a>(
    steps: &[Step],
    context: u64,
    history: impl Iterator<Item = &'a Event> + Clone,
    values: &mut Vec<bool>,
) -> Result<()> {
    values.clear();
    for step in steps {
        let mut code = 0;
        for (slot, arg) in step.arguments.iter().enumerate() {
            let y = match *arg {
                Argument::Primitive(q) => q.ask(context, history.clone()),
                Argument::Learned(index) => values[index],
            };
            code |= u64::from(y) << slot;
        }
        values.push(step.concept.eval(code)?);
    }
    Ok(())
}

fn scores(steps: &[Step], rows: &[Audit]) -> Result<Vec<i64>> {
    let mut totals = vec![0; steps.len()];
    let mut values = Vec::with_capacity(steps.len());
    for audit in rows {
        evaluate(steps, audit.context, audit.history.iter(), &mut values)?;
        for (&hold, score) in values.iter().zip(&mut totals) {
            if !hold {
                *score += if audit.error() { -2 } else { 1 };
            }
        }
    }
    Ok(totals)
}

// Discard the unused candidates after selection. Shared ancestors remain
// single steps even if several paths refer to them.
fn compact(steps: Vec<Step>, winner: usize) -> Vec<Step> {
    let mut needed = vec![false; steps.len()];
    needed[winner] = true;
    for i in (0..=winner).rev() {
        if needed[i] {
            for arg in &steps[i].arguments {
                if let Argument::Learned(j) = *arg {
                    needed[j] = true;
                }
            }
        }
    }
    let mut indices = vec![0; steps.len()];
    let mut program = Vec::new();
    for (i, mut step) in steps.into_iter().enumerate() {
        if !needed[i] {
            continue;
        }
        indices[i] = program.len();
        for arg in &mut step.arguments {
            if let Argument::Learned(j) = arg {
                *j = indices[*j];
            }
        }
        program.push(step);
    }
    program
}

fn disjoint(training: &[Audit], validation: &[Audit]) -> bool {
    fn receipts(a: &Audit) -> impl Iterator<Item = *const std::sync::OnceLock<()>> + '_ {
        std::iter::once(Arc::as_ptr(&a.withdrawn))
            .chain(a.history.iter().map(|e| Arc::as_ptr(&e.withdrawn)))
    }
    let used: BTreeSet<_> = training.iter().flat_map(receipts).collect();
    !validation
        .iter()
        .flat_map(receipts)
        .any(|p| used.contains(&p))
}

impl<'a> RecursiveInvention<'a> {
    /// Train layers on paid feedback, then choose one root using separate
    /// validation streams. A repeated check or shared prior check is rejected.
    pub fn fit(
        memory: &'a Reflection,
        training: &[Audit],
        validation: &[Audit],
        depth: usize,
        width: usize,
    ) -> Result<Self> {
        if depth == 0 || width == 0 {
            return Err("positive depth and width required");
        }
        validate(memory, training)?;
        validate(memory, validation)?;
        if !disjoint(training, validation) {
            return Err("training and validation share an audit");
        }

        let menu = Question::menu(SearchSpace::Pairs);
        let (columns, errors) = training_data(&menu, training);
        let rules = grow(&columns, &errors, depth, width);
        let mut steps = Vec::new();
        for rule in &rules {
            let arguments = rule
                .terms
                .iter()
                .map(|&i| {
                    if i < menu.len() {
                        Argument::Primitive(menu[i])
                    } else {
                        Argument::Learned(i - menu.len())
                    }
                })
                .collect();
            steps.push(Step {
                arguments,
                table: rule.table,
                concept: rule.concept()?,
            });
        }
        #[cfg(debug_assertions)]
        assert!(scores(&steps, training)?
            .iter()
            .copied()
            .eq(rules.iter().map(|r| r.utility)));
        let validation_scores = scores(&steps, validation)?;
        let winner = (0..steps.len())
            .max_by_key(|&i| (validation_scores[i], Reverse(i)))
            .expect("constant available");
        let program = compact(steps, winner);
        #[cfg(debug_assertions)]
        assert_eq!(
            scores(&program, validation)?.last(),
            Some(&validation_scores[winner])
        );
        Ok(Self {
            memory,
            compiled: CompiledJudgment::build(&program)?,
            program,
            counts: rules.chunks(width).map(<[Rule]>::len).collect(),
            winner,
            training: rules[winner].utility,
            validation: validation_scores[winner],
        })
    }

    /// The selected subgraph. The final step is the root.
    pub fn program(&self) -> &[Step] {
        &self.program
    }
    pub fn layer_sizes(&self) -> &[usize] {
        &self.counts
    }
    /// Zero-based selection index before unused steps were removed.
    pub fn winner(&self) -> usize {
        self.winner
    }
    pub fn training_utility(&self) -> i64 {
        self.training
    }
    pub fn validation_utility(&self) -> i64 {
        self.validation
    }

    /// A complete concept over primitive replies when at most ten are needed.
    pub fn compiled(&self) -> Option<&CompiledJudgment> {
        self.compiled.as_ref()
    }

    /// Replies at each selected step in program order. Only the last one
    /// controls release. Direct observations and ineligible rows return None.
    pub fn trace(
        &self,
        monitor: &Reliability,
        world: &Model,
        input: u64,
    ) -> Result<Option<Vec<bool>>> {
        if !std::ptr::eq(self.memory, monitor.memory) {
            return Err("different reflection model");
        }
        let Some(context) = monitor.context(world, input)? else {
            return Ok(None);
        };
        let mut values = Vec::with_capacity(self.program.len());
        evaluate(&self.program, context, monitor.recent(), &mut values)?;
        Ok(Some(values))
    }

    /// All smallest primitive reasons for a particular decision. A program
    /// outside the compiler width still supports prediction and tracing.
    pub fn reasons(
        &self,
        monitor: &Reliability,
        world: &Model,
        input: u64,
    ) -> Result<Option<Vec<Reason>>> {
        if !std::ptr::eq(self.memory, monitor.memory) {
            return Err("different reflection model");
        }
        let Some(context) = monitor.context(world, input)? else {
            return Ok(None);
        };
        let compiled = self.compiled().ok_or("more than ten primitive questions")?;
        compiled
            .reasons(compiled.replies(context, monitor))
            .map(Some)
    }

    /// Compile an exact decision tree for the final judgment. This needs
    /// no calibration data and prices every primitive assignment equally.
    pub fn optimize(&mut self) -> Result<()> {
        let c = self
            .compiled
            .as_mut()
            .ok_or("more than ten primitive questions")?;
        if c.plan.is_none() {
            c.plan = Some(c.uniform_plan()?);
        }
        Ok(())
    }

    pub fn predict(
        &self,
        monitor: &Reliability,
        world: &Model,
        input: u64,
    ) -> Result<Option<bool>> {
        if !std::ptr::eq(self.memory, monitor.memory) {
            return Err("different reflection model");
        }
        if let Some(y) = world.observed(input)? {
            return Ok(Some(y));
        }
        let Some(context) = monitor.context(world, input)? else {
            return Ok(None);
        };
        let withhold = if let Some(c) = self.compiled() {
            match &c.plan {
                Some(plan) => {
                    plan.run(|i| c.questions[i].ask(context, monitor.recent()))
                        .0
                }
                None => c.concept.eval(c.replies(context, monitor))?,
            }
        } else {
            let mut values = Vec::with_capacity(self.program.len());
            evaluate(&self.program, context, monitor.recent(), &mut values)?;
            *values.last().expect("nonempty selected program")
        };
        if withhold {
            Ok(None)
        } else {
            world.predict(input)
        }
    }
}

/// The composed decision over the full Boolean cube. Some combinations
/// may be unreachable when two questions count overlapping windows.
#[derive(Debug)]
pub struct CompiledJudgment {
    questions: Vec<Question>,
    plan: Option<stopping::Plan>,
    concept: Concept,
}

fn step_tables(program: &[Step], questions: &[Question]) -> Result<Vec<Vec<bool>>> {
    let size = 1usize << questions.len();
    let mut tables: Vec<Vec<bool>> = (0..program.len())
        .map(|_| Vec::with_capacity(size))
        .collect();
    for code in 0..size {
        for (k, step) in program.iter().enumerate() {
            let mut reply = 0;
            for (i, arg) in step.arguments.iter().enumerate() {
                let yes = match *arg {
                    Argument::Learned(j) => tables[j][code],
                    Argument::Primitive(q) => {
                        let j = questions
                            .iter()
                            .position(|v| *v == q)
                            .expect("registered question");
                        code & (1 << j) != 0
                    }
                };
                reply |= u64::from(yes) << i;
            }

            tables[k].push(step.concept.eval(reply)?);
        }
    }
    Ok(tables)
}

impl CompiledJudgment {
    fn build(program: &[Step]) -> Result<Option<Self>> {
        let mut questions = Vec::new();
        for arg in program.iter().flat_map(|s| &s.arguments) {
            if let Argument::Primitive(q) = arg {
                if !questions.contains(q) {
                    questions.push(*q);
                }
                if questions.len() > 10 {
                    return Ok(None);
                }
            }
        }
        let width = questions.len().max(1);
        let tables = step_tables(program, &questions)?;
        let last = tables.last().expect("selected root");
        let rows = (0..1u64 << width).map(|code| (code, last[code as usize % last.len()]));
        let concept = Model::replay(width, width, rows)?
            .concept()
            .ok_or("incomplete recursive table")?;
        Ok(Some(Self {
            questions,
            concept,
            plan: None,
        }))
    }

    /// Primitive arguments in first-use order, least significant bit first.
    pub fn questions(&self) -> &[Question] {
        &self.questions
    }
    /// True means withhold. A constant uses one ignored bit.
    pub fn concept(&self) -> &Concept {
        &self.concept
    }

    fn uniform_plan(&self) -> Result<stopping::Plan> {
        let labels = (0..1u64 << self.questions.len())
            .map(|code| self.concept.eval(code))
            .collect::<Result<Vec<_>>>()?;
        Ok(stopping::Plan::build(&labels, &vec![1; labels.len()]))
    }

    fn replies(&self, context: u64, monitor: &Reliability) -> u64 {
        self.questions.iter().enumerate().fold(0, |code, (i, q)| {
            code | (u64::from(q.ask(context, monitor.recent())) << i)
        })
    }

    pub fn reasons(&self, code: u64) -> Result<Vec<Reason>> {
        if code >= 1 << self.questions.len() {
            return Err("invalid primitive reply code");
        }
        let answer = self.concept.eval(code)?;
        let mut rows = vec![(code as u16, true)];
        for rival in 0..1u64 << self.questions.len() {
            if self.concept.eval(rival)? != answer {
                rows.push((rival as u16, false));
            }
        }
        let basis =
            Basis::fit(self.questions.len().max(1), &rows).expect("disjoint counterexamples");
        Ok(basis
            .supports()
            .iter()
            .map(|&mask| Reason {
                mask,
                values: (code as u16) & mask,
            })
            .collect())
    }
}
