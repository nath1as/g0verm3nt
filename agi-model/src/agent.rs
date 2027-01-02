use crate::{Goal, Model, Offer, Result, Update};
use std::sync::Arc;

mod planning;
pub use planning::Policy;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Body {
    pub capacity: u32,
    pub available: u32,
    pub reserve: u32,
    pub recovery: u32,
}

impl Body {
    fn recovered(self, elapsed: u64) -> u32 {
        let ticks = elapsed.min(u64::from(u32::MAX)) as u32;
        self.available
            .saturating_add(self.recovery.saturating_mul(ticks))
            .min(self.capacity)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Intention {
    pub goal: Goal,
    /// Replies received on this tick still count.
    pub deadline: u64,
}

/// Inclusive bounds on dispatch. A reply can arrive after this window closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub offer: Offer,
    pub opens: u64,
    pub closes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub intention: Intention,
    pub answer: Option<bool>,
    pub observed: bool,
}

/// Bound to one agent revision and the entire menu used for comparison.
#[derive(Debug, Clone)]
pub struct Proposal {
    pub(crate) monitor: Option<crate::reliability::Dispatch>,
    review: Option<std::sync::Weak<()>>,
    version: Arc<()>,
    menu: Vec<Window>,
    offer: Offer,
    start: u64,
    prior: Option<bool>,
}

impl Proposal {
    pub fn offer(&self) -> Offer {
        self.offer
    }
    pub fn starts_at(&self) -> u64 {
        self.start
    }
    pub fn prior(&self) -> Option<bool> {
        self.prior
    }
}

/// A receipt for an already charged action. Clones refer to the same action.
#[derive(Debug, Clone)]
pub struct Ticket {
    pub(crate) signature: Option<u64>,
    pub(crate) monitor: Option<crate::reliability::Dispatch>,
    pub(crate) id: Arc<()>,
    offer: Offer,
    ready: u64,
    prior: Option<bool>,
}

impl Ticket {
    pub fn offer(&self) -> Offer {
        self.offer
    }
    pub fn ready_at(&self) -> u64 {
        self.ready
    }
    /// Forecast at dispatch, even if a ground is withdrawn during the wait.
    pub fn prior(&self) -> Option<bool> {
        self.prior
    }
}

// Planning can copy this state without copying the ability to dispatch or resolve.
#[derive(Debug, Clone)]
struct Frame {
    model: Model,
    body: Body,
    now: u64,
    intentions: Vec<Intention>,
}

impl Frame {
    fn decision(&self, intention: Intention) -> Decision {
        let input = intention.goal.input;
        Decision {
            intention,
            answer: self.model.predict(input).expect("validated goal"),
            observed: self
                .model
                .observed(input)
                .expect("validated goal")
                .is_some(),
        }
    }

    fn advance_to(&mut self, time: u64) -> Vec<Decision> {
        let count = self.intentions.partition_point(|i| i.deadline < time);
        let closed = self.intentions[..count]
            .iter()
            .map(|&i| self.decision(i))
            .collect();
        self.intentions.drain(..count);
        self.body.available = self.body.recovered(time - self.now);
        self.now = time;
        closed
    }
}

/// One stable question with a clock, protected resources and at most one action in flight.
#[derive(Debug)]
pub struct Agent {
    frame: Frame,
    version: Arc<()>,
    pending: Option<Ticket>,
    closed: Vec<Decision>,
    width: usize,
    floor: usize,
}

impl Agent {
    pub fn new(
        width: usize,
        floor: usize,
        history: &[(u64, bool)],
        body: Body,
        intentions: &[Intention],
    ) -> Result<Self> {
        if body.reserve > body.available || body.available > body.capacity {
            return Err("invalid resource limits");
        }
        let model = Model::replay(width, floor, history.iter().copied())?;
        let mut agent = Self {
            frame: Frame {
                model,
                body,
                now: 0,
                intentions: Vec::new(),
            },
            version: Arc::new(()),
            pending: None,
            closed: Vec::new(),
            width,
            floor,
        };
        for &i in intentions {
            agent.intend(i)?;
        }
        Ok(agent)
    }

