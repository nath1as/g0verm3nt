//! Learn small questions about the learner's own recent checks.
use crate::{reliability::Event, Audit, Concept, Model, Reflection, Reliability, Result};

mod recursive;
pub use recursive::{
    Argument, CompiledJudgment, RecursiveInvention, Step, StopDecision, StopMode, Stopping,
};

#[cfg(test)]
mod oracle;

fn validate(memory: &Reflection, audits: &[Audit]) -> Result<()> {
    crate::trust::validate(memory, audits)?;
    if audits.is_empty() {
        return Err("no audits for invention");
    }
    if audits
        .iter()
        .flat_map(|a| a.history.iter())
        .any(|e| e.withdrawn.get().is_some())
    {
        return Err("withdrawn history in audit");
    }
    Ok(())
}

fn training_data(menu: &[Question], audits: &[Audit]) -> (Vec<Vec<bool>>, Vec<bool>) {
    let columns: Vec<Vec<bool>> = menu
        .iter()
        .map(|q| {
            audits
                .iter()
                .map(|a| q.ask(a.context, a.history.iter()))
                .collect()
        })
        .collect();
    let errors: Vec<_> = audits.iter().map(Audit::error).collect();
    (columns, errors)
}

impl Rule {
    fn concept(&self) -> Result<Concept> {
        // Concept requires a positive width. A constant ignores its dummy bit.
        let width = self.terms.len().max(1);
        let rows = (0..1u64 << width).map(|row| {
            let code = if self.terms.is_empty() { 0 } else { row };
            (row, self.table & (1 << code) != 0)
        });
        Model::replay(width, width, rows)?
            .concept()
            .ok_or("incomplete learned table")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchSpace {
    Current,
    Errors,
    Single,
    Pairs,
}

/// Signals 0..8 are the trust context bits. Historical signal 8 is error.
/// A window consists of completed audits in reverse arrival order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Question {
    Current(u8),
    Recent { signal: u8, window: u8, minimum: u8 },
}

impl Question {
    /// Names in bit order. Only past checks can contribute the last signal.
    pub const SIGNALS: [&'static str; 9] = [
        "at least two errors among the last sixteen checks",
        "at least four errors among the last sixteen checks",
        "at least six errors among the last sixteen checks",
        "at least two errors among the last four checks",
        "all sufficient reasons suspended",
        "world ceiling above two fields",
        "forecast survives one wider ceiling",
        "forecast opposes a strict majority",
        "forecast failed",
    ];

    fn menu(space: SearchSpace) -> Vec<Self> {
        let mut menu: Vec<_> = (0..8).map(Self::Current).collect();
        if space != SearchSpace::Current {
            for signal in 0..=8 {
                if space == SearchSpace::Errors && signal != 8 {
                    continue;
                }
                for window in [2, 4, 8, 16] {
                    for minimum in 1..=window {
                        menu.push(Self::Recent {
                            signal,
                            window,
                            minimum,
                        });
                    }
                }
            }
        }
        menu
    }

