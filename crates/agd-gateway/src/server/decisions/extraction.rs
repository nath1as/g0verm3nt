//! Translate a whole independent-record question into one Aessence threshold.
//! The client opts into record independence. No free-form history is shortened.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Chat {
    model: String,
    messages: [Message; 1],
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    temperature: f64,
    n: Option<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    role: String,
    content: String,
}

struct Plan {
    request: Request,
    // Preserve multiplicity when equal records share one observation.
    positions: Vec<&'static str>,
    criterion: String,
    weights: Vec<usize>,
    needed: usize,
}

// Lexical order must agree with the order used for multiplicities and masks.
const NAMES: [&str; ThresholdPolicy::MAX_VOTES] = [
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s",
    "t", "u", "v", "w", "x", "y", "z", "z1", "z2", "z3", "z4", "z5", "z6",
];
const NOUNS: &[&str] = &[
    "review", "ticket", "email", "message", "comment", "record", "document", "report", "item",
    "order", "invoice", "request", "post", "note",
];

// Keep relational questions such as "are all these reviews identical?"
// on the ordinary path. The whole predicate has to fit, not just a keyword.
fn supported(is: bool, predicate: &str) -> bool {
    if is {
        return matches!(
            predicate,
            "urgent"
                | "positive"
                | "negative"
                | "neutral"
                | "overdue"
                | "spam"
                | "critical"
                | "resolved"
                | "unresolved"
                | "approved"
                | "rejected"
                | "paid"
                | "unpaid"
                | "refundable"
                | "actionable"
                | "late"
                | "damaged"
        );
    }
    if predicate.starts_with("contain the exact text ") {
        return true;
    }
    let Some((verb, object)) = predicate.split_once(' ') else {
        return false;
    };
    matches!(
        verb,
        "mention" | "report" | "request" | "recommend" | "describe"
    ) && !object.starts_with(' ')
        && object
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '\''))
        && !object.split_whitespace().any(|word| {
            matches!(
                word.to_ascii_lowercase().as_str(),
                "other"
                    | "another"
                    | "each"
                    | "same"
                    | "both"
                    | "above"
                    | "below"
                    | "previous"
                    | "following"
                    | "these"
                    | "those"
                    | "than"
                    | "explain"
                    | "answer"
            )
        })
}

// Both branches refer to the same remaining observations. No additional
// questions are introduced by compiling a count to nested conditionals.
fn threshold(weights: &[usize], first: usize, needed: usize) -> String {
    if needed == 0 {
        return "Bool(true)".into();
    }
    if weights.iter().sum::<usize>() < needed {
        return "Bool(false)".into();
    }
    let name = NAMES[first];
    if weights.len() == 1 {
        return name.into();
    }
    let yes = threshold(&weights[1..], first + 1, needed.saturating_sub(weights[0]));
    let no = threshold(&weights[1..], first + 1, needed);
    format!("{name}?{yes}:{no}")
}

fn question(line: &str, count: usize) -> Option<(&str, bool, &str, usize)> {
    let (verb, rest) = line.strip_suffix('?')?.split_once(' ')?;
    let (singular, is) = match verb {
        "Is" => (true, true),
        "Are" => (false, true),
        "Does" => (true, false),
        "Do" => (false, false),
        _ => return None,
    };
    let (body, needed, plural) = if singular {
        if let Some(body) = rest.strip_prefix("this ") {
            if count != 1 {
                return None;
            }
            (body, 1, false)
        } else if let Some(body) = rest.strip_prefix("each of these ") {
            (body, count, true)
        } else {
            (rest.strip_prefix("any of these ")?, 1, true)
        }
    } else if let Some(body) = rest.strip_prefix("any of these ") {
        (body, 1, true)
    } else if let Some(body) = rest
        .strip_prefix("all of these ")
        .or_else(|| rest.strip_prefix("all these "))
    {
        (body, count, true)
    } else {
        let (number, body) = rest.strip_prefix("at least ")?.split_once(" of these ")?;
        if !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        (body, number.parse::<usize>().ok()?, true)
    };
    let (noun, predicate) = body.split_once(' ')?;
    let noun = if plural {
        noun.strip_suffix('s')?
    } else {
        noun
    };
    if !NOUNS.contains(&noun)
        || predicate.is_empty()
        || predicate.trim() != predicate
        || !supported(is, predicate)
    {
        return None;
    }
    Some((noun, is, predicate, needed))
}

