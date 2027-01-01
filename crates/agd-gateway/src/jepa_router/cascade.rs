//! Compile the finite cost gate once. Store only answers to hypothetical
//! feature combinations. Neither prompts nor provider observations are cached.
use super::{RequestFeatures, RoutingRegime};
use aessence::{
    Bounds,
    promises::{
        Runtime,
        lambda::{HostInputRef, InputType, Program, VmScratch, VmVal},
    },
    surface::Env,
};
use std::sync::OnceLock;

const SOURCE: &str = include_str!("cascade.aesp");
const INPUTS: [&str; 10] = [
    "draft",
    "hasLog",
    "manySnippets",
    "warning",
    "belowHard",
    "wideOutput",
    "wideInput",
    "prior",
    "largePrompt",
    "longPrompt",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    Standard,
    Fast,
    Predict,
}

// Seven cheap facts, then two possible histories and three size bands.
// Below 2k, 2k..3k and at least 3k are the only realizable bands.
type Rows = [[Action; 3]; 2];
type Table = [Rows; 128];

fn compile(source: &str) -> Result<Table, String> {
    let program = Program::parse_with_inputs(&INPUTS.map(|name| (name, InputType::Bool)), source)?;
    let vm = program.compile_register_vm("decision")?;
    let order = vm
        .input_names
        .iter()
        .map(|name| {
            INPUTS
                .iter()
                .position(|&n| n == name)
                .ok_or("unexpected cascade input")
        })
        .collect::<Result<Vec<_>, _>>()?;
    let env = Env::new();
    let mut rt = Runtime::new(&env, Bounds::new(100, 8));
    let mut scratch = VmScratch::new();
    let mut inputs = vec![HostInputRef::Bool(false); order.len()];
    let mut table = [[[Action::Standard; 3]; 2]; 128];
    for (mask, rows) in table.iter_mut().enumerate() {
        for (prior, row) in rows.iter_mut().enumerate() {
            for (band, action) in row.iter_mut().enumerate() {
                let bits = mask
                    | (prior << 7)
                    | (usize::from(band >= 1) << 8)
                    | (usize::from(band >= 2) << 9);
                for (value, bit) in inputs.iter_mut().zip(&order) {
                    *value = HostInputRef::Bool(bits & (1 << bit) != 0);
                }
                *action = match vm.eval_aesp_ref(&inputs, &mut rt, &mut scratch)? {
                    VmVal::Int(0) => Action::Standard,
                    VmVal::Int(1) => Action::Fast,
                    VmVal::Int(2) => Action::Predict,
                    _ => return Err("unsettled or invalid cascade action".into()),
                };
                if !scratch.trace.is_empty() {
                    return Err("cascade policy requested an observation".into());
                }
            }
        }
    }
    Ok(table)
}

fn resolve(
    rows: &Rows,
    prior: impl FnOnce() -> bool,
    size: impl FnOnce() -> u64,
    predict: impl FnOnce(u64) -> bool,
) -> bool {
    // Ask only about distinctions that can still change this answer.
    let row = rows[usize::from(rows[0] != rows[1] && prior())];
    let (action, tokens) = if row == [row[0]; 3] && row[0] != Action::Predict {
        (row[0], 0)
    } else {
        let n = size();
        (row[usize::from(n >= 2000) + usize::from(n >= 3000)], n)
    };
    match action {
        Action::Standard => false,
        Action::Fast => true,
        Action::Predict => predict(tokens),
    }
}

