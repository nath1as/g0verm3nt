//! v12 commercial physical-limit zero-token primitives (strictly volatile RAM, `#![forbid(unsafe_code)]`, zero new crates):
//! 1. Zero-token Turn-0 parallel scout (`try_zero_token_turn0_scout`, `X-Agd-Auto-Scout: true`)
//! 2. Zero-token post-green completion (`try_zero_token_post_green_reply`, `X-Agd-Post-Green: true`)

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::api_limits_v9::{first_user_text, is_broad_refactor_intent};
use crate::openai_proxy::UsageDialect;
use crate::proxy_accel::SynthesizedToolCall;

const MAX_SCOUT_CALLS: usize = 10;
const MAX_SCOUT_FILES: usize = 8;
const MAX_BOOT_STEM_FILES: usize = 10;
const MAX_BOOT_LARGE_REPO_FILES: usize = 6;
const MAX_BOOT_GLOB_FILES: usize = 16;
const MAX_BOOT_TOTAL_CALLS: usize = 18;
const MAX_BOOT_SMALL_WS_CALLS: usize = 10;

const ALLOWLISTED_TEST_CMDS: &[&str] = &[
    "python3 run_tests.py",
    "python3 run_checks.py",
    "python3 -W error::DeprecationWarning -m unittest -q",
    "python3 -m unittest discover -s tests -q",
    "python3 -m unittest -q",
    "python3 -m unittest",
    "cargo test --offline",
    "cargo test",
    "pytest",
];

fn is_code_ext(path: &str) -> bool {
    const EXTS: &[&str] = &[".py", ".rs", ".ts", ".tsx", ".js", ".jsx", ".go"];
    EXTS.iter().any(|e| path.ends_with(e))
}

fn is_scout_doc_or_log_ext(path: &str) -> bool {
    const EXTS: &[&str] = &[".md", ".json", ".toml", ".yaml", ".yml"];
    EXTS.iter().any(|e| path.ends_with(e))
}

fn find_tool_name(req_json: &Value, candidates: &[&str]) -> Option<String> {
    let tools = req_json.get("tools").and_then(Value::as_array)?;
    for t in tools {
        let name = t
            .pointer("/function/name")
            .and_then(Value::as_str)
            .or_else(|| t.get("name").and_then(Value::as_str))?;
        let nl = name.to_ascii_lowercase();
        if candidates.iter().any(|c| nl == *c) {
            return Some(name.to_string());
        }
    }
    None
}

fn find_exec_arg_key(req_json: &Value, tool_name: &str) -> String {
    if let Some(tools) = req_json.get("tools").and_then(Value::as_array) {
        for t in tools {
            let n = t
                .pointer("/function/name")
                .and_then(Value::as_str)
                .or_else(|| t.get("name").and_then(Value::as_str))
                .unwrap_or("");
            if n == tool_name {
                let props = t
                    .pointer("/function/parameters/properties")
                    .or_else(|| t.pointer("/input_schema/properties"))
                    .or_else(|| t.pointer("/parameters/properties"))
                    .and_then(Value::as_object);
                if let Some(p) = props {
                    for k in ["command", "cmd", "CommandLine"] {
                        if p.contains_key(k) {
                            return k.to_string();
                        }
                    }
                }
            }
        }
    }
    "command".to_string()
}

fn find_read_path_key(req_json: &Value, tool_name: &str) -> String {
    if let Some(tools) = req_json.get("tools").and_then(Value::as_array) {
        for t in tools {
            let n = t
                .pointer("/function/name")
                .and_then(Value::as_str)
                .or_else(|| t.get("name").and_then(Value::as_str))
                .unwrap_or("");
            if n == tool_name {
                let props = t
                    .pointer("/function/parameters/properties")
                    .or_else(|| t.pointer("/input_schema/properties"))
                    .or_else(|| t.pointer("/parameters/properties"))
                    .and_then(Value::as_object);
                if let Some(p) = props {
                    for k in ["path", "file_path", "filename"] {
                        if p.contains_key(k) {
                            return k.to_string();
                        }
                    }
                }
            }
        }
    }
    "path".to_string()
}

fn is_turn0(req_json: &Value, dialect: UsageDialect) -> bool {
    let Some(items) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    }) else {
        return false;
    };
    let mut has_user = false;
    for it in items {
        let role = it.get("role").and_then(Value::as_str).unwrap_or("");
        let itype = it.get("type").and_then(Value::as_str).unwrap_or("");
        if role == "user" {
            has_user = true;
        }
        if role == "assistant"
            || role == "tool"
            || matches!(
                itype,
                "function_call" | "function_call_output" | "tool_use" | "tool_result"
            )
            || it.get("tool_calls").is_some()
        {
            return false;
        }
        if let Some(blocks) = it.get("content").and_then(Value::as_array)
            && blocks.iter().any(|b| {
                matches!(
                    b.get("type").and_then(Value::as_str),
                    Some("tool_use" | "tool_result")
                )
            })
        {
            return false;
        }
    }
    has_user
}

fn strip_safe_env_prefix(span: &str) -> &str {
    let mut cur = span.trim();
    if let Some(rest) = cur.strip_prefix("PYTHONPATH=")
        && let Some((val, after)) = rest.split_once(char::is_whitespace)
        && !val.is_empty()
        && !val.contains("..")
        && val
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b':' | b'-'))
    {
        cur = after.trim_start();
    }
    cur
}

pub(crate) fn extract_allowlisted_test_cmd(prompt: &str) -> Option<String> {
    const SAFE_PREFIXES: &[&str] = &[
        "pytest ",
        "python3 -m pytest ",
        "python3 -m unittest ",
        "python3 -w error::deprecationwarning -m unittest",
        "python3 run_tests.py",
        "python3 run_checks.py",
        "cargo test",
    ];
    let mut rest = prompt;
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('`') else {
            break;
        };
        let span = after[..close].trim();
        rest = &after[close + 1..];
        if !span.is_empty()
            && span.len() <= 160
            && !span.contains('\n')
            && !span.contains('\r')
            && !span.contains("&&")
            && !span.contains("||")
            && !has_unquoted_shell_meta(span)
        {
            let lower = strip_safe_env_prefix(span).to_ascii_lowercase();
            if SAFE_PREFIXES.iter().any(|p| lower.starts_with(p)) {
                return Some(span.to_string());
            }
        }
    }
    let pl = prompt.to_ascii_lowercase();
    ALLOWLISTED_TEST_CMDS
        .iter()
        .find(|&&cmd| pl.contains(cmd))
        .map(|&cmd| cmd.to_string())
}

fn is_runner_file(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    matches!(base.as_str(), "run_tests.py" | "run_checks.py" | "cases.py")
}

fn is_test_code_file(path: &str) -> bool {
    let pl = path.to_ascii_lowercase();
    let base = pl.rsplit('/').next().unwrap_or(&pl);
    pl.starts_with("tests/")
        || pl.contains("/tests/")
        || base.starts_with("test_")
        || base.ends_with("_test.py")
        || base.ends_with("_test.rs")
        || base.ends_with("_test.go")
        || base.ends_with(".test.ts")
        || base.ends_with(".test.js")
}

fn is_preceded_by_create_phrase(prompt_lower: &str, token: &str) -> bool {
    let tok_l = token.to_ascii_lowercase();
    let Some(pos) = prompt_lower.find(&tok_l) else {
        return false;
    };
    let mut start = pos.saturating_sub(32);
    while start < pos && !prompt_lower.is_char_boundary(start) {
        start += 1;
    }
    let raw_prefix = &prompt_lower[start..pos];
    let prefix = raw_prefix
        .rsplit_once(" and ")
        .map_or(raw_prefix, |(_, tail)| tail);
    [
        "new module",
        "new file",
        "create ",
        "into a new",
        "add a new",
        "write their list to",
        "write to ",
        "write ",
        "save to ",
        "output to ",
        "report to ",
        "produce ",
        "generate ",
        "dump ",
        "emit ",
    ]
    .iter()
    .any(|p| prefix.contains(p))
}

fn is_artifact_ext(path: &str) -> bool {
    const EXTS: &[&str] = &[".txt", ".csv", ".json", ".md"];
    EXTS.iter().any(|e| path.ends_with(e))
}

fn extract_prompt_output_artifacts(prompt: &str) -> Vec<String> {
    let pl = prompt.to_ascii_lowercase();
    let has_write_verb = [
        "write ", "save ", "create ", "produce ", "generate ", "dump ", "emit ", "output ",
        "report to ",
    ]
    .iter()
    .any(|v| pl.contains(v));
    let mut out = Vec::new();
    for path in extract_raw_prompt_paths_with(prompt, is_artifact_ext) {
        if is_preceded_by_create_phrase(&pl, &path)
            || ((path.ends_with(".txt") || path.ends_with(".csv")) && has_write_verb)
        {
            out.push(path);
        }
    }
    out
}

pub(crate) fn extract_prompt_target_edit_files(prompt: &str) -> Vec<String> {
    let pl = prompt.to_ascii_lowercase();
    let mut out = Vec::new();
    for path in extract_all_prompt_code_files(prompt) {
        let tok_l = path.to_ascii_lowercase();
        let mut is_readonly_ref = false;
        if let Some(pos) = pl.find(&tok_l) {
            let mut start = pos.saturating_sub(36);
            while start < pos && !pl.is_char_boundary(start) {
                start += 1;
            }
            let raw_prefix = &pl[start..pos];
            let prefix = raw_prefix
                .rsplit_once(" and ")
                .map_or(raw_prefix, |(_, tail)| tail);
            let prefix = prefix
                .rsplit_once('.')
                .map_or(prefix, |(_, tail)| tail);
            let prefix = prefix
                .rsplit_once(';')
                .map_or(prefix, |(_, tail)| tail);
            if [
                "zones in ",
                "helpers in ",
                "defined in ",
                "from ",
                "see ",
                "uses ",
                "read ",
                "do not change ",
                "do not edit ",
            ]
            .iter()
            .any(|p| prefix.contains(p))
            {
                is_readonly_ref = true;
            }
        }
        if !is_readonly_ref {
            out.push(path);
        }
    }
    out
}

