//! The apperception interface (ARCHITECTURE 11.2), pure parts: the typed [`Question`] with a
//! closed set of answers, how rules, a responder's raw answer and the fallback are combined
//! ([`resolve`]), and the shape of the decision record.
//!
//! The asking itself (a responder under a deadline) is async and lives in
//! `agd_runtime::apperception`. Nothing here does I/O.
//!
//! Rules it keeps:
//! * rules answer first; a responder (a small model) is only consulted when the rules'
//!   confidence is below [`Question::sure_at_bps`];
//! * the fallback is always the cautious choice ([`Question::cautious`]);
//! * doubt goes up: where a question defines an order of caution
//!   ([`Question::caution_rank`]), a low-confidence model answer never lowers caution.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Question kind of the per-turn routing decision.
pub const KIND_ROUTE: &str = "route";
/// Question kind of "is this message really one of golem's commands in plain words".
pub const KIND_IS_COMMAND: &str = "is_command";

/// Why the cautious choice was used instead of an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackReason {
    /// The rules were unsure and there was no responder to ask.
    NoResponder,
    /// The responder did not answer within the deadline.
    DeadlineMissed,
    /// The responder failed (transport, provider error).
    ResponderError,
    /// The responder's answer was not one of the closed set.
    Malformed,
    /// The responder was unsure and its answer was less cautious than the rules' fallback.
    LowConfidence,
}

impl FallbackReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoResponder => "no_responder",
            Self::DeadlineMissed => "deadline_missed",
            Self::ResponderError => "responder_error",
            Self::Malformed => "malformed",
            Self::LowConfidence => "low_confidence",
        }
    }
}

/// Who gave the answer.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerBy {
    Rules,
    /// The responder, by its id (a model alias or name).
    Model(String),
    Fallback(FallbackReason),
}

impl AnswerBy {
    /// `rules`, `model` or `fallback`: the class the telemetry counts by.
    pub fn class(&self) -> &'static str {
        match self {
            Self::Rules => "rules",
            Self::Model(_) => "model",
            Self::Fallback(_) => "fallback",
        }
    }
}

/// The result of asking a [`Question`].
#[derive(Debug, Clone, PartialEq)]
pub struct Answer<C> {
    pub choice: C,
    /// Confidence in basis points (`0..=10_000`).
    pub confidence_bps: u16,
    pub by: AnswerBy,
    /// Wall-clock time from asking to answering, including the responder's.
    pub latency_ms: u64,
}

/// What the rules said, with how sure they are.
#[derive(Debug, Clone, PartialEq)]
pub struct RuleAnswer<C> {
    pub choice: C,
    pub confidence_bps: u16,
}

/// What a responder said, after parsing.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelAnswer<C> {
    pub choice: C,
    pub confidence_bps: u16,
}

/// What a responder is asked: a system text and a payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub system: String,
    pub user: String,
}

/// A typed question with a closed answer set.
pub trait Question: Send + Sync {
    /// One of the closed set of answers.
    type Choice: Clone + Send + Sync + std::fmt::Debug + PartialEq + Serialize;

    /// Stable name of the question kind (`route`, `is_command`).
    fn kind(&self) -> &'static str;

    /// The rules' answer is final at or above this confidence (basis points).
    fn sure_at_bps(&self) -> u16;

    /// The deterministic answer, free and instant.
    fn rules(&self) -> RuleAnswer<Self::Choice>;

    /// What to ask a responder when the rules are unsure. `None`: rules only.
    fn prompt(&self) -> Option<Prompt> {
        None
    }

    /// Read a responder's raw text. `None` when it is not one of the closed set.
    fn parse(
        &self,
        _raw: &str,
        _rules: &RuleAnswer<Self::Choice>,
    ) -> Option<ModelAnswer<Self::Choice>> {
        None
    }

    /// The cautious choice, used on timeout, a malformed answer, no responder or a failure.
    fn cautious(&self, rules: &RuleAnswer<Self::Choice>) -> Self::Choice;

