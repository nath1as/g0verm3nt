//! A priority reply selects a utility function. It never eliminates a
//! possible world. Ordinary observations never update these independent odds.
use super::*;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Profile {
    Current,
    Alternative,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Review {
    alternative: [u32; TEST.len()],
    odds: [u8; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed: Option<Profile>,
    #[serde(default)]
    future_tasks: u8,
}

pub(super) struct Branches {
    planners: [Planner; 2],
    odds: [u8; 2],
}

impl Focus {
    pub(super) fn future_tasks(&self) -> u8 {
        self.review.map_or(0, |r| r.future_tasks)
    }
    // Transfer only a declared stable interest. The next world starts
    // with an empty ledger and a fresh observation budget.
    pub(super) fn carry(self) -> Option<Self> {
        let mut review = self.review?;
        review.future_tasks = review.future_tasks.checked_sub(1)?;
        Some(match review.confirmed {
            None => Self {
                review: Some(review),
                ..self
            },
            Some(profile) => Self {
                budget: self.budget.min(MENU.len()),
                weights: match profile {
                    Profile::Current => self.weights,
                    Profile::Alternative => review.alternative,
                },
                review: None,
            },
        })
    }
    pub(super) fn planner(self, observed: usize) -> Result<(Planner, usize)> {
        let limit = MENU.len() + usize::from(self.review.is_some());
        if self.budget > limit {
            return Err(format!("Question budget exceeds {limit}."));
        }
        let Some(review) = self.review else {
            return Ok((
                Planner::new(self.weights),
                self.budget.saturating_sub(observed),
            ));
        };
        if review.odds.contains(&0) {
            return Err("Both priority odds must be positive.".into());
        }
        let paid = usize::from(review.confirmed.is_some());
        if observed + paid > self.budget {
            return Err("Answers and priority confirmation exceed the question budget.".into());
        }
        let planner = match review.confirmed {
            None => Planner::reviewing(self.weights, review.alternative, review.odds),
            Some(Profile::Current) => Planner::new(self.weights),
            Some(Profile::Alternative) => Planner::new(review.alternative),
        };
        Ok((planner, self.budget - observed - paid))
    }

    pub(super) fn question(&self, task: &Lesson) -> String {
        let review = self.review.expect("review is an available action");
        let describe = |weights: [u32; 6]| {
            let cases = TEST
                .into_iter()
                .zip(weights)
                .filter(|(_, w)| *w > 0)
                .map(|(x, w)| format!("input {x} (weight {w})"))
                .collect::<Vec<_>>()
                .join(", ");
            if cases.is_empty() {
                "none".to_owned()
            } else {
                cases
            }
        };
        let mut lines = vec![
            task.question.clone(),
            "Which cases matter for this inquiry?".into(),
            format!("Current priority — {}", describe(self.weights)),
            format!("Alternative priority — {}", describe(review.alternative)),
        ];
        for (i, x) in TEST.into_iter().enumerate() {
            if self.weights[i] == 0 && review.alternative[i] == 0 {
                continue;
            }
            let conditions = task
                .fields
                .iter()
                .enumerate()
                .map(|(j, f)| format!("{f} = {}", if x & (1 << j) == 0 { "no" } else { "yes" }))
                .collect::<Vec<_>>();
            lines.push(format!("Input {x} — {}", conditions.join(", ")));
        }
        lines.join("\n")
    }
}

impl Planner {
    pub(super) fn reviewing(current: [u32; 6], alternative: [u32; 6], odds: [u8; 2]) -> Self {
        let [a, b] = odds.map(u64::from);
        Self {
            weights: std::array::from_fn(|i| {
                a * u64::from(current[i]) + b * u64::from(alternative[i])
            }),
            mass: a + b,
            copies: 1,
            future: Cost {
                unsettled: 0,
                calls: 0,
            },
            review: Some(Box::new(Branches {
                planners: [Self::new(current), Self::new(alternative)],
                odds,
            })),
            memo: HashMap::new(),
        }
    }

    pub(super) fn check(
        &mut self,
        tables: &[u16],
        menu: u16,
        yes: u16,
        left: usize,
    ) -> Option<Cost> {
        let left = left.checked_sub(1)?;
        let branches = self.review.as_mut()?;
        let mut cost = Cost {
            unsettled: 0,
            calls: self.mass * self.copies * tables.len() as u64,
        };
        for (known, weight) in branches.planners.iter_mut().zip(branches.odds) {
            let next = known.best(tables, menu, yes, left);
            cost.unsettled += u64::from(weight) * next.unsettled;
            cost.calls += u64::from(weight) * next.calls;
        }
        Some(cost)
    }

    /// Price independent future tasks from last to first. Ending this
    /// task buys the continuation once per current table. A check switches
    /// to the corresponding known-interest continuation for all later tasks.
    pub(super) fn extend(
        &mut self,
        all: &[u16],
        menu: u16,
        budget: usize,
        future_tasks: u8,
    ) -> Result<()> {
        let count = u32::from(future_tasks) + 1;
        let charge = self
            .weights
            .iter()
            .sum::<u64>()
            .max(self.mass * budget as u64)
            .max(self.mass);
        (all.len() as u64)
            .checked_pow(count)
            .and_then(|n| n.checked_mul(u64::from(count)))
            .and_then(|n| n.checked_mul(charge))
            .ok_or("The requested task horizon exceeds the exact score range.")?;
        for _ in 0..future_tasks {
            self.prepend(all, menu, budget);
        }
        Ok(())
    }

    fn prepend(&mut self, all: &[u16], menu: u16, budget: usize) {
        self.future = self.best(all, menu, 0, budget);
        self.copies *= all.len() as u64;
        self.memo.clear();
        if let Some(review) = &mut self.review {
            for planner in &mut review.planners {
                planner.prepend(all, menu, budget);
            }
        }
    }
}