fn extract_raw_prompt_paths_with(prompt: &str, allow_ext: fn(&str) -> bool) -> Vec<String> {
    let mut all = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in prompt.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '`' | '\'' | '"' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}'
            )
    }) {
        let cleaned = raw
            .trim_start_matches("./")
            .trim_end_matches(['.', ':', '!', '?']);
        if cleaned.is_empty()
            || cleaned.starts_with('/')
            || cleaned.contains("..")
            || cleaned.contains('*')
            || cleaned.contains("http")
            || !allow_ext(cleaned)
        {
            continue;
        }
        if !cleaned
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
        {
            continue;
        }
        if seen.insert(cleaned.to_string()) {
            all.push(cleaned.to_string());
        }
    }
    all
}

fn extract_raw_prompt_code_files(prompt: &str) -> Vec<String> {
    extract_raw_prompt_paths_with(prompt, is_code_ext)
}

/// All non-runner, non-test code filenames explicitly named in the user prompt.
pub(crate) fn extract_all_prompt_code_files(prompt: &str) -> Vec<String> {
    extract_raw_prompt_code_files(prompt)
        .into_iter()
        .filter(|p| !is_runner_file(p) && !is_test_code_file(p))
        .collect()
}

fn is_scoutable_ext(path: &str) -> bool {
    is_code_ext(path) || is_scout_doc_or_log_ext(path)
}

fn extract_prompt_scout_files(prompt: &str) -> Vec<String> {
    let pl = prompt.to_ascii_lowercase();
    let all: Vec<String> = extract_raw_prompt_paths_with(prompt, is_scoutable_ext)
        .into_iter()
        .filter(|p| {
            let base = p.rsplit('/').next().unwrap_or(p).to_ascii_lowercase();
            base != "anomalies.txt" && !is_preceded_by_create_phrase(&pl, p)
        })
        .collect();
    let non_runner: Vec<String> = all
        .iter()
        .filter(|p| !is_runner_file(p))
        .cloned()
        .collect();
    if !non_runner.is_empty() {
        non_runner.into_iter().take(MAX_SCOUT_FILES).collect()
    } else {
        all.into_iter().take(MAX_SCOUT_FILES).collect()
    }
}

/// 1. Zero-token Turn-0 parallel scout: emits `list_files`, an allowlisted read-only test
///    command explicitly named in the prompt, and up to 4 explicit code file reads in ONE
///    zero-token turn before the first LLM call.
pub fn try_zero_token_turn0_scout(
    req_json: &Value,
    dialect: UsageDialect,
) -> Option<Vec<SynthesizedToolCall>> {
    if !is_turn0(req_json, dialect) {
        return None;
    }
    let prompt = first_user_text(req_json, dialect)?;
    let mut calls: Vec<SynthesizedToolCall> = Vec::new();
    let mut idx = 0usize;

    if let Some(list_tool) = find_tool_name(req_json, &["list_files", "ls", "list_dir"]) {
        calls.push(SynthesizedToolCall {
            tool_name: list_tool,
            call_id: format!("call_scout_{idx}"),
            arguments: json!({}),
            family: "turn0_scout",
        });
        idx += 1;
    }

    if let Some(cmd) = extract_allowlisted_test_cmd(&prompt)
        && let Some(exec_tool) = find_tool_name(req_json, &["bash", "shell", "run_command"])
    {
        let key = find_exec_arg_key(req_json, &exec_tool);
        let mut args = serde_json::Map::new();
        args.insert(key, Value::String(cmd));
        calls.push(SynthesizedToolCall {
            tool_name: exec_tool,
            call_id: format!("call_scout_{idx}"),
            arguments: Value::Object(args),
            family: "turn0_scout",
        });
        idx += 1;
    }

    if let Some(read_tool) =
        find_tool_name(req_json, &["read_file", "read", "view_file", "get_file"])
    {
        let pkey = find_read_path_key(req_json, &read_tool);
        for path in extract_prompt_scout_files(&prompt) {
            if calls.len() >= MAX_SCOUT_CALLS {
                break;
            }
            let mut args = serde_json::Map::new();
            args.insert(pkey.clone(), Value::String(path));
            calls.push(SynthesizedToolCall {
                tool_name: read_tool.clone(),
                call_id: format!("call_scout_{idx}"),
                arguments: Value::Object(args),
                family: "turn0_scout",
            });
            idx += 1;
        }
    }

    (!calls.is_empty()).then_some(calls)
}

fn extract_quoted_identifiers(prompt: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for delim in ['`', '\'', '"'] {
        let mut rest = prompt;
        while let Some(open) = rest.find(delim) {
            let after = &rest[open + delim.len_utf8()..];
            let Some(close) = after.find(delim) else {
                break;
            };
            let inner = after[..close].trim();
            let ident = inner.split('.').next().unwrap_or(inner);
            if !ident.is_empty()
                && ident.len() <= 64
                && ident
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                out.insert(ident.to_ascii_lowercase());
            }
            rest = &after[close + delim.len_utf8()..];
        }
    }
    out
}

fn file_stem_lower(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.rsplit_once('.')
        .map_or(base, |(stem, _)| stem)
        .to_ascii_lowercase()
}

fn infer_test_cmd_from_workspace(files: &[String]) -> Option<&'static str> {
    let mut has_cargo = false;
    let mut has_run_tests = false;
    let mut has_run_checks = false;
    let mut has_py_test = false;
    let mut has_go_mod = false;
    for f in files {
        let base = f.rsplit('/').next().unwrap_or(f);
        if base == "run_tests.py" {
            has_run_tests = true;
        } else if base == "run_checks.py" {
            has_run_checks = true;
        } else if base == "Cargo.toml" {
            has_cargo = true;
        } else if base == "go.mod" {
            has_go_mod = true;
        } else if base.ends_with(".py") && (base.starts_with("test_") || base.ends_with("_test.py"))
        {
            has_py_test = true;
        }
    }
    if has_run_tests {
        Some("python3 run_tests.py")
    } else if has_run_checks {
        Some("python3 run_checks.py")
    } else if has_cargo {
        Some("cargo test --offline")
    } else if has_py_test {
        Some("python3 -m unittest -q")
    } else if has_go_mod {
        Some("go test ./...")
    } else {
        None
    }
}

fn extract_diag_matching_workspace_files(diag: &str, ws_files: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in diag.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '`' | '\'' | '"' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}'
            )
    }) {
        let clean = raw
            .trim_start_matches("./")
            .split(':')
            .next()
            .unwrap_or("")
            .trim_end_matches('.');
        if clean.is_empty() || !is_code_ext(clean) {
            continue;
        }
        let resolved = if let Some(exact) = ws_files.iter().find(|f| f.as_str() == clean) {
            Some(exact.clone())
        } else if clean.starts_with('/') {
            ws_files
                .iter()
                .find(|f| clean.ends_with(&format!("/{f}")))
                .cloned()
        } else {
            ws_files
                .iter()
                .find(|f| f.rsplit('/').next().unwrap_or(f.as_str()) == clean)
                .cloned()
        };
        if let Some(p) = resolved
            && seen.insert(p.clone())
        {
            out.push(p);
        }
    }
    out
}

fn glob_match_star(pat: &str, text: &str) -> bool {
    let parts: Vec<&str> = pat.split('*').collect();
    if parts.len() == 1 {
        return pat == text;
    }
    let Some(mut rest) = text.strip_prefix(parts[0]) else {
        return false;
    };
    let last = parts[parts.len() - 1];
    let Some(end_trimmed) = rest.strip_suffix(last) else {
        return false;
    };
    rest = end_trimmed;
    for mid in &parts[1..parts.len() - 1] {
        if mid.is_empty() {
            continue;
        }
        let Some(pos) = rest.find(mid) else {
            return false;
        };
        rest = &rest[pos + mid.len()..];
    }
    true
}

fn parse_numbered_glob_stem(tok: &str) -> Option<(String, u32, String)> {
    // Parse e.g. `m01_*.py` -> ("m", 1, "_.py")
    let clean = tok
        .trim_matches(|c: char| matches!(c, '`' | '\'' | '"' | ',' | ';' | '(' | ')' | '[' | ']'))
        .trim_start_matches("./");
    let (before_star, after_star) = clean.split_once('*')?;
    if after_star.contains('*') || before_star.is_empty() {
        return None;
    }
    let mut prefix_end = before_star.len();
    let sep = if before_star.ends_with('_') || before_star.ends_with('-') {
        let s = before_star.as_bytes()[before_star.len() - 1] as char;
        prefix_end -= 1;
        s.to_string()
    } else {
        String::new()
    };
    let mut digit_start = prefix_end;
    let b = before_star.as_bytes();
    while digit_start > 0 && b[digit_start - 1].is_ascii_digit() {
        digit_start -= 1;
    }
    if digit_start == prefix_end || digit_start == 0 {
        return None;
    }
    let prefix = &before_star[..digit_start];
    let num: u32 = before_star[digit_start..prefix_end].parse().ok()?;
    Some((prefix.to_string(), num, format!("{sep}{after_star}")))
}

fn extract_prompt_glob_matches(prompt: &str, ws_files: &[String]) -> Vec<String> {
    let pl = prompt.to_ascii_lowercase();
    let forbid_tests = pl.contains("do not edit the test")
        || pl.contains("do not change the test")
        || pl.contains("do not edit test");
    let allow_tests = !forbid_tests
        && ["update", "migrate", "edit"]
            .iter()
            .any(|k| pl.contains(k));

    let toks: Vec<&str> = prompt
        .split(|c: char| {
            c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}')
        })
        .map(|t| t.trim_matches(|c: char| matches!(c, '`' | '\'' | '"')).trim_start_matches("./"))
        .filter(|t| !t.is_empty())
        .collect();

    let mut matched = Vec::new();
    let mut seen = BTreeSet::new();

    // 1. Range patterns: `m01_*.py .. m14_*.py`
    for win in toks.windows(3) {
        if (win[1] == ".." || win[1] == "-" || win[1].eq_ignore_ascii_case("to"))
            && let (Some((p1, n1, s1)), Some((p2, n2, s2))) =
                (parse_numbered_glob_stem(win[0]), parse_numbered_glob_stem(win[2]))
            && p1 == p2
            && s1 == s2
            && n1 <= n2
            && n2 - n1 <= 64
        {
            let (sep, ext) = if let Some(rest) = s1.strip_prefix('_') {
                ("_", rest)
            } else if let Some(rest) = s1.strip_prefix('-') {
                ("-", rest)
            } else {
                ("", s1.as_str())
            };
            for f in ws_files {
                if !is_code_ext(f) || is_runner_file(f) {
                    continue;
                }
                if is_test_code_file(f) {
                    continue;
                }
                let base = f.rsplit('/').next().unwrap_or(f);
                if let Some(after_p) = base.strip_prefix(&p1)
                    && let Some(before_ext) = after_p.strip_suffix(ext)
                {
                    let num_part = if !sep.is_empty() {
                        before_ext.split_once(sep).map(|(d, _)| d)
                    } else {
                        let len = before_ext.bytes().take_while(u8::is_ascii_digit).count();
                        Some(&before_ext[..len])
                    };
                    if let Some(ds) = num_part
                        && !ds.is_empty()
                        && let Ok(val) = ds.parse::<u32>()
                        && (n1..=n2).contains(&val)
                        && seen.insert(f.clone())
                    {
                        matched.push(f.clone());
                    }
                }
            }
        }
    }

    // 2. Standalone simple `*` glob tokens (e.g., `m*.py`, `src/*.rs`).
    for tok in &toks {
        if !tok.contains('*')
            || tok.contains("http")
            || tok.starts_with('/')
            || tok.contains("..")
            || !is_code_ext(tok)
        {
            continue;
        }
        let is_test_pat = tok.to_ascii_lowercase().contains("test_");
        if is_test_pat && !allow_tests {
            continue;
        }
        for f in ws_files {
            if !is_code_ext(f) || is_runner_file(f) {
                continue;
            }
            if is_test_code_file(f) && !is_test_pat {
                continue;
            }
            let base = f.rsplit('/').next().unwrap_or(f);
            if (glob_match_star(tok, f) || (!tok.contains('/') && glob_match_star(tok, base)))
                && seen.insert(f.clone())
            {
                matched.push(f.clone());
            }
        }
    }

    matched.sort();
    matched.truncate(MAX_BOOT_GLOB_FILES);
    matched
}

