//! Learn an empirical question about the learner's own forecasts.
use crate::{Agent, Model, Result, Ticket, Update};
use aessence_agent::learning::field_basis::Basis;
use std::sync::{Arc, OnceLock};

const WIDTH: usize = 6;
const SIZE: usize = 1 << WIDTH;

/// A definite prediction about the world, and a separate forecast of its risk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Assessment {
    pub signature: u64,
    pub forecast: bool,
    pub checks: u64,
    pub errors: u64,
    /// Some(true) predicts that this kind of forecast often fails.
    pub risk: Option<bool>,
}

/// One removable contribution. Keep this with the host's provenance.
#[derive(Debug)]
pub struct Receipt {
    scope: Arc<()>,
    signature: u64,
    error: bool,
    withdrawn: OnceLock<()>,
}

#[derive(Default, Debug, Clone, Copy)]
struct Count {
    checks: u64,
    errors: u64,
}

impl Count {
    fn label(self) -> Option<bool> {
        (self.checks >= 4).then_some(self.errors >= self.checks.div_ceil(4))
    }
}

/// One host-defined population of forecasts. Only resolved checks count.
/// Retaining the receipts is optional unless withdrawal is needed.
#[derive(Debug)]
pub struct Reflection {
    counts: [Count; SIZE],
    model: Model,
    scope: Arc<()>,
    pub(crate) version: Arc<()>,
}

impl Default for Reflection {
    fn default() -> Self {
        Self::new()
    }
}

impl Reflection {
    pub fn new() -> Self {
        Self {
            counts: [Count::default(); SIZE],
            model: Model::new(WIDTH, 1).expect("fixed signature width"),
            scope: Arc::new(()),
            version: Arc::new(()),
        }
    }

    /// The same kind of model can itself be inspected. Its inputs are signatures.
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// Bit names for reading a signature or a mask returned by reasons().
    pub const SIGNALS: [&'static str; WIDTH] = [
        "ceiling above one",
        "agreeing neighbor",
        "opposing neighbor",
        "minority forecast",
        "survives one wider ceiling",
        "at least one quarter opposition",
    ];

    /// All smallest sets of signature bits sufficient for the current risk
    /// judgment. Holding these bits fixed must exclude open cases as well
    /// as the opposite answer. None means this judgment is itself open.
    pub fn reasons(&self, signature: u64) -> Result<Option<Vec<u16>>> {
        let Some(risk) = self.model.predict(signature)? else {
            return Ok(None);
        };
        let mut rows = vec![(signature as u16, true)];
        for other in 0..SIZE as u64 {
            if self.model.predict(other)? != Some(risk) {
                rows.push((other as u16, false));
            }
        }
        let basis = Basis::fit(WIDTH, &rows).expect("one positive and disjoint alternatives");
        Ok(Some(basis.supports().to_vec()))
    }

    pub fn assess(&self, model: &Model, input: u64) -> Result<Option<Assessment>> {
        if model.observed(input)?.is_some() {
            return Ok(None);
        }
        let Some(forecast) = model.predict(input)? else {
            return Ok(None);
        };
        let signature = signature(model, input, forecast)?;
        let Count { checks, errors } = self.counts[signature as usize];
        Ok(Some(Assessment {
            signature,
            forecast,
            checks,
            errors,
            risk: self.model.predict(signature)?,
        }))
    }

    /// Resolve once through the agent. Only a forecast made before dispatch
    /// can earn a check. An open question still supplies a world observation.
    pub fn resolve(
        &mut self,
        agent: &mut Agent,
        ticket: &Ticket,
        answer: bool,
    ) -> Result<(Update, Option<Receipt>)> {
        if let Some(key) = ticket.signature {
            if self.counts[key as usize].checks == u64::MAX {
                return Err("check count exhausted");
            }
        }
        let update = agent.resolve(ticket, answer)?;
        let receipt = ticket.signature.map(|signature| {
            let error = ticket.prior() != Some(answer);
            let mut count = self.counts[signature as usize];
            count.checks += 1;
            count.errors += u64::from(error);
            self.revise(signature, count);
            Receipt {
                scope: self.scope.clone(),
                signature,
                error,
                withdrawn: OnceLock::new(),
            }
        });
        Ok((update, receipt))
    }

    /// Remove one check from the meta-model. The host manages the original
    /// observation separately, since it may belong to a different episode.
    pub fn forget(&mut self, receipt: &Receipt) -> Result<()> {
        if !Arc::ptr_eq(&self.scope, &receipt.scope) {
            return Err("foreign review");
        }
        receipt
            .withdrawn
            .set(())
            .map_err(|_| "review already withdrawn")?;
        let mut count = self.counts[receipt.signature as usize];
        count.checks -= 1;
        count.errors -= u64::from(receipt.error);
        self.revise(receipt.signature, count);
        Ok(())
    }

    fn revise(&mut self, signature: u64, next: Count) {
        let old = std::mem::replace(&mut self.counts[signature as usize], next);
        self.version = Arc::new(());
        if old.label() != next.label() {
            let labels = self
                .counts
                .iter()
                .enumerate()
                .filter_map(|(i, count)| count.label().map(|label| (i as u64, label)));
            self.model = Model::replay(WIDTH, 1, labels).expect("one label per signature");
        }
    }
}

// Use only the state at dispatch. The caller has validated a definite,
// unobserved input. At full width both answers must still be possible.
pub(crate) fn signature(model: &Model, input: u64, forecast: bool) -> Result<u64> {
    let q = model
        .seek_from(&[input])?
        .ok_or("no rival for unobserved prediction")?;
    let mut same_neighbor = false;
    let mut other_neighbor = false;
    let mut same = 0;
    for &(row, label) in model.evidence() {
        same += usize::from(label == forecast);
        if (input ^ row).is_power_of_two() {
            if label == forecast {
                same_neighbor = true;
            } else {
                other_neighbor = true;
            }
        }
    }
    let opposition = if forecast { q.no } else { q.yes };
    let tests = [
        model.arity() > 1,
        same_neighbor,
        other_neighbor,
        2 * same < model.evidence().len(),
        q.fields > model.arity() + 1,
        4 * opposition >= q.yes + q.no,
    ];
    Ok(tests
        .into_iter()
        .enumerate()
        .fold(0, |key, (bit, yes)| key | (u64::from(yes) << bit)))
}
