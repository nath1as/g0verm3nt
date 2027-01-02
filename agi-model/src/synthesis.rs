//! A local observation loop. A fitted response is an anticipation. An
//! Aessence question may become a reusable argument after a separate check.
//! Only host replies enter an episode's evidence.
mod anticipation;
mod store;
use crate::{Concept, Model, Result};
use aessence_agent::learning::requirements::Laws;
use anticipation::Anticipation;
use serde::{Deserialize, Serialize};
pub use store::Journal;

const WIDTH: usize = 4;
const SIZE: usize = 1 << WIDTH;
const ACTIVE: usize = 8;
const FREEZE: usize = 12;
type Row = (u64, bool);
type Proposal = [Option<bool>; SIZE];

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    Remember {
        text: String,
        sources: Vec<String>,
    },
    Define {
        term: String,
        meaning: String,
        ground: String,
        source: Option<String>,
    },
    Forget {
        id: u64,
    },
    Begin {
        id: u64,
        budget: u8,
    },
    Answer {
        revision: u64,
        input: u64,
        value: bool,
    },
    Withdraw {
        id: u64,
        input: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Argument {
    Field(usize),
    Question(u64),
}

/// The named predicate is scoped to one complete ledger. A decomposition
/// is an explanation of that predicate. It need not be unique.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Definition {
    pub id: u64,
    pub anticipated: bool,
    pub arguments: Option<Vec<Argument>>,
    pub alternatives: usize,
    pub operation: Option<u8>,
    pub depth: usize,
    #[serde(skip)]
    concept: Concept,
}
impl Definition {
    pub fn concept(&self) -> &Concept {
        &self.concept
    }
}

