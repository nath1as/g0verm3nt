use super::{fit, gguf, tokens, Mode, Result, Server};
use serde_json::json;
use std::path::Path;

const YES: &str = " Yes";
const NO: &str = " No";
const GRAMMAR: &str = "root ::= \" Yes\" | \" No\"";

fn hidden_last(server: &Server, prompt: &str) -> Result<Vec<f32>> {
    let ids = tokens(server, prompt)?;
    if ids.is_empty() {
        return Err("empty binary prompt".into());
    }
    let mut data = server.post("embeddings", json!({"content":ids}))?;
    let rows: Vec<Vec<f32>> =
        serde_json::from_value(data[0]["embedding"].take()).map_err(|e| e.to_string())?;
    if rows.len() != ids.len() {
        return Err("missing prompt hidden states".into());
    }
    let last = rows.last().ok_or("missing final prompt hidden state")?;
    if last.is_empty() || last.iter().any(|v| !v.is_finite()) {
        return Err("invalid final prompt hidden state".into());
    }
    Ok(last.clone())
}

fn parse_binary_reply(text: &str) -> Result<bool> {
    match text {
        YES => Ok(true),
        NO => Ok(false),
        _ => Err("malformed binary completion".into()),
    }
}

/// Distill supervised binary labels into an output projection adapter, then
/// replay every prompt with the adapter disabled and enabled.
pub(crate) fn distill_binary(
    prompts: &[String; 16],
    training: &[(u64, bool)],
    adapter_path: &Path,
) -> Result<([bool; 16], [bool; 16])> {
    validate_rows(training)?;
    if prompts
        .iter()
        .any(|p| !p.trim_end().ends_with("Answer:") || p.trim().is_empty())
    {
        return Err("binary prompts must be nonempty and end in Answer:".into());
    }

    let features = Server::start(Mode::Features)?;
    let vocab = features.vocab()?;
    let yes = tokens(&features, YES)?;
    let no = tokens(&features, NO)?;
    if yes.len() != 1 || no.len() != 1 || yes[0] == no[0] {
        return Err("binary labels must each be one distinct token".into());
    }
    let mut hidden = Vec::with_capacity(training.len());
    let mut targets = Vec::with_capacity(training.len());
    for &(index, label) in training {
        hidden.push(hidden_last(&features, &prompts[index as usize])?);
        targets.push(if label { yes[0] } else { no[0] });
    }
    drop(features);

    let (a, b) = fit::fit(&hidden, &targets, 24.0)?;
    gguf::write(adapter_path, &a, &b, vocab)?;

    let edited = Server::start(Mode::Adapted(adapter_path))?;
    let mut base_predictions = [false; 16];
    let mut edited_predictions = [false; 16];
    for (i, prompt) in prompts.iter().enumerate() {
        base_predictions[i] = predict_binary(&edited, prompt, 0.0)?;
        edited_predictions[i] = predict_binary(&edited, prompt, 1.0)?;
    }
    Ok((base_predictions, edited_predictions))
}

fn validate_rows(training: &[(u64, bool)]) -> Result<()> {
    if training.is_empty() || training.len() > 16 {
        return Err("binary training needs 1 to 16 rows".into());
    }
    let mut seen = [false; 16];
    for &(index, _) in training {
        let index = usize::try_from(index).map_err(|_| "binary row index overflow")?;
        if index >= seen.len() || std::mem::replace(&mut seen[index], true) {
            return Err("binary training row index is invalid or duplicated".into());
        }
    }
    Ok(())
}

/// Classify one plain completion prompt using a one-token binary grammar.
pub(crate) fn predict_binary(server: &Server, prompt: &str, scale: f32) -> Result<bool> {
    if !scale.is_finite() || prompt.trim().is_empty() {
        return Err("invalid binary prediction input".into());
    }
    let data = server.post(
        "completion",
        json!({
            "prompt":prompt,
            "temperature":0.0,
            "n_predict":1,
            "cache_prompt":false,
            "grammar":GRAMMAR,
            "lora":[{"id":0,"scale":scale}]
        }),
    )?;
    let content = data["content"]
        .as_str()
        .ok_or("missing binary completion")?;
    parse_binary_reply(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_training_row_indices() {
        assert!(validate_rows(&[]).is_err());
        assert!(validate_rows(&[(16, true)]).is_err());
        assert!(validate_rows(&[(2, true), (2, false)]).is_err());
        assert!(validate_rows(&[(0, true), (15, false)]).is_ok());
    }

    #[test]
    fn rejects_malformed_binary_replies() {
        assert!(parse_binary_reply(" Yes").unwrap());
        assert!(!parse_binary_reply(" No").unwrap());
        for malformed in ["Yes", " No\n", " Yes indeed", "", "  Yes"] {
            assert!(parse_binary_reply(malformed).is_err(), "{malformed:?}");
        }
    }
}
