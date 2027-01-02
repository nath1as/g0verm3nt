//! Recheck the assumptions behind low-risk forecasts on a live stream.
use crate::{Agent, Model, Proposal, Reflection, Result, Ticket, Update, Window};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, OnceLock, Weak};

#[derive(Clone, Debug)]
pub(crate) struct Dispatch {
    scope: Weak<()>,
    withdrawn: Arc<OnceLock<()>>,
    context: u64,
    history: Arc<[Event]>,
}

/// A paid observation with its original assessment context.
/// Keep one copy per check in the host's training ledger.
#[derive(Debug, Clone)]
pub struct Audit {
    pub update: Update,
    pub(crate) context: u64,
    pub(crate) history: Arc<[Event]>,
    pub(crate) error: bool,
    pub(crate) memory: Weak<()>,
    pub(crate) withdrawn: Arc<OnceLock<()>>,
}

impl Audit {
    pub fn context(&self) -> u64 {
        self.context
    }
    pub fn error(&self) -> bool {
        self.error
    }
}

/// A minimum sufficient mask and its particular assignment.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Reason {
    pub mask: u16,
    pub values: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReliabilityStatus {
    pub checks: usize,
    pub errors: usize,
    pub suspended: bool,
}

/// Dispatch context in bits 0..8, checked error in bit 8. Retain the receipt
/// marker so a withdrawn ground can be detected when fitting from snapshots.
#[derive(Clone, Debug)]
pub(crate) struct Event {
    pub(crate) word: u16,
    pub(crate) withdrawn: Arc<OnceLock<()>>,
}

impl Event {
    fn error(&self) -> bool {
        self.word & 256 != 0
    }
}

#[derive(Default, Debug)]
struct History(VecDeque<Event>);

impl History {
    fn push(&mut self, ticket: &Ticket, error: bool) {
        if self.0.len() == 16 {
            self.0.pop_front();
        }
        let dispatch = ticket.monitor.as_ref().expect("checked dispatch");
        self.0.push_back(Event {
            word: dispatch.context as u16 | (u16::from(error) << 8),
            withdrawn: dispatch.withdrawn.clone(),
        });
    }

    fn remove(&mut self, ticket: &Ticket) -> bool {
        let n = self.0.len();
        let receipt = &ticket.monitor.as_ref().expect("checked dispatch").withdrawn;
        self.0.retain(|e| !Arc::ptr_eq(&e.withdrawn, receipt));
        self.0.len() != n
    }

    fn status(&self) -> ReliabilityStatus {
        let checks = self.0.len();
        let errors = self.0.iter().filter(|e| e.error()).count();
        ReliabilityStatus {
            checks,
            errors,
            suspended: checks >= 8 && 4 * errors >= checks,
        }
    }
}

/// One stream under an immutable reflection model. Keep separate monitors
/// for distinct populations, even if they share the same learned rule.
#[derive(Debug)]
pub struct Reliability<'a> {
    pub(crate) memory: &'a Reflection,
    reasons: Vec<Vec<Reason>>,
    histories: BTreeMap<Reason, History>,
    pool: History,
    scope: Arc<()>,
    version: Arc<()>,
}

impl<'a> Reliability<'a> {
    pub fn new(memory: &'a Reflection) -> Self {
        // Compute explanations once for this frozen classifier.
        let mut histories = BTreeMap::new();
        let mut reasons = Vec::new();
        for signature in 0..1u64 << Reflection::SIGNALS.len() {
            let mut keys = Vec::new();
            if memory
                .model()
                .predict(signature)
                .expect("signature in range")
                == Some(false)
            {
                for mask in memory
                    .reasons(signature)
                    .expect("valid signature")
                    .expect("low risk")
                {
                    let key = Reason {
                        mask,
                        values: signature as u16 & mask,
                    };
                    histories.entry(key).or_default();
                    keys.push(key);
                }
            }
            reasons.push(keys);
        }
        Self {
            memory,
            reasons,
            histories,
            pool: History::default(),
            scope: Arc::new(()),
            version: Arc::new(()),
        }
    }

    /// The pooled comparison counts each audit once even with many reasons.
    pub fn pooled(&self) -> ReliabilityStatus {
        self.pool.status()
    }

