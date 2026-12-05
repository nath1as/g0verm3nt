//! Offline and IPC apperception record inspection (`agd apperception stats` / `export`).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use agd_aex::AexBackend;
use agd_core::apperception::{AnswerBy, DecisionRecord, KIND_ROUTE};
use agd_core::schema::CoreError;
use serde::{Deserialize, Serialize};

use crate::{CliError, Result};

const MS_PER_DAY: u64 = 86_400_000;

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Counts for one decision `kind` (`route`, `is_command`, ...).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindStats {
    pub total: u64,
    pub with_outcome: u64,
}

/// Breakdown of decisions by [`AnswerBy`] source (`rules`, `model`, `fallback`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerByStats {
    pub rules: u64,
    pub model: u64,
    pub fallback: u64,
}

/// Breakdown of routing decisions by chosen model tier (`fast`, `standard`, `deep`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierStats {
    pub fast: u64,
    pub standard: u64,
    pub deep: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub other: u64,
}

/// Aggregated turn-outcome metrics across recorded decisions that have a [`DecisionOutcome`](agd_core::apperception::DecisionOutcome).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutcomeStats {
    pub total: u64,
    pub completed: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub other_turn_outcomes: BTreeMap<String, u64>,
    pub tool_errors: u64,
    pub stop_blocked: u64,
    pub interventions: u64,
    pub reruns: u64,
}

/// Summary printed by `agd apperception stats`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApperceptionSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    pub total_decisions: u64,
    pub by_kind: BTreeMap<String, KindStats>,
    pub by_answer_by: AnswerByStats,
    pub by_tier: TierStats,
    pub escalations: u64,
    pub outcomes: OutcomeStats,
}

impl ApperceptionSummary {
    /// Aggregate summary statistics from a slice of [`DecisionRecord`]s.
    pub fn from_records(
        records: &[DecisionRecord],
        recording: Option<bool>,
        truncated: bool,
    ) -> Self {
        let mut summary = Self {
            recording,
            truncated,
            ..Self::default()
        };
        for record in records {
            summary.total_decisions += 1;

            let kind_entry = summary.by_kind.entry(record.kind.clone()).or_default();
            kind_entry.total += 1;
            if record.outcome.is_some() {
                kind_entry.with_outcome += 1;
            }

            match &record.by {
                AnswerBy::Rules => summary.by_answer_by.rules += 1,
                AnswerBy::Model(_) => summary.by_answer_by.model += 1,
                AnswerBy::Fallback(_) => summary.by_answer_by.fallback += 1,
            }

            if record.kind == KIND_ROUTE
                && let Some(tier) = record.answer.get("tier").and_then(|v| v.as_str())
            {
                match tier {
                    "fast" => summary.by_tier.fast += 1,
                    "standard" => summary.by_tier.standard += 1,
                    "deep" => summary.by_tier.deep += 1,
                    _ => summary.by_tier.other += 1,
                }
            }

            if let Some(outcome) = &record.outcome {
                summary.outcomes.total += 1;
                if outcome.escalated {
                    summary.escalations += 1;
                }
                if outcome.turn_outcome == "completed" {
                    summary.outcomes.completed += 1;
                } else {
                    *summary
                        .outcomes
                        .other_turn_outcomes
                        .entry(outcome.turn_outcome.clone())
                        .or_default() += 1;
                }
                summary.outcomes.tool_errors += outcome.tool_errors;
                summary.outcomes.stop_blocked += outcome.stop_blocked;
                summary.outcomes.interventions += outcome.interventions;
                if outcome.rerun {
                    summary.outcomes.reruns += 1;
                }
            }
        }
        summary
    }

    /// Render a clean human-readable multi-line report.
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        match self.recording {
            Some(on) => {
                out.push_str(&format!(
                    "apperception stats (recording: {})\n",
                    if on { "on" } else { "off" }
                ));
            }
            None => out.push_str("apperception stats\n"),
        }
        if self.truncated {
            out.push_str("note: daemon export was truncated; stats reflect exported records only\n");
        }
        out.push_str(&format!("total decisions: {}\n", self.total_decisions));