fn is_failing_output_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "failed",
        "assertionerror",
        "traceback",
        "error[",
        "panicked at",
        "[exit 1",
        "[exit 2",
        "[exit 101",
    ]
    .iter()
    .any(|m| lower.contains(m))
}

/// Zero-token Turn-1 workspace bootstrap immediately following Turn-0 scout:
/// infers a read-only test command when Turn 0 didn't run one on a bug-fix prompt, and
/// pre-loads unread target code files resolved against `list_files` in one parallel batch.
pub fn try_zero_token_turn1_bootstrap(
    req_json: &Value,
    dialect: UsageDialect,
) -> Option<Vec<SynthesizedToolCall>> {
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };

    let mut assistant_count = 0usize;
    let mut scout_calls: BTreeMap<String, (String, Value)> = BTreeMap::new();
    match dialect {
        UsageDialect::OpenAiResponses => {
            let mut saw_fc = false;
            for item in items {
                if item.get("role").and_then(Value::as_str) == Some("assistant") {
                    assistant_count += 1;
                }
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    saw_fc = true;
                    let id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)?;
                    if !id.starts_with("call_scout_") {
                        return None;
                    }
                    let name = item.get("name").and_then(Value::as_str)?;
                    let args = item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .unwrap_or(Value::Null);
                    scout_calls.insert(id.to_string(), (name.to_string(), args));
                }
            }
            if !saw_fc || assistant_count > 1 {
                return None;
            }
        }
        _ => {
            for item in items {
                if item.get("role").and_then(Value::as_str) == Some("assistant") {
                    assistant_count += 1;
                    if assistant_count > 1 {
                        return None;
                    }
                    if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
                        for tc in tcs {
                            let id = tc.get("id").and_then(Value::as_str)?;
                            if !id.starts_with("call_scout_") {
                                return None;
                            }
                            let name = tc.pointer("/function/name").and_then(Value::as_str)?;
                            let args = tc
                                .pointer("/function/arguments")
                                .and_then(Value::as_str)
                                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                .unwrap_or(Value::Null);
                            scout_calls.insert(id.to_string(), (name.to_string(), args));
                        }
                    }
                    if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                        for b in blocks {
                            if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                                let id = b.get("id").and_then(Value::as_str)?;
                                if !id.starts_with("call_scout_") {
                                    return None;
                                }
                                let name = b.get("name").and_then(Value::as_str)?;
                                let args = b.get("input").cloned().unwrap_or(Value::Null);
                                scout_calls.insert(id.to_string(), (name.to_string(), args));
                            }
                        }
                    }
                }
            }
            if assistant_count != 1 {
                return None;
            }
        }
    }
    if scout_calls.is_empty() {
        return None;
    }

    let mut list_text: Option<String> = None;
    let mut failing_exec_outputs: Vec<String> = Vec::new();
    let mut ran_exec = false;
    let mut already_read: BTreeSet<String> = BTreeSet::new();
    for (name, args) in scout_calls.values() {
        let nl = name.to_ascii_lowercase();
        if matches!(nl.as_str(), "bash" | "shell" | "run_command") {
            ran_exec = true;
        } else if matches!(
            nl.as_str(),
            "read_file" | "read" | "view_file" | "get_file"
        ) && let Some(p) = ["path", "file_path", "filename"]
            .into_iter()
            .find_map(|k| args.get(k).and_then(Value::as_str))
        {
            let norm = p.trim_start_matches("./");
            already_read.insert(norm.to_string());
            if let Some(base) = norm.rsplit('/').next() {
                already_read.insert(base.to_string());
            }
        }
    }

    for item in items {
        let pairs: Vec<(Option<&str>, Option<&str>)> = match dialect {
            UsageDialect::OpenAi if item.get("role").and_then(Value::as_str) == Some("tool") => {
                vec![(
                    item.get("tool_call_id").and_then(Value::as_str),
                    item.get("content").and_then(Value::as_str),
                )]
            }
            UsageDialect::Anthropic => item
                .get("content")
                .and_then(Value::as_array)
                .map(|bs| {
                    bs.iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                        .map(|b| {
                            (
                                b.get("tool_use_id").and_then(Value::as_str),
                                b.get("content").and_then(Value::as_str),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default(),
            UsageDialect::OpenAiResponses
                if item.get("type").and_then(Value::as_str) == Some("function_call_output") =>
            {
                vec![(
                    item.get("call_id").and_then(Value::as_str),
                    item.get("output").and_then(Value::as_str),
                )]
            }
            _ => Vec::new(),
        };
        for (cid_opt, txt_opt) in pairs {
            let (Some(cid), Some(txt)) = (cid_opt, txt_opt) else {
                continue;
            };
            let Some((name, args)) = scout_calls.get(cid) else {
                continue;
            };
            let nl = name.to_ascii_lowercase();
            if matches!(nl.as_str(), "list_files" | "ls" | "list_dir") {
                list_text = Some(txt.to_string());
            } else if is_failing_output_text(txt)
                && (matches!(nl.as_str(), "bash" | "shell" | "run_command")
                    || (matches!(
                        nl.as_str(),
                        "read_file" | "read" | "view_file" | "get_file"
                    ) && ["path", "file_path", "filename"]
                        .into_iter()
                        .find_map(|k| args.get(k).and_then(Value::as_str))
                        .is_some_and(|p| p.ends_with(".log") || p.ends_with(".txt"))))
            {
                failing_exec_outputs.push(txt.to_string());
            }
        }
    }

    let listing = list_text?;
    let ws_files: Vec<String> = listing
        .lines()
        .map(|l| l.trim().trim_start_matches("./"))
        .filter(|l| !l.is_empty() && !l.contains(' ') && !l.starts_with('('))
        .map(str::to_string)
        .collect();
    if ws_files.is_empty() {
        return None;
    }

    let prompt = first_user_text(req_json, dialect)?;
    let pl = prompt.to_ascii_lowercase();
    let has_fail_cue = ["fail", "bug", "broken", "fix"]
        .iter()
        .any(|kw| pl.contains(kw));
    let has_impl_cue = ["implement ", "notimplementederror", "todo!()"]
        .iter()
        .any(|kw| pl.contains(kw));
    let mut calls: Vec<SynthesizedToolCall> = Vec::new();
    let mut idx = 0usize;

    // A: Infer read-only test command when Turn 0 didn't run one on a bug-fix or implementation prompt.
    if !ran_exec
        && (has_fail_cue || has_impl_cue)
        && let Some(cmd) = infer_test_cmd_from_workspace(&ws_files)
        && let Some(exec_tool) = find_tool_name(req_json, &["bash", "shell", "run_command"])
    {
        let key = find_exec_arg_key(req_json, &exec_tool);
        let mut args = serde_json::Map::new();
        args.insert(key, Value::String(cmd.to_string()));
        calls.push(SynthesizedToolCall {
            tool_name: exec_tool,
            call_id: format!("call_boot_{idx}"),
            arguments: Value::Object(args),
            family: "turn1_bootstrap",
        });
        idx += 1;
    }

    // B: Pre-load unread target code files resolved against `list_files`.
    if let Some(read_tool) =
        find_tool_name(req_json, &["read_file", "read", "view_file", "get_file"])
    {
        let pkey = find_read_path_key(req_json, &read_tool);
        let mut queued: BTreeSet<String> = BTreeSet::new();
        let is_unread = |p: &str, ar: &BTreeSet<String>, q: &BTreeSet<String>| {
            let base = p.rsplit('/').next().unwrap_or(p);
            !ar.contains(p) && !ar.contains(base) && !q.contains(p)
        };

        // 1. Unread non-test code files matching backticked/quoted identifiers in prompt.
        // Cap pre-reads on large repos (> 40 files) to avoid flooding Turn-1 context.
        let is_large_repo = ws_files.len() > 40;
        let stem_cap = if is_large_repo {
            MAX_BOOT_LARGE_REPO_FILES
        } else {
            MAX_BOOT_STEM_FILES
        };
        let total_cap = if is_large_repo {
            MAX_BOOT_LARGE_REPO_FILES + usize::from(!ran_exec && has_fail_cue)
        } else {
            MAX_BOOT_TOTAL_CALLS
        };
        let quoted = extract_quoted_identifiers(&prompt);
        let span_ret = aessence::tiny_models::TinySpanRetriever::pretrained_default();
        let mut stem_candidates: Vec<(usize, String, f32)> = Vec::new();
        for (oi, f) in ws_files.iter().enumerate() {
            if !is_code_ext(f) || is_runner_file(f) || is_test_code_file(f) {
                continue;
            }
            let stem = file_stem_lower(f);
            if quoted.contains(&stem) && is_unread(f, &already_read, &queued) {
                let sc = if is_large_repo {
                    span_ret.score(&prompt, f, "")
                } else {
                    0.0
                };
                stem_candidates.push((oi, f.clone(), sc));
            }
        }
        if is_large_repo && stem_candidates.len() > stem_cap {
            stem_candidates.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        }
        for (_, f, _) in stem_candidates.into_iter().take(stem_cap) {
            queued.insert(f.clone());
            let mut args = serde_json::Map::new();
            args.insert(pkey.clone(), Value::String(f));
            calls.push(SynthesizedToolCall {
                tool_name: read_tool.clone(),
                call_id: format!("call_boot_{idx}"),
                arguments: Value::Object(args),
                family: "turn1_bootstrap",
            });
            idx += 1;
        }

        // 1b. Unread non-test code files matched by prompt glob/range patterns (e.g., `m01_*.py .. m14_*.py`).
        let mut glob_candidates: Vec<(usize, String, f32)> = extract_prompt_glob_matches(&prompt, &ws_files)
            .into_iter()
            .enumerate()
            .filter(|(_, f)| is_unread(f, &already_read, &queued))
            .map(|(oi, f)| {
                let sc = if is_large_repo {
                    span_ret.score(&prompt, &f, "")
                } else {
                    0.0
                };
                (oi, f, sc)
            })
            .collect();
        if is_large_repo && glob_candidates.len() > total_cap.saturating_sub(calls.len()) {
            glob_candidates.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        }
        for (_, f, _) in glob_candidates {
            if calls.len() >= total_cap {
                break;
            }
            if is_unread(&f, &already_read, &queued) {
                queued.insert(f.clone());
                let mut args = serde_json::Map::new();
                args.insert(pkey.clone(), Value::String(f));
                calls.push(SynthesizedToolCall {
                    tool_name: read_tool.clone(),
                    call_id: format!("call_boot_{idx}"),
                    arguments: Value::Object(args),
                    family: "turn1_bootstrap",
                });
                idx += 1;
            }
        }

        // 1c. Natural-language fallback when quoted stems & globs found nothing on a multi-file repo.
        let non_test_code_count = ws_files
            .iter()
            .filter(|f| is_code_ext(f) && !is_runner_file(f) && !is_test_code_file(f))
            .count();
        if queued.is_empty() && non_test_code_count >= 4 {
            let p_low = prompt.to_ascii_lowercase();
            let wants_tests = p_low.contains("test")
                || p_low.contains("pytest")
                || p_low.contains("unittest")
                || p_low.contains("assert");
            let mut nl_cands: Vec<(usize, &String, f32)> = ws_files
                .iter()
                .enumerate()
                .filter(|(_, f)| {
                    is_code_ext(f)
                        && !is_runner_file(f)
                        && (wants_tests || !is_test_code_file(f))
                        && is_unread(f, &already_read, &queued)
                })
                .map(|(oi, f)| (oi, f, span_ret.score(&prompt, f, "")))
                .filter(|(_, _, sc)| *sc >= 0.35)
                .collect();
            nl_cands.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
            for (_, f, _) in nl_cands.into_iter().take(2) {
                if calls.len() >= total_cap {
                    break;
                }
                queued.insert(f.clone());
                let mut args = serde_json::Map::new();
                args.insert(pkey.clone(), Value::String(f.clone()));
                calls.push(SynthesizedToolCall {
                    tool_name: read_tool.clone(),
                    call_id: format!("call_boot_{idx}"),
                    arguments: Value::Object(args),
                    family: "turn1_bootstrap",
                });
                idx += 1;
            }
        }

        // 2. Unread code files referenced in any Turn-0 failing bash or distilled .log output.
        for diag in &failing_exec_outputs {
            for f in extract_diag_matching_workspace_files(diag, &ws_files) {
                if calls.len() >= MAX_BOOT_TOTAL_CALLS {
                    break;
                }
                if is_unread(&f, &already_read, &queued) {
                    queued.insert(f.clone());
                    let mut args = serde_json::Map::new();
                    args.insert(pkey.clone(), Value::String(f));
                    calls.push(SynthesizedToolCall {
                        tool_name: read_tool.clone(),
                        call_id: format!("call_boot_{idx}"),
                        arguments: Value::Object(args),
                        family: "turn1_bootstrap",
                    });
                    idx += 1;
                }
            }
        }

        // 3. Small workspace (<= 6 code files excluding runners): pre-load remaining unread code
        //    files, plus small spec/data files and test files when <= 20 total files (cap 10 calls).
        let code_files: Vec<&String> = ws_files
            .iter()
            .filter(|f| is_code_ext(f) && !is_runner_file(f))
            .collect();
        let include_tests = has_fail_cue || !failing_exec_outputs.is_empty() || ws_files.len() <= 20;
        let is_lockfile = |f: &str| {
            let base = f.rsplit('/').next().unwrap_or(f).to_ascii_lowercase();
            matches!(
                base.as_str(),
                "cargo.lock" | "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock"
            )
        };
        if code_files.len() <= 6 {
            for f in code_files {
                if calls.len() >= MAX_BOOT_SMALL_WS_CALLS {
                    break;
                }
                if is_test_code_file(f) && !include_tests {
                    continue;
                }
                if is_unread(f, &already_read, &queued) {
                    queued.insert(f.clone());
                    let mut args = serde_json::Map::new();
                    args.insert(pkey.clone(), Value::String(f.clone()));
                    calls.push(SynthesizedToolCall {
                        tool_name: read_tool.clone(),
                        call_id: format!("call_boot_{idx}"),
                        arguments: Value::Object(args),
                        family: "turn1_bootstrap",
                    });
                    idx += 1;
                }
            }
            if ws_files.len() <= 20 {
                for f in &ws_files {
                    if calls.len() >= MAX_BOOT_SMALL_WS_CALLS {
                        break;
                    }
                    let base = f.rsplit('/').next().unwrap_or(f).to_ascii_lowercase();
                    if !is_scout_doc_or_log_ext(f)
                        || is_lockfile(f)
                        || base == "anomalies.txt"
                        || is_preceded_by_create_phrase(&pl, f)
                    {
                        continue;
                    }
                    if is_unread(f, &already_read, &queued) {
                        queued.insert(f.clone());
                        let mut args = serde_json::Map::new();
                        args.insert(pkey.clone(), Value::String(f.clone()));
                        calls.push(SynthesizedToolCall {
                            tool_name: read_tool.clone(),
                            call_id: format!("call_boot_{idx}"),
                            arguments: Value::Object(args),
                            family: "turn1_bootstrap",
                        });
                        idx += 1;
                    }
                }
            }
        }
    }

    (!calls.is_empty()).then_some(calls)
}

fn is_allowlisted_check_invocation(cmd: &str) -> bool {
    let t = cmd.trim();
    if t.contains('|')
        || t.contains(';')
        || t.contains("&&")
        || t.contains("||")
        || t.contains('>')
        || t.contains('<')
        || t.contains('`')
        || t.contains("$(")
    {
        return false;
    }
    let cl = t.to_ascii_lowercase();
    [
        "run_tests.py",
        "run_checks.py",
        "unittest",
        "pytest",
        "cargo test",
    ]
    .iter()
    .any(|kw| cl.contains(kw))
}

fn is_clean_inline_self_test(
    cmd: &str,
    edited_paths: &BTreeSet<String>,
    req_callables: &[String],
) -> bool {
    let t = cmd.trim();
    if t.is_empty()
        || t.contains('|')
        || t.contains('>')
        || t.contains('<')
        || t.contains("||")
        || t.contains('`')
        || t.contains("$(")
    {
        return false;
    }
    let tl = t.to_ascii_lowercase();
    if tl.starts_with("rm ") || tl.starts_with("mv ") || tl.starts_with("git ") {
        return false;
    }
    let mut after_env = t;
    while let Some(first_tok) = after_env.split_whitespace().next() {
        if first_tok.starts_with("PYTHONPATH=") {
            after_env = after_env[first_tok.len()..].trim_start();
        } else {
            break;
        }
    }
    let after_env_l = after_env.to_ascii_lowercase();
    let is_py_c = after_env_l.starts_with("python3 -c ")
        || after_env_l.starts_with("python -c ")
        || after_env_l.starts_with("python3 -c\"")
        || after_env_l.starts_with("python -c\"")
        || after_env_l.starts_with("python3 -c'")
        || after_env_l.starts_with("python -c'");
    if !is_py_c {
        return false;
    }
    const CUES: &[&str] = &[
        "assert",
        "unittest",
        "main(",
        "print(",
        "==",
        "!=",
        "Error",
        "exit",
    ];
    if !CUES.iter().any(|cue| t.contains(cue)) {
        return false;
    }
    let refs_edited_stem = edited_paths
        .iter()
        .filter(|p| p.ends_with(".py") && !is_test_code_file(p))
        .any(|p| {
            let stem = file_stem_lower(p);
            !stem.is_empty() && tl.contains(&stem)
        });
    let refs_callable = req_callables
        .iter()
        .any(|sym| !sym.is_empty() && tl.contains(&sym.to_ascii_lowercase()));
    refs_edited_stem || refs_callable
}

fn is_read_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "read_file" | "read" | "view_file" | "get_file"
    )
}

fn extract_edit_blob_from_args(v: &Value) -> Option<String> {
    ["new_string", "new_str", "new_text", "replacement", "content"]
        .into_iter()
        .find_map(|k| v.get(k).and_then(Value::as_str))
        .map(str::to_string)
}

fn extract_prompt_required_callables(prompt: &str) -> Vec<String> {
    const IGNORE: &[&str] = &[
        "int", "str", "dict", "list", "set", "tuple", "len", "print", "range", "open", "json",
        "sum", "min", "max", "abs", "sorted", "type", "repr", "bool", "float", "bytes", "none",
    ];
    let mut out = Vec::new();
    let mut rest = prompt;
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('`') else {
            break;
        };
        let span = after[..close].trim();
        rest = &after[close + 1..];
        let Some((before_paren, _)) = span.split_once('(') else {
            continue;
        };
        let raw_ident = before_paren
            .trim()
            .rsplit('.')
            .next()
            .unwrap_or("")
            .trim();
        if raw_ident.len() >= 3
            && raw_ident.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            && raw_ident.as_bytes()[0].is_ascii_lowercase()
            && !IGNORE.contains(&raw_ident)
            && !out.contains(&raw_ident.to_string())
        {
            out.push(raw_ident.to_string());
        }
    }
    out
}

fn is_edit_or_write_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "edit_file" | "write_file" | "apply_patch" | "str_replace_editor" | "edit" | "write"
    )
}