pub(super) fn decide(
    regime: RoutingRegime,
    f: &RequestFeatures,
    wide_output: bool,
    wide_input: bool,
    prior: impl FnOnce() -> bool,
    size: impl FnOnce() -> u64,
    predict: impl FnOnce(u64) -> bool,
) -> bool {
    static TABLE: OnceLock<Result<Table, String>> = OnceLock::new();
    let Ok(table) = TABLE.get_or_init(|| {
        let compiled = compile(SOURCE);
        if let Err(error) = &compiled {
            tracing::error!(%error, "Aessence cascade unavailable, declining speculation");
        }
        compiled
    }) else {
        return false;
    };
    let facts = [
        regime == RoutingRegime::SpeculativeDraft,
        f.has_log_or_traceback,
        f.code_snippet_count >= 3,
        f.error_severity >= 0.5,
        f.error_severity < 1.0,
        wide_output,
        wide_input,
    ];
    let mask = facts
        .into_iter()
        .rev()
        .fold(0, |mask, b| mask * 2 + usize::from(b));
    resolve(&table[mask], prior, size, predict)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    // Independent reproduction of the old hard gates, with a symbolic
    // prediction for the one branch that depends on the tiny model.
    fn reference(mask: usize, prior: bool, size: u64) -> Action {
        let bit = |b: usize| mask & (1usize << b) != 0;
        let draft = bit(0);
        let log = bit(1);
        let many = bit(2);
        let allow_first = !prior && bit(5) && bit(4);
        if draft && ((log && many) || (prior && size >= 3000) || (bit(3) && !allow_first)) {
            return Action::Standard;
        }
        if bit(5) || bit(6) {
            return Action::Fast;
        }
        if prior || log || many || size >= 2000 {
            return Action::Standard;
        }
        if draft { Action::Predict } else { Action::Fast }
    }

    #[test]
    fn all_rows_boundaries_and_discarded_observations() -> Result<(), String> {
        let table = compile(SOURCE)?;
        let mut counts = [0; 4];
        for (mask, rows) in table.iter().enumerate() {
            for prior in [false, true] {
                for size in [0, 1999, 2000, 2999, 3000, u64::MAX] {
                    let expected = reference(mask, prior, size);
                    for prediction in [false, true] {
                        let history = Cell::new(false);
                        let measure = Cell::new(false);
                        let model = Cell::new(false);
                        let fast = resolve(
                            rows,
                            || {
                                history.set(true);
                                prior
                            },
                            || {
                                measure.set(true);
                                size
                            },
                            |n| {
                                assert_eq!(n, size);
                                model.set(true);
                                prediction
                            },
                        );
                        assert_eq!(
                            fast,
                            expected == Action::Fast || (expected == Action::Predict && prediction)
                        );
                        assert_eq!(model.get(), expected == Action::Predict);
                        for possible_prior in [false, true] {
                            for possible_size in [0, 2000, 3000] {
                                let band = |n: u64| (n >= 2000, n >= 3000);
                                if (history.get() && possible_prior != prior)
                                    || (measure.get() && band(possible_size) != band(size))
                                {
                                    continue;
                                }
                                assert_eq!(
                                    reference(mask, possible_prior, possible_size),
                                    expected
                                );
                            }
                        }
                        counts[0] += 1;
                        counts[1] += usize::from(history.get());
                        counts[2] += usize::from(measure.get());
                        counts[3] += usize::from(model.get());
                    }
                }
            }
        }
        assert_eq!(counts, [3072, 720, 288, 8]);
        Ok(())
    }

    #[test]
    fn gate_rejects_bad_codes_and_world_reads() {
        assert!(compile("decision = Int(3)").is_err());
        assert!(compile("decision = home is ready ? Int(1) : Int(0)").is_err());
    }

    #[test]
    fn real_host_inputs_preserve_boundaries_and_lazy_tiny_advice() {
        for mask in 0..32usize {
            let regime = if mask & 1 != 0 {
                RoutingRegime::SpeculativeDraft
            } else {
                RoutingRegime::PureFast
            };
            for severity in [0.0, 0.49, 0.5, 0.99, 1.0, f32::NAN] {
                let f = RequestFeatures {
                    has_log_or_traceback: mask & 2 != 0,
                    code_snippet_count: if mask & 4 != 0 { 3 } else { 2 },
                    error_severity: severity,
                    ..Default::default()
                };
                let index = (mask & 7)
                    | ((mask & 24) << 2)
                    | (usize::from(severity >= 0.5) << 3)
                    | (usize::from(severity < 1.0) << 4);
                for prior in [false, true] {
                    for n in [1999, 2000, 2999, 3000] {
                        let expected = reference(index, prior, n);
                        let called = Cell::new(false);
                        let actual = decide(
                            regime,
                            &f,
                            mask & 8 != 0,
                            mask & 16 != 0,
                            || prior,
                            || n,
                            |tokens| {
                                called.set(true);
                                assert_eq!(tokens, n);
                                false
                            },
                        );
                        assert_eq!(called.get(), expected == Action::Predict);
                        assert_eq!(actual, expected == Action::Fast);
                    }
                }
            }
        }
    }

    #[test]
    fn replay_price_probes_on_synthetic_api_requests() {
        use crate::jepa_router::{cascade_with_probes, cascade_worth_speculating, route_snapshot};
        use crate::{api_limits_v11::has_real_assistant_turn, openai_proxy::UsageDialect};
        use serde_json::json;
        let mut totals = [0usize; 5];
        for (dialect, key) in [
            (UsageDialect::Anthropic, "messages"),
            (UsageDialect::OpenAiResponses, "input"),
        ] {
            for prior in [false, true] {
                for len in [0, 100, 4096, 8100, 11900, 16000] {
                    let mut messages =
                        vec![json!({"role":"user","content":"Summarize this document."})];
                    if prior {
                        messages.push(json!({"role":"assistant","content":"Please send it."}));
                    }
                    messages.push(json!({"role":"user","content":"z".repeat(len)}));
                    let request = json!({key:messages,"model":"auto"});
                    let (features, route) = route_snapshot(&request, None, None);
                    assert!(route.use_fast);
                    let bytes = request.to_string().len();
                    assert_eq!(has_real_assistant_turn(&request, dialect), prior);
                    for standard in ["deepseek-chat", "opus"] {
                        let eager = cascade_worth_speculating(
                            standard,
                            "glm-5.3-flash",
                            route.regime,
                            &features,
                            prior,
                            (bytes / 4) as u64,
                        );
                        let mut history = false;
                        let mut measure = false;
                        let lazy = cascade_with_probes(
                            standard,
                            "glm-5.3-flash",
                            route.regime,
                            &features,
                            || {
                                history = true;
                                has_real_assistant_turn(&request, dialect)
                            },
                            || {
                                measure = true;
                                (request.to_string().len() / 4) as u64
                            },
                        );
                        assert_eq!(eager, lazy);
                        totals[0] += 1;
                        totals[1] += usize::from(history);
                        totals[2] += usize::from(measure);
                        totals[3] += bytes;
                        totals[4] += usize::from(measure) * bytes;
                    }
                }
            }
        }
        eprintln!("cases, history, size, eager bytes, demanded bytes = {totals:?}");
        assert_eq!(totals[0], 48);
        assert!(totals[1] < totals[0] && totals[2] < totals[0] && totals[4] < totals[3]);
    }
}