    fn ask<'a>(self, context: u64, events: impl Iterator<Item = &'a Event>) -> bool {
        match self {
            Self::Current(bit) => context & (1 << bit) != 0,
            Self::Recent {
                signal,
                window,
                minimum,
            } => {
                events
                    .take(window.into())
                    .filter(|e| e.word & (1 << signal) != 0)
                    .count()
                    >= minimum.into()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    terms: Vec<usize>,
    table: u8,
    utility: i64,
}

#[derive(Clone, Copy, Default)]
struct Cell {
    rows: i64,
    errors: i64,
}

impl Cell {
    fn minus(self, other: Self) -> Self {
        Self {
            rows: self.rows - other.rows,
            errors: self.errors - other.errors,
        }
    }
    fn release(self) -> i64 {
        self.rows - 3 * self.errors
    }
}

fn pack(values: &[bool]) -> Vec<u64> {
    values
        .chunks(64)
        .map(|chunk| {
            chunk
                .iter()
                .enumerate()
                .fold(0, |bits, (i, &yes)| bits | (u64::from(yes) << i))
        })
        .collect()
}

fn intersection(a: &[u64], b: &[u64], errors: &[u64]) -> Cell {
    let mut result = Cell::default();
    for ((x, y), wrong) in a.iter().zip(b).zip(errors) {
        let both = x & y;
        result.rows += i64::from(both.count_ones());
        result.errors += i64::from((both & wrong).count_ones());
    }
    result
}

// The maximizing truth table releases each positive-utility cell. On a
// zero-utility cell, release gives the smaller table. Visit terms in tie order.
fn enumerate(
    columns: &[Vec<u64>],
    errors: &[u64],
    total: Cell,
    first_new: usize,
    max_terms: usize,
    mut emit: impl FnMut(&[usize], u8, i64),
) {
    if first_new == 0 {
        emit(&[], u8::from(total.release() < 0), total.release().max(0));
    }
    if max_terms == 0 || total.rows < 16 {
        return;
    }
    let mut consider = |terms: &[usize], cells: &[Cell]| {
        let mut utility = 0;
        let mut table = 0;
        for (code, c) in cells.iter().enumerate() {
            if c.rows < 8 {
                return;
            }
            if c.release() < 0 {
                table |= 1 << code;
            } else {
                utility += c.release();
            }
        }
        emit(terms, table, utility);
    };
    let singles: Vec<_> = columns.iter().map(|c| intersection(c, c, errors)).collect();
    if first_new == 0 {
        for (i, &yes) in singles.iter().enumerate() {
            consider(&[i], &[total.minus(yes), yes]);
        }
    }
    if max_terms >= 2 && total.rows >= 32 {
        for (i, &a) in singles.iter().enumerate() {
            if a.rows < 16 || total.rows - a.rows < 16 {
                continue;
            }
            for (j, &b) in singles.iter().enumerate().skip((i + 1).max(first_new)) {
                if b.rows < 16 || total.rows - b.rows < 16 {
                    continue;
                }
                let both = intersection(&columns[i], &columns[j], errors);
                let only_b = b.minus(both);
                consider(
                    &[i, j],
                    &[total.minus(a).minus(only_b), a.minus(both), only_b, both],
                );
            }
        }
    }
}

fn total(errors: &[bool]) -> Cell {
    Cell {
        rows: errors.len() as i64,
        errors: errors.iter().filter(|&&e| e).count() as i64,
    }
}

fn search(columns: &[Vec<bool>], errors: &[bool], max_terms: usize) -> Rule {
    let columns: Vec<_> = columns.iter().map(|c| pack(c)).collect();
    let mut best = Rule {
        terms: vec![],
        table: 0,
        utility: i64::MIN,
    };
    enumerate(
        &columns,
        &pack(errors),
        total(errors),
        0,
        max_terms,
        |terms, table, utility| {
            if utility > best.utility {
                best = Rule {
                    terms: terms.to_vec(),
                    table,
                    utility,
                };
            }
        },
    );
    best
}

/// A frozen reporting policy. Its Aessence concept maps question replies
/// to the decision to withhold. No observation is made by evaluating it.
#[derive(Debug)]
pub struct Invention<'a> {
    memory: &'a Reflection,
    questions: Vec<Question>,
    concept: Concept,
    table: u8,
    utility: i64,
}

impl<'a> Invention<'a> {
    /// Use the same receipt and revision checks as Trust, and also verify
    /// that no retained history relies on a withdrawn measurement.
    pub fn fit(memory: &'a Reflection, audits: &[Audit], space: SearchSpace) -> Result<Self> {
        validate(memory, audits)?;
        let menu = Question::menu(space);
        let (columns, errors) = training_data(&menu, audits);
        let max_terms = if space == SearchSpace::Single { 1 } else { 2 };
        let rule = search(&columns, &errors, max_terms);
        let questions: Vec<_> = rule.terms.iter().map(|&i| menu[i]).collect();
        let concept = rule.concept()?;
        let result = Self {
            memory,
            questions,
            concept,
            table: rule.table,
            utility: rule.utility,
        };
        #[cfg(debug_assertions)]
        assert_eq!(result.training_utility(), result.replay_score(audits));
        Ok(result)
    }

    /// Evaluate the exported connective on the original pre-feedback snapshots.
    /// Used for checking training utility against the packed search.
    #[cfg(debug_assertions)]
    fn replay_score(&self, audits: &[Audit]) -> i64 {
        audits
            .iter()
            .map(|a| {
                let code = self.questions.iter().enumerate().fold(0, |code, (bit, q)| {
                    code | (u64::from(q.ask(a.context, a.history.iter())) << bit)
                });
                if self.concept.eval(code).unwrap() {
                    0
                } else if a.error() {
                    -2
                } else {
                    1
                }
            })
            .sum()
    }

    pub fn questions(&self) -> &[Question] {
        &self.questions
    }
    pub fn concept(&self) -> &Concept {
        &self.concept
    }
    /// Bit i is one when reply code i should be withheld. First question is bit zero.
    pub fn table(&self) -> u8 {
        self.table
    }
    pub fn training_utility(&self) -> i64 {
        self.utility
    }

    /// Report direct observations unchanged and only consider low-risk inferences.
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
        let code = self.questions.iter().enumerate().fold(0, |code, (bit, q)| {
            code | (u64::from(q.ask(context, monitor.recent())) << bit)
        });
        if self.concept.eval(code)? {
            Ok(None)
        } else {
            world.predict(input)
        }
    }
}
