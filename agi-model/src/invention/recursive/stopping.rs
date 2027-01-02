//! Separate an empirical choice to end a judgment early from exact
//! short-circuit evaluation of the resulting reporting policy.
use super::{
    disjoint, step_tables, validate, Argument, Audit, Model, RecursiveInvention, Reflection,
    Reliability, Result,
};
use std::collections::BTreeMap;

#[cfg(test)]
mod oracle;

#[derive(Clone, Copy, Debug)]
enum Node {
    Answer(bool),
    Ask { bit: usize, children: [usize; 2] },
}

#[derive(Debug)]
pub(super) struct Plan(Vec<Node>);

type State = (usize, usize); // unset bits, fixed true bits
type Memo = BTreeMap<State, (u128, Option<usize>)>;

// Each split costs the total weight of its region plus both independent
// subproblems. A leaf must agree on every completion, even an unseen one.
fn solve(labels: &[bool], weights: &[u64], state: State, memo: &mut Memo) -> u128 {
    if let Some(&(cost, _)) = memo.get(&state) {
        return cost;
    }
    let (free, values) = state;
    let mut subset = free;
    let mut weight = 0u128;
    let mut uniform = true;
    loop {
        let row = values | subset;
        weight += u128::from(weights[row]);
        uniform &= labels[row] == labels[values];
        if subset == 0 {
            break;
        }
        subset = (subset - 1) & free;
    }
    let mut choice = (0, None);
    if !uniform {
        let mut remaining = free;
        while remaining != 0 {
            let bit = remaining.trailing_zeros() as usize;
            remaining &= remaining - 1;
            let flag = 1 << bit;
            let cost = weight
                + solve(labels, weights, (free ^ flag, values), memo)
                + solve(labels, weights, (free ^ flag, values | flag), memo);
            if choice.1.is_none() || cost < choice.0 {
                choice = (cost, Some(bit));
            }
        }
    }
    memo.insert(state, choice);
    choice.0
}

impl Plan {
    pub(super) fn build(labels: &[bool], weights: &[u64]) -> Self {
        assert!(labels.len().is_power_of_two() && labels.len() <= 1024);
        assert_eq!(labels.len(), weights.len());
        let root = (labels.len() - 1, 0);
        let mut memo = Memo::new();
        solve(labels, weights, root, &mut memo);
        fn emit(
            nodes: &mut Vec<Node>,
            memo: &Memo,
            labels: &[bool],
            (free, values): State,
        ) -> usize {
            let node = if let Some(bit) = memo[&(free, values)].1 {
                let flag = 1 << bit;
                let children =
                    [values, values | flag].map(|v| emit(nodes, memo, labels, (free ^ flag, v)));
                Node::Ask { bit, children }
            } else {
                Node::Answer(labels[values])
            };
            nodes.push(node);
            nodes.len() - 1
        }
        let mut nodes = Vec::new();
        emit(&mut nodes, &memo, labels, root);
        let plan = Self(nodes);
        for (code, &label) in labels.iter().enumerate() {
            assert_eq!(plan.run(|bit| code & (1 << bit) != 0).0, label);
        }
        plan
    }

    pub(super) fn run(&self, mut read: impl FnMut(usize) -> bool) -> (bool, u16, u16) {
        let mut index = self.0.len() - 1;
        let (mut mask, mut values) = (0, 0);
        loop {
            match self.0[index] {
                Node::Answer(answer) => return (answer, mask, values),
                Node::Ask { bit, children } => {
                    let yes = read(bit);
                    mask |= 1 << bit;
                    values |= u16::from(yes) << bit;
                    index = children[usize::from(yes)];
                }
            }
        }
    }
}

/// Step indices are zero-based. Uniform uses the final step without
/// calibration weights. Selected uses the best fixed step on calibration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopMode {
    Step(usize),
    /// Original final judgment with read order optimized for calibration.
    Final,
    Selected,
    Uniform,
    Adaptive,
}

/// A sufficient path in first-use primitive coordinates. Minimizing average
/// reads across a population need not minimize this particular path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StopDecision {
    pub withhold: bool,
    pub mask: u16,
    pub values: u16,
}

#[derive(Debug)]
pub struct Stopping<'a> {
    program: RecursiveInvention<'a>,
    steps: Vec<Plan>,
    uniform: Plan,
    adaptive: Plan,
    scores: Vec<i64>,
    selected: usize,
    exits: Vec<usize>,
}

#[derive(Default, Clone, Copy)]
struct Sample {
    count: u64,
    utility: i64,
}