/// Which learned arguments a counterfactual trial may use. Live inquiry
/// always uses Full. No trial can write to the journal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    Fresh,
    Features,
    Full,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Forecast {
    pub observed: Option<bool>,
    pub conditional: Option<bool>,
    pub anticipated: Option<bool>,
}
impl Forecast {
    pub fn best(self) -> Option<bool> {
        self.observed.or(self.conditional).or(self.anticipated)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Question {
    pub input: u64,
    pub yes: usize,
    pub no: usize,
    /// None when splitting composed explanations. Otherwise the size of
    /// the raw field family being checked after agreement or failure.
    pub audit_fields: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct Inquiry {
    model: Model,
    laws: Option<Laws>,
    features: Vec<Concept>,
    names: Vec<Argument>,
    spent: u8,
    budget: u8,
    supports: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Assessment {
    pub forecasts: [Forecast; SIZE],
    pub updates: usize,
    pub explanations: usize,
    pub initial_supports: usize,
}

impl Inquiry {
    fn new(bank: &[Definition], access: Access, budget: u8) -> Result<Self> {
        let mut features = Concept::bits(WIDTH)?;
        let mut names: Vec<_> = (0..WIDTH).map(Argument::Field).collect();
        if access != Access::Fresh {
            for d in bank.iter().rev().take(ACTIVE).rev() {
                features.push(d.concept.clone());
                names.push(Argument::Question(d.id));
            }
        }
        let count = if access == Access::Full {
            features.len()
        } else {
            WIDTH
        };
        let laws = Laws::new(&features[..count], 2)?;
        Ok(Self {
            model: Model::new(WIDTH, 2)?,
            supports: laws.supports(),
            laws: Some(laws),
            features,
            names,
            spent: 0,
            budget,
        })
    }
    pub fn remaining(&self) -> u8 {
        self.budget - self.spent
    }
    pub fn evidence(&self) -> &[Row] {
        self.model.evidence()
    }

    pub fn ask(&self) -> Result<Option<Question>> {
        self.select(u16::MAX)
    }

    /// Limit acquisition without removing held-out inputs from the model.
    pub fn ask_among(&self, eligible: &[u64]) -> Result<Option<Question>> {
        let mut mask = 0u16;
        for &x in eligible {
            if x >= SIZE as u64 {
                return Err("question outside the four-field domain");
            }
            mask |= 1 << x;
        }
        self.select(mask)
    }

    fn select(&self, eligible: u16) -> Result<Option<Question>> {
        if self.remaining() == 0 {
            return Ok(None);
        }
        let menu: Vec<_> = (0..SIZE as u64)
            .filter(|&x| eligible & (1 << x) != 0 && self.model.observed(x) == Ok(None))
            .collect();
        if let Some(laws) = &self.laws {
            if let Some(q) = laws.seek_from(&menu)? {
                return Ok(Some(Question {
                    input: q.input,
                    yes: q.yes,
                    no: q.no,
                    audit_fields: None,
                }));
            }
        }
        Ok(self.model.seek_from(&menu)?.map(|q| Question {
            input: q.input,
            yes: q.yes,
            no: q.no,
            audit_fields: Some(q.fields),
        }))
    }

    /// Also accepts a different policy's input for matched trials.
    pub fn observe(&mut self, input: u64, value: bool) -> Result<()> {
        if self.remaining() == 0 {
            return Err("budget exhausted");
        }
        if self.model.observed(input)?.is_some() {
            return Err("duplicate reading");
        }
        self.model.observe(input, value)?;
        if let Some(laws) = &mut self.laws {
            // Keep the receipt even when every binary composition is refuted.
            if laws.observe(input, value).is_err() {
                self.laws = None;
            }
        }
        self.spent += 1;
        Ok(())
    }
    pub fn assess(&self) -> Result<Assessment> {
        let a = Anticipation::fit(self.evidence(), &self.features);
        let mut forecasts = [Forecast {
            observed: None,
            conditional: None,
            anticipated: None,
        }; SIZE];
        for (i, f) in forecasts.iter_mut().enumerate() {
            let x = i as u64;
            f.observed = self.model.observed(x)?;
            if f.observed.is_none() {
                if let Some(laws) = &self.laws {
                    f.conditional = laws.predict(x)?;
                }
                f.anticipated = a.predict(x);
            }
        }
        Ok(Assessment {
            forecasts,
            updates: a.updates(),
            explanations: self.laws.as_ref().map_or(0, Laws::explanations),
            initial_supports: self.supports,
        })
    }

    /// Sufficient raw inputs under the current binary grammar only.
    pub fn grounds(&self, input: u64) -> Result<Option<Vec<Row>>> {
        if let Some(value) = self.model.observed(input)? {
            return Ok(Some(vec![(input, value)]));
        }
        let Some(laws) = &self.laws else {
            return Ok(None);
        };
        Ok(laws
            .grounds(input)?
            .map(|(_, ids)| ids.into_iter().map(|i| self.evidence()[i]).collect()))
    }

    fn freeze(&self) -> Option<Proposal> {
        let prefix = self.evidence().get(..FREEZE)?;
        let trained = Anticipation::fit(prefix, &self.features);
        Some(std::array::from_fn(|i| trained.predict(i as u64)))
    }

    fn signify(&self, id: u64, frozen: &Proposal) -> Result<Definition> {
        let rows = self.evidence();
        if rows.len() != SIZE {
            return Err("incomplete scope");
        }
        let anticipated = rows.iter().all(|&(x, y)| frozen[x as usize] == Some(y));
        let lesson = self.laws.as_ref().and_then(Laws::lesson);
        let (concept, arguments, operation, alternatives) = match lesson {
            Some(l) => {
                let args = l.slots.iter().map(|&i| self.names[i]).collect();
                (
                    l.concept,
                    Some(args),
                    l.law.map(|op| op.table()),
                    l.alternatives,
                )
            }
            None => (
                self.model.concept().ok_or("incomplete concept")?,
                None,
                None,
                0,
            ),
        };
        for &(x, y) in rows {
            if concept.eval(x)? != y {
                return Err("concept disagrees with a receipt");
            }
        }
        Ok(Definition {
            id,
            anticipated,
            arguments,
            operation,
            alternatives,
            depth: concept.depth(),
            concept,
        })
    }
}

#[derive(Clone, Debug)]
struct Task {
    id: u64,
    budget: u8,
    spent: u8,
    rows: Vec<Row>,
    frozen: Option<Proposal>,
}

impl Task {
    fn inquiry(&self, bank: &[Definition]) -> Result<Inquiry> {
        let mut q = Inquiry::new(bank, Access::Full, self.budget)?;
        for &(x, y) in &self.rows {
            q.observe(x, y)?;
        }
        q.spent = self.spent;
        Ok(q)
    }
}

/// Human-approved testimony, kept apart from switch observations and proofs.
/// Its ID is the journal revision that introduced it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Lesson {
    pub id: u64,
    pub text: String,
    pub sources: Vec<String>,
}

/// A grounded term entry in the local journal. Multiple active entries may
/// give a term competing meanings until one is withdrawn.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Term {
    pub id: u64,
    pub term: String,
    pub meaning: String,
    pub ground: String,
    pub source: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Mind {
    lessons: Vec<Lesson>,
    terms: Vec<Term>,
    revision: u64,
    tasks: Vec<Task>,
    bank: Vec<Definition>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Status {
    pub revision: u64,
    pub task: Option<u64>,
    pub remaining: u8,
    pub concepts: usize,
    pub next: Option<Question>,
}

impl Mind {
    pub fn lessons(&self) -> &[Lesson] {
        &self.lessons
    }

    pub fn terms(&self) -> &[Term] {
        &self.terms
    }

    pub fn meanings(&self, term: &str) -> Vec<&Term> {
        self.terms
            .iter()
            .filter(|entry| entry.term.eq_ignore_ascii_case(term))
            .collect()
    }

    pub fn resolve(&self, term: &str) -> Option<&Term> {
        let mut meanings = self.meanings(term).into_iter();
        let first = meanings.next()?;
        meanings.next().is_none().then_some(first)
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }
    /// A candidate from the first twelve still active replies. Recomputed
    /// on retraction under the rebuilt basis, never used as evidence.
    pub fn proposal(&self, id: u64) -> Result<Option<&Proposal>> {
        Ok(self
            .tasks
            .iter()
            .find(|t| t.id == id)
            .ok_or("unknown task")?
            .frozen
            .as_ref())
    }

    pub fn definitions(&self) -> &[Definition] {
        &self.bank
    }
    pub fn evidence(&self, id: u64) -> Option<&[Row]> {
        self.tasks
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.rows.as_slice())
    }
    /// Independent, non-persistent branch for evaluating future questions.
    pub fn trial(&self, access: Access, budget: u8) -> Result<Inquiry> {
        if !(1..=16).contains(&budget) {
            return Err("budget must be 1..16");
        }
        Inquiry::new(&self.bank, access, budget)
    }
    pub fn current(&self) -> Result<Inquiry> {
        let task = self.tasks.last().ok_or("no current task")?;
        let end = self.bank.len() - usize::from(self.bank.last().is_some_and(|d| d.id == task.id));
        task.inquiry(&self.bank[..end])
    }
    pub fn status(&self) -> Result<Status> {
        let mut status = Status {
            revision: self.revision,
            task: None,
            remaining: 0,
            concepts: self.bank.len(),
            next: None,
        };
        if let Some(t) = self.tasks.last() {
            status.task = Some(t.id);
            status.remaining = t.budget - t.spent;
            if status.remaining > 0 {
                status.next = self.current()?.ask()?;
            }
        }
        Ok(status)
    }

    pub fn apply(&mut self, event: Event) -> Result<()> {
        let next = self.revision.checked_add(1).ok_or("revision exhausted")?;
        match event {
            Event::Remember { text, sources } => {
                let valid = |s: &str| {
                    !s.trim().is_empty() && s.len() <= 2048 && !s.chars().any(char::is_control)
                };
                if !valid(&text) || sources.len() > 4 || sources.iter().any(|s| !valid(s)) {
                    return Err("invalid lesson or source");
                }
                self.lessons.push(Lesson {
                    id: next,
                    text,
                    sources,
                });
            }
            Event::Define {
                term,
                meaning,
                ground,
                source,
            } => {
                let clean = |s: &str, max: usize| {
                    !s.is_empty()
                        && s.len() <= max
                        && !s.chars().any(char::is_control)
                        && s.split_whitespace().collect::<Vec<_>>().join(" ") == s
                        && !s.contains("<|")
                        && !s.contains("|>")
                };
                let contains_ci = |haystack: &str, needle: &str| {
                    haystack
                        .to_ascii_lowercase()
                        .contains(&needle.to_ascii_lowercase())
                };
                if !clean(&term, 96)
                    || !clean(&meaning, 256)
                    || !clean(&ground, 2048)
                    || source.as_ref().is_some_and(|s| !clean(s, 2048))
                    || !contains_ci(&ground, &term)
                    || !contains_ci(&ground, &meaning)
                {
                    return Err("invalid grounded term");
                }
                if self.terms.iter().any(|entry| {
                    entry.term.eq_ignore_ascii_case(&term)
                        && entry.meaning.eq_ignore_ascii_case(&meaning)
                }) {
                    return Err("duplicate term meaning");
                }
                self.terms.push(Term {
                    id: next,
                    term,
                    meaning,
                    ground,
                    source,
                });
            }
            Event::Forget { id } => {
                if let Some(i) = self.lessons.iter().position(|l| l.id == id) {
                    self.lessons.remove(i);
                } else if let Some(i) = self.terms.iter().position(|t| t.id == id) {
                    self.terms.remove(i);
                } else {
                    return Err("unknown lesson or term");
                }
            }
            Event::Begin { id, budget } => {
                if !(1..=16).contains(&budget) {
                    return Err("budget must be 1..16");
                }
                if self.tasks.last().is_some_and(|t| t.spent < t.budget) {
                    return Err("finish current task first");
                }
                if self.tasks.iter().any(|t| t.id == id) {
                    return Err("task id already used");
                }
                self.tasks.push(Task {
                    id,
                    budget,
                    spent: 0,
                    rows: vec![],
                    frozen: None,
                });
            }
            Event::Answer {
                revision,
                input,
                value,
            } => {
                if revision != self.revision {
                    return Err("stale revision");
                }
                let mut inquiry = self.current()?;
                if inquiry.ask()?.ok_or("no pending question")?.input != input {
                    return Err("unexpected input");
                }
                inquiry.observe(input, value)?;
                let t = self.tasks.last_mut().expect("current task");
                if inquiry.evidence().len() == FREEZE {
                    t.frozen = inquiry.freeze();
                }
                if inquiry.evidence().len() == SIZE {
                    self.bank
                        .push(inquiry.signify(t.id, t.frozen.as_ref().ok_or("missing proposal")?)?);
                }
                t.rows.push((input, value));
                t.spent += 1;
            }
            Event::Withdraw { id, input } => {
                let index = self
                    .tasks
                    .iter()
                    .position(|t| t.id == id)
                    .ok_or("unknown task")?;
                let mut tasks = self.tasks.clone();
                let task = &mut tasks[index];
                let row = task
                    .rows
                    .iter()
                    .position(|r| r.0 == input)
                    .ok_or("missing receipt")?;
                task.rows.remove(row);
                // Re-establish later definitions from their own receipts in
                // chronological order. No refund and no simulated host reply.
                let mut bank = Vec::new();
                for t in &mut tasks {
                    let inquiry = t.inquiry(&bank)?;
                    t.frozen = inquiry.freeze();
                    if t.rows.len() == SIZE {
                        bank.push(
                            inquiry.signify(t.id, t.frozen.as_ref().ok_or("missing proposal")?)?,
                        );
                    }
                }
                self.tasks = tasks;
                self.bank = bank;
            }
        }
        self.revision = next;
        Ok(())
    }
}