    /// Order of caution: higher is more cautious. `None`: the question has no such order.
    fn caution_rank(&self, _choice: &Self::Choice) -> Option<u32> {
        None
    }

    /// Applied to whichever choice is returned (for `Route`, the epistemological gate).
    fn settle(&self, choice: Self::Choice) -> Self::Choice {
        choice
    }

    /// The question's inputs as recorded (the user's words; redacted before they are stored).
    fn record_inputs(&self) -> Value;

    /// The closed answer set as recorded.
    fn record_options(&self) -> Value;

    /// A choice as recorded.
    fn record_choice(&self, choice: &Self::Choice) -> Value {
        serde_json::to_value(choice).unwrap_or(Value::Null)
    }
}

/// What the responder step came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelResult {
    /// The rules were unsure and no responder is available.
    NoResponder,
    DeadlineMissed,
    Error,
    /// The responder's raw text and its id.
    Raw { text: String, id: String },
}

/// Combine the rules' answer with the responder step into the final [`Answer`].
/// `model` is `None` when the rules were sure and the responder was not asked.
pub fn resolve<Q: Question>(
    q: &Q,
    rules: RuleAnswer<Q::Choice>,
    model: Option<ModelResult>,
    latency_ms: u64,
) -> Answer<Q::Choice> {
    let fallback = |q: &Q, rules: &RuleAnswer<Q::Choice>, why: FallbackReason| Answer {
        choice: q.settle(q.cautious(rules)),
        confidence_bps: rules.confidence_bps,
        by: AnswerBy::Fallback(why),
        latency_ms,
    };
    let Some(model) = model else {
        return Answer {
            confidence_bps: rules.confidence_bps,
            choice: q.settle(rules.choice),
            by: AnswerBy::Rules,
            latency_ms,
        };
    };
    match model {
        ModelResult::NoResponder => fallback(q, &rules, FallbackReason::NoResponder),
        ModelResult::DeadlineMissed => fallback(q, &rules, FallbackReason::DeadlineMissed),
        ModelResult::Error => fallback(q, &rules, FallbackReason::ResponderError),
        ModelResult::Raw { text, id } => match q.parse(&text, &rules) {
            None => fallback(q, &rules, FallbackReason::Malformed),
            Some(m) => {
                let doubtful = m.confidence_bps < q.sure_at_bps();
                if doubtful {
                    let safe = q.cautious(&rules);
                    if let (Some(model_rank), Some(safe_rank)) =
                        (q.caution_rank(&m.choice), q.caution_rank(&safe))
                        && model_rank < safe_rank
                    {
                        // Doubt goes up.
                        return Answer {
                            choice: q.settle(safe),
                            confidence_bps: m.confidence_bps,
                            by: AnswerBy::Fallback(FallbackReason::LowConfidence),
                            latency_ms,
                        };
                    }
                }
                Answer {
                    choice: q.settle(m.choice),
                    confidence_bps: m.confidence_bps,
                    by: AnswerBy::Model(id),
                    latency_ms,
                }
            }
        },
    }
}

/// Classify an apperception [`Answer`] using Aessence's 4-valued `EpistemicDist`.
pub fn epistemic_status<C>(
    answer: &Answer<C>,
    sure_at_bps: u16,
    clash: bool,
) -> crate::aessence_engine::EpistemicStatus {
    if clash {
        return crate::aessence_engine::EpistemicStatus::Distinction;
    }
    if matches!(answer.by, AnswerBy::Fallback(_)) {
        return crate::aessence_engine::EpistemicStatus::Outstanding;
    }
    crate::aessence_engine::epistemic_from_confidence_and_clash(
        answer.confidence_bps,
        sure_at_bps,
        false,
    )
    .0
}

