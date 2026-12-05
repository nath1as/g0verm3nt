//! Compact observations from tool results. Callers redact output before exposing it.
use serde_json::Value;

pub(crate) fn finding(tool: &str, content: &str, is_error: bool) -> Option<String> {
    let line = content.lines().map(str::trim).find(|line| {
        !line.is_empty() && !line.starts_with("[exit_code:") && !line.starts_with("exit_code:")
    })?;
    if is_error && let Ok(json) = serde_json::from_str::<Value>(content) {
        let kind = json["status"].as_str().or_else(|| json["error"].as_str());
        if let Some(kind) = kind {
            let reason = json["reason"].as_str().or_else(|| json["detail"].as_str());
            let target = json["target"].as_str().or_else(|| json["path"].as_str());
            let parts: Vec<_> = [Some(kind), reason, target].into_iter().flatten().collect();
            return Some(bounded(&parts.join(" · ")));
        }
    }
    let result = match tool {
        "tool_search" if !is_error => {
            let report: Value = serde_json::from_str(content).ok()?;
            let admitted = report["admitted"].as_array()?;
            let blocked = report["blocked"].as_array()?;
            if admitted.is_empty() && blocked.is_empty() {
                format!(
                    "No matching tools for {}",
                    report["query"].as_str().unwrap_or("this search")
                )
            } else if admitted.is_empty() {
                format!("{} matching tools blocked", blocked.len())
            } else {
                let name = admitted.first()?.get("name")?.as_str()?;
                format!("{} matching tools · {name}", admitted.len())
            }
        }
        "bash" => shell_finding(content, is_error)?,
        _ if is_error => {
            if let Some((path, reason)) = line
                .strip_prefix("failed to stat '")
                .and_then(|s| s.rsplit_once("': "))
            {
                if reason.starts_with("No such file or directory") {
                    format!("Path missing · {path}")
                } else if reason.to_ascii_lowercase().contains("permission denied") {
                    format!("Permission denied · {path}")
                } else {
                    line.to_owned()
                }
            } else {
                line.to_owned()
            }
        }
        _ => return None,
    };
    Some(bounded(&result))
}

fn bounded(value: &str) -> String {
    let mut chars = value.chars();
    let mut out: String = chars.by_ref().take(180).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

fn shell_finding(content: &str, is_error: bool) -> Option<String> {
    if let Some(head) = content
        .lines()
        .find(|line| !line.starts_with("[exit_code:"))
        .and_then(|line| line.strip_prefix("Result · "))
    {
        return Some(head.to_owned());
    }
    if is_error {
        let diagnostic = content.lines().map(str::trim).find(|line| {
            line.starts_with("error[")
                || line.starts_with("error:")
                || line.starts_with("FAILED ")
                || line.starts_with("FAIL:")
                || (line.starts_with("test ") && line.ends_with(" ... FAILED"))
                || line.contains(": error: ")
                || line.starts_with("timed_out: true")
                || line.starts_with("cancelled: true")
        });
        if let Some(line) = diagnostic {
            return Some(line.to_owned());
        }
    }
    if let Some(change) = content
        .lines()
        .find(|line| line.starts_with("Test counts · "))
    {
        return Some(change.to_owned());
    }
    if let Some((passed, failed)) = test_counts(content) {
        return Some(format!("{passed} passed · {failed} failed"));
    }
    if is_error {
        return content
            .lines()
            .skip_while(|line| {
                !line.starts_with("stderr:") && !line.starts_with("stderr [truncated]:")
            })
            .skip(1)
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_owned);
    }
    None
}

// Cargo prints one summary per test binary, including binaries with no tests.
pub(crate) fn test_counts(output: &str) -> Option<(u64, u64)> {
    let mut totals: Option<(u64, u64)> = None;
    for line in output.lines().map(str::trim) {
        let (body, cargo) = if let Some(tail) = line.strip_prefix("test result: ") {
            let Some(body) = tail
                .strip_prefix("ok. ")
                .or_else(|| tail.strip_prefix("FAILED. "))
            else {
                continue;
            };
            (body, true)
        } else {
            // pytest's terminal summary ends in "in <seconds>s" (optionally surrounded by '=').
            let Some((body, time)) = line.trim_matches('=').trim().rsplit_once(" in ") else {
                continue;
            };
            if !time
                .strip_suffix('s')
                .is_some_and(|s| s.parse::<f64>().is_ok())
            {
                continue;
            }
            (body, false)
        };
        let mut counts = (0u64, 0u64);
        let mut matched = false;
        for part in body.split(if cargo { ';' } else { ',' }) {
            let Some((n, kind)) = part.trim().split_once(' ') else {
                continue;
            };
            let Ok(n) = n.parse::<u64>() else { continue };
            match kind {
                "passed" => counts.0 = n,
                "failed" => counts.1 = n,
                _ => continue,
            }
            matched = true;
        }
        if matched {
            let (passed, failed) = totals.get_or_insert((0, 0));
            *passed = passed.saturating_add(counts.0);
            *failed = failed.saturating_add(counts.1);
        }
    }
    totals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surf_evidence_keeps_missing_denied_and_unavailable_distinct() {
        let missing = "failed to stat '/demo/README.md': No such file or directory (os error 2)";
        let denied = r#"{"status":"policy_denied","tool":"fs_read","target":"/demo/README.md","reason":"read denied by rule"}"#;
        let unavailable = r#"{"query":"Surf","admitted":[],"blocked":[]}"#;
        assert_eq!(
            finding("fs_read", missing, true).as_deref(),
            Some("Path missing · /demo/README.md")
        );
        assert_eq!(
            finding("fs_read", denied, true).as_deref(),
            Some("policy_denied · read denied by rule · /demo/README.md")
        );
        assert_eq!(
            finding("tool_search", unavailable, false).as_deref(),
            Some("No matching tools for Surf")
        );
        assert_eq!(finding("fs_read", missing, false), None);
        let ambiguous = "hidden or missing (outside the opened folders); use folder_open";
        assert_eq!(
            finding("fs_read", ambiguous, true).as_deref(),
            Some(ambiguous)
        );
    }

    #[test]
    fn test_output_reports_the_failure_and_counts_across_binaries() {
        let log = "stdout:\ntest parse ... FAILED\ntest result: FAILED. 2 passed; 1 failed; 0 ignored\ntest result: ok. 4 passed; 0 failed; 1 ignored";
        assert_eq!(
            finding("bash", log, true).as_deref(),
            Some("test parse ... FAILED")
        );
        assert_eq!(test_counts(log), Some((6, 1)));
        assert_eq!(
            finding("bash", "== 12 passed in 1.03s ==", false).as_deref(),
            Some("12 passed · 0 failed")
        );
        assert_eq!(
            finding(
                "bash",
                "stderr:\nerror[E0308]: mismatched types\nerror: aborting",
                true
            )
            .as_deref(),
            Some("error[E0308]: mismatched types")
        );
    }
}
