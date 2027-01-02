//! Ask the author to confirm or refute a proposed scope. Only the ordering
//! uses the local bound. Truth is conditional on the actual teacher replies.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transcript {
    question: String,
    fields: [String; 4],
    #[serde(default)]
    local_answers: Vec<(u64, bool)>,
    #[serde(default)]
    direct_answers: Option<Vec<(u64, bool)>>,
    #[serde(default)]
    reviews: Vec<Review>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    input: u64,
    mask: u8,
    sufficient: bool,
}

#[derive(Clone, Copy)]
struct Proposal {
    input: u64,
    mask: u8,
    answer: bool,
    region: u16,
}

impl Proposal {
    fn holds(self, t: u16) -> bool {
        let exceptions = if self.answer { !t } else { t };
        self.region & exceptions == 0
    }

    fn describe(self, task: &Lesson) -> Value {
        let fields = (0..4)
            .filter(|i| self.mask & (1 << i) != 0)
            .map(|i| format!("{} = {}", task.fields[i], self.input & (1 << i) != 0))
            .collect::<Vec<_>>();
        let scope = if fields.is_empty() {
            "every setting".into()
        } else {
            fields.join(", ")
        };
        json!({"input":self.input,"mask":self.mask,"answer":self.answer,
            "prompt":format!("{} Is the answer always {} for {scope}, however the other facts vary?",task.question,if self.answer {"yes"}else{"no"})})
    }
}

struct ReviewState {
    tables: Vec<u16>,
    local: Vec<u16>,
}

impl ReviewState {
    fn start(rows: &[(u64, bool)]) -> Result<Self> {
        let state = State::replay(rows)?;
        if state.next.is_some() {
            return Err("Complete the six initial questions before reviewing reasons.".into());
        }
        Self::from_direct(rows)
    }

    // Another acquisition policy can submit its direct teacher replies.
    // Its hypothesis family and forecasts never restrict these survivors.
    fn from_direct(rows: &[(u64, bool)]) -> Result<Self> {
        if !(BUDGET..=MENU.len()).contains(&rows.len())
            || rows
                .iter()
                .enumerate()
                .any(|(i, (x, _))| !MENU.contains(x) || rows[..i].iter().any(|row| row.0 == *x))
        {
            return Err(
                "Expected six to ten distinct teacher answers from the training menu.".into(),
            );
        }
        let tables = (0..=u16::MAX)
            .filter(|t| rows.iter().all(|&(x, y)| (t & (1 << x) != 0) == y))
            .collect::<Vec<_>>();
        let local = tables
            .iter()
            .copied()
            .filter(|t| family().binary_search(t).is_ok())
            .collect();
        Ok(Self { tables, local })
    }

    fn update(&self, p: Proposal, accepted: bool) -> Self {
        let filter = |tables: &[u16]| {
            tables
                .iter()
                .copied()
                .filter(|&t| p.holds(t) == accepted)
                .collect()
        };
        Self {
            tables: filter(&self.tables),
            local: filter(&self.local),
        }
    }

    fn open(&self) -> u16 {
        self.tables.iter().fold(0, |m, t| m | (t ^ self.tables[0]))
    }

    fn ask(&self, rows: &[(u64, bool)]) -> Option<Proposal> {
        let open = self.open();
        let mut best = None;
        let mut score = (0, 0);
        for &(input, answer) in rows {
            for mask in 0u8..16 {
                if mask.count_ones() > 2 {
                    continue;
                }
                let region = (0..16)
                    .filter(|x| (x ^ input) & u64::from(mask) == 0)
                    .fold(0u16, |m, x| m | (1 << x));
                let gain = (open & region).count_ones() as usize;
                if gain == 0 {
                    continue;
                }
                let p = Proposal {
                    input,
                    mask,
                    answer,
                    region,
                };
                let support = |tables: &[u16]| tables.iter().filter(|&&t| p.holds(t)).count();
                let full = support(&self.tables);
                if full == 0 || full == self.tables.len() {
                    continue;
                }
                let rank = (support(&self.local) * gain, full * gain);
                if rank > score {
                    best = Some(p);
                    score = rank;
                }
            }
        }
        best
    }
}

struct Reviewed {
    task: Lesson,
    state: ReviewState,
    next: Option<Value>,
    count: usize,
}

fn evaluate(transcript: Transcript) -> Result<Reviewed> {
    let Transcript {
        question,
        fields,
        local_answers,
        direct_answers,
        reviews,
    } = transcript;
    let task = Lesson {
        question,
        fields,
        teacher_context: String::new(),
    };
    task.check()?;
    if reviews.len() > BUDGET {
        return Err("Expected at most six reviews.".into());
    }
    let (rows, mut state) = match direct_answers {
        Some(rows) if local_answers.is_empty() => {
            let state = ReviewState::from_direct(&rows)?;
            (rows, state)
        }
        Some(_) => return Err("Use just one acquisition record.".into()),
        None => {
            let state = ReviewState::start(&local_answers)?;
            (local_answers, state)
        }
    };
    for review in &reviews {
        let p = state
            .ask(&rows)
            .ok_or("No further scope question is available.")?;
        if (p.input, p.mask) != (review.input, review.mask) {
            return Err("The review does not match the proposed reason. Replay in order.".into());
        }
        state = state.update(p, review.sufficient);
    }
    let next = if reviews.len() < BUDGET {
        state.ask(&rows).map(|p| p.describe(&task))
    } else {
        None
    };
    Ok(Reviewed {
        task,
        state,
        next,
        count: reviews.len(),
    })
}