fn extract(req: &HttpRequest, model: &str, preview: bool) -> Option<Plan> {
    if req.body.len() > 65536
        || req.headers.keys().any(|k| {
            k.starts_with("x-agd-")
                && !matches!(
                    k.as_str(),
                    "x-agd-concepts"
                        | "x-agd-zk-cache"
                        | "x-agd-session-key"
                        | "x-agd-max-usd"
                        | "x-agd-concept-batch"
                        | "x-agd-concept-order"
                )
        })
    {
        return None;
    }
    let chat: Chat = serde_json::from_slice(&req.body).ok()?;
    let [msg] = chat.messages;
    if msg.role != "user"
        || chat.model != model
        || chat.stream
        || chat.temperature != 0.0
        || chat.n.unwrap_or(1) != 1
    {
        return None;
    }
    let mut lines = msg.content.lines();
    let line = lines.next()?;
    let rows: Vec<_> = lines
        .skip_while(|s| s.is_empty())
        .take(NAMES.len() + 1)
        .collect();
    if !(1..=NAMES.len()).contains(&rows.len()) {
        return None;
    }
    let (noun, is, predicate, needed) = question(line, rows.len())?;
    let criterion = if is {
        format!("Is this {noun} {predicate}?")
    } else {
        format!("Does this {noun} {predicate}?")
    };
    if criterion.len() > 256 {
        return None;
    }
    let literal = if !is && predicate.starts_with("contain the exact text ") {
        let quoted = predicate.strip_prefix("contain the exact text ")?;
        let needle = quoted.strip_prefix('"')?.strip_suffix('"')?;
        if needle.is_empty() || needle.contains(['"', '\\']) {
            return None;
        }
        Some(needle)
    } else {
        None
    };

    let mut positions = Vec::new();
    let mut records = Vec::new();
    let mut weights = Vec::new();
    for row in &rows {
        let text = row
            .strip_prefix("- ")
            .or_else(|| row.strip_prefix("* "))
            .or_else(|| (rows.len() == 1).then_some(*row))?;
        if text.trim().is_empty() {
            return None;
        }
        let i = records.iter().position(|&s| s == text).unwrap_or_else(|| {
            records.push(text);
            weights.push(0);
            records.len() - 1
        });
        weights[i] += 1;
        positions.push(NAMES[i]);
    }
    let mut inputs = BTreeMap::new();
    let mut allow_provider = Vec::new();
    for (i, text) in records.iter().enumerate() {
        let input = if let Some(needle) = literal {
            Input::Known(text.contains(needle))
        } else {
            if !preview {
                allow_provider.push(NAMES[i].to_owned());
            }
            Input::Ask(Probe {
                source: noun.into(),
                revision: "verbatim-v1".into(),
                criterion: criterion.clone(),
                text: (*text).into(),
            })
        };
        inputs.insert(NAMES[i].to_owned(), input);
    }
    // Keep the original small-expression preview. Larger questions go
    // straight to the count solver, without expanding an expression tree.
    let goals = if rows.len() <= 6 {
        BTreeMap::from([("answer".into(), threshold(&weights, 0, needed))])
    } else {
        BTreeMap::new()
    };
    Some(Plan {
        request: Request {
            scope: "chat".into(),
            subject: "independent records".into(),
            model: chat.model,
            allow_provider,
            inputs,
            goals,
        },
        positions,
        criterion,
        weights,
        needed,
    })
}