        out.push_str("by kind:\n");
        if self.by_kind.is_empty() {
            out.push_str("  (none)\n");
        } else {
            for (kind, counts) in &self.by_kind {
                out.push_str(&format!(
                    "  {kind}: {} ({} with outcome)\n",
                    counts.total, counts.with_outcome
                ));
            }
        }

        out.push_str("by answerer:\n");
        out.push_str(&format!("  rules: {}\n", self.by_answer_by.rules));
        out.push_str(&format!("  model: {}\n", self.by_answer_by.model));
        out.push_str(&format!("  fallback: {}\n", self.by_answer_by.fallback));

        out.push_str("by tier:\n");
        out.push_str(&format!("  fast: {}\n", self.by_tier.fast));
        out.push_str(&format!("  standard: {}\n", self.by_tier.standard));
        out.push_str(&format!("  deep: {}\n", self.by_tier.deep));
        if self.by_tier.other > 0 {
            out.push_str(&format!("  other: {}\n", self.by_tier.other));
        }

        out.push_str(&format!("escalations: {}\n", self.escalations));

        out.push_str(&format!("outcomes ({} recorded):\n", self.outcomes.total));
        out.push_str(&format!("  completed: {}\n", self.outcomes.completed));
        for (label, count) in &self.outcomes.other_turn_outcomes {
            out.push_str(&format!("  {label}: {count}\n"));
        }
        out.push_str(&format!("  tool_errors: {}\n", self.outcomes.tool_errors));
        out.push_str(&format!(
            "  interventions: {}\n",
            self.outcomes.interventions
        ));
        if self.outcomes.stop_blocked > 0 || self.outcomes.reruns > 0 {
            out.push_str(&format!(
                "  stop_blocked: {} (reruns: {})\n",
                self.outcomes.stop_blocked, self.outcomes.reruns
            ));
        }
        out
    }
}

/// Load apperception [`DecisionRecord`]s directly from `<store_dir>/aex`, oldest first.
pub fn load_records_from_store(
    store_dir: &Path,
    kind: Option<&str>,
    since_days: Option<u64>,
    now_ms: u64,
) -> Result<Vec<DecisionRecord>> {
    if !store_dir.exists() {
        return Err(CliError::InvalidArgument(format!(
            "store directory `{}` does not exist",
            store_dir.display()
        )));
    }
    if !store_dir.join("aex").join("STORE").exists() {
        return Ok(Vec::new());
    }
    let backend = AexBackend::open(store_dir)?;
    let rows = match backend.apperception_scan("rec/", usize::MAX, false) {
        Ok(rows) => rows,
        Err(CoreError::Backend(msg)) if msg.contains("locked") => {
            return Err(CliError::InvalidArgument(format!(
                "store `{}` is locked by a running daemon; omit `--store` (or pass `--socket`) to query via IPC, or stop the daemon first",
                store_dir.display()
            )));
        }
        Err(err) => return Err(CliError::Core(err)),
    };
    let cutoff = since_days.map(|days| now_ms.saturating_sub(days.saturating_mul(MS_PER_DAY)));
    let records = rows
        .into_iter()
        .filter_map(|(_, bytes)| serde_json::from_slice::<DecisionRecord>(&bytes).ok())
        .filter(|r| kind.is_none_or(|k| r.kind == k))
        .filter(|r| cutoff.is_none_or(|c| r.ts_ms >= c))
        .collect();
    Ok(records)
}

/// Parse JSONL lines (e.g. from `IpcResponse::ApperceptionExport`) into [`DecisionRecord`]s.
pub fn parse_export_lines(lines: &[String]) -> Result<Vec<DecisionRecord>> {
    lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<DecisionRecord>(l).map_err(CliError::Json))
        .collect()
}