fn is_exec_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "bash" | "shell" | "run_command"
    )
}

fn extract_cmd_from_args(v: &Value) -> Option<String> {
    ["command", "cmd", "CommandLine"]
        .into_iter()
        .find_map(|k| v.get(k).and_then(Value::as_str))
        .map(str::to_string)
}

fn output_is_clean_green(text: &str) -> bool {
    let has_fail_marker = [
        "FAILED",
        "FAIL ",
        "\nFAIL",
        "=skipped",
        "ERROR:",
        "Traceback",
        "AssertionError",
        "error[",
        "panicked at",
        "[exit 1",
        "[exit 2",
        "[exit 101",
        "error: command timed out",
    ]
    .iter()
    .any(|m| text.contains(m));
    if has_fail_marker {
        return false;
    }
    if text.lines().any(|l| {
        let tl = l.to_ascii_lowercase();
        tl.contains(" failed") && !tl.contains("0 failed")
    }) {
        return false;
    }
    if text.trim_start().starts_with("[exit 0]") {
        return true;
    }
    if text.contains("test result: ok.") && text.contains("0 failed") {
        return true;
    }
    text.lines().any(|l| l.trim() == "OK") && text.contains("Ran ")
}

fn has_unquoted_shell_meta(cmd: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let bytes = cmd.as_bytes();
    for i in 0..bytes.len() {
        let b = bytes[i];
        if escape {
            escape = false;
            continue;
        }
        if b == b'\\' && !in_single {
            escape = true;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if b == b'"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if in_single || in_double {
            if b == b'`' || (b == b'$' && bytes.get(i + 1) == Some(&b'(')) {
                return true;
            }
            continue;
        }
        if matches!(b, b'|' | b'>' | b'<' | b';' | b'`')
            || (b == b'$' && bytes.get(i + 1) == Some(&b'('))
        {
            return true;
        }
    }
    in_single || in_double
}