/// What came of a turn that a decision led to (filled in when the turn ends).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionOutcome {
    pub ts_ms: u64,
    /// `completed`, `blocked`, `failed`, `cancelled`, `budget_exhausted`, `overflowed`.
    pub turn_outcome: String,
    pub tool_errors: u64,
    /// Stop-hook blocks that sent the turn round again.
    pub stop_blocked: u64,
    /// Steers the user injected into the turn.
    pub interventions: u64,
    /// The turn was run again (a stop hook sent it back).
    pub rerun: bool,
    /// The turn was re-run one level up. Nothing escalates yet; the field is for later.
    #[serde(default)]
    pub escalated: bool,
}

/// One asked question, as stored in the apperception History. It holds the user's words, so it
/// is kept apart from telemetry (which is numbers only).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionRecord {
    /// Unique and sortable: `<ts_ms:016>-<boot:08x><n:06>`.
    pub id: String,
    pub ts_ms: u64,
    pub kind: String,
    /// The question's inputs (text redacted).
    pub inputs: Value,
    /// The closed answer set.
    pub options: Value,
    pub answer: Value,
    pub by: AnswerBy,
    pub confidence_bps: u16,
    pub latency_ms: u64,
    /// The telemetry turn id of the turn this decision started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<DecisionOutcome>,
}

/// The commands of golem that plain words may stand for.
pub const KNOWN_COMMANDS: &[&str] = &[
    "/status",
    "/context",
    "/agatho",
    "/model",
    "/help",
    "/undo",
    "/intentions",
    "/quit",
];

/// A known command with at most one argument.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandMatch {
    pub name: String,
    pub arg: Option<String>,
}

/// "Is this message really one of golem's commands in plain words?" Closed answer set: one of
/// [`KNOWN_COMMANDS`] with at most one argument, or none. Rules only: no responder is needed
/// or asked. It is observed and recorded, never acted on.
#[derive(Debug, Clone)]
pub struct IsCommandQuestion {
    pub text: String,
}

const IS_COMMAND_SURE_BPS: u16 = 7_000;
const MODEL_PREFIXES: &[&str] =
    &["switch to model", "use model", "change model to", "switch model to", "set model to"];
const FILLER: &[&str] = &[
    "please", "could", "can", "would", "you", "the", "my", "me", "a", "now", "show", "display",
    "open", "give", "see", "check", "tell", "current",
];

impl IsCommandQuestion {
    fn words(&self) -> Vec<String> {
        self.text
            .split_whitespace()
            .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_' && c != ':' && c != '.' && c != '/'))
            .map(|w| w.trim_end_matches('.'))
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    }
}

impl Question for IsCommandQuestion {
    type Choice = Option<CommandMatch>;

