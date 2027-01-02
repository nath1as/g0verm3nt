use serde::{Deserialize, Serialize};

use super::{Result, BUDGET, MENU, TEST};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Example {
    pub input: u64,
    pub answer: bool,
    pub requires: Vec<usize>,
}

pub(super) fn expand(examples: &[Example]) -> Result<Vec<(u64, bool)>> {
    if examples.len() != BUDGET {
        return Err(format!(
            "expected exactly {BUDGET} grounds, got {}",
            examples.len()
        ));
    }

    for (i, example) in examples.iter().enumerate() {
        if !MENU.contains(&example.input) {
            return Err(format!("ground {i} input {} is not in MENU", example.input));
        }
        if examples[..i]
            .iter()
            .any(|prior| prior.input == example.input)
        {
            return Err(format!("ground {i} repeats input {}", example.input));
        }
        for (j, &field) in example.requires.iter().enumerate() {
            if field >= 4 {
                return Err(format!("ground {i} has invalid field index {field}"));
            }
            if example.requires[..j].contains(&field) {
                return Err(format!("ground {i} repeats field index {field}"));
            }
        }
    }

    for input in 0..16 {
        let mut answer = None;
        for example in examples {
            if supports(example, input) {
                if answer.is_some_and(|prior| prior != example.answer) {
                    return Err(format!("contradictory grounds cover input {input}"));
                }
                answer = Some(example.answer);
            }
        }
    }

    let mut expanded = examples
        .iter()
        .map(|example| (example.input, example.answer))
        .collect::<Vec<_>>();
    let mut additional = MENU
        .iter()
        .copied()
        .filter(|input| !TEST.contains(input) && !examples.iter().any(|e| e.input == *input))
        .filter_map(|input| reason(examples, input).map(|(_, answer)| (input, answer)))
        .collect::<Vec<_>>();
    additional.sort_unstable_by_key(|row| row.0);
    expanded.extend(additional);
    Ok(expanded)
}

pub(super) fn reason(examples: &[Example], input: u64) -> Option<(usize, bool)> {
    if input >= 16 {
        return None;
    }
    examples
        .iter()
        .enumerate()
        .find(|(_, example)| supports(example, input))
        .map(|(index, example)| (index, example.answer))
}

fn supports(example: &Example, input: u64) -> bool {
    example
        .requires
        .iter()
        .all(|&field| ((example.input >> field) & 1) == ((input >> field) & 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grounds() -> Vec<Example> {
        MENU.iter()
            .take(BUDGET)
            .map(|&input| Example {
                input,
                answer: input & 1 != 0,
                requires: vec![0],
            })
            .collect()
    }

    #[test]
    fn expands_negative_and_positive_sufficient_reasons() {
        let examples = grounds();
        let expanded = expand(&examples).unwrap();
        assert_eq!(
            &expanded[..BUDGET],
            &examples
                .iter()
                .map(|e| (e.input, e.answer))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            &expanded[BUDGET..],
            &[(4, false), (6, false), (9, true), (11, true)]
        );
    }

    #[test]
    fn rejects_contradiction_on_unobserved_assignment() {
        let mut examples = grounds();
        for example in &mut examples {
            example.requires = vec![0, 1, 2, 3];
        }
        examples[0].requires = vec![1, 2, 3];
        examples[0].answer = false;
        examples[2].requires = vec![0, 2, 3];
        assert_eq!(
            expand(&examples).unwrap_err(),
            "contradictory grounds cover input 1"
        );
    }

    #[test]
    fn narrow_reasons_leave_new_cases_open_and_reject_duplicate_inputs() {
        let mut examples = grounds();
        for example in &mut examples {
            example.requires = vec![0, 1, 2, 3];
        }
        assert_eq!(expand(&examples).unwrap().len(), BUDGET);
        assert!(reason(&examples, 1).is_none());
        examples[1] = examples[0].clone();
        assert!(expand(&examples).is_err());
        examples[1].input = TEST[0];
        assert!(expand(&examples).is_err());
        examples[1].input = MENU[1];
        examples[1].requires = vec![4];
        assert!(expand(&examples).is_err());
        examples[1].requires = vec![1, 1];
        assert!(expand(&examples).is_err());
    }

    #[test]
    fn never_expands_held_out_rows() {
        let examples = grounds();
        let expanded = expand(&examples).unwrap();
        assert!(TEST
            .iter()
            .all(|test| !expanded.iter().any(|(input, _)| input == test)));
    }

    #[test]
    fn reason_returns_first_support_and_rejects_outside_domain() {
        let mut examples = grounds();
        examples[0].requires.clear();
        examples[0].answer = true;
        assert_eq!(reason(&examples, 15), Some((0, true)));
        assert_eq!(reason(&examples, 16), None);
    }
}
