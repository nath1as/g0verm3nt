use super::{Agent, Decision, Frame, Proposal, Window};
use crate::{Budget, Offer, Reflection, Result};
use std::cmp::Reverse;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    First,
    Inquiry,
    Focus,
    Deliberate,
    /// Change the planning forecast only. Dispatch always uses the real budget.
    AssumeRecovery(u32),
}

impl Agent {
    /// A future start is advice to wait. Replan after advancing the clock.
    pub fn plan(&self, policy: Policy, windows: &[Window]) -> Result<Option<Proposal>> {
        self.validate_menu(windows)?;
        let choice = match policy {
            Policy::Deliberate => self.frame.best(2, windows)?.first,
            Policy::AssumeRecovery(rate) => {
                let mut frame = self.frame.clone();
                frame.body.recovery = rate;
                frame.best(2, windows)?.first
            }
            _ => self
                .frame
                .immediate(policy, windows)?
                .map(|offer| (self.now(), offer)),
        };
        self.propose(choice, windows, None)
    }

    /// Check the riskiest immediately available definite inference.
    /// Unknown risk ranks between high and low. Menu order breaks ties.
    pub fn plan_review(&self, memory: &Reflection, windows: &[Window]) -> Result<Option<Proposal>> {
        self.rank_checks(windows, &memory.version, |input| {
            Ok(memory.assess(self.model(), input)?.map(|a| match a.risk {
                Some(true) => 2,
                None => 1,
                Some(false) => 0,
            }))
        })
    }

    pub(crate) fn rank_checks(
        &self,
        windows: &[Window],
        version: &Arc<()>,
        rank: impl Fn(u64) -> Result<Option<u8>>,
    ) -> Result<Option<Proposal>> {
        self.validate_menu(windows)?;
        let mut best = None;
        for &w in windows {
            if self.frame.earliest(w) != Some(self.now()) {
                continue;
            }
            if let Some(priority) = rank(w.offer.input)? {
                if best.is_none_or(|(r, _)| priority > r) {
                    best = Some((priority, w.offer));
                }
            }
        }
        self.propose(best.map(|(_, o)| (self.now(), o)), windows, Some(version))
    }

    fn validate_menu(&self, windows: &[Window]) -> Result<()> {
        if self.pending.is_some() {
            return Err("measurement pending");
        }
        if windows.len() > 16 {
            return Err("more than 16 windows");
        }
        for w in windows {
            self.model().observed(w.offer.input)?;
            if w.opens > w.closes || w.offer.ticks == 0 {
                return Err("invalid measurement window");
            }
        }
        Ok(())
    }

    fn propose(
        &self,
        choice: Option<(u64, Offer)>,
        windows: &[Window],
        version: Option<&Arc<()>>,
    ) -> Result<Option<Proposal>> {
        let Some((start, offer)) = choice else {
            return Ok(None);
        };
        Ok(Some(Proposal {
            review: version.map(Arc::downgrade),
            monitor: None,
            version: self.version.clone(),
            menu: windows.to_vec(),
            offer,
            start,
            prior: self.model().predict(offer.input)?,
        }))
    }
}

struct Choice {
    score: u64,
    cost: u64,
    first: Option<(u64, Offer)>,
}

impl Choice {
    fn better_than(&self, old: &Self) -> bool {
        let rank = |c: &Self| {
            let time = c.first.map(|(t, o)| (t + u64::from(o.ticks), t, o.input));
            (c.score, Reverse(c.cost), Reverse(time))
        };
        rank(self) > rank(old)
    }
}

fn value(decision: Decision) -> u64 {
    let stake = u64::from(decision.intention.goal.stake);
    if decision.observed {
        2 * stake
    } else if decision.answer.is_some() {
        stake
    } else {
        0
    }
}

impl Frame {
    // Consider the earliest feasible dispatch in each window.
    fn earliest(&self, w: Window) -> Option<u64> {
        let offer = w.offer;
        let deadline = self.intentions.last()?.deadline;
        if offer.cost > self.body.capacity - self.body.reserve
            || self
                .model
                .observed(offer.input)
                .expect("validated window")
                .is_some()
        {
            return None;
        }
        let short = offer
            .cost
            .saturating_sub(self.body.available - self.body.reserve);
        let mut start = self.now.max(w.opens);
        if short > 0 {
            if self.body.recovery == 0 {
                return None;
            }
            start = start.max(
                self.now
                    .checked_add(u64::from(short.div_ceil(self.body.recovery)))?,
            );
        }
        (start <= w.closes && start.checked_add(u64::from(offer.ticks))? <= deadline)
            .then_some(start)
    }

    fn immediate(&self, policy: Policy, windows: &[Window]) -> Result<Option<Offer>> {
        let offers: Vec<_> = windows
            .iter()
            .filter(|&&w| self.earliest(w) == Some(self.now))
            .map(|w| w.offer)
            .collect();
        match policy {
            Policy::First => Ok(offers.first().copied()),
            Policy::Inquiry => {
                let menu: Vec<_> = offers.iter().map(|o| o.input).collect();
                Ok(self
                    .model
                    .seek_from(&menu)?
                    .and_then(|q| offers.into_iter().find(|o| o.input == q.input)))
            }
            Policy::Focus => {
                let budget = Budget {
                    available: self.body.available,
                    reserve: self.body.reserve,
                    ticks: u32::MAX,
                };
                let mut plans = Vec::new();
                for offer in offers {
                    let end = self.now + u64::from(offer.ticks);
                    let goals: Vec<_> = self
                        .intentions
                        .iter()
                        .filter(|i| i.deadline >= end)
                        .map(|i| i.goal)
                        .collect();
                    if let Some(plan) = self.model.focus(budget, &[offer], &goals)? {
                        plans.push(plan);
                    }
                }
                Ok(plans.into_iter().max_by_key(|p| p.rank()).map(|p| p.offer))
            }
            _ => unreachable!("lookahead policies use best"),
        }
    }

    /// The second action can depend on the first reply. Stop is always available.
    fn best(&self, depth: u8, windows: &[Window]) -> Result<Choice> {
        let mut best = Choice {
            score: self
                .intentions
                .iter()
                .map(|&i| value(self.decision(i)))
                .sum(),
            cost: 0,
            first: None,
        };
        if depth == 0 {
            return Ok(best);
        }
        for &w in windows {
            let Some(start) = self.earliest(w) else {
                continue;
            };
            let offer = w.offer;
            let mut next = self.clone();
            let mut closed = next.advance_to(start);
            next.body.available -= offer.cost;
            closed.extend(next.advance_to(start + u64::from(offer.ticks)));
            let past: u64 = closed.into_iter().map(value).sum();
            let branch = |mut frame: Frame, answer| {
                frame.model.observe(offer.input, answer)?;
                frame.best(depth - 1, windows)
            };
            let yes = branch(next.clone(), true)?;
            let no = branch(next, false)?;
            let choice = Choice {
                score: past + yes.score.min(no.score),
                cost: u64::from(offer.cost) + yes.cost.max(no.cost),
                first: Some((start, offer)),
            };
            if choice.better_than(&best) {
                best = choice;
            }
        }
        Ok(best)
    }
}
