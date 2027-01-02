//! Compare a raw-prompt adapter with one given reviewed concept answers.
use crate::distill::{adapt, Lesson, Mode, Result, Server, TEST};
use serde_json::{json, Value};
use std::path::Path;

const ROWS: usize = TEST.len();

/// Construct a prompt with the raw observations followed by explicit concept
/// answers. A feature's u16 is its truth table over the sixteen inputs.
pub(super) fn prompt(task: &Lesson, features: &[(String, u16)], x: u64) -> String {
    variant_prompt(task, features, x, false, false)
}

pub(super) fn fit(
    task: &Lesson,
    features: &[(String, u16)],
    rows: &[(u64, bool)],
    out: &Path,
) -> Result<Value> {
    if rows.len() != ROWS || rows.iter().any(|&(x, _)| x >= 16) {
        return Err("paired distillation requires exactly six valid observed rows".into());
    }
    if features
        .iter()
        .any(|(q, _)| q.trim().is_empty() || q.chars().any(char::is_control))
    {
        return Err("reviewed concept questions must be nonempty plain text".into());
    }

    let raw = std::array::from_fn(|x| task.prompt(x as u64));
    let featured = std::array::from_fn(|x| prompt(task, features, x as u64));
    let (raw_base, raw_edited) = adapt::distill_binary(&raw, rows, &out.join("raw.gguf"))?;
    let (featured_base, featured_edited) =
        adapt::distill_binary(&featured, rows, &out.join("featured.gguf"))?;

    // Run each adapter and all six prompts before starting the next server.
    let raw_variants = replay_variants(&out.join("raw.gguf"), task, &[])?;
    let featured_variants = replay_variants(&out.join("featured.gguf"), task, features)?;
    Ok(json!({
        "raw": {
            "base": raw_base,
            "edited": raw_edited,
            "reversed": raw_variants.0,
            "truth_words": raw_variants.1,
        },
        "featured": {
            "base": featured_base,
            "edited": featured_edited,
            "reversed": featured_variants.0,
            "truth_words": featured_variants.1,
        }
    }))
}

fn replay_variants(
    adapter: &Path,
    task: &Lesson,
    features: &[(String, u16)],
) -> Result<([bool; ROWS], [bool; ROWS])> {
    let server = Server::start(Mode::Adapted(adapter))?;
    let mut reversed = [false; ROWS];
    let mut truth_words = [false; ROWS];
    for (index, &x) in TEST.iter().enumerate() {
        reversed[index] = adapt::predict_binary(
            &server,
            &variant_prompt(task, features, x, true, false),
            1.0,
        )?;
        truth_words[index] = adapt::predict_binary(
            &server,
            &variant_prompt(task, features, x, false, true),
            1.0,
        )?;
    }
    Ok((reversed, truth_words))
}

fn variant_prompt(
    task: &Lesson,
    features: &[(String, u16)],
    x: u64,
    reverse: bool,
    truth_words: bool,
) -> String {
    let values = if truth_words {
        ["False", "True"]
    } else {
        ["No", "Yes"]
    };
    let mut fields: Vec<(&str, bool)> = task
        .fields
        .iter()
        .enumerate()
        .map(|(i, name)| (name.as_str(), (x >> i) & 1 != 0))
        .collect();
    fields.extend(
        features
            .iter()
            .map(|(question, table)| (question.as_str(), (table >> x) & 1 != 0)),
    );
    if reverse {
        fields.reverse();
    }
    let mut result = format!("{}\n", task.question);
    for (name, value) in fields {
        result.push_str(&format!("{}: {}\n", name, values[value as usize]));
    }
    result.push_str("Answer:");
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task() -> Lesson {
        Lesson {
            question: "Proceed?".into(),
            fields: [
                "Ready".into(),
                "Safe".into(),
                "Known".into(),
                "Allowed".into(),
            ],
            teacher_context: String::new(),
        }
    }

    #[test]
    fn prompt_places_reviewed_answers_after_raw_fields() {
        let prompt = prompt(&task(), &[("Has approval".into(), 1 << 2)], 3);
        assert_eq!(
            prompt,
            "Proceed?\nReady: Yes\nSafe: Yes\nKnown: No\nAllowed: No\nHas approval: No\nAnswer:"
        );
    }

    #[test]
    fn raw_control_uses_no_reviewed_attributes() {
        for x in 0..16 {
            assert_eq!(prompt(&task(), &[], x), task().prompt(x));
            assert_eq!(
                variant_prompt(&task(), &[], x, true, false),
                task().render(x, [3, 2, 1, 0], ["No", "Yes"])
            );
        }
    }

    #[test]
    fn variants_reverse_fields_and_change_only_answer_words() {
        let featured = [("Approved".into(), 1u16 << 2)];
        assert_eq!(
            variant_prompt(&task(), &featured, 3, true, false),
            "Proceed?\nApproved: No\nAllowed: No\nKnown: No\nSafe: Yes\nReady: Yes\nAnswer:"
        );
        assert_eq!(
            variant_prompt(&task(), &featured, 3, false, true),
            "Proceed?\nReady: True\nSafe: True\nKnown: False\nAllowed: False\nApproved: False\nAnswer:"
        );
    }
}