fn split_unquoted_and(cmd: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let mut start = 0usize;
    let bytes = cmd.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if escape {
            escape = false;
            i += 1;
            continue;
        }
        if b == b'\\' && !in_single {
            escape = true;
            i += 1;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if b == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double && b == b'&' && bytes.get(i + 1) == Some(&b'&') {
            out.push(cmd[start..i].trim());
            i += 2;
            start = i;
            continue;
        }
        i += 1;
    }
    out.push(cmd[start..].trim());
    out
}

fn classify_clean_check_command(
    cmd: &str,
    prompt_l: &str,
    edited_paths: &BTreeSet<String>,
    req_callables: &[String],
) -> (bool, bool) {
    let t = cmd.trim();
    if t.is_empty() || has_unquoted_shell_meta(t) {
        return (false, false);
    }
    let segments = split_unquoted_and(t);
    if segments.is_empty() || segments.len() > 3 || segments.iter().any(|s| s.is_empty()) {
        return (false, false);
    }
    let mut any_allow = false;
    let mut any_self = false;
    for seg in segments {
        let allow_ok = is_allowlisted_check_invocation(seg)
            && ["run_tests.py", "run_checks.py"]
                .iter()
                .all(|s| !prompt_l.contains(s) || seg.to_ascii_lowercase().contains(s));
        let self_ok = is_clean_inline_self_test(seg, edited_paths, req_callables);
        if !allow_ok && !self_ok {
            return (false, false);
        }
        any_allow |= allow_ok;
        any_self |= self_ok;
    }
    (any_allow, any_self)
}