    pub fn statuses(&self) -> impl Iterator<Item = (Reason, ReliabilityStatus)> + '_ {
        self.histories.iter().map(|(&key, h)| (key, h.status()))
    }

    pub fn reasons(&self, signature: u64) -> Result<&[Reason]> {
        self.reasons
            .get(usize::try_from(signature).map_err(|_| "invalid signature")?)
            .map(Vec::as_slice)
            .ok_or("invalid signature")
    }

    /// A reporting policy only. The underlying world forecast stays intact.
    pub fn predict(&self, model: &Model, input: u64) -> Result<Option<bool>> {
        if let Some(answer) = model.observed(input)? {
            return Ok(Some(answer));
        }
        let Some(a) = self.memory.assess(model, input)? else {
            return Ok(None);
        };
        let allowed = self
            .reasons(a.signature)?
            .iter()
            .any(|key| !self.histories[key].status().suspended);
        Ok(allowed.then_some(a.forecast))
    }

    /// Capture only information already available when making the prediction.
    pub fn context(&self, model: &Model, input: u64) -> Result<Option<u64>> {
        let Some(a) = self.memory.assess(model, input)? else {
            return Ok(None);
        };
        let keys = self.reasons(a.signature)?;
        if keys.is_empty() {
            return Ok(None);
        }
        let errors = self.pooled().errors;
        let recent = self
            .pool
            .0
            .iter()
            .rev()
            .take(4)
            .filter(|e| e.error())
            .count();
        let tests = [
            errors >= 2,
            errors >= 4,
            errors >= 6,
            recent >= 2,
            keys.iter()
                .all(|key| self.histories[key].status().suspended),
            model.arity() > 2,
            a.signature & 16 != 0,
            a.signature & 8 != 0,
        ];
        Ok(Some(
            tests
                .into_iter()
                .enumerate()
                .fold(0, |key, (bit, yes)| key | (u64::from(yes) << bit)),
        ))
    }

    pub(crate) fn recent(&self) -> impl Iterator<Item = &Event> + Clone {
        self.pool.0.iter().rev()
    }

    /// Audit even a withheld answer. With retest enabled, give a suspended
    /// reason first chance to recover. Menu order breaks ties.
    pub fn plan(
        &self,
        agent: &Agent,
        windows: &[Window],
        retest: bool,
    ) -> Result<Option<Proposal>> {
        let mut plan = agent.rank_checks(windows, &self.version, |input| {
            let Some(a) = self.memory.assess(agent.model(), input)? else {
                return Ok(None);
            };
            let keys = self.reasons(a.signature)?;
            let suspended = retest
                && keys
                    .iter()
                    .any(|key| self.histories[key].status().suspended);
            Ok((!keys.is_empty()).then_some(u8::from(suspended)))
        })?;
        if let Some(p) = &mut plan {
            p.monitor = Some(Dispatch {
                scope: Arc::downgrade(&self.scope),
                history: self.recent().cloned().collect(),
                withdrawn: Arc::new(OnceLock::new()),
                context: self
                    .context(agent.model(), p.offer().input)?
                    .expect("low-risk check"),
            });
        }
        Ok(plan)
    }

    fn signature(&self, ticket: &Ticket) -> Result<usize> {
        if !ticket
            .monitor
            .as_ref()
            .is_some_and(|id| Weak::ptr_eq(&id.scope, &Arc::downgrade(&self.scope)))
        {
            return Err("ticket from another monitor");
        }
        Ok(ticket.signature.ok_or("no dispatch forecast")? as usize)
    }

    /// Use the original dispatch judgment even when feedback is delayed.
    /// Pending audits can complete in any order. Histories use receipt order.
    pub fn resolve(&mut self, agent: &mut Agent, ticket: &Ticket, answer: bool) -> Result<Audit> {
        let index = self.signature(ticket)?;
        let update = agent.resolve(ticket, answer)?;
        let error = ticket.prior() != Some(answer);
        self.pool.push(ticket, error);
        for key in &self.reasons[index] {
            self.histories
                .get_mut(key)
                .expect("registered reason")
                .push(ticket, error);
        }
        self.version = Arc::new(());
        Ok(Audit {
            update,
            history: ticket
                .monitor
                .as_ref()
                .expect("checked dispatch")
                .history
                .clone(),
            context: ticket.monitor.as_ref().expect("checked dispatch").context,
            error,
            memory: Arc::downgrade(&self.memory.version),
            withdrawn: ticket
                .monitor
                .as_ref()
                .expect("checked dispatch")
                .withdrawn
                .clone(),
        })
    }

    /// Retract a retained audit everywhere. Expired checks stay expired.
    /// The host handles withdrawal of the original world observation.
    pub fn forget(&mut self, ticket: &Ticket) -> Result<()> {
        let index = self.signature(ticket)?;
        let mut removed = self.pool.remove(ticket);
        for key in &self.reasons[index] {
            removed |= self
                .histories
                .get_mut(key)
                .expect("registered reason")
                .remove(ticket);
        }
        if !removed {
            return Err("audit absent or expired");
        }
        let _ = ticket
            .monitor
            .as_ref()
            .expect("checked dispatch")
            .withdrawn
            .set(());
        self.version = Arc::new(());
        Ok(())
    }
}
