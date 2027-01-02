//! Learn whether to release a forecast from past audits of the same classifier.
use crate::{Audit, Model, Reflection, Reliability, Result};
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TrustDecision {
    pub context: u64,
    pub forecast: bool,
    /// Empirical label for this context, if it had enough checks.
    pub label: Option<bool>,
    /// The learned answer to "should this be withheld?"
    pub judgment: Option<bool>,
    /// Includes the pooled fallback for an open judgment.
    pub withhold: bool,
}

#[derive(Debug)]
pub struct Trust<'a> {
    memory: &'a Reflection,
    model: Model,
}

impl<'a> Trust<'a> {
    /// Rebuild from active paid audits. The host chooses the population.
    pub fn fit(memory: &'a Reflection, audits: &[Audit]) -> Result<Self> {
        validate(memory, audits)?;
        let mut counts = [(0usize, 0usize); 256];
        for a in audits {
            let (n, wrong) = &mut counts[a.context as usize];
            *n += 1;
            *wrong += usize::from(a.error);
        }
        let rows = counts
            .into_iter()
            .enumerate()
            .filter_map(|(key, (n, wrong))| {
                (n >= 8).then_some((key as u64, wrong >= n.div_ceil(3)))
            });
        Ok(Self {
            memory,
            model: Model::replay(8, 1, rows)?,
        })
    }

    pub fn model(&self) -> &Model {
        &self.model
    }

    /// Only low-risk inferences are candidates for release.
    pub fn assess(
        &self,
        monitor: &Reliability,
        world: &Model,
        input: u64,
    ) -> Result<Option<TrustDecision>> {
        if !std::ptr::eq(self.memory, monitor.memory) {
            return Err("different reflection model");
        }
        let Some(context) = monitor.context(world, input)? else {
            return Ok(None);
        };
        let judgment = self.model.predict(context)?;
        Ok(Some(TrustDecision {
            context,
            forecast: world.predict(input)?.expect("assessed forecast"),
            label: self.model.observed(context)?,
            judgment,
            withhold: judgment.unwrap_or_else(|| monitor.pooled().suspended),
        }))
    }

    pub fn predict(
        &self,
        monitor: &Reliability,
        world: &Model,
        input: u64,
    ) -> Result<Option<bool>> {
        if let Some(y) = world.observed(input)? {
            return Ok(Some(y));
        }
        Ok(self
            .assess(monitor, world, input)?
            .and_then(|d| (!d.withhold).then_some(d.forecast)))
    }
}

pub(crate) fn validate(memory: &Reflection, audits: &[Audit]) -> Result<()> {
    let version = Arc::downgrade(&memory.version);
    let mut ids = BTreeSet::new();
    for a in audits {
        if !version.ptr_eq(&a.memory) {
            return Err("audit from another reflection revision");
        }
        if a.withdrawn.get().is_some() {
            return Err("withdrawn audit");
        }
        if !ids.insert(Arc::as_ptr(&a.withdrawn)) {
            return Err("repeated audit");
        }
    }
    Ok(())
}