/// 2. Zero-token post-green completion: when a non-refactor task has at least one successful
///    edit/write and the very last tool result is a clean exit-0 pass of an allowlisted test
///    runner matching any explicit runner named in Turn 0, return `"All checks pass."` at
///    0 LLM tokens in <1 ms.
pub fn try_zero_token_post_green_reply(
    req_json: &Value,
    dialect: UsageDialect,
) -> Option<String> {
    let first_u = first_user_text(req_json, dialect)?;
    let prompt_l = first_u.to_ascii_lowercase();
    let req_callables = extract_prompt_required_callables(&first_u);
    let is_refactor = is_broad_refactor_intent(&first_u);
    let required_artifacts = extract_prompt_output_artifacts(&first_u);
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    if items.len() < 3 {
        return None;
    }

    type CallMeta = (String, Option<String>, Option<String>, Option<String>);
    let mut call_meta: BTreeMap<String, CallMeta> = BTreeMap::new();
    let mut edit_succeeded = false;
    let mut edited_paths: BTreeSet<String> = BTreeSet::new();
    let mut edited_texts: BTreeMap<String, String> = BTreeMap::new();
    let mut read_texts: BTreeMap<String, String> = BTreeMap::new();
    let mut saw_prior_test_failure = false;
    let mut saw_allowlisted_green_after_edits = false;
    let mut saw_self_test_green_after_edits = false;
    let extract_path_from_args = |v: &Value| {
        ["path", "file_path", "filename"]
            .into_iter()
            .find_map(|k| v.get(k).and_then(Value::as_str))
            .map(|p| p.trim().trim_start_matches("./").to_string())
    };
    let last_idx = items.len().saturating_sub(1);
    for (item_idx, item) in items.iter().enumerate() {
        if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                if let Some(id) = tc.get("id").and_then(Value::as_str)
                    && let Some(name) = tc.pointer("/function/name").and_then(Value::as_str)
                {
                    let parsed = tc
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .and_then(|s| serde_json::from_str::<Value>(s).ok());
                    let cmd = parsed.as_ref().and_then(extract_cmd_from_args);
                    let path = parsed.as_ref().and_then(extract_path_from_args);
                    let blob = parsed.as_ref().and_then(extract_edit_blob_from_args);
                    call_meta.insert(id.to_string(), (name.to_string(), cmd, path, blob));
                }
            }
        }
        if let Some(blocks) = item.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(id) = b.get("id").and_then(Value::as_str)
                    && let Some(name) = b.get("name").and_then(Value::as_str)
                {
                    let cmd = b.get("input").and_then(extract_cmd_from_args);
                    let path = b.get("input").and_then(extract_path_from_args);
                    let blob = b.get("input").and_then(extract_edit_blob_from_args);
                    call_meta.insert(id.to_string(), (name.to_string(), cmd, path, blob));
                }
            }
        }
        if item.get("type").and_then(Value::as_str) == Some("function_call")
            && let Some(id) = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
            && let Some(name) = item.get("name").and_then(Value::as_str)
        {
            let parsed = item
                .get("arguments")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok());
            let cmd = parsed.as_ref().and_then(extract_cmd_from_args);
            let path = parsed.as_ref().and_then(extract_path_from_args);
            let blob = parsed.as_ref().and_then(extract_edit_blob_from_args);
            call_meta.insert(id.to_string(), (name.to_string(), cmd, path, blob));
        }

        // Track successful edit/write results and prior failing exec runs.
        let result_pairs: Vec<(Option<&str>, Option<&str>)> = match dialect {
            UsageDialect::OpenAi if item.get("role").and_then(Value::as_str) == Some("tool") => {
                vec![(
                    item.get("tool_call_id").and_then(Value::as_str),
                    item.get("content").and_then(Value::as_str),
                )]
            }
            UsageDialect::Anthropic => item
                .get("content")
                .and_then(Value::as_array)
                .map(|bs| {
                    bs.iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                        .map(|b| {
                            (
                                b.get("tool_use_id").and_then(Value::as_str),
                                b.get("content").and_then(Value::as_str),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default(),
            UsageDialect::OpenAiResponses
                if item.get("type").and_then(Value::as_str) == Some("function_call_output") =>
            {
                vec![(
                    item.get("call_id").and_then(Value::as_str),
                    item.get("output").and_then(Value::as_str),
                )]
            }
            _ => Vec::new(),
        };
        for (cid_opt, txt_opt) in result_pairs {
            let (Some(cid), Some(txt)) = (cid_opt, txt_opt) else {
                continue;
            };
            let Some((name, cmd_opt, path_opt, blob_opt)) = call_meta.get(cid) else {
                continue;
            };
            if is_edit_or_write_name(name) {
                let tl = txt.trim().to_ascii_lowercase();
                if !tl.starts_with("error") && !tl.starts_with("edit failed") {
                    edit_succeeded = true;
                    if let Some(p) = path_opt {
                        edited_paths.insert(p.clone());
                        if let Some(b) = blob_opt {
                            edited_texts.entry(p.clone()).or_default().push_str(b);
                            edited_texts.entry(p.clone()).or_default().push('\n');
                        }
                        if !is_test_code_file(p) {
                            saw_allowlisted_green_after_edits = false;
                            saw_self_test_green_after_edits = false;
                        }
                    } else {
                        saw_allowlisted_green_after_edits = false;
                        saw_self_test_green_after_edits = false;
                    }
                }
            } else if is_read_name(name) {
                if let Some(p) = path_opt {
                    read_texts.entry(p.clone()).or_default().push_str(txt);
                }
            } else if is_exec_name(name) {
                if item_idx < last_idx && is_failing_output_text(txt) {
                    saw_prior_test_failure = true;
                }
                if edit_succeeded
                    && output_is_clean_green(txt)
                    && let Some(c) = cmd_opt.as_deref()
                {
                    let (allow_ok, self_ok) =
                        classify_clean_check_command(c, &prompt_l, &edited_paths, &req_callables);
                    saw_allowlisted_green_after_edits |= allow_ok;
                    saw_self_test_green_after_edits |= self_ok;
                }
            }
        }
    }
    if !edit_succeeded {
        return None;
    }

    let last = items.last()?;
    let (last_cid, last_txt) = match dialect {
        UsageDialect::OpenAi => {
            if last.get("role").and_then(Value::as_str) != Some("tool") {
                return None;
            }
            (
                last.get("tool_call_id").and_then(Value::as_str)?,
                last.get("content").and_then(Value::as_str)?,
            )
        }
        UsageDialect::Anthropic => {
            let b = last
                .get("content")
                .and_then(Value::as_array)?
                .last()?;
            if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                return None;
            }
            (
                b.get("tool_use_id").and_then(Value::as_str)?,
                b.get("content").and_then(Value::as_str)?,
            )
        }
        UsageDialect::OpenAiResponses => {
            if last.get("type").and_then(Value::as_str) != Some("function_call_output") {
                return None;
            }
            (
                last.get("call_id").and_then(Value::as_str)?,
                last.get("output").and_then(Value::as_str)?,
            )
        }
    };
    let is_local_verified_batch =
        last_cid.starts_with("call_local_") || last_cid.starts_with("call_ws_verify_");
    if required_artifacts
        .iter()
        .any(|art| !edited_paths.contains(art.trim_start_matches("./")))
    {
        return None;
    }
    if is_refactor && edited_paths.len() < 4 && !is_local_verified_batch {
        return None;
    }

    // Red->Edit->Green OR All-Target-Files-Edited->Green OR verified local batch guard:
    if !saw_prior_test_failure && !is_local_verified_batch {
        let expected_files = extract_prompt_target_edit_files(&first_u);
        if !expected_files.is_empty()
            && expected_files.iter().any(|f| !edited_paths.contains(f))
        {
            return None;
        }
    }

    // 3-part scoped-necessity soundness guards for non-local-oracle batches:
    if !is_local_verified_batch {
        let pl = first_u.to_ascii_lowercase();
        // Guard A: every callable signature named in backticks in the prompt must be defined.
        if !edited_texts.is_empty() {
            for sym in &req_callables {
                let pat1 = format!("def {sym}(");
                let pat2 = format!("def {sym} (");
                let pat3 = format!("fn {sym}(");
                let in_edit = edited_texts
                    .values()
                    .any(|b| b.contains(&pat1) || b.contains(&pat2) || b.contains(&pat3));
                let already_impl = read_texts.values().any(|orig| {
                    orig.contains(&pat1)
                        && !orig.contains("NotImplementedError")
                        && !orig.contains("todo!()")
                });
                if !in_edit && !already_impl {
                    return None;
                }
            }
        }
        // Guard B: uncovered starter test suite (hidden tests / user asked to write tests).
        if pl.contains("write the tests yourself")
            || pl.contains("will be run")
            || (pl.contains("more cases will be checked") && !saw_prior_test_failure)
        {
            let added_test = edited_paths.iter().any(|p| is_test_code_file(p));
            if !added_test && !saw_self_test_green_after_edits {
                return None;
            }
        }
        // Guard C: docstring `Raise ValueError` contract preservation on Python files.
        for (path, new_blob) in &edited_texts {
            if path.ends_with(".py")
                && let Some(orig_src) = read_texts.get(path)
            {
                let orig_count = orig_src.to_ascii_lowercase().matches("raise valueerror").count();
                if orig_count >= 2 && new_blob.matches("ValueError").count() < orig_count {
                    return None;
                }
            }
        }
    }

    let (last_name, last_cmd, _, _) = call_meta.get(last_cid)?;
    if !is_exec_name(last_name) {
        return None;
    }
    let cmd = last_cmd.as_deref()?;
    let (last_allow, last_self) =
        classify_clean_check_command(cmd, &prompt_l, &edited_paths, &req_callables);
    if !last_allow && !(last_self && saw_allowlisted_green_after_edits) {
        return None;
    }
    if !output_is_clean_green(last_txt) {
        return None;
    }
    Some("All checks pass.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn0_scout_batches_list_test_and_prompt_files_only_on_turn0() {
        let req = json!({
            "tools": [
                { "type": "function", "function": { "name": "list_files", "parameters": { "type": "object", "properties": {} } } },
                { "type": "function", "function": { "name": "read_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "bash", "parameters": { "type": "object", "properties": { "command": { "type": "string" } } } } }
            ],
            "messages": [
                { "role": "system", "content": "Be concise." },
                { "role": "user", "content": "Run `python3 run_tests.py` and fix `wrap.py`, `csvline.py`, and `dates.py`." }
            ]
        });
        let calls = try_zero_token_turn0_scout(&req, UsageDialect::OpenAi).expect("scout");
        assert_eq!(calls.len(), 5);
        assert_eq!(calls[0].tool_name, "list_files");
        assert_eq!(calls[1].tool_name, "bash");
        assert_eq!(calls[1].arguments["command"], "python3 run_tests.py");
        assert_eq!(calls[2].arguments["path"], "wrap.py");

        let mut turn1 = req.clone();
        turn1["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "role": "assistant", "content": "checking" }));
        assert!(try_zero_token_turn0_scout(&turn1, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn post_green_reply_fires_only_after_edit_and_clean_check_and_skips_refactors() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Fix `python3 run_tests.py`." },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"a.py\",\"old_string\":\"1\",\"new_string\":\"2\"}" } }] },
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 run_tests.py\"}" } }] },
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nAll suites passed." }
            ]
        });
        assert_eq!(
            try_zero_token_post_green_reply(&req, UsageDialect::OpenAi).as_deref(),
            Some("All checks pass.")
        );

        let mut refactor = req.clone();
        refactor["messages"][0]["content"] = json!("Migrate every module to a dataclass.");
        assert!(try_zero_token_post_green_reply(&refactor, UsageDialect::OpenAi).is_none());

        let mut fail = req.clone();
        fail["messages"][4]["content"] = json!("[exit 1]\nFAILED test_a");
        assert!(try_zero_token_post_green_reply(&fail, UsageDialect::OpenAi).is_none());

        // Non-failing multi-file prompt: must NOT reply early when only one named file was edited.
        let partial_multi = json!({
            "messages": [
                { "role": "user", "content": "Move parse_duration from `cli.py` into new module `durations.py` and update `scheduler.py`." },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "write_file", "arguments": "{\"path\":\"durations.py\",\"content\":\"def f(): pass\"}" } }] },
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } }] },
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nRan 3 tests\nOK" }
            ]
        });
        assert!(try_zero_token_post_green_reply(&partial_multi, UsageDialect::OpenAi).is_none());

        // Piped shell commands can mask exit status via `tail`/`grep` -> must NOT trigger post_green.
        let piped_fail = json!({
            "messages": [
                { "role": "user", "content": "Fix `python3 run_tests.py`." },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"wrap.py\",\"old_string\":\"1\",\"new_string\":\"2\"}" } }] },
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 run_tests.py | tail -n 20\"}" } }] },
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nSUMMARY wrap=2 failed, csvline=skipped" }
            ]
        });
        assert!(try_zero_token_post_green_reply(&piped_fail, UsageDialect::OpenAi).is_none());

        // Plain command with `[exit 0]` but `FAIL ` line must NOT trigger post_green.
        let plain_fail_line = json!({
            "messages": [
                { "role": "user", "content": "Fix `python3 run_tests.py`." },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"wrap.py\",\"old_string\":\"1\",\"new_string\":\"2\"}" } }] },
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 run_tests.py\"}" } }] },
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nFAIL wrap.x#1" }
            ]
        });
        assert!(try_zero_token_post_green_reply(&plain_fail_line, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn turn0_skips_new_module_files_and_turn1_bootstrap_handles_small_rust_and_refactor_repos() {
        let tools = json!([
            { "type": "function", "function": { "name": "list_files", "parameters": { "type": "object", "properties": {} } } },
            { "type": "function", "function": { "name": "read_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" } } } } },
            { "type": "function", "function": { "name": "bash", "parameters": { "type": "object", "properties": { "command": { "type": "string" } } } } }
        ]);
        let refactor_t0 = json!({
            "tools": tools.clone(),
            "messages": [{ "role": "user", "content": "Move helper from `cli.py` into a new module `durations.py` and update `scheduler.py`." }]
        });
        let c0 = try_zero_token_turn0_scout(&refactor_t0, UsageDialect::OpenAi).unwrap();
        let read_paths: Vec<&str> = c0
            .iter()
            .filter_map(|c| c.arguments.get("path").and_then(Value::as_str))
            .collect();
        assert!(read_paths.contains(&"cli.py") && read_paths.contains(&"scheduler.py"));
        assert!(!read_paths.contains(&"durations.py"), "must skip newly created module: {read_paths:?}");

        // Turn-1 bootstrap on small failing Python repo infers unittest + loads unread files.
        let py_t1 = json!({
            "tools": tools.clone(),
            "messages": [
                { "role": "user", "content": "The unit tests fail. Find the bug and fix it." },
                { "role": "assistant", "tool_calls": [{ "id": "call_scout_0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } }] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": "textutil.py\ntest_textutil.py" }
            ]
        });
        let b_py = try_zero_token_turn1_bootstrap(&py_t1, UsageDialect::OpenAi).expect("py boot");
        assert!(b_py.iter().any(|c| c.tool_name == "bash" && c.arguments["command"] == "python3 -m unittest -q"));
        assert!(b_py.iter().any(|c| c.arguments.get("path").and_then(Value::as_str) == Some("textutil.py")));
        assert!(b_py.iter().any(|c| c.arguments.get("path").and_then(Value::as_str) == Some("test_textutil.py")));

        // Turn-1 bootstrap on Rust crate resolves failing files from bash output.
        let rs_t1 = json!({
            "tools": tools.clone(),
            "messages": [
                { "role": "user", "content": "`cargo test` fails. Fix the bug." },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_scout_0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } },
                    { "id": "call_scout_1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"cargo test\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": "Cargo.toml\nsrc/lib.rs\ntests/rounding.rs" },
                { "role": "tool", "tool_call_id": "call_scout_1", "content": "[exit 101]\npanicked at tests/rounding.rs:5:5\ntest result: FAILED." }
            ]
        });
        let b_rs = try_zero_token_turn1_bootstrap(&rs_t1, UsageDialect::OpenAi).expect("rs boot");
        let rs_reads: Vec<&str> = b_rs.iter().filter_map(|c| c.arguments.get("path").and_then(Value::as_str)).collect();
        assert!(rs_reads.contains(&"src/lib.rs") && rs_reads.contains(&"tests/rounding.rs"));

        // Turn-1 bootstrap on refactor repo with backticked bare module stems skips test_*.py.
        let mod_t1 = json!({
            "tools": tools,
            "messages": [
                { "role": "user", "content": "Migrate every module (`loader`, `queries`, `pricing`, `reports`, `stock`, `merge`, `export`, `validate`, `cli`) to Record." },
                { "role": "assistant", "tool_calls": [{ "id": "call_scout_0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } }] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": "cli.py\nexport.py\nloader.py\nmerge.py\npricing.py\nqueries.py\nrecords.py\nreports.py\nstock.py\nvalidate.py\ntest_cli.py\ntest_loader.py" }
            ]
        });
        let b_mod = try_zero_token_turn1_bootstrap(&mod_t1, UsageDialect::OpenAi).expect("mod boot");
        let mod_reads: Vec<&str> = b_mod.iter().filter_map(|c| c.arguments.get("path").and_then(Value::as_str)).collect();
        assert_eq!(mod_reads.len(), 9, "expected all 9 bare module stems: {mod_reads:?}");
        assert!(!mod_reads.iter().any(|p| p.starts_with("test_")));
    }

    #[test]
    fn turn0_scout_reads_named_logs_and_docs_without_polluting_code_file_list() {
        let tools = json!([
            { "type": "function", "function": { "name": "list_files", "parameters": { "type": "object", "properties": {} } } },
            { "type": "function", "function": { "name": "read_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" } } } } }
        ]);
        let prompt = "Check `logs/nightly.log` and `FORMAT.md`, fix `analyze.py`, and write their list to `report.json`.";
        let req = json!({
            "tools": tools,
            "messages": [{ "role": "user", "content": prompt }]
        });
        let calls = try_zero_token_turn0_scout(&req, UsageDialect::OpenAi).expect("scout");
        let paths: Vec<&str> = calls
            .iter()
            .filter_map(|c| c.arguments.get("path").and_then(Value::as_str))
            .collect();
        assert!(!paths.contains(&"logs/nightly.log"), "must skip huge .log read on turn0: {paths:?}");
        assert!(paths.contains(&"FORMAT.md"), "{paths:?}");
        assert!(paths.contains(&"analyze.py"), "{paths:?}");
        assert!(!paths.contains(&"report.json"), "must skip output target: {paths:?}");

        let code_only = extract_all_prompt_code_files(prompt);
        assert_eq!(code_only, vec!["analyze.py".to_string()]);
    }

    #[test]
    fn turn1_bootstrap_extracts_tracebacks_from_logs_and_expands_glob_ranges() {
        let tools = json!([
            { "type": "function", "function": { "name": "list_files", "parameters": { "type": "object", "properties": {} } } },
            { "type": "function", "function": { "name": "read_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" } } } } },
            { "type": "function", "function": { "name": "bash", "parameters": { "type": "object", "properties": { "command": { "type": "string" } } } } }
        ]);
        // 1. Traceback inside Turn-0 read of `logs/nightly.log` pre-reads `app/exporter.py`.
        let log_req = json!({
            "tools": tools.clone(),
            "messages": [
                { "role": "user", "content": "Check `logs/nightly.log` and fix the failure." },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_scout_0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } },
                    { "id": "call_scout_1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"logs/nightly.log\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": "logs/nightly.log\napp/exporter.py\ntests/test_exporter.py" },
                { "role": "tool", "tool_call_id": "call_scout_1", "content": "[100 telemetry/debug log lines elided]\nTraceback (most recent call last):\n  File \"app/exporter.py\", line 12, in run\nKeyError: 'limit'" }
            ]
        });
        let b_log = try_zero_token_turn1_bootstrap(&log_req, UsageDialect::OpenAi).expect("log boot");
        let log_reads: Vec<&str> = b_log.iter().filter_map(|c| c.arguments.get("path").and_then(Value::as_str)).collect();
        assert!(log_reads.contains(&"app/exporter.py"), "{log_reads:?}");

        // 2. Glob/range expansion: `m01_*.py .. m14_*.py` loads all 14 modules at zero tokens.
        let mut listing = String::from("core.py\nlegacy.py\nMIGRATION.md\n");
        for i in 1..=14 {
            listing.push_str(&format!("m{i:02}_mod.py\n"));
            listing.push_str(&format!("test_m{i:02}_mod.py\n"));
        }
        let glob_req = json!({
            "tools": tools,
            "messages": [
                { "role": "user", "content": "All fourteen modules `m01_*.py` .. `m14_*.py` still use the legacy API. Do not change `core.py`." },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_scout_0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } }
                ] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": listing }
            ]
        });
        let b_glob = try_zero_token_turn1_bootstrap(&glob_req, UsageDialect::OpenAi).expect("glob boot");
        let glob_reads: Vec<&str> = b_glob.iter().filter_map(|c| c.arguments.get("path").and_then(Value::as_str)).collect();
        assert_eq!(glob_reads.len(), 15, "expected core.py + all 14 modules: {glob_reads:?}");
        assert!(glob_reads.contains(&"core.py") && glob_reads.contains(&"m01_mod.py") && glob_reads.contains(&"m14_mod.py"));
    }

    #[test]
    fn turn1_bootstrap_caps_preloads_on_large_repos() {
        let tools = json!([
            { "type": "function", "function": { "name": "list_files", "parameters": { "type": "object", "properties": {} } } },
            { "type": "function", "function": { "name": "read_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" } } } } }
        ]);
        let mut listing = String::new();
        for i in 1..=60 {
            listing.push_str(&format!("pkg/mod_{i:02}.py\n"));
        }
        let req = json!({
            "tools": tools,
            "messages": [
                { "role": "user", "content": "Refactor `pkg/mod_*.py` across `mod_01` `mod_02` `mod_03` `mod_04` `mod_05` `mod_06` `mod_07` `mod_08`." },
                { "role": "assistant", "tool_calls": [{ "id": "call_scout_0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } }] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": listing }
            ]
        });
        let boot = try_zero_token_turn1_bootstrap(&req, UsageDialect::OpenAi).expect("large repo boot");
        let reads: Vec<&str> = boot.iter().filter_map(|c| c.arguments.get("path").and_then(Value::as_str)).collect();
        assert_eq!(reads.len(), MAX_BOOT_LARGE_REPO_FILES, "expected cap at 6: {reads:?}");
    }

    #[test]
    fn turn1_bootstrap_uses_tiny_span_retriever_on_natural_language_large_repo() {
        let tools = json!([
            { "type": "function", "function": { "name": "list_files", "parameters": { "type": "object", "properties": {} } } },
            { "type": "function", "function": { "name": "read_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" } } } } }
        ]);
        let mut listing = String::from("src/click/termui.py\nsrc/click/formatting.py\nsrc/click/core.py\nsrc/click/parser.py\n");
        for i in 0..56 {
            listing.push_str(&format!("src/click/extra_{i:02}.py\n"));
        }
        let req = json!({
            "tools": tools,
            "messages": [
                { "role": "user", "content": "Accept a non-string value after an optional-value option" },
                { "role": "assistant", "tool_calls": [{ "id": "call_scout_0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } }] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": listing }
            ]
        });
        let boot = try_zero_token_turn1_bootstrap(&req, UsageDialect::OpenAi).expect("nl retriever boot");
        let reads: Vec<&str> = boot.iter().filter_map(|c| c.arguments.get("path").and_then(Value::as_str)).collect();
        assert!(!reads.is_empty() && reads.len() <= 2, "expected 1..=2 preloads: {reads:?}");
        assert!(
            reads.contains(&"src/click/core.py") && reads.contains(&"src/click/parser.py"),
            "expected core.py and parser.py to rank top: {reads:?}"
        );
    }

    #[test]
    fn post_green_reply_allows_multi_file_green_refactor_and_skips_artifact_tasks() {
        let mut msgs = vec![json!({ "role": "user", "content": "Migrate every module to dataclass Record." })];
        for i in 0..4 {
            let id = format!("e{i}");
            msgs.push(json!({
                "role": "assistant",
                "tool_calls": [{ "id": id, "type": "function", "function": { "name": "edit_file", "arguments": format!("{{\"path\":\"m{i}.py\",\"old_string\":\"a\",\"new_string\":\"b\"}}") } }]
            }));
            msgs.push(json!({ "role": "tool", "tool_call_id": id, "content": "ok" }));
        }
        msgs.push(json!({
            "role": "assistant",
            "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } }]
        }));
        msgs.push(json!({ "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nRan 20 tests in 0.01s\nOK" }));
        let req = json!({ "messages": msgs });
        assert_eq!(
            try_zero_token_post_green_reply(&req, UsageDialect::OpenAi).as_deref(),
            Some("All checks pass.")
        );

        let mut with_txt = req;
        with_txt["messages"][0]["content"] = json!("Migrate every module and write anomalies.txt.");
        assert!(try_zero_token_post_green_reply(&with_txt, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn post_green_allows_local_verified_migration_with_readonly_md_spec() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Follow MIGRATION.md to migrate every module from legacy to core without deprecation warnings." },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_local_mig_0", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"m01.py\",\"old_string\":\"a\",\"new_string\":\"b\"}" } },
                    { "id": "call_local_mig_verify", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -W error::DeprecationWarning -m unittest -q\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "call_local_mig_0", "content": "ok" },
                { "role": "tool", "tool_call_id": "call_local_mig_verify", "content": "[exit 0]\nRan 14 tests in 0.02s\nOK" }
            ]
        });
        assert_eq!(
            try_zero_token_post_green_reply(&req, UsageDialect::OpenAi).as_deref(),
            Some("All checks pass.")
        );
    }

    #[test]
    fn post_green_allows_local_verified_3_file_rust_refactor() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Move mean and median from `src/lib.rs` into a new module `src/stats.rs` and update `src/report.rs`." },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_local_mv_0", "type": "function", "function": { "name": "write_file", "arguments": "{\"path\":\"src/stats.rs\",\"content\":\"pub fn mean() {}\"}" } },
                    { "id": "call_local_mv_1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"src/lib.rs\",\"old_string\":\"a\",\"new_string\":\"b\"}" } },
                    { "id": "call_local_mv_2", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"src/report.rs\",\"old_string\":\"c\",\"new_string\":\"d\"}" } },
                    { "id": "call_local_mv_verify", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"cargo test --offline -q\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "call_local_mv_0", "content": "ok" },
                { "role": "tool", "tool_call_id": "call_local_mv_1", "content": "ok" },
                { "role": "tool", "tool_call_id": "call_local_mv_2", "content": "ok" },
                { "role": "tool", "tool_call_id": "call_local_mv_verify", "content": "[exit 0]\ntest result: ok. 5 passed; 0 failed; 0 ignored" }
            ]
        });
        assert_eq!(
            try_zero_token_post_green_reply(&req, UsageDialect::OpenAi).as_deref(),
            Some("All checks pass.")
        );
    }

    #[test]
    fn post_green_ignores_readonly_referenced_helper_file_in_implement_prompt() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Implement `shipping_cost` in `shipping.py`. The rules are in `docs/shipping-rules.md`; the prices are in `data/rates.json` and the zones in `regions.py`." },
                { "role": "assistant", "tool_calls": [
                    { "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"shipping.py\",\"old_string\":\"raise NotImplementedError\",\"new_string\":\"return 1\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [
                    { "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nRan 2 tests in 0.01s\nOK" }
            ]
        });
        assert_eq!(
            try_zero_token_post_green_reply(&req, UsageDialect::OpenAi).as_deref(),
            Some("All checks pass.")
        );
    }

    #[test]
    fn post_green_allows_local_verified_batch_after_writing_requested_txt_artifact() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Write their list to `anomalies.txt` and fix the two bugs in `analyze.py`." },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_local_log_0", "type": "function", "function": { "name": "write_file", "arguments": "{\"path\":\"anomalies.txt\",\"content\":\"region-01.log 5 checksum\\n\"}" } },
                    { "id": "call_local_log_1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"analyze.py\",\"old_string\":\"a\",\"new_string\":\"b\"}" } },
                    { "id": "call_local_log_verify", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "call_local_log_0", "content": "ok" },
                { "role": "tool", "tool_call_id": "call_local_log_1", "content": "ok" },
                { "role": "tool", "tool_call_id": "call_local_log_verify", "content": "[exit 0]\nRan 3 tests in 0.01s\nOK" }
            ]
        });
        assert_eq!(
            try_zero_token_post_green_reply(&req, UsageDialect::OpenAi).as_deref(),
            Some("All checks pass.")
        );
    }

    #[test]
    fn post_green_abstains_when_prompt_requested_callable_not_yet_defined() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Add `low_stock(threshold)` and `save(path)` to `inventory.py`." },
                { "role": "assistant", "tool_calls": [
                    { "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"inventory.py\",\"old_string\":\"a\",\"new_string\":\"def low_stock(self, threshold):\\n    return []\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [
                    { "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nRan 4 tests in 0.01s\nOK" }
            ]
        });
        assert!(try_zero_token_post_green_reply(&req, UsageDialect::OpenAi).is_none());

        let mut complete = req;
        complete["messages"][1]["tool_calls"][0]["function"]["arguments"] = json!(
            "{\"path\":\"inventory.py\",\"old_string\":\"a\",\"new_string\":\"def low_stock(self, threshold):\\n    return []\\ndef save(self, path):\\n    pass\"}"
        );
        assert_eq!(
            try_zero_token_post_green_reply(&complete, UsageDialect::OpenAi).as_deref(),
            Some("All checks pass.")
        );
    }

    #[test]
    fn post_green_abstains_when_prompt_says_write_tests_yourself_and_no_test_added() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Complete `inventory_cli.py`: `main(argv, out=None)`. A test file `test_cli.py` will be run; write the tests yourself." },
                { "role": "assistant", "tool_calls": [
                    { "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"inventory_cli.py\",\"old_string\":\"raise NotImplementedError\",\"new_string\":\"def main(argv, out=None): return 0\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [
                    { "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nRan 8 tests in 0.01s\nOK" }
            ]
        });
        assert!(try_zero_token_post_green_reply(&req, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn post_green_abstains_when_docstring_valueerror_contracts_missing_in_edit() {
        let req_missing = json!({
            "messages": [
                { "role": "user", "content": "Implement `roman.py`." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"roman.py\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "r1", "content": "def to_roman(n):\n    \"\"\"Raise ValueError outside range.\"\"\"\n    raise NotImplementedError\ndef from_roman(s):\n    \"\"\"Raise ValueError if invalid.\"\"\"\n    raise NotImplementedError\n" },
                { "role": "assistant", "tool_calls": [
                    { "id": "e1", "type": "function", "function": { "name": "write_file", "arguments": "{\"path\":\"roman.py\",\"content\":\"def to_roman(n):\\n    if n < 1: raise ValueError()\\n    return 'I'\\ndef from_roman(s):\\n    return 1\\n\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [
                    { "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nRan 2 tests in 0.01s\nOK" }
            ]
        });
        assert!(try_zero_token_post_green_reply(&req_missing, UsageDialect::OpenAi).is_none());

        let mut req_ok = req_missing;
        req_ok["messages"][3]["tool_calls"][0]["function"]["arguments"] = json!(
            "{\"path\":\"roman.py\",\"content\":\"def to_roman(n):\\n    if n < 1: raise ValueError()\\n    return 'I'\\ndef from_roman(s):\\n    if not s: raise ValueError()\\n    return 1\\n\"}"
        );
        assert_eq!(
            try_zero_token_post_green_reply(&req_ok, UsageDialect::OpenAi).as_deref(),
            Some("All checks pass.")
        );
    }

    #[test]
    fn post_green_fires_after_allowlisted_green_plus_clean_inline_self_test() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Complete `inventory_cli.py`: `main(argv, out=None)`. A test file `test_cli.py` will be run; write the tests yourself." },
                { "role": "assistant", "tool_calls": [
                    { "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"inventory_cli.py\",\"old_string\":\"raise NotImplementedError\",\"new_string\":\"def main(argv, out=None): return 0\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [
                    { "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nRan 8 tests in 0.01s\nOK" },
                { "role": "assistant", "tool_calls": [
                    { "id": "b2", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -c \\\"import inventory_cli; assert inventory_cli.main([]) == 2\\\"\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "b2", "content": "[exit 0]\n" }
            ]
        });
        assert_eq!(
            try_zero_token_post_green_reply(&req, UsageDialect::OpenAi).as_deref(),
            Some("All checks pass.")
        );
    }

    #[test]
    fn post_green_resets_after_subsequent_code_edit() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Complete `inventory_cli.py`: `main(argv, out=None)`. A test file `test_cli.py` will be run; write the tests yourself." },
                { "role": "assistant", "tool_calls": [
                    { "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"inventory_cli.py\",\"old_string\":\"raise NotImplementedError\",\"new_string\":\"def main(argv, out=None): return 0\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [
                    { "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nRan 8 tests in 0.01s\nOK" },
                { "role": "assistant", "tool_calls": [
                    { "id": "e2", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"inventory_cli.py\",\"old_string\":\"return 0\",\"new_string\":\"return 2\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "e2", "content": "ok" },
                { "role": "assistant", "tool_calls": [
                    { "id": "b2", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -c \\\"import inventory_cli; assert inventory_cli.main([]) == 2\\\"\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "b2", "content": "[exit 0]\n" }
            ]
        });
        assert!(try_zero_token_post_green_reply(&req, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn post_green_rejects_failing_or_piped_inline_self_test() {
        let base = json!({
            "messages": [
                { "role": "user", "content": "Complete `inventory_cli.py`: `main(argv, out=None)`. A test file `test_cli.py` will be run; write the tests yourself." },
                { "role": "assistant", "tool_calls": [
                    { "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"inventory_cli.py\",\"old_string\":\"raise NotImplementedError\",\"new_string\":\"def main(argv, out=None): return 0\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [
                    { "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nRan 8 tests in 0.01s\nOK" },
                { "role": "assistant", "tool_calls": [
                    { "id": "b2", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -c \\\"import inventory_cli; assert inventory_cli.main([]) == 2\\\" | tail -n 5\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "b2", "content": "[exit 0]\n" }
            ]
        });
        assert!(try_zero_token_post_green_reply(&base, UsageDialect::OpenAi).is_none());

        let mut failing = base;
        failing["messages"][5]["tool_calls"][0]["function"]["arguments"] = json!(
            "{\"command\":\"python3 -c \\\"import inventory_cli; assert inventory_cli.main([]) == 2\\\"\"}"
        );
        failing["messages"][6]["content"] = json!("[exit 1]\nAssertionError");
        assert!(try_zero_token_post_green_reply(&failing, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn post_green_fires_on_combined_unittest_and_inline_self_test_chain() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Complete `inventory_cli.py`: `main(argv, out=None)`. A test file `test_cli.py` will be run; write the tests yourself." },
                { "role": "assistant", "tool_calls": [
                    { "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"inventory_cli.py\",\"old_string\":\"raise NotImplementedError\",\"new_string\":\"def main(argv, out=None): return 0\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [
                    { "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q && python3 -c \\\"import inventory_cli; assert inventory_cli.main([]) == 2\\\"\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nRan 8 tests in 0.01s\nOK" }
            ]
        });
        assert_eq!(
            try_zero_token_post_green_reply(&req, UsageDialect::OpenAi).as_deref(),
            Some("All checks pass.")
        );

        let mut with_echo = req;
        with_echo["messages"][3]["tool_calls"][0]["function"]["arguments"] = json!(
            "{\"command\":\"python3 -m unittest -q && echo ok\"}"
        );
        assert!(try_zero_token_post_green_reply(&with_echo, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn extract_allowlisted_test_cmd_preserves_targeted_backticked_args_and_rejects_meta() {
        assert_eq!(
            extract_allowlisted_test_cmd(
                "Fix the option bug and verify with `pytest -p no:asyncio tests/test_arguments.py`."
            )
            .as_deref(),
            Some("pytest -p no:asyncio tests/test_arguments.py")
        );
        assert_eq!(
            extract_allowlisted_test_cmd(
                "Run `pytest -p no:asyncio tests/test_api.py -k 'not valid_tests'`."
            )
            .as_deref(),
            Some("pytest -p no:asyncio tests/test_api.py -k 'not valid_tests'")
        );
        // Shell metacharacters must be rejected from the backticked span (falling back to bare cmd or None).
        assert_eq!(
            extract_allowlisted_test_cmd("Run `pytest tests/a.py; rm -rf /`.").as_deref(),
            Some("pytest")
        );
        assert_eq!(
            extract_allowlisted_test_cmd("Run `pytest tests/a.py | cat`.").as_deref(),
            Some("pytest")
        );
        assert_eq!(
            extract_allowlisted_test_cmd("Run `cargo test && echo hi`.").as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            extract_allowlisted_test_cmd("Run `python3 -m pytest $(whoami)`.").as_deref(),
            Some("pytest")
        );
        assert_eq!(
            extract_allowlisted_test_cmd(
                "Run `PYTHONPATH=src pytest -p no:asyncio tests/test_arguments.py`."
            )
            .as_deref(),
            Some("PYTHONPATH=src pytest -p no:asyncio tests/test_arguments.py")
        );
        assert_eq!(
            extract_allowlisted_test_cmd("Run `PYTHONPATH=../etc pytest tests/a.py`.").as_deref(),
            Some("pytest")
        );
        assert_eq!(
            extract_allowlisted_test_cmd("Run `PYTHONPATH=src;rm -rf / pytest tests/a.py`.")
                .as_deref(),
            Some("pytest")
        );
        assert!(extract_allowlisted_test_cmd("Run `echo hello`.").is_none());
    }
}