/// Serialize [`DecisionRecord`]s into JSON lines (one JSON object per line).
pub fn records_to_lines(records: &[DecisionRecord]) -> Result<Vec<String>> {
    records
        .iter()
        .map(|r| serde_json::to_string(r).map_err(CliError::Json))
        .collect()
}

/// Write JSONL lines to `out_path` (creating or truncating the file).
pub fn write_jsonl_file(out_path: &Path, lines: &[String]) -> Result<()> {
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let file = File::create(out_path)?;
    let mut writer = BufWriter::new(file);
    for line in lines {
        writeln!(writer, "{line}")?;
    }
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::apperception::{DecisionOutcome, FallbackReason, KIND_IS_COMMAND};
    use serde_json::json;

    fn sample_route_record(
        id: &str,
        ts_ms: u64,
        tier: &str,
        by: AnswerBy,
        outcome: Option<DecisionOutcome>,
    ) -> DecisionRecord {
        DecisionRecord {
            id: id.to_string(),
            ts_ms,
            kind: KIND_ROUTE.to_string(),
            inputs: json!({ "request": "hello", "taint": "clean" }),
            options: json!({ "tier": ["fast", "standard", "deep"] }),
            answer: json!({ "tier": tier, "strategy": "direct_inline" }),
            by,
            confidence_bps: 8_500,
            latency_ms: 4,
            turn_id: Some(1),
            outcome,
        }
    }

    fn sample_is_command_record(id: &str, ts_ms: u64) -> DecisionRecord {
        DecisionRecord {
            id: id.to_string(),
            ts_ms,
            kind: KIND_IS_COMMAND.to_string(),
            inputs: json!({ "text": "show status" }),
            options: json!({ "commands": ["/status"] }),
            answer: json!({ "name": "/status", "arg": null }),
            by: AnswerBy::Rules,
            confidence_bps: 9_000,
            latency_ms: 1,
            turn_id: None,
            outcome: None,
        }
    }

    #[test]
    fn summary_aggregates_all_breakdowns_and_renders_text() {
        let records = vec![
            sample_route_record(
                "0001",
                1_000,
                "fast",
                AnswerBy::Rules,
                Some(DecisionOutcome {
                    ts_ms: 1_500,
                    turn_outcome: "completed".into(),
                    tool_errors: 0,
                    stop_blocked: 0,
                    interventions: 0,
                    rerun: false,
                    escalated: false,
                }),
            ),
            sample_route_record(
                "0002",
                2_000,
                "standard",
                AnswerBy::Model("haiku".into()),
                Some(DecisionOutcome {
                    ts_ms: 2_500,
                    turn_outcome: "completed".into(),
                    tool_errors: 2,
                    stop_blocked: 1,
                    interventions: 1,
                    rerun: true,
                    escalated: true,
                }),
            ),
            sample_route_record(
                "0003",
                3_000,
                "deep",
                AnswerBy::Fallback(FallbackReason::DeadlineMissed),
                Some(DecisionOutcome {
                    ts_ms: 3_500,
                    turn_outcome: "blocked".into(),
                    tool_errors: 1,
                    stop_blocked: 0,
                    interventions: 2,
                    rerun: false,
                    escalated: true,
                }),
            ),
            sample_is_command_record("0004", 4_000),
        ];

        let summary = ApperceptionSummary::from_records(&records, Some(true), false);
        assert_eq!(summary.total_decisions, 4);
        assert_eq!(
            summary.by_kind.get(KIND_ROUTE),
            Some(&KindStats {
                total: 3,
                with_outcome: 3
            })
        );
        assert_eq!(
            summary.by_kind.get(KIND_IS_COMMAND),
            Some(&KindStats {
                total: 1,
                with_outcome: 0
            })
        );
        assert_eq!(
            summary.by_answer_by,
            AnswerByStats {
                rules: 2,
                model: 1,
                fallback: 1
            }
        );
        assert_eq!(
            summary.by_tier,
            TierStats {
                fast: 1,
                standard: 1,
                deep: 1,
                other: 0
            }
        );
        assert_eq!(summary.escalations, 2);
        assert_eq!(summary.outcomes.total, 3);
        assert_eq!(summary.outcomes.completed, 2);
        assert_eq!(summary.outcomes.other_turn_outcomes.get("blocked"), Some(&1));
        assert_eq!(summary.outcomes.tool_errors, 3);
        assert_eq!(summary.outcomes.stop_blocked, 1);
        assert_eq!(summary.outcomes.interventions, 3);
        assert_eq!(summary.outcomes.reruns, 1);

        let text = summary.render_text();
        for needle in [
            "apperception stats (recording: on)",
            "total decisions: 4",
            "route: 3 (3 with outcome)",
            "is_command: 1 (0 with outcome)",
            "rules: 2",
            "model: 1",
            "fallback: 1",
            "fast: 1",
            "standard: 1",
            "deep: 1",
            "escalations: 2",
            "outcomes (3 recorded):",
            "completed: 2",
            "blocked: 1",
            "tool_errors: 3",
            "interventions: 3",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }

        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&summary).unwrap()).unwrap();
        assert_eq!(json["total_decisions"], 4);
        assert_eq!(json["by_tier"]["fast"], 1);
        assert_eq!(json["by_tier"]["standard"], 1);
        assert_eq!(json["by_tier"]["deep"], 1);
        assert_eq!(json["escalations"], 2);
        assert_eq!(json["outcomes"]["completed"], 2);
        assert_eq!(json["outcomes"]["tool_errors"], 3);
        assert_eq!(json["outcomes"]["interventions"], 3);
    }

    #[test]
    fn load_from_store_and_export_jsonl_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        // Existing empty store dir (no `aex/STORE`) returns empty without creating `aex/`.
        assert!(load_records_from_store(dir.path(), None, None, 10_000).unwrap().is_empty());
        assert!(!dir.path().join("aex").exists());

        let r1 = sample_route_record(
            "0000000000001000-00000001000001",
            1_000,
            "fast",
            AnswerBy::Rules,
            None,
        );
        let r2 = sample_route_record(
            "0000000090000000-00000001000002",
            90_000_000,
            "deep",
            AnswerBy::Model("flash".into()),
            Some(DecisionOutcome {
                ts_ms: 90_001_000,
                turn_outcome: "completed".into(),
                tool_errors: 1,
                stop_blocked: 0,
                interventions: 0,
                rerun: false,
                escalated: true,
            }),
        );
        let r3 = sample_is_command_record("0000000090005000-00000001000003", 90_005_000);

        {
            let backend = AexBackend::open(dir.path()).unwrap();
            backend
                .apperception_put(&[
                    (format!("rec/{}", r1.id), serde_json::to_vec(&r1).unwrap()),
                    (format!("rec/{}", r2.id), serde_json::to_vec(&r2).unwrap()),
                    (format!("rec/{}", r3.id), serde_json::to_vec(&r3).unwrap()),
                ])
                .unwrap();
        }

        let all = load_records_from_store(dir.path(), None, None, 95_000_000).unwrap();
        assert_eq!(all.len(), 3);

        let routes_recent =
            load_records_from_store(dir.path(), Some(KIND_ROUTE), Some(1), 95_000_000).unwrap();
        assert_eq!(routes_recent.len(), 1);
        assert_eq!(routes_recent[0].id, r2.id);

        let lines = records_to_lines(&all).unwrap();
        let out_file = dir.path().join("exports").join("records.jsonl");
        write_jsonl_file(&out_file, &lines).unwrap();
        let written = std::fs::read_to_string(&out_file).unwrap();
        let parsed: Vec<DecisionRecord> = written
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(parsed, all);
    }

    #[test]
    fn missing_store_dir_errors_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let err = load_records_from_store(&missing, None, None, 0).unwrap_err();
        assert!(err.to_string().contains("does not exist"));
    }
}
