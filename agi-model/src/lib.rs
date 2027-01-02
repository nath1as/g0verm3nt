//! A finite Aessence learner with a separate, read-only attention policy.
//! Hosts supply the grounded observations, stakes and available resources.
mod agent;
mod invention;
pub use invention::{
    Argument, CompiledJudgment, Invention, Question, RecursiveInvention, SearchSpace, Step,
    StopDecision, StopMode, Stopping,
};
mod reflection;
mod reliability;
pub mod synthesis;
mod trust;
pub use agent::{Agent, Body, Decision, Intention, Policy, Proposal, Ticket, Window};
pub use reflection::{Assessment, Receipt, Reflection};
pub use reliability::{Audit, Reason, Reliability, ReliabilityStatus};
pub use trust::{Trust, TrustDecision};

use aessence_agent::learning::field_basis::Revision;
pub use aessence_agent::learning::{field_basis::RevisionQuestion, requirements::Concept};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::BTreeSet;

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    world: Revision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Update {
    pub input: u64,
    pub prior: Option<bool>,
    pub answer: bool,
    pub new_observation: bool,
    pub previous_arity: usize,
    pub arity: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub available: u32,
    pub reserve: u32,
    pub ticks: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub input: u64,
    pub cost: u32,
    pub ticks: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Goal {
    pub input: u64,
    pub stake: u32,
}

/// A counterfactual comparison. None means the answer would remain or become open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Effect {
    pub goal: Goal,
    pub current: Option<bool>,
    pub if_yes: Option<bool>,
    pub if_no: Option<bool>,
}

/// One recommendation. No budget or observation has been committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub offer: Offer,
    pub prior: Option<bool>,
    pub arity_if_yes: usize,
    pub arity_if_no: usize,
    pub distinguishing_stake: u64,
    /// Subset of the affected stake with opposite definite predictions.
    pub decisive_stake: u64,
    pub effects: Vec<Effect>,
}

impl Plan {
    fn rank(&self) -> (u64, u64, Reverse<u32>, Reverse<u32>, Reverse<u64>) {
        (
            self.distinguishing_stake,
            self.decisive_stake,
            Reverse(self.offer.cost),
            Reverse(self.offer.ticks),
            Reverse(self.offer.input),
        )
    }
}

impl Model {
    pub fn new(width: usize, floor: usize) -> Result<Self> {
        Ok(Self {
            world: Revision::new(width, floor)?,
        })
    }

    /// Rebuild after a host withdrawal or restart. A forecast is never a row.
    pub fn replay(
        width: usize,
        floor: usize,
        rows: impl IntoIterator<Item = (u64, bool)>,
    ) -> Result<Self> {
        let mut model = Self::new(width, floor)?;
        for (input, answer) in rows {
            model.observe(input, answer)?;
        }
        Ok(model)
    }

    pub fn arity(&self) -> usize {
        self.world.arity()
    }
    pub fn evidence(&self) -> &[(u64, bool)] {
        self.world.evidence()
    }
    pub fn observed(&self, input: u64) -> Result<Option<bool>> {
        self.world.observed(input)
    }
    pub fn predict(&self, input: u64) -> Result<Option<bool>> {
        self.world.predict(input)
    }
    pub fn predict_at(&self, input: u64, fields: usize) -> Result<Option<bool>> {
        self.world.predict_at(input, fields)
    }
    pub fn concept(&self) -> Option<Concept> {
        self.world.concept()
    }

    /// Ask for the closest test of the current rule family, without stakes.
    pub fn seek_from(&self, menu: &[u64]) -> Result<Option<RevisionQuestion>> {
        self.world.seek_from(menu)
    }

    /// Compare the actual answer with the expectation held before learning.
    /// A repeated observation cannot earn a second learning event.
    pub fn observe(&mut self, input: u64, answer: bool) -> Result<Update> {
        let prior = self.predict(input)?;
        let previous_arity = self.arity();
        let new_observation = self.observed(input)?.is_none();
        let arity = self.world.observe(input, answer)?;
        Ok(Update {
            input,
            prior,
            answer,
            new_observation,
            previous_arity,
            arity,
        })
    }

    /// Compare both possible replies for each affordable unseen input.
    /// Count a goal once when the two branches predict differently, including
    /// reopening a previous answer. This is potential impact, not a probability.
    /// Break stake ties by decisive stake, cost, duration and input number.
    pub fn focus(&self, budget: Budget, offers: &[Offer], goals: &[Goal]) -> Result<Option<Plan>> {
        let spendable = budget
            .available
            .checked_sub(budget.reserve)
            .ok_or("reserve exceeds available budget")?;
        if offers.len() > 1024 || goals.len() > 1024 {
            return Err("menu exceeds 1024 entries");
        }
        let mut seen = BTreeSet::new();
        let mut current = Vec::with_capacity(goals.len());
        for goal in goals {
            if !seen.insert(goal.input) {
                return Err("repeated goal");
            }
            current.push(self.predict(goal.input)?);
        }
        // Validate even options which the current budget excludes.
        for offer in offers {
            self.observed(offer.input)?;
        }
        let mut best: Option<Plan> = None;
        for &offer in offers {
            if offer.cost > spendable
                || offer.ticks > budget.ticks
                || self.observed(offer.input)?.is_some()
            {
                continue;
            }
            let mut yes = self.world.clone();
            let mut no = self.world.clone();
            let arity_if_yes = yes.observe(offer.input, true)?;
            let arity_if_no = no.observe(offer.input, false)?;
            let mut effects = Vec::new();
            let mut distinguishing_stake = 0;
            let mut decisive_stake = 0;
            for (&goal, &prior) in goals.iter().zip(&current) {
                let if_yes = yes.predict(goal.input)?;
                let if_no = no.predict(goal.input)?;
                if if_yes != if_no {
                    distinguishing_stake += u64::from(goal.stake);
                    if if_yes.is_some() && if_no.is_some() {
                        decisive_stake += u64::from(goal.stake);
                    }
                }
                if prior != if_yes || prior != if_no {
                    effects.push(Effect {
                        goal,
                        current: prior,
                        if_yes,
                        if_no,
                    });
                }
            }
            if distinguishing_stake == 0 {
                continue;
            }
            let plan = Plan {
                offer,
                prior: self.predict(offer.input)?,
                arity_if_yes,
                arity_if_no,
                distinguishing_stake,
                decisive_stake,
                effects,
            };
            if best.as_ref().is_none_or(|old| plan.rank() > old.rank()) {
                best = Some(plan);
            }
        }
        Ok(best)
    }
}