    pub fn now(&self) -> u64 {
        self.frame.now
    }
    pub fn body(&self) -> Body {
        self.frame.body
    }
    pub fn model(&self) -> &Model {
        &self.frame.model
    }
    pub fn pending(&self) -> Option<&Ticket> {
        self.pending.as_ref()
    }
    pub fn intentions(&self) -> &[Intention] {
        &self.frame.intentions
    }
    pub fn decisions(&self) -> &[Decision] {
        &self.closed
    }

    pub fn intend(&mut self, intention: Intention) -> Result<()> {
        self.model().observed(intention.goal.input)?;
        if intention.deadline < self.now() || intention.deadline == u64::MAX {
            return Err("deadline cannot be closed");
        }
        if self
            .intentions()
            .iter()
            .any(|i| i.goal.input == intention.goal.input)
        {
            return Err("repeated active goal");
        }
        self.frame.intentions.push(intention);
        self.frame.intentions.sort_by_key(|i| i.deadline);
        self.version = Arc::new(());
        Ok(())
    }

    /// Moving past a deadline freezes its answer, even with a reply outstanding.
    pub fn advance(&mut self, ticks: u64) -> Result<()> {
        if ticks != 0 {
            let time = self.now().checked_add(ticks).ok_or("clock overflow")?;
            self.closed.extend(self.frame.advance_to(time));
            self.version = Arc::new(());
        }
        Ok(())
    }

    /// The host must supply its live menu again at dispatch.
    pub fn start(&mut self, proposal: &Proposal, windows: &[Window]) -> Result<Ticket> {
        if proposal
            .review
            .as_ref()
            .is_some_and(|v| v.upgrade().is_none())
        {
            return Err("expired self-assessment");
        }
        if !Arc::ptr_eq(&self.version, &proposal.version) || proposal.menu != windows {
            return Err("stale or foreign proposal");
        }
        let offer = proposal.offer;
        if self.pending.is_some()
            || proposal.start != self.now()
            || offer.cost > self.body().available - self.body().reserve
        {
            return Err("cannot dispatch now");
        }
        let ready = self
            .now()
            .checked_add(u64::from(offer.ticks))
            .ok_or("clock overflow")?;
        let ticket = Ticket {
            monitor: proposal.monitor.clone(),
            signature: proposal
                .prior
                .map(|prior| crate::reflection::signature(self.model(), offer.input, prior))
                .transpose()?,
            id: Arc::new(()),
            offer,
            ready,
            prior: proposal.prior,
        };
        self.frame.body.available -= offer.cost;
        self.pending = Some(ticket.clone());
        self.version = Arc::new(());
        Ok(ticket)
    }

    fn check(&self, ticket: &Ticket) -> Result<()> {
        if self
            .pending()
            .is_some_and(|p| Arc::ptr_eq(&p.id, &ticket.id))
        {
            Ok(())
        } else {
            Err("unknown or spent ticket")
        }
    }

    /// The update compares against the live model immediately before reception.
    pub fn resolve(&mut self, ticket: &Ticket, answer: bool) -> Result<Update> {
        self.check(ticket)?;
        if self.now() < ticket.ready {
            return Err("reply too early");
        }
        let update = self.frame.model.observe(ticket.offer.input, answer)?;
        self.pending = None;
        self.version = Arc::new(());
        Ok(update)
    }

    /// No answer and no refund.
    pub fn abandon(&mut self, ticket: &Ticket) -> Result<()> {
        self.check(ticket)?;
        self.pending = None;
        self.version = Arc::new(());
        Ok(())
    }

    /// Rebuild from surviving grounds. Past decisions remain historical records.
    pub fn withdraw(&mut self, input: u64) -> Result<()> {
        self.model()
            .observed(input)?
            .ok_or("no observation to withdraw")?;
        self.frame.model = Model::replay(
            self.width,
            self.floor,
            self.model()
                .evidence()
                .iter()
                .copied()
                .filter(|(row, _)| *row != input),
        )?;
        self.version = Arc::new(());
        Ok(())
    }
}