// Decide once per prefix. Unobserved suffixes follow the same choice as
// observed ones. A pseudocount can price a read but cannot justify an exit.
fn exits(tables: &[Vec<bool>], widths: &[usize], samples: &[Sample]) -> Vec<usize> {
    let last = tables.len() - 1;
    let mut choice = vec![last; samples.len()];
    for step in (0..last).rev() {
        let n = 1 << widths[step];
        let mut gains = vec![Sample::default(); n];
        for (code, sample) in samples.iter().enumerate() {
            let hold = tables[step][code];
            if hold != tables[choice[code]][code] {
                let gain = &mut gains[code & (n - 1)];
                gain.count += sample.count;
                gain.utility += if hold {
                    -sample.utility
                } else {
                    sample.utility
                };
            }
        }
        for (code, exit) in choice.iter_mut().enumerate() {
            let gain = gains[code & (n - 1)];
            if gain.count >= 8 && gain.utility > 0 {
                *exit = step;
            }
        }
    }
    choice
}

impl<'a> Stopping<'a> {
    /// Fit a recursive judgment, then calibrate on disjoint paid checks.
    /// All decisions remain frozen until a new fit.
    pub fn fit(
        memory: &'a Reflection,
        training: &[Audit],
        validation: &[Audit],
        calibration: &[Audit],
        depth: usize,
        width: usize,
    ) -> Result<Self> {
        validate(memory, calibration)?;
        if !disjoint(training, calibration) || !disjoint(validation, calibration) {
            return Err("calibration shares an audit");
        }
        let program = RecursiveInvention::fit(memory, training, validation, depth, width)?;
        let questions = program
            .compiled()
            .ok_or("more than ten primitive questions")?
            .questions();
        let tables = step_tables(program.program(), questions)?;
        let mut samples = vec![Sample::default(); 1 << questions.len()];
        for a in calibration {
            let code = questions.iter().enumerate().fold(0, |code, (i, q)| {
                code | (usize::from(q.ask(a.context, a.history.iter())) << i)
            });
            samples[code].count += 1;
            samples[code].utility += if a.error() { -2 } else { 1 };
        }
        let scores: Vec<i64> = tables
            .iter()
            .map(|t| {
                t.iter()
                    .zip(&samples)
                    .filter(|(hold, _)| !**hold)
                    .map(|(_, s)| s.utility)
                    .sum()
            })
            .collect();
        let selected = (0..scores.len())
            .max_by_key(|&i| (scores[i], std::cmp::Reverse(i)))
            .expect("selected root");
        let mut seen = 0;
        let widths: Vec<_> = program
            .program()
            .iter()
            .map(|step| {
                for arg in &step.arguments {
                    if let Argument::Primitive(q) = arg {
                        if questions.get(seen) == Some(q) {
                            seen += 1;
                        }
                    }
                }
                seen
            })
            .collect();
        debug_assert_eq!(seen, questions.len());
        let exits = exits(&tables, &widths, &samples);
        let labels: Vec<_> = exits
            .iter()
            .enumerate()
            .map(|(code, &step)| tables[step][code])
            .collect();
        let weights: Vec<_> = samples.iter().map(|s| s.count + 1).collect();
        let steps = tables.iter().map(|t| Plan::build(t, &weights)).collect();
        let uniform = program.compiled().unwrap().uniform_plan()?;
        let adaptive = Plan::build(&labels, &weights);
        Ok(Self {
            program,
            steps,
            uniform,
            adaptive,
            scores,
            selected,
            exits,
        })
    }

    pub fn program(&self) -> &RecursiveInvention<'a> {
        &self.program
    }
    pub fn calibration_scores(&self) -> &[i64] {
        &self.scores
    }
    pub fn selected_step(&self) -> usize {
        self.selected
    }
    /// Reporting step for every complete reply code before tree optimization.
    pub fn adaptive_steps(&self) -> &[usize] {
        &self.exits
    }

    fn plan(&self, mode: StopMode) -> Result<&Plan> {
        match mode {
            StopMode::Step(i) => self.steps.get(i).ok_or("unknown reporting step"),
            StopMode::Final => Ok(self.steps.last().expect("selected root")),
            StopMode::Selected => Ok(&self.steps[self.selected]),
            StopMode::Uniform => Ok(&self.uniform),
            StopMode::Adaptive => Ok(&self.adaptive),
        }
    }

    /// Only eligible inferences enter a decision tree. A path is evidence
    /// for the frozen policy's decision, never for the world's answer.
    pub fn inspect(
        &self,
        mode: StopMode,
        monitor: &Reliability,
        world: &Model,
        input: u64,
    ) -> Result<Option<StopDecision>> {
        let plan = self.plan(mode)?;
        if !std::ptr::eq(self.program.memory, monitor.memory) {
            return Err("different reflection model");
        }
        let Some(context) = monitor.context(world, input)? else {
            return Ok(None);
        };
        let questions = self.program.compiled().unwrap().questions();
        let (withhold, mask, values) = plan.run(|i| questions[i].ask(context, monitor.recent()));
        Ok(Some(StopDecision {
            withhold,
            mask,
            values,
        }))
    }
    pub fn predict(
        &self,
        mode: StopMode,
        monitor: &Reliability,
        world: &Model,
        input: u64,
    ) -> Result<Option<bool>> {
        match self.inspect(mode, monitor, world, input)? {
            None => world.observed(input),
            Some(d) if d.withhold => Ok(None),
            Some(_) => world.predict(input),
        }
    }
}