    fn kind(&self) -> &'static str {
        KIND_IS_COMMAND
    }

    fn sure_at_bps(&self) -> u16 {
        IS_COMMAND_SURE_BPS
    }

    fn rules(&self) -> RuleAnswer<Self::Choice> {
        let words = self.words();
        let lower: Vec<String> = words.iter().map(|w| w.to_ascii_lowercase()).collect();
        let none = RuleAnswer { choice: None, confidence_bps: 9_000 };

        // `switch to model X`: the argument is the one word after the phrase.
        let joined = lower.join(" ");
        for prefix in MODEL_PREFIXES {
            let polite: Vec<&str> = joined.split(' ').filter(|w| !FILLER.contains(w)).collect();
            let polite = polite.join(" ");
            if let Some(rest) = polite.strip_prefix(prefix) {
                let rest = rest.trim();
                let count = rest.split(' ').filter(|w| !w.is_empty()).count();
                return match count {
                    0 => RuleAnswer {
                        choice: Some(CommandMatch { name: "/model".into(), arg: None }),
                        confidence_bps: 4_000,
                    },
                    1 => {
                        // Keep the argument as typed.
                        let arg = words
                            .iter()
                            .find(|w| w.eq_ignore_ascii_case(rest))
                            .cloned()
                            .unwrap_or_else(|| rest.to_string());
                        RuleAnswer {
                            choice: Some(CommandMatch { name: "/model".into(), arg: Some(arg) }),
                            confidence_bps: 8_000,
                        }
                    }
                    _ => none,
                };
            }
        }

        let core: Vec<&str> = lower.iter().map(String::as_str).filter(|w| !FILLER.contains(w)).collect();
        let name = match core.join(" ").as_str() {
            "status" => "/status",
            "context" | "context usage" => "/context",
            "agatho" | "agatho report" => "/agatho",
            "help" | "commands" => "/help",
            "undo" | "undo that" | "undo last" => "/undo",
            "intentions" | "list intentions" | "scheduled intentions" => "/intentions",
            "quit" | "exit" | "quit golem" => "/quit",
            _ => return none,
        };
        RuleAnswer {
            choice: Some(CommandMatch { name: name.into(), arg: None }),
            confidence_bps: 9_000,
        }
    }

    /// Doubt resolves to "none": not treating a message as a command is the cautious choice.
    fn cautious(&self, _rules: &RuleAnswer<Self::Choice>) -> Self::Choice {
        None
    }

    fn caution_rank(&self, choice: &Self::Choice) -> Option<u32> {
        Some(u32::from(choice.is_none()))
    }

    fn record_inputs(&self) -> Value {
        serde_json::json!({ "text": self.text })
    }

    fn record_options(&self) -> Value {
        serde_json::json!({ "commands": KNOWN_COMMANDS, "arguments": "at most one", "or": "none" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A toy question: an order of caution `Low < Mid < High`.
    struct Toy {
        rules_conf: u16,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
    enum Level {
        Low,
        Mid,
        High,
    }

    impl Question for Toy {
        type Choice = Level;
        fn kind(&self) -> &'static str {
            "toy"
        }
        fn sure_at_bps(&self) -> u16 {
            7_000
        }
        fn rules(&self) -> RuleAnswer<Level> {
            RuleAnswer { choice: Level::Low, confidence_bps: self.rules_conf }
        }
        fn prompt(&self) -> Option<Prompt> {
            Some(Prompt { system: "s".into(), user: "u".into() })
        }
        fn parse(&self, raw: &str, _: &RuleAnswer<Level>) -> Option<ModelAnswer<Level>> {
            let (word, conf) = raw.split_once(' ')?;
            let choice = match word {
                "low" => Level::Low,
                "mid" => Level::Mid,
                "high" => Level::High,
                _ => return None,
            };
            Some(ModelAnswer { choice, confidence_bps: conf.parse().ok()? })
        }
        fn cautious(&self, _: &RuleAnswer<Level>) -> Level {
            Level::High
        }
        fn caution_rank(&self, c: &Level) -> Option<u32> {
            Some(*c as u32)
        }
        fn record_inputs(&self) -> Value {
            Value::Null
        }
        fn record_options(&self) -> Value {
            serde_json::json!(["low", "mid", "high"])
        }
    }

    fn raw(text: &str) -> Option<ModelResult> {
        Some(ModelResult::Raw { text: text.into(), id: "m".into() })
    }

    #[test]
    fn sure_rules_are_final() {
        let q = Toy { rules_conf: 9_000 };
        let a = resolve(&q, q.rules(), None, 3);
        assert_eq!((a.choice, a.by, a.confidence_bps, a.latency_ms), (Level::Low, AnswerBy::Rules, 9_000, 3));
    }

    #[test]
    fn a_confident_model_answer_stands() {
        let q = Toy { rules_conf: 1_000 };
        let a = resolve(&q, q.rules(), raw("mid 9000"), 5);
        assert_eq!((a.choice, a.by), (Level::Mid, AnswerBy::Model("m".into())));
    }

    #[test]
    fn doubt_goes_up() {
        let q = Toy { rules_conf: 1_000 };
        // Unsure and less cautious than the fallback: the cautious choice wins.
        let a = resolve(&q, q.rules(), raw("low 2000"), 5);
        assert_eq!((a.choice, a.by), (Level::High, AnswerBy::Fallback(FallbackReason::LowConfidence)));
        // Unsure but at least as cautious: the model's answer stands.
        let a = resolve(&q, q.rules(), raw("high 2000"), 5);
        assert_eq!((a.choice, a.by), (Level::High, AnswerBy::Model("m".into())));
    }

    #[test]
    fn every_failure_is_the_cautious_choice() {
        let q = Toy { rules_conf: 1_000 };
        for (m, why) in [
            (ModelResult::NoResponder, FallbackReason::NoResponder),
            (ModelResult::DeadlineMissed, FallbackReason::DeadlineMissed),
            (ModelResult::Error, FallbackReason::ResponderError),
            (ModelResult::Raw { text: "banana".into(), id: "m".into() }, FallbackReason::Malformed),
        ] {
            let a = resolve(&q, q.rules(), Some(m), 1);
            assert_eq!((a.choice, a.by), (Level::High, AnswerBy::Fallback(why)));
        }
    }

    #[test]
    fn answer_by_serialises_compactly() {
        assert_eq!(serde_json::to_string(&AnswerBy::Rules).unwrap(), "\"rules\"");
        assert_eq!(serde_json::to_string(&AnswerBy::Model("haiku".into())).unwrap(), "{\"model\":\"haiku\"}");
        assert_eq!(
            serde_json::to_string(&AnswerBy::Fallback(FallbackReason::DeadlineMissed)).unwrap(),
            "{\"fallback\":\"deadline_missed\"}"
        );
    }

    fn command(text: &str) -> Answer<Option<CommandMatch>> {
        let q = IsCommandQuestion { text: text.into() };
        resolve(&q, q.rules(), Some(ModelResult::NoResponder).filter(|_| q.rules().confidence_bps < q.sure_at_bps()), 0)
    }

    #[test]
    fn plain_words_for_a_command_are_recognised_by_rules_alone() {
        let name = |t: &str| command(t).choice.map(|c| (c.name, c.arg));
        assert_eq!(name("Please show me the agatho report."), Some(("/agatho".into(), None)));
        assert_eq!(name("how is the status"), None, "unknown phrasing is not guessed");
        assert_eq!(name("status?"), Some(("/status".into(), None)));
        assert_eq!(name("can you undo that"), Some(("/undo".into(), None)));
        assert_eq!(
            name("switch to model Haiku"),
            Some(("/model".into(), Some("Haiku".into())))
        );
        assert_eq!(command("switch to model Haiku").by, AnswerBy::Rules);
        assert_eq!(name("fix the status page in src/main.rs"), None);
        assert_eq!(name("switch to model a b c"), None, "more than one argument");
    }

    #[test]
    fn a_command_missing_its_argument_resolves_to_none_as_the_cautious_choice() {
        let a = command("use model");
        assert_eq!(a.choice, None);
        assert_eq!(a.by, AnswerBy::Fallback(FallbackReason::NoResponder));
        assert_eq!(
            epistemic_status(&a, IS_COMMAND_SURE_BPS, false),
            crate::aessence_engine::EpistemicStatus::Outstanding
        );
    }

    #[test]
    fn epistemic_status_maps_yes_outstanding_and_distinction() {
        let ok = command("switch to model Haiku");
        assert_eq!(
            epistemic_status(&ok, IS_COMMAND_SURE_BPS, false),
            crate::aessence_engine::EpistemicStatus::Yes
        );
        assert_eq!(
            epistemic_status(&ok, IS_COMMAND_SURE_BPS, true),
            crate::aessence_engine::EpistemicStatus::Distinction
        );
        let low = Answer {
            choice: (),
            confidence_bps: 4_000,
            by: AnswerBy::Model("m".into()),
            latency_ms: 1,
        };
        assert_eq!(
            epistemic_status(&low, 7_000, false),
            crate::aessence_engine::EpistemicStatus::Outstanding
        );
    }
}