impl Reviewed {
    fn apply(&self, x: u64) -> String {
        let prompt = self.task.prompt(x);
        if self.state.open() & (1 << x) != 0 {
            return format!("{prompt} Open\nThe teacher's replies still allow both answers. Ask about this setting directly.");
        }
        let answer = if self.state.tables[0] & (1 << x) != 0 {
            "Yes"
        } else {
            "No"
        };
        let conditions = reasons(&self.state.tables, x)
            .into_iter()
            .map(|mask| {
                if mask == 0 {
                    return "every setting".to_owned();
                }
                (0..4)
                    .filter(|i| mask & (1 << i) != 0)
                    .map(|i| {
                        format!(
                            "{} = {}",
                            self.task.fields[i],
                            if x & (1 << i) != 0 { "yes" } else { "no" }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .collect::<Vec<_>>()
            .join("\n  or ");
        format!("{prompt} {answer}\nThe teacher's replies suffice when\n  {conditions}")
    }

    fn report(&self) -> Value {
        let state = &self.state;
        let open = state.open();
        let answers = (0..16)
            .map(|x| (open & (1 << x) == 0).then_some(state.tables[0] & (1 << x) != 0))
            .collect::<Vec<_>>();
        let masks = (0..16)
            .map(|x| reasons(&state.tables, x))
            .collect::<Vec<_>>();
        json!({"next":self.next,"answers":answers,"masks":masks,"survivors":state.tables.len(),
        "local_survivors":state.local.len(),"reviews":self.count})
    }
}

pub(in crate::distill) fn run(file: &Path, index: Option<&str>) -> Result<()> {
    let input = fs::read(file).map_err(|e| e.to_string())?;
    let transcript = serde_json::from_slice(&input).map_err(|e| e.to_string())?;
    let reviewed = evaluate(transcript)?;
    if let Some(raw) = index {
        let x = raw
            .parse::<u64>()
            .ok()
            .filter(|&x| x < 16)
            .ok_or("expected an input number from 0 to 15")?;
        println!("{}", reviewed.apply(x));
    } else {
        println!("{}", reviewed.report());
    }
    Ok(())
}

/// The ranking prior never authorizes reuse. All unrestricted survivors
/// must agree, including on rows that were not direct observations.
pub(in crate::distill) fn complete(source: &Value) -> Result<(Lesson, u16)> {
    let transcript = serde_json::from_value(source.clone()).map_err(|e| e.to_string())?;
    let reviewed = evaluate(transcript)?;
    let [table] = reviewed.state.tables.as_slice() else {
        return Err("The parent review still has open settings.".into());
    };
    Ok((reviewed.task, *table))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Debug, Default)]
    struct Coverage {
        teachers: usize,
        questions: usize,
        newly_settled: usize,
        complete: usize,
    }

    fn walk(
        rows: &[(u64, bool)],
        state: ReviewState,
        depth: usize,
        seen: &mut [bool],
        scores: &mut [Coverage; 2],
        prior: bool,
    ) {
        if depth < BUDGET {
            if let Some(p) = state.ask(rows) {
                for &t in &state.tables {
                    let agrees = (0..16)
                        .filter(|x| (x ^ p.input) & u64::from(p.mask) == 0)
                        .all(|x| (t & (1 << x) != 0) == p.answer);
                    assert_eq!(agrees, p.holds(t));
                }
                for answer in [false, true] {
                    let branch = state.update(p, answer);
                    assert!(!branch.tables.is_empty() && branch.tables.len() < state.tables.len());
                    walk(rows, branch, depth + 1, seen, scores, prior);
                }
                return;
            }
        }
        let open = state.open();
        for x in 0..16 {
            let yes = state.tables.iter().filter(|&&t| t & (1 << x) != 0).count();
            assert_eq!(open & (1 << x) == 0, yes == 0 || yes == state.tables.len());
        }
        for &t in &state.tables {
            assert!(!std::mem::replace(&mut seen[t as usize], true));
            assert_eq!((t ^ state.tables[0]) & !open, 0);
            let outside = family().binary_search(&t).is_err();
            assert_eq!(state.local.contains(&t), prior && !outside);
            let s = &mut scores[usize::from(outside)];
            s.teachers += 1;
            s.questions += depth;
            s.newly_settled += 16 - BUDGET - open.count_ones() as usize;
            s.complete += usize::from(open == 0);
        }
    }

    fn measure(prior: bool) -> [Coverage; 2] {
        let mut scores = [Coverage::default(), Coverage::default()];
        let mut seen = vec![false; 65536];
        for code in 0u8..64 {
            let mut rows = Vec::new();
            for i in 0..BUDGET {
                let x = State::replay(&rows).unwrap().next.unwrap();
                rows.push((x, code & (1 << i) != 0));
            }
            let mut state = ReviewState::start(&rows).unwrap();
            if !prior {
                state.local.clear();
            }
            assert_eq!(state.tables.len(), 1024);
            walk(&rows, state, 0, &mut seen, &mut scores, prior);
        }
        assert!(seen.into_iter().all(|v| v));
        scores
    }

    #[test]
    fn unrestricted_review_checks_every_possible_teacher() {
        let scores = measure(true);
        let control = measure(false);
        assert_eq!(
            control
                .each_ref()
                .map(|s| [s.teachers, s.questions, s.newly_settled, s.complete]),
            [[678, 4060, 4916, 70], [64858, 388904, 218240, 256]]
        );
        println!("Without local ranking {control:?}");
        assert_eq!(
            scores
                .each_ref()
                .map(|s| [s.teachers, s.questions, s.newly_settled, s.complete]),
            [[678, 3848, 6176, 362], [64858, 388984, 196116, 340]]
        );
        println!("Review coverage {scores:?}");
    }
}

#[cfg(test)]
mod archive;