type Reply = (Vec<(&'static str, String)>, Vec<u8>);

pub(in super::super) async fn chat(
    state: &GatewayState,
    tenant: &str,
    req: &HttpRequest,
) -> Option<Result<Reply, Failure>> {
    let mode = req.headers.get("x-agd-concepts")?.as_str();
    if !matches!(mode, "auto" | "only" | "preview") {
        return Some(Err((400, "invalid X-Agd-Concepts mode")));
    }
    let preview = mode == "preview";
    if let Some(order) = req.headers.get("x-agd-concept-order") {
        if order != "learned" {
            return Some(Err((400, "invalid X-Agd-Concept-Order")));
        }
        if !header_bool(&req.headers, "x-agd-zk-cache")
            || req
                .headers
                .get("x-agd-session-key")
                .is_none_or(|key| key.len() < 16)
        {
            return Some(Err((400, "learned order requires a private cache session")));
        }
    }
    let batch = match req.headers.get("x-agd-concept-batch").map(String::as_str) {
        None => Batch::Fixed(NAMES.len()),
        Some("adaptive") if req.headers.contains_key("x-agd-concept-order") => Batch::Adaptive,
        Some("adaptive") => return Some(Err((400, "adaptive batch requires learned order"))),
        Some(s) => match s.parse::<usize>() {
            Ok(n) if (1..=NAMES.len()).contains(&n) => Batch::Fixed(n),
            _ => return Some(Err((400, "invalid X-Agd-Concept-Batch size"))),
        },
    };
    let Some(plan) = extract(req, &state.upstream_openai.default_model, preview) else {
        return (mode != "auto").then_some(Err((400, "unsupported independent-record question")));
    };
    Some(execute(state, tenant, req, plan, preview, batch).await)
}

async fn execute(
    state: &GatewayState,
    tenant: &str,
    req: &HttpRequest,
    plan: Plan,
    preview: bool,
    batch: Batch,
) -> Result<Reply, Failure> {
    let Plan {
        request,
        positions,
        criterion,
        weights,
        needed,
    } = plan;
    let expression = request.goals.get("answer").cloned();
    let mut receipt = evaluate(
        state,
        tenant,
        &req.headers,
        request,
        Origin::IndependentRecords {
            preview,
            weights: &weights,
            needed,
            batch,
        },
    )
    .await?;
    let receipt_calls = receipt["calls"].as_u64().unwrap_or(0);
    let reordered = receipt["reordered"].as_bool().unwrap_or(false);
    let sent = receipt["sent"].as_array().unwrap().len();
    let reused = receipt["reused"].as_array().unwrap().len();
    let model = &state.upstream_openai.default_model;
    let body = if preview {
        receipt["positions"] = json!(positions);
        receipt["criterion"] = json!(criterion);
        receipt["expression"] = json!(expression);
        receipt["threshold"] = json!({"needed":needed, "weights":weights});
        receipt
    } else {
        let content = match receipt["goals"]["answer"]["value"].as_bool() {
            Some(true) => "Yes",
            Some(false) => "No",
            None => "Unknown",
        };
        let usage = &receipt["usage"];
        let seq = state.job_seq.fetch_add(1, Ordering::Relaxed);
        let id = format!("chatcmpl-agd-{}-{seq}", now_unix_secs());
        let mut completion = crate::openai_proxy::build_openai_completion_json(
            &id,
            model,
            content,
            usage["prompt_tokens"].as_u64().unwrap_or(0),
            usage["completion_tokens"].as_u64().unwrap_or(0),
            "stop",
        );
        completion["usage"]["prompt_tokens_details"] =
            json!({"cached_tokens":usage["cached_prompt_tokens"].as_u64().unwrap_or(0)});
        if let Some(tokens) = usage["reasoning_tokens"].as_u64() {
            completion["usage"]["completion_tokens_details"] = json!({"reasoning_tokens":tokens});
        }
        if receipt_calls > 0 {
            completion["usage"]["totals_reported"] = usage["totals_reported"].clone();
            completion["usage"]["cache_reported"] = usage["cache_reported"].clone();
        }
        completion
    };
    let headers = vec![
        ("Cache-Control", "no-store".into()),
        ("X-Agd-Zdr", state.privacy_policy.zdr_header_value().into()),
        (
            "X-Agd-Training",
            state.privacy_policy.training_header_value().into(),
        ),
        ("X-Agd-Route", "aessence-concepts".into()),
        ("X-Agd-Concepts-Sent", sent.to_string()),
        ("X-Agd-Concepts-Reused", reused.to_string()),
        ("X-Agd-Concepts-Calls", receipt_calls.to_string()),
        ("X-Agd-Concepts-Reordered", reordered.to_string()),
        ("X-Agd-Zero-Token-Hit", (sent == 0 && !preview).to_string()),
    ];
    Ok((
        headers,
        serde_json::to_vec(&body).map_err(|_| (500, "decision serialization failed"))?,
    ))
}

#[test]
fn decision_thresholds_match_counting_and_minimal_reads() {
    // All ordered multiplicities of up to six records, including duplicates.
    for count in 1usize..=6 {
        for cuts in 0..(1usize << (count - 1)) {
            let mut weights = vec![1];
            for i in 0..count - 1 {
                if cuts & (1 << i) != 0 {
                    weights.push(1);
                } else {
                    *weights.last_mut().unwrap() += 1;
                }
            }
            let n = weights.len();
            for needed in 0..=count + 1 {
                let expr = threshold(&weights, 0, needed);
                let policy = BooleanPolicy::compile(&NAMES[..n], &[&expr])
                    .unwrap_or_else(|e| panic!("{expr}: {e}"));
                for code in 0..3usize.pow(n as u32) {
                    let mut yes = 0;
                    let mut open = 0;
                    let mut facts = Vec::new();
                    for (i, &weight) in weights.iter().enumerate() {
                        match code / 3usize.pow(i as u32) % 3 {
                            0 => open += weight,
                            1 => facts.push((i, false)),
                            _ => {
                                facts.push((i, true));
                                yes += weight;
                            }
                        }
                    }
                    let expected = if yes >= needed {
                        Some(true)
                    } else if yes + open < needed {
                        Some(false)
                    } else {
                        None
                    };
                    let got = policy.goals()[0]
                        .condition(&facts)
                        .unwrap()
                        .map(|c| c.value());
                    assert_eq!(got, expected);
                    assert_eq!(
                        policy.residual(&facts).unwrap().is_empty(),
                        expected.is_some()
                    );
                }
            }
        }
    }
}
