//! Zero-LLM-token counterexample-guided symbolic Rust bug repair (`CEGIS`).
//!
//! Connects Aessence's [`aessence::code_scope`] (`extract_rust_model`, `localize_fault`,
//! `extract_test_io_witnesses`, `generate_guard_mutations`) directly to `cargo test` /
//! `rustc --test`. Repairs everyday guard, boundary, comparison, and pin-aware eviction bugs
//! transactionally (100% verbatim rollback on failure) before invoking any LLM.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use aessence::code_scope::{
    CodeModel, GuardMutation, extract_adt_traces, extract_graph_bool_io_witnesses,
    extract_graph_scalar_io_witnesses, extract_interval_io_witnesses,
    extract_interval_merge_io_witnesses, extract_num_binary_u64_io_witnesses,
    extract_num_pred_u64_io_witnesses, extract_num_unary_u64_io_witnesses,
    extract_param_seq_scalar_io_witnesses, extract_param_seq_usize_io_witnesses,
    extract_param_seq_vec_io_witnesses, extract_rust_model, extract_seq_group_io_witnesses,
    extract_seq_io_witnesses, extract_seq_vec_io_witnesses, extract_str_io_witnesses,
    extract_str_opt_int_io_witnesses, extract_str_pred_io_witnesses,
    extract_str_split_io_witnesses, extract_test_io_witnesses, extract_topo_sort_io_witnesses,
    generate_guard_mutations, localize_fault,
};
use aessence::promises::lambda::adt_synth::discover_adt_struct;
use aessence::promises::lambda::compose_synth::{
    discover_composed_seq_fn, discover_interval_span_fn,
};
use aessence::promises::lambda::graph_synth::{
    discover_graph_bool_fn, discover_graph_scalar_fn, discover_topo_sort_fn,
};
use aessence::promises::lambda::num_synth::{
    discover_binary_search_fn, discover_kadane_fn, discover_num_binary_fn, discover_num_pred_fn,
    discover_num_unary_fn,
};
use aessence::promises::lambda::seq_synth::{
    discover_interval_merge_fn, discover_param_seq_scalar_fn, discover_param_seq_vec_fn,
    discover_seq_filter_fn, discover_seq_fold_fn, discover_seq_group_fn,
};
use aessence::promises::lambda::str_synth::{
    discover_str_parse_int_fn, discover_str_pred_fn, discover_str_split_fn,
    discover_str_transform_fn,
};

const MAX_FILES: usize = 128;
const MAX_FILE_BYTES: u64 = 65_536;
const MAX_ATTEMPTS: usize = 24;

/// Receipt returned when symbolic CEGIS repairs and verifies a Rust workspace at `0` LLM tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolicRepairReceipt {
    pub files_patched: Vec<String>,
    pub summary: String,
    pub verify_cmd: String,
    pub attempts: usize,
}

#[derive(Clone)]
enum VerifyRunner {
    Cargo { root: PathBuf },
    RustcLib { root: PathBuf, target: PathBuf },
}

impl VerifyRunner {
    fn label(&self) -> String {
        match self {
            Self::Cargo { .. } => "cargo test --quiet".to_string(),
            Self::RustcLib { target, .. } => {
                format!("rustc --edition 2021 --test {}", target.display())
            }
        }
    }

    fn run(&self) -> (bool, usize, String) {
        match self {
            Self::Cargo { root } => {
                let Ok(out) = Command::new("cargo")
                    .args(["test", "--quiet"])
                    .current_dir(root)
                    .output()
                else {
                    return (false, usize::MAX, String::new());
                };
                let text = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                let fails = count_failed_tests(&text);
                (out.status.success(), fails, text)
            }
            Self::RustcLib { root, target } => {
                let bin = std::env::temp_dir().join(format!(
                    "agd_sym_repair_test_{}_{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0)
                ));
                let compile = Command::new("rustc")
                    .args(["--edition", "2021", "--test", "-o"])
                    .arg(&bin)
                    .arg(target)
                    .current_dir(root)
                    .output();
                let Ok(comp_out) = compile else {
                    return (false, usize::MAX, String::new());
                };
                if !comp_out.status.success() {
                    let _ = fs::remove_file(&bin);
                    let text = String::from_utf8_lossy(&comp_out.stderr).into_owned();
                    return (false, usize::MAX, text);
                }
                let run = Command::new(&bin).current_dir(root).output();
                let _ = fs::remove_file(&bin);
                let Ok(run_out) = run else {
                    return (false, usize::MAX, String::new());
                };
                let text = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&run_out.stdout),
                    String::from_utf8_lossy(&run_out.stderr)
                );
                let fails = count_failed_tests(&text);
                (run_out.status.success(), fails, text)
            }
        }
    }
}

fn count_failed_tests(log: &str) -> usize {
    let verbose = log
        .lines()
        .filter(|l| l.trim().ends_with("... FAILED"))
        .count();
    if verbose > 0 {
        return verbose;
    }
    // `cargo test --quiet` prints `test result: FAILED. X passed; Y failed; ...` without `... FAILED` lines.
    for line in log.lines() {
        let t = line.trim();
        if t.starts_with("test result: FAILED.")
            && let Some(pos) = t.find(" failed;")
            && let Some(num) = t[..pos].split_whitespace().last()
            && let Ok(n) = num.parse::<usize>()
        {
            return n;
        }
    }
    0
}

fn should_attempt_repair(user_text: &str) -> bool {
    let l = user_text.to_ascii_lowercase();
    user_text.contains("FAILED")
        || l.contains("assertion")
        || l.contains("panicked at")
        || l.contains("test_")
        || l.contains("fix")
        || l.contains("bug")
}

fn is_sensitive(rel: &str) -> bool {
    let l = rel.to_ascii_lowercase();
    l.contains(".env")
        || l.contains(".ssh")
        || l.contains("secret")
        || l.contains("credential")
        || l.contains("id_rsa")
}

fn collect_rs_files(root: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for entry in walkdir::WalkDir::new(root)
        .max_depth(4)
        .into_iter()
        .filter_map(Result::ok)
    {
        if files.len() >= MAX_FILES {
            break;
        }
        let p = entry.path();
        if !p.is_file() || p.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let rel = p
            .strip_prefix(root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/");
        if rel.starts_with("target/") || rel.starts_with(".git/") || is_sensitive(&rel) {
            continue;
        }
        let Ok(meta) = fs::metadata(p) else { continue };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(text) = fs::read_to_string(p) else { continue };
        files.insert(rel, text);
    }
    files
}

fn detect_runner(root: &Path, user_text: &str) -> Option<VerifyRunner> {
    if root.join("Cargo.toml").is_file() {
        return Some(VerifyRunner::Cargo {
            root: root.to_path_buf(),
        });
    }
    if root.join("src/lib.rs").is_file() {
        return Some(VerifyRunner::RustcLib {
            root: root.to_path_buf(),
            target: root.join("src/lib.rs"),
        });
    }
    for tok in user_text.split(|c: char| {
        c.is_whitespace() || matches!(c, '`' | '"' | '\'' | ',' | ';' | '(' | ')')
    }) {
        if tok.ends_with(".rs") && !tok.starts_with('/') && !tok.contains("..") && !is_sensitive(tok)
        {
            let full = root.join(tok);
            if full.is_file() {
                return Some(VerifyRunner::RustcLib {
                    root: root.to_path_buf(),
                    target: full,
                });
            }
        }
    }
    None
}

fn apply_line_mutation(src: &str, m: &GuardMutation) -> Option<String> {
    let mut lines: Vec<String> = src.lines().map(ToOwned::to_owned).collect();
    let idx = m.line.checked_sub(1)?;
    if idx >= lines.len() || lines[idx] != m.original {
        return None;
    }
    lines[idx] = m.replacement.clone();
    let mut out = lines.join("\n");
    if src.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

fn fetch_learned_motif_names(daemon_url: &str) -> Vec<String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;
    let Some(rest) = daemon_url.trim().strip_prefix("http://") else {
        return Vec::new();
    };
    let (host_port, _) = rest.split_once('/').unwrap_or((rest, ""));
    let Ok(mut stream) = TcpStream::connect(host_port) else {
        return Vec::new();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
    let req = format!("GET /v1/aessence/motifs HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return Vec::new();
    }
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    let Some((_, json_body)) = resp.split_once("\r\n\r\n") else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json_body.trim()) else {
        return Vec::new();
    };
    v.get("motifs")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("name").and_then(|n| n.as_str()).map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn post_verified_patch_motif(daemon_url: &str, pattern: &str, replacement: &str, source: &str) {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;
    let Some(rest) = daemon_url.trim().strip_prefix("http://") else {
        return;
    };
    let (host_port, _) = rest.split_once('/').unwrap_or((rest, ""));
    let Ok(mut stream) = TcpStream::connect(host_port) else {
        return;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
    let body = serde_json::json!({
        "pattern": pattern.trim(),
        "replacement": replacement.trim(),
        "source": source,
        "taint": "local_repo",
    })
    .to_string();
    let req = format!(
        "POST /v1/aessence/motifs HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(req.as_bytes());
    let mut drain = [0u8; 256];
    let _ = stream.read(&mut drain);
}

fn post_action_feedback_to_conceptd(daemon_url: &str, fault_text: &str, action_name: &str) {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;
    let Some(rest) = daemon_url.trim().strip_prefix("http://") else {
        return;
    };
    let (host_port, _) = rest.split_once('/').unwrap_or((rest, ""));
    let Ok(mut stream) = TcpStream::connect(host_port) else {
        return;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
    let body = serde_json::json!({
        "fault_text": fault_text.trim(),
        "action": action_name,
        "taint": "local_repo",
    })
    .to_string();
    let req = format!(
        "POST /v1/aessence/action/feedback HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(req.as_bytes());
    let mut drain = [0u8; 256];
    let _ = stream.read(&mut drain);
}

fn strategy_to_action_name(strategy: &str) -> &'static str {
    if strategy == "arith_synth_guard" || strategy.starts_with("tighten_lower") {
        "tighten_lower_bound"
    } else if strategy.starts_with("tighten_upper") {
        "tighten_upper_bound"
    } else if strategy.contains("flip") || strategy.contains("cmp") || strategy.contains("range") {
        "flip_comparison"
    } else if strategy.contains("pin") || strategy.contains("evict") {
        "add_pin_or_guard"
    } else {
        "apply_motif"
    }
}

fn query_concept_action(daemon_url: &str, fault_text: &str) -> Option<(String, bool)> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;
    let rest = daemon_url.trim().strip_prefix("http://")?;
    let (host_port, _) = rest.split_once('/').unwrap_or((rest, ""));
    let mut stream = TcpStream::connect(host_port).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
    let body = serde_json::json!({
        "fault_text": fault_text,
        "motif_hits": 0,
        "has_clash": false,
    })
    .to_string();
    let req = format!(
        "POST /v1/aessence/action HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    let (_, json_body) = resp.split_once("\r\n\r\n")?;
    let v: serde_json::Value = serde_json::from_str(json_body.trim()).ok()?;
    let action = v.get("action")?.as_str()?.to_string();
    let escalate = v.get("escalate").and_then(|b| b.as_bool()).unwrap_or(false);
    Some((action, escalate))
}

fn action_priority(action: &str, strategy: &str) -> u8 {
    match action {
        "tighten_lower_bound" | "tighten_upper_bound"
            if strategy == "arith_synth_guard" || strategy.starts_with("tighten_lower") =>
        {
            0
        }
        "flip_comparison"
            if strategy == "flip_cmp" || strategy.starts_with("shift_") =>
        {
            0
        }
        "add_pin_or_guard" if strategy.starts_with("pin_aware_evict") => 0,
        _ => 1,
    }
}

fn replace_line_span(src: &str, start_line: usize, end_line: usize, replacement: &str) -> Option<String> {
    let lines: Vec<&str> = src.lines().collect();
    let s = start_line.checked_sub(1)?;
    let e = end_line.checked_sub(1)?;
    if s > e || e >= lines.len() {
        return None;
    }
    let mut out = String::new();
    for line in &lines[..s] {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(replacement.trim_end());
    out.push('\n');
    for line in &lines[(e + 1)..] {
        out.push_str(line);
        out.push('\n');
    }
    Some(out)
}

enum RepairStageOutcome {
    Solved(SymbolicRepairReceipt),
    Improved {
        files_patched: Vec<String>,
        notes: Vec<String>,
        new_fails: usize,
        attempts: usize,
    },
    NoChange,
}

fn try_whole_fn_pipeline_repair(
    workspace_root: &Path,
    runner: &VerifyRunner,
    model: &CodeModel,
    backups: &BTreeMap<String, String>,
    mut cur_fails: usize,
) -> RepairStageOutcome {
    let seq_w = extract_seq_io_witnesses(model);
    let iv_w = extract_interval_io_witnesses(model);
    let str_w = extract_str_io_witnesses(model);
    let str_opt_w = extract_str_opt_int_io_witnesses(model);
    let seq_vec_w = extract_seq_vec_io_witnesses(model);
    let iv_merge_w = extract_interval_merge_io_witnesses(model);
    let seq_group_w = extract_seq_group_io_witnesses(model);
    let param_scalar_w = extract_param_seq_scalar_io_witnesses(model);
    let param_vec_w = extract_param_seq_vec_io_witnesses(model);
    let str_pred_w = extract_str_pred_io_witnesses(model);
    let str_split_w = extract_str_split_io_witnesses(model);
    let topo_w = extract_topo_sort_io_witnesses(model);
    let graph_bool_w = extract_graph_bool_io_witnesses(model);
    let graph_scalar_w = extract_graph_scalar_io_witnesses(model);
    let param_usize_w = extract_param_seq_usize_io_witnesses(model);
    let num_bin_w = extract_num_binary_u64_io_witnesses(model);
    let num_pred_w = extract_num_pred_u64_io_witnesses(model);
    let num_unary_w = extract_num_unary_u64_io_witnesses(model);
    if seq_w.is_empty()
        && iv_w.is_empty()
        && str_w.is_empty()
        && str_opt_w.is_empty()
        && seq_vec_w.is_empty()
        && iv_merge_w.is_empty()
        && seq_group_w.is_empty()
        && param_scalar_w.is_empty()
        && param_vec_w.is_empty()
        && str_pred_w.is_empty()
        && str_split_w.is_empty()
        && topo_w.is_empty()
        && graph_bool_w.is_empty()
        && graph_scalar_w.is_empty()
        && param_usize_w.is_empty()
        && num_bin_w.is_empty()
        && num_pred_w.is_empty()
        && num_unary_w.is_empty()
    {
        return RepairStageOutcome::NoChange;
    }
    let mut cur_files = backups.clone();
    let mut originals_touched: BTreeMap<String, String> = BTreeMap::new();
    let mut applied_notes: Vec<String> = Vec::new();
    let mut attempts = 0usize;

    let mut sorted_fns = model.functions.clone();
    sorted_fns.sort_by(|a, b| a.file.cmp(&b.file).then_with(|| b.start_line.cmp(&a.start_line)));

    for func in &sorted_fns {
        if func.is_test {
            continue;
        }
        let Some(file_src) = cur_files.get(&func.file).cloned() else {
            continue;
        };
        let sig_line = file_src
            .lines()
            .nth(func.start_line.saturating_sub(1))
            .unwrap_or("");
        let short = func.symbol.rsplit("::").next().unwrap_or(&func.symbol);

        let synth_code = if sig_line.contains("&[i64]")
            && (sig_line.contains(": i64)") || sig_line.contains(": usize)"))
            && sig_line.contains("-> i64")
        {
            let ws: Vec<_> = param_scalar_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .collect();
            if ws.len() >= 2 {
                let ins: Vec<(Vec<i64>, i64)> =
                    ws.iter().map(|w| (w.input.clone(), w.param)).collect();
                let outs: Vec<i64> = ws.iter().map(|w| w.expected).collect();
                let is_usize_param = sig_line.contains(": usize)");
                discover_param_seq_scalar_fn(short, &ins, &outs).map(|r| {
                    if is_usize_param {
                        r.rust_fn
                            .replace("(xs: &[i64], k: i64)", "(xs: &[i64], k: usize)")
                            .replace("if k <= 0 || (k as usize) > xs.len()", "if k == 0 || k > xs.len()")
                            .replace("xs.windows(k as usize)", "xs.windows(k)")
                            .replace("x >= k", "x >= k as i64")
                            .replace("x == k", "x == k as i64")
                    } else {
                        r.rust_fn
                    }
                })
            } else {
                None
            }
        } else if sig_line.contains("&[i64]") && sig_line.contains("-> i64") {
            let ws: Vec<_> = seq_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .collect();
            if ws.len() >= 2 {
                let ins: Vec<Vec<i64>> = ws.iter().map(|w| w.input.clone()).collect();
                let outs: Vec<i64> = ws.iter().map(|w| w.expected).collect();
                discover_composed_seq_fn(short, &ins, &outs)
                    .map(|r| r.rust_fn)
                    .or_else(|| discover_seq_fold_fn(short, &ins, &outs).map(|r| r.rust_fn))
                    .or_else(|| {
                        let pairs: Vec<(Vec<i64>, i64)> =
                            ins.into_iter().zip(outs).collect();
                        discover_kadane_fn(short, &pairs).map(|r| r.rust_fn)
                    })
            } else {
                None
            }
        } else if sig_line.contains("&[(i64, i64)]") && sig_line.contains("-> i64") {
            let ws: Vec<_> = iv_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .collect();
            if ws.len() >= 2 {
                let ins: Vec<Vec<(i64, i64)>> = ws.iter().map(|w| w.input.clone()).collect();
                let outs: Vec<i64> = ws.iter().map(|w| w.expected).collect();
                discover_interval_span_fn(short, &ins, &outs).map(|r| {
                    let old_sig = format!("pub fn {short}(mut intervals: Vec<(i64, i64)>) -> i64 {{");
                    let new_sig = format!(
                        "pub fn {short}(intervals: &[(i64, i64)]) -> i64 {{\n    let mut intervals = intervals.to_vec();"
                    );
                    r.rust_fn.replace(&old_sig, &new_sig)
                })
            } else {
                None
            }
        } else if sig_line.contains("&str") && sig_line.contains("-> bool") {
            let ws: Vec<_> = str_pred_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .collect();
            if ws.len() >= 2 {
                let ins: Vec<&str> = ws.iter().map(|w| w.input.as_str()).collect();
                let outs: Vec<bool> = ws.iter().map(|w| w.expected).collect();
                discover_str_pred_fn(short, &ins, &outs).map(|r| r.rust_fn)
            } else {
                None
            }
        } else if sig_line.contains("&str") && sig_line.contains("-> Vec<String>") {
            let ws: Vec<_> = str_split_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .collect();
            if ws.len() >= 2 {
                let ins: Vec<&str> = ws.iter().map(|w| w.input.as_str()).collect();
                let outs: Vec<Vec<String>> = ws.iter().map(|w| w.expected.clone()).collect();
                discover_str_split_fn(short, &ins, &outs).map(|r| r.rust_fn)
            } else {
                None
            }
        } else if sig_line.contains("&str") && sig_line.contains("-> String") {
            let ws: Vec<_> = str_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .collect();
            if ws.len() >= 2 {
                let ins: Vec<&str> = ws.iter().map(|w| w.input.as_str()).collect();
                let outs: Vec<&str> = ws.iter().map(|w| w.expected.as_str()).collect();
                discover_str_transform_fn(short, &ins, &outs).map(|r| r.rust_fn)
            } else {
                None
            }
        } else if sig_line.contains("&str")
            && (sig_line.contains("-> Option<i64>") || sig_line.contains("-> Option<usize>"))
        {
            let ws: Vec<_> = str_opt_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .collect();
            if ws.len() >= 3 {
                let ins: Vec<&str> = ws.iter().map(|w| w.input.as_str()).collect();
                let outs: Vec<Option<i64>> = ws.iter().map(|w| w.expected).collect();
                let is_usize = sig_line.contains("-> Option<usize>");
                discover_str_parse_int_fn(short, &ins, &outs).map(|r| {
                    if is_usize {
                        r.rust_fn
                            .replace("-> Option<i64>", "-> Option<usize>")
                            .replace("Some(v)", "usize::try_from(v).ok()")
                    } else {
                        r.rust_fn
                    }
                })
            } else {
                None
            }
        } else if sig_line.contains("&[i64]")
            && (sig_line.contains(", k: i64)") || sig_line.contains(": i64)") || sig_line.contains(": usize)"))
            && sig_line.contains("-> Vec<i64>")
        {
            let ws: Vec<_> = param_vec_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .collect();
            if ws.len() >= 2 {
                let ins: Vec<(Vec<i64>, i64)> =
                    ws.iter().map(|w| (w.input.clone(), w.param)).collect();
                let outs: Vec<Vec<i64>> = ws.iter().map(|w| w.expected.clone()).collect();
                let is_usize_param = sig_line.contains(": usize)");
                discover_param_seq_vec_fn(short, &ins, &outs).map(|r| {
                    if is_usize_param {
                        r.rust_fn
                            .replace("(xs: &[i64], k: i64)", "(xs: &[i64], k: usize)")
                            .replace("k.max(0) as usize", "k")
                            .replace("x >= k", "x >= k as i64")
                            .replace("x > k", "x > k as i64")
                            .replace("x <= k", "x <= k as i64")
                            .replace("x < k", "x < k as i64")
                    } else {
                        r.rust_fn
                    }
                })
            } else {
                None
            }
        } else if sig_line.contains("&[i64]") && sig_line.contains("-> Vec<i64>") {
            let ws: Vec<_> = seq_vec_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .collect();
            if ws.len() >= 2 {
                let ins: Vec<Vec<i64>> = ws.iter().map(|w| w.input.clone()).collect();
                let outs: Vec<Vec<i64>> = ws.iter().map(|w| w.expected.clone()).collect();
                discover_seq_filter_fn(short, &ins, &outs).map(|r| r.rust_fn)
            } else {
                None
            }
        } else if (sig_line.contains("Vec<(i64, i64)>") || sig_line.contains("&[(i64, i64)]"))
            && sig_line.contains("-> Vec<(i64, i64)>")
        {
            let ws: Vec<_> = iv_merge_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .collect();
            if ws.len() >= 2 {
                let ins: Vec<Vec<(i64, i64)>> = ws.iter().map(|w| w.input.clone()).collect();
                let outs: Vec<Vec<(i64, i64)>> = ws.iter().map(|w| w.expected.clone()).collect();
                let is_slice = sig_line.contains("&[(i64, i64)]");
                discover_interval_merge_fn(short, &ins, &outs).map(|r| {
                    if is_slice {
                        let old_sig = format!("pub fn {short}(mut intervals: Vec<(i64, i64)>) -> Vec<(i64, i64)> {{");
                        let new_sig = format!(
                            "pub fn {short}(intervals: &[(i64, i64)]) -> Vec<(i64, i64)> {{\n    let mut intervals = intervals.to_vec();"
                        );
                        r.rust_fn.replace(&old_sig, &new_sig)
                    } else {
                        r.rust_fn
                    }
                })
            } else {
                None
            }
        } else if sig_line.contains("&[i64]") && sig_line.contains("-> Vec<(i64, usize)>") {
            let ws: Vec<_> = seq_group_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .collect();
            if ws.len() >= 2 {
                let ins: Vec<Vec<i64>> = ws.iter().map(|w| w.input.clone()).collect();
                let outs: Vec<Vec<(i64, usize)>> = ws.iter().map(|w| w.expected.clone()).collect();
                discover_seq_group_fn(short, &ins, &outs).map(|r| r.rust_fn)
            } else {
                None
            }
        } else if sig_line.contains("&[(usize, usize)]") && sig_line.contains("-> Option<Vec<usize>>") {
            let ws: Vec<_> = topo_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .map(|w| (w.n, w.edges.clone(), w.expected.clone()))
                .collect();
            if ws.len() >= 2 {
                discover_topo_sort_fn(short, &ws).map(|r| r.rust_fn)
            } else {
                None
            }
        } else if sig_line.contains("&[(usize, usize)]") && sig_line.contains("-> bool") {
            let ws: Vec<_> = graph_bool_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .map(|w| (w.n, w.edges.clone(), w.expected))
                .collect();
            if ws.len() >= 2 {
                discover_graph_bool_fn(short, &ws).map(|r| r.rust_fn)
            } else {
                None
            }
        } else if sig_line.contains("&[(usize, usize)]") && sig_line.contains("-> usize") {
            let ws: Vec<_> = graph_scalar_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .map(|w| (w.n, w.edges.clone(), w.expected))
                .collect();
            if ws.len() >= 2 {
                discover_graph_scalar_fn(short, &ws).map(|r| r.rust_fn)
            } else {
                None
            }
        } else if sig_line.contains("&[i64]") && sig_line.contains(": i64)") && sig_line.contains("-> usize") {
            let ws: Vec<_> = param_usize_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .map(|w| (w.input.clone(), w.param, w.expected))
                .collect();
            if ws.len() >= 3 {
                discover_binary_search_fn(short, &ws).map(|r| r.rust_fn)
            } else {
                None
            }
        } else if sig_line.contains("u64") && sig_line.contains(',') && sig_line.contains("-> u64") {
            let ws: Vec<_> = num_bin_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .map(|w| (w.a, w.b, w.expected))
                .collect();
            if ws.len() >= 3 {
                discover_num_binary_fn(short, &ws).map(|r| r.rust_fn)
            } else {
                None
            }
        } else if sig_line.contains("u64") && sig_line.contains("-> bool") {
            let ws: Vec<_> = num_pred_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .map(|w| (w.x, w.expected))
                .collect();
            if ws.len() >= 4 {
                discover_num_pred_fn(short, &ws).map(|r| r.rust_fn)
            } else {
                None
            }
        } else if sig_line.contains("u64") && !sig_line.contains(',') && sig_line.contains("-> u64") {
            let ws: Vec<_> = num_unary_w
                .iter()
                .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == short)
                .map(|w| (w.x, w.expected))
                .collect();
            if ws.len() >= 3 {
                discover_num_unary_fn(short, &ws).map(|r| r.rust_fn)
            } else {
                None
            }
        } else {
            None
        };

        let Some(new_fn) = synth_code else {
            continue;
        };
        let Some(patched) = replace_line_span(&file_src, func.start_line, func.end_line, &new_fn)
        else {
            continue;
        };
        let full = workspace_root.join(&func.file);
        if fs::write(&full, patched.as_bytes()).is_err() {
            continue;
        }
        attempts += 1;
        let (ok, fails, _) = runner.run();
        if ok {
            applied_notes.push(format!("{}:{short}", func.file));
            let mut files_patched: Vec<String> = originals_touched.keys().cloned().collect();
            if !files_patched.contains(&func.file) {
                files_patched.push(func.file.clone());
            }
            return RepairStageOutcome::Solved(SymbolicRepairReceipt {
                files_patched,
                summary: format!(
                    "Synthesized whole function body [{}] ({attempts} trial(s), verified by `{}`, 0 LLM tokens).",
                    applied_notes.join(", "),
                    runner.label()
                ),
                verify_cmd: runner.label(),
                attempts,
            });
        }
        if fails < cur_fails {
            originals_touched
                .entry(func.file.clone())
                .or_insert_with(|| backups.get(&func.file).cloned().unwrap_or_default());
            cur_files.insert(func.file.clone(), patched);
            cur_fails = fails;
            applied_notes.push(format!("{}:{short}", func.file));
        } else {
            let _ = fs::write(&full, file_src.as_bytes());
        }
    }

    if !originals_touched.is_empty() {
        return RepairStageOutcome::Improved {
            files_patched: originals_touched.keys().cloned().collect(),
            notes: applied_notes,
            new_fails: cur_fails,
            attempts,
        };
    }
    RepairStageOutcome::NoChange
}

fn find_struct_and_impl_span(src: &str, struct_name: &str) -> Option<(usize, usize)> {
    let mut start_byte: Option<usize> = None;
    let mut end_byte: Option<usize> = None;
    let mut depth = 0i32;
    let mut in_block = false;
    let mut off = 0usize;
    let s_pat1 = format!("pub struct {struct_name}");
    let s_pat2 = format!("struct {struct_name}");
    let i_pat = format!("impl {struct_name}");
    for line in src.split_inclusive('\n') {
        let t = line.trim();
        let is_target_struct = (t.starts_with(&s_pat1)
            && !t[s_pat1.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
            || (t.starts_with(&s_pat2)
                && !t[s_pat2.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'));
        let is_target_impl = t.starts_with(&i_pat)
            && !t[i_pat.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
        if !in_block && is_target_struct && start_byte.is_none() {
            start_byte = Some(off);
            in_block = true;
            depth = 0;
        } else if !in_block && is_target_impl && start_byte.is_some() {
            in_block = true;
            depth = 0;
        }
        if in_block {
            for ch in line.chars() {
                if ch == '{' {
                    depth += 1;
                } else if ch == '}' {
                    depth -= 1;
                }
            }
            if depth <= 0 && line.contains('}') {
                in_block = false;
                end_byte = Some(off + line.len());
            }
        }
        off += line.len();
    }
    Some((start_byte?, end_byte?))
}

fn try_whole_struct_adt_repair(
    workspace_root: &Path,
    runner: &VerifyRunner,
    backups: &BTreeMap<String, String>,
    file_refs: &[(&str, &str)],
    mut cur_fails: usize,
) -> RepairStageOutcome {
    let all_traces = extract_adt_traces(file_refs);
    if all_traces.is_empty() {
        return RepairStageOutcome::NoChange;
    }
    let mut by_name: BTreeMap<String, Vec<aessence::promises::lambda::adt_synth::AdtTrace>> =
        BTreeMap::new();
    for (name, tr) in all_traces {
        by_name.entry(name).or_default().push(tr);
    }
    let mut cur_files = backups.clone();
    let mut originals_touched: BTreeMap<String, String> = BTreeMap::new();
    let mut notes = Vec::new();
    let mut attempts = 0usize;

    for (sname, traces) in by_name {
        let Some(synth) = discover_adt_struct(&sname, &traces) else {
            continue;
        };
        let mut target_hit: Option<(String, usize, usize)> = None;
        for (file, src) in &cur_files {
            if let Some((bs, be)) = find_struct_and_impl_span(src, &sname) {
                target_hit = Some((file.clone(), bs, be));
                break;
            }
        }
        let Some((file, bs, be)) = target_hit else {
            continue;
        };
        let Some(orig_cur) = cur_files.get(&file).cloned() else {
            continue;
        };
        let mut patched = String::with_capacity(orig_cur.len() + synth.rust_code.len());
        patched.push_str(&orig_cur[..bs]);
        patched.push_str(&synth.rust_code);
        patched.push_str(&orig_cur[be..]);
        let full = workspace_root.join(&file);
        if fs::write(&full, patched.as_bytes()).is_err() {
            continue;
        }
        attempts += 1;
        let (ok, fails, _) = runner.run();
        if ok {
            notes.push(format!("{file}:{sname}"));
            let mut files_patched: Vec<String> = originals_touched.keys().cloned().collect();
            if !files_patched.contains(&file) {
                files_patched.push(file);
            }
            return RepairStageOutcome::Solved(SymbolicRepairReceipt {
                files_patched,
                summary: format!(
                    "Synthesized stateful ADT struct(s) [{}] ({attempts} trial(s), verified by `{}`, 0 LLM tokens).",
                    notes.join(", "),
                    runner.label()
                ),
                verify_cmd: runner.label(),
                attempts,
            });
        }
        if fails < cur_fails {
            originals_touched
                .entry(file.clone())
                .or_insert_with(|| backups.get(&file).cloned().unwrap_or_default());
            cur_files.insert(file.clone(), patched);
            cur_fails = fails;
            notes.push(format!("{file}:{sname}"));
        } else {
            let _ = fs::write(&full, orig_cur.as_bytes());
        }
    }
    if !originals_touched.is_empty() {
        return RepairStageOutcome::Improved {
            files_patched: originals_touched.keys().cloned().collect(),
            notes,
            new_fails: cur_fails,
            attempts,
        };
    }
    RepairStageOutcome::NoChange
}

fn restore_files(workspace_root: &Path, backups: &BTreeMap<String, String>) {
    for (file, orig) in backups {
        let _ = fs::write(workspace_root.join(file), orig.as_bytes());
    }
}

/// Attempt bounded, test-verified symbolic repair over a failing Rust workspace at `0` LLM tokens.
/// Returns `None` if the baseline already passes or no candidate passes cleanly; rolls back all
/// modified files verbatim on every non-passing candidate.
pub fn try_symbolic_rust_repair(
    workspace_root: &Path,
    user_text: &str,
) -> Option<SymbolicRepairReceipt> {
    try_symbolic_rust_repair_with_action(workspace_root, user_text, None)
}

/// Action-guided multi-module variant: saves `outer_backups` once and composes
/// compile-repair -> stateful-ADT -> whole-fn/graph -> guard-CEGIS stages.
/// Rolls back every modified file verbatim if the workspace does not end green.
pub fn try_symbolic_rust_repair_with_action(
    workspace_root: &Path,
    user_text: &str,
    concept_daemon_url: Option<&str>,
) -> Option<SymbolicRepairReceipt> {
    if !should_attempt_repair(user_text) {
        return None;
    }
    let runner = detect_runner(workspace_root, user_text)?;
    let outer_backups = collect_rs_files(workspace_root);
    if outer_backups.is_empty() {
        return None;
    }

    // Never touch an already-passing workspace.
    let (mut base_ok, mut base_fails, mut base_log) = runner.run();
    if base_ok {
        return None;
    }

    let mut combined_files: BTreeSet<String> = BTreeSet::new();
    let mut combined_notes: Vec<String> = Vec::new();
    let mut total_attempts = 0usize;

    // Stage 1: compiler-error repair (E0308/E0382/E0433/E0277/E0596/E0507/E0599/?).
    if (base_fails == 0 || base_fails == usize::MAX || base_log.contains("error[E"))
        && let Some(msg) = crate::cegar::try_symbolic_compile_repair(workspace_root)
    {
        total_attempts += 1;
        let (ok2, fails2, log2) = runner.run();
        if ok2 {
            return Some(SymbolicRepairReceipt {
                files_patched: Vec::new(),
                summary: msg,
                verify_cmd: runner.label(),
                attempts: total_attempts,
            });
        }
        combined_notes.push("compile_fix".to_string());
        base_ok = ok2;
        base_fails = fails2;
        base_log = log2;
    }
    if base_ok || base_fails == 0 || base_fails == usize::MAX {
        restore_files(workspace_root, &outer_backups);
        return None;
    }

    // Stage 2: whole-struct stateful ADT synthesis (MinStack/MaxStack/Ring/Counter/Freq/Lru/Dsu/TokenBucket).
    let backups = collect_rs_files(workspace_root);
    let file_refs: Vec<(&str, &str)> = backups
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    match try_whole_struct_adt_repair(workspace_root, &runner, &backups, &file_refs, base_fails) {
        RepairStageOutcome::Solved(mut r) => {
            combined_files.extend(r.files_patched);
            combined_notes.push(r.summary.clone());
            r.files_patched = combined_files.into_iter().collect();
            r.attempts += total_attempts;
            if combined_notes.len() > 1 {
                r.summary = format!(
                    "Multi-stage symbolic repair [{}] (verified by `{}`, 0 LLM tokens).",
                    combined_notes.join(" + "),
                    runner.label()
                );
            }
            return Some(r);
        }
        RepairStageOutcome::Improved {
            files_patched,
            notes,
            new_fails,
            attempts,
        } => {
            combined_files.extend(files_patched);
            combined_notes.extend(notes);
            base_fails = new_fails;
            total_attempts += attempts;
        }
        RepairStageOutcome::NoChange => {}
    }

    // Stage 3: whole-function pipeline/string/graph synthesis (re-reading current on-disk state).
    let backups = collect_rs_files(workspace_root);
    let file_refs: Vec<(&str, &str)> = backups
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let model = extract_rust_model(&file_refs);
    match try_whole_fn_pipeline_repair(workspace_root, &runner, &model, &backups, base_fails) {
        RepairStageOutcome::Solved(mut r) => {
            combined_files.extend(r.files_patched);
            combined_notes.push(r.summary.clone());
            r.files_patched = combined_files.into_iter().collect();
            r.attempts += total_attempts;
            if combined_notes.len() > 1 {
                r.summary = format!(
                    "Multi-stage symbolic repair [{}] (verified by `{}`, 0 LLM tokens).",
                    combined_notes.join(" + "),
                    runner.label()
                );
            }
            return Some(r);
        }
        RepairStageOutcome::Improved {
            files_patched,
            notes,
            new_fails,
            attempts,
        } => {
            combined_files.extend(files_patched);
            combined_notes.extend(notes);
            base_fails = new_fails;
            total_attempts += attempts;
        }
        RepairStageOutcome::NoChange => {}
    }

    // Stage 4: guard/pin CEGIS mutations on current on-disk state.
    let backups = collect_rs_files(workspace_root);
    let file_refs: Vec<(&str, &str)> = backups
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let model = extract_rust_model(&file_refs);
    let diag = format!("{user_text}\n{base_log}");
    let loc = localize_fault(&model, &[], &diag);
    if loc.ranked.is_empty() {
        restore_files(workspace_root, &outer_backups);
        return None;
    }
    let witnesses = extract_test_io_witnesses(&model);

    let (preferred_action, learned_motifs) = if let Some(url) = concept_daemon_url {
        let slice_txt = loc.format_compact_slice(4);
        if let Some((act, escalate)) = query_concept_action(url, &slice_txt) {
            if escalate || act == "escalate_to_llm" {
                restore_files(workspace_root, &outer_backups);
                return None;
            }
            (Some(act), fetch_learned_motif_names(url))
        } else {
            (None, fetch_learned_motif_names(url))
        }
    } else {
        (None, Vec::new())
    };

    let mut candidates: Vec<GuardMutation> = Vec::new();
    let mut seen_sites = BTreeSet::new();
    for r in &loc.ranked {
        if candidates.len() >= MAX_ATTEMPTS {
            break;
        }
        if !seen_sites.insert((r.file.clone(), r.line)) {
            continue;
        }
        let Some(src) = backups.get(&r.file) else {
            continue;
        };
        let site = aessence::code_scope::SuspiciousSite {
            file: r.file.clone(),
            line: r.line,
            symbol: r.symbol.clone(),
            kind: r.kind,
            snippet: r.snippet.clone(),
        };
        candidates.extend(generate_guard_mutations(&site, src, &witnesses));
    }
    if preferred_action.is_some() || !learned_motifs.is_empty() {
        candidates.sort_by_key(|m| {
            let motif_hit = learned_motifs
                .iter()
                .any(|nm| !nm.is_empty() && (nm.contains(m.strategy) || m.replacement.contains(nm.as_str())));
            let ap = preferred_action
                .as_deref()
                .map_or(1, |act| action_priority(act, m.strategy));
            (u8::from(!motif_hit), ap)
        });
    }
    candidates.truncate(MAX_ATTEMPTS);

    let mut attempts = total_attempts;
    let mut best_per_file: BTreeMap<String, (usize, GuardMutation)> = BTreeMap::new();

    // Phase A: single-site trials with verbatim rollback.
    for m in &candidates {
        let Some(orig_src) = backups.get(&m.file) else {
            continue;
        };
        let Some(patched_src) = apply_line_mutation(orig_src, m) else {
            continue;
        };
        let full = workspace_root.join(&m.file);
        if fs::write(&full, patched_src.as_bytes()).is_err() {
            continue;
        }
        attempts += 1;
        let (ok, fails, _) = runner.run();
        if ok {
            if let Some(url) = concept_daemon_url {
                post_verified_patch_motif(url, &m.original, &m.replacement, &m.file);
                let fault_txt = loc.format_compact_slice(4);
                post_action_feedback_to_conceptd(
                    url,
                    &fault_txt,
                    strategy_to_action_name(m.strategy),
                );
            }
            let summary = format!(
                "Repaired {}:{} via `{}` ({attempts} symbolic trial(s), verified by `{}`, 0 LLM tokens).",
                m.file,
                m.line,
                m.strategy,
                runner.label()
            );
            return Some(SymbolicRepairReceipt {
                files_patched: vec![m.file.clone()],
                summary,
                verify_cmd: runner.label(),
                attempts,
            });
        }
        let _ = fs::write(&full, orig_src.as_bytes());
        if fails < base_fails {
            let improve = best_per_file
                .get(&m.file)
                .is_none_or(|(prev_f, _)| fails < *prev_f);
            if improve {
                best_per_file.insert(m.file.clone(), (fails, m.clone()));
            }
        }
    }

    // Phase B: compose best improving single-line repair across >= 2 distinct files.
    if best_per_file.len() >= 2 {
        let mut applied_files = Vec::new();
        let mut strategies = Vec::new();
        for (file, (_, m)) in &best_per_file {
            if let Some(orig_src) = backups.get(file)
                && let Some(patched) = apply_line_mutation(orig_src, m)
                && fs::write(workspace_root.join(file), patched.as_bytes()).is_ok()
            {
                applied_files.push(file.clone());
                strategies.push(format!("{file}:{} ({})", m.line, m.strategy));
            }
        }
        attempts += 1;
        let (ok, _, _) = runner.run();
        if ok {
            if let Some(url) = concept_daemon_url {
                for (file, (_, m)) in &best_per_file {
                    post_verified_patch_motif(url, &m.original, &m.replacement, file);
                }
            }
            let summary = format!(
                "Repaired {} file(s) [{}] ({attempts} symbolic trial(s), verified by `{}`, 0 LLM tokens).",
                applied_files.len(),
                strategies.join(", "),
                runner.label()
            );
            return Some(SymbolicRepairReceipt {
                files_patched: applied_files,
                summary,
                verify_cmd: runner.label(),
                attempts,
            });
        }
        // Verbatim rollback of every modified file across all stages.
        for file in &applied_files {
            if let Some(orig_src) = backups.get(file) {
                let _ = fs::write(workspace_root.join(file), orig_src.as_bytes());
            }
        }
    }
    restore_files(workspace_root, &outer_backups);

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_two_file_parse_limit_and_lru_pin_cache_at_zero_llm_tokens() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/lib.rs"), "pub mod parser;\npub mod cache;\n").unwrap();
        fs::write(
            dir.path().join("src/parser.rs"),
            r#"pub fn parse_limit(raw: &str) -> Option<usize> {
    let val: usize = raw.trim().parse().ok()?;
    if val <= 1024 {
        Some(val)
    } else {
        None
    }
}

#[test]
fn test_parse_limit_rejects_zero() {
    assert_eq!(parse_limit("0"), None);
}

#[test]
fn test_parse_limit_accepts_valid() {
    assert_eq!(parse_limit("64"), Some(64));
}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("src/cache.rs"),
            r#"pub struct LruPinCache {
    pub cap: usize,
    pub items: Vec<(u64, bool)>,
}

impl LruPinCache {
    pub fn evict(&mut self) {
        if self.items.len() >= self.cap {
            self.items.remove(0);
        }
    }
}

#[test]
fn test_cache_respects_pin() {
    let mut c = LruPinCache { cap: 2, items: vec![(1, true), (2, false)] };
    c.evict();
    assert_eq!(c.items, vec![(1, true)]);
}
"#,
        )
        .unwrap();

        let receipt = try_symbolic_rust_repair(
            dir.path(),
            "Fix failing tests: test_parse_limit_rejects_zero and test_cache_respects_pin",
        )
        .expect("should repair both files symbolically");
        assert_eq!(receipt.files_patched.len(), 2, "receipt={receipt:?}");
        assert!(receipt.summary.contains("0 LLM tokens"), "{}", receipt.summary);

        // Confirm patched workspace passes `rustc --test` standalone.
        let runner = VerifyRunner::RustcLib {
            root: dir.path().to_path_buf(),
            target: dir.path().join("src/lib.rs"),
        };
        let (ok, fails, log) = runner.run();
        assert!(ok && fails == 0, "patched repo still failing:\n{log}");
    }

    #[test]
    fn action_daemon_escalate_skips_trial_compiles() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::{Duration, Instant};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _ = listener.set_nonblocking(true);
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut st = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            };
            let _ = st.set_nonblocking(false);
            let mut buf = [0u8; 2048];
            let _ = st.read(&mut buf);
            let body = r#"{"action":"escalate_to_llm","confidence":1.0,"escalate":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = st.write_all(resp.as_bytes());
        });
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        let orig = "pub fn f(x: i64) -> i64 {\n    if x <= 1 {\n        0\n    } else {\n        x\n    }\n}\n\n#[test]\nfn test_f() {\n    assert_eq!(f(1), 1);\n}\n";
        fs::write(dir.path().join("src/lib.rs"), orig).unwrap();
        let res = try_symbolic_rust_repair_with_action(
            dir.path(),
            "Fix failing test_f",
            Some(&format!("http://{addr}")),
        );
        srv.join().unwrap();
        assert!(res.is_none(), "escalate_to_llm must skip repair");
        assert_eq!(fs::read_to_string(dir.path().join("src/lib.rs")).unwrap(), orig);
    }

    #[test]
    fn repairs_qwen4_task3_three_tuple_cache_and_parse_limit() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            "mod parser;\nmod cache;\npub use parser::parse_limit;\npub use cache::LruPinCache;\n\
#[cfg(test)] mod tests { use super::*; #[test] fn t_parse() { assert_eq!(parse_limit(\"0\"), None); assert_eq!(parse_limit(\"1\"), Some(1)); assert_eq!(parse_limit(\"8\"), Some(8)); } \
#[test] fn t_cache() { let mut c = LruPinCache::new(2); c.insert(\"a\", \"1\", true); c.insert(\"b\", \"2\", false); c.insert(\"c\", \"3\", false); assert_eq!(c.get(\"a\").as_deref(), Some(\"1\")); assert_eq!(c.get(\"b\"), None); assert_eq!(c.get(\"c\").as_deref(), Some(\"3\")); } }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/parser.rs"),
            "pub fn parse_limit(s: &str) -> Option<usize> {\n    let n: usize = s.trim().parse().ok()?;\n    if n <= 1 { return None; }\n    Some(n)\n}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/cache.rs"),
            r#"pub struct LruPinCache {
    cap: usize,
    items: Vec<(String, String, bool)>,
}
impl LruPinCache {
    pub fn new(cap: usize) -> Self { Self { cap, items: Vec::new() } }
    pub fn insert(&mut self, k: &str, v: &str, pinned: bool) {
        if let Some(pos) = self.items.iter().position(|e| e.0 == k) {
            self.items.remove(pos);
        } else if self.items.len() >= self.cap {
            self.items.remove(0);
        }
        self.items.push((k.to_string(), v.to_string(), pinned));
    }
    pub fn get(&mut self, k: &str) -> Option<String> {
        let pos = self.items.iter().position(|e| e.0 == k)?;
        let item = self.items.remove(pos);
        let val = item.1.clone();
        self.items.push(item);
        Some(val)
    }
}
"#,
        )
        .unwrap();
        let receipt = try_symbolic_rust_repair(
            dir.path(),
            "Fix failing tests in src/parser.rs and src/cache.rs",
        )
        .expect("should repair Qwen4 Task 3 fixture at 0 LLM tokens");
        assert_eq!(receipt.files_patched.len(), 2, "receipt={receipt:?}");
        assert!(receipt.summary.contains("0 LLM tokens"));
    }

    #[test]
    fn repairs_broken_seq_pipeline_and_interval_span_whole_bodies_at_zero_tokens() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            r#"pub fn sum_valid(xs: &[i64]) -> i64 {
    0
}

pub fn covered_span(iv: &[(i64, i64)]) -> i64 {
    0
}

#[test]
fn test_sum_valid() {
    assert_eq!(sum_valid(&[-5, 0, 1, 50, 100, 101]), 151);
    assert_eq!(sum_valid(&[0, 200, 10]), 10);
}

#[test]
fn test_covered_span() {
    assert_eq!(covered_span(&[(1, 5), (3, 8), (10, 12)]), 9);
    assert_eq!(covered_span(&[(0, 2), (2, 5)]), 5);
}
"#,
        )
        .unwrap();
        let receipt = try_symbolic_rust_repair(
            dir.path(),
            "Fix failing tests test_sum_valid and test_covered_span",
        )
        .expect("should synthesize both broken function bodies at 0 LLM tokens");
        assert!(receipt.summary.contains("0 LLM tokens"), "{}", receipt.summary);
        assert!(receipt.summary.contains("sum_valid"), "{}", receipt.summary);
        assert!(receipt.summary.contains("covered_span"), "{}", receipt.summary);
    }

    #[test]
    fn repairs_str_transform_and_vec_filter_whole_bodies_at_zero_tokens() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            r#"pub fn normalize_tag(s: &str) -> String {
    String::new()
}

pub fn keep_pos(xs: &[i64]) -> Vec<i64> {
    Vec::new()
}

#[test]
fn test_norm() {
    assert_eq!(normalize_tag("  Foo "), "foo");
    assert_eq!(normalize_tag("BAR"), "bar");
}

#[test]
fn test_keep_pos() {
    assert_eq!(keep_pos(&[-2, 0, 3, 5]), vec![3, 5]);
    assert_eq!(keep_pos(&[-1, 1]), vec![1]);
}
"#,
        )
        .unwrap();
        let receipt = try_symbolic_rust_repair(
            dir.path(),
            "Fix failing tests test_norm and test_keep_pos",
        )
        .expect("should synthesize both string & vec filter bodies at 0 LLM tokens");
        assert!(receipt.summary.contains("0 LLM tokens"), "{}", receipt.summary);
        assert!(receipt.summary.contains("normalize_tag"), "{}", receipt.summary);
        assert!(receipt.summary.contains("keep_pos"), "{}", receipt.summary);
    }

    #[test]
    fn verified_symbolic_repair_posts_motif_to_conceptd() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _ = listener.set_nonblocking(true);
        let addr = listener.local_addr().unwrap();
        let seen_post = Arc::new(Mutex::new(false));
        let seen_flag = Arc::clone(&seen_post);
        let seen_fb = Arc::new(Mutex::new(false));
        let seen_fb_flag = Arc::clone(&seen_fb);
        let srv = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut handled = 0usize;
            while handled < 4 && Instant::now() < deadline {
                let mut st = match listener.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = st.set_nonblocking(false);
                handled += 1;
                let mut buf = [0u8; 4096];
                let n = st.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.starts_with("POST /v1/aessence/action/feedback ") {
                    if req.contains("\"taint\":\"local_repo\"") && req.contains("\"action\":") {
                        *seen_fb_flag.lock().unwrap() = true;
                    }
                    r#"{"recorded":true}"#
                } else if req.starts_with("POST /v1/aessence/action ") {
                    r#"{"action":"tighten_lower_bound","confidence":0.95,"escalate":false}"#
                } else if req.starts_with("GET /v1/aessence/motifs ") {
                    r#"{"count":0,"motifs":[]}"#
                } else if req.starts_with("POST /v1/aessence/motifs ") {
                    if req.contains("\"taint\":\"local_repo\"") {
                        *seen_flag.lock().unwrap() = true;
                    }
                    r#"{"recorded":true,"total":1}"#
                } else {
                    "{}"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = st.write_all(resp.as_bytes());
            }
        });
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            "pub fn parse_limit(val: usize) -> Option<usize> {\n    if val <= 1024 {\n        Some(val)\n    } else {\n        None\n    }\n}\n\n#[test]\nfn test_zero() {\n    assert_eq!(parse_limit(0), None);\n}\n\n#[test]\nfn test_ok() {\n    assert_eq!(parse_limit(64), Some(64));\n}\n",
        )
        .unwrap();
        let receipt = try_symbolic_rust_repair_with_action(
            dir.path(),
            "Fix failing test_zero",
            Some(&format!("http://{addr}")),
        )
        .expect("should repair parse_limit");
        assert!(receipt.summary.contains("0 LLM tokens"));
        srv.join().unwrap();
        assert!(*seen_post.lock().unwrap(), "expected POST /v1/aessence/motifs with local_repo taint");
        assert!(*seen_fb.lock().unwrap(), "expected POST /v1/aessence/action/feedback with local_repo taint");
    }

    #[test]
    fn repairs_rle_encode_and_param_seq_whole_bodies_at_zero_tokens() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            r#"pub fn rle_encode(xs: &[i64]) -> Vec<(i64, usize)> {
    let _ = xs;
    Vec::new()
}

pub fn filter_ge(xs: &[i64], k: i64) -> Vec<i64> {
    let _ = (xs, k);
    Vec::new()
}

pub fn window_max_sum(xs: &[i64], k: usize) -> i64 {
    let _ = (xs, k);
    0
}

#[test]
fn t_rle() {
    assert_eq!(rle_encode(&[1, 1, 2, 3, 3, 3]), vec![(1, 2), (2, 1), (3, 3)]);
    assert_eq!(rle_encode(&[]), Vec::new());
}

#[test]
fn t_fge() {
    assert_eq!(filter_ge(&[1, 5, 2, 8], 5), vec![5, 8]);
    assert_eq!(filter_ge(&[0, 3], 4), Vec::new());
}

#[test]
fn t_wmax() {
    assert_eq!(window_max_sum(&[1, 4, 2, 10, 2, 3], 2), 12);
    assert_eq!(window_max_sum(&[1, 2], 5), 0);
}
"#,
        )
        .unwrap();
        let receipt = try_symbolic_rust_repair(dir.path(), "Fix failing t_rle t_fge t_wmax")
            .expect("should repair rle_encode, filter_ge, and window_max_sum");
        assert!(receipt.summary.contains("0 LLM tokens"), "{}", receipt.summary);
        assert!(receipt.summary.contains("rle_encode"), "{}", receipt.summary);
        assert!(receipt.summary.contains("filter_ge"), "{}", receipt.summary);
        assert!(receipt.summary.contains("window_max_sum"), "{}", receipt.summary);
    }

    #[test]
    fn repairs_str_pred_split_and_2stage_slug_at_zero_tokens() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            r#"pub fn slugify(s: &str) -> String {
    let _ = s;
    String::new()
}

pub fn valid_code(s: &str) -> bool {
    let _ = s;
    false
}

pub fn parse_tags(s: &str) -> Vec<String> {
    let _ = s;
    Vec::new()
}

#[test]
fn t_slug() {
    assert_eq!(slugify("  Hello   World "), "hello-world");
    assert_eq!(slugify("Rust  Lang"), "rust-lang");
}

#[test]
fn t_code() {
    assert!(valid_code("ab12"));
    assert!(!valid_code("ab-1"));
    assert!(!valid_code(""));
    assert!(!valid_code("ab"));
    assert!(!valid_code("123456789"));
}

#[test]
fn t_tags() {
    assert_eq!(parse_tags("  Alpha , BETA,, gamma "), vec!["alpha", "beta", "gamma"]);
    assert_eq!(parse_tags(""), Vec::<String>::new());
}
"#,
        )
        .unwrap();
        let receipt = try_symbolic_rust_repair(dir.path(), "Fix failing t_slug t_code t_tags")
            .expect("should repair slugify, valid_code, and parse_tags");
        assert!(receipt.summary.contains("0 LLM tokens"), "{}", receipt.summary);
        assert!(receipt.summary.contains("slugify"), "{}", receipt.summary);
        assert!(receipt.summary.contains("valid_code"), "{}", receipt.summary);
        assert!(receipt.summary.contains("parse_tags"), "{}", receipt.summary);
    }

    #[test]
    fn repairs_stubbed_min_stack_and_ring_buffer_adts_at_zero_tokens() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            r#"pub struct MinStack {
    _unused: (),
}
impl MinStack {
    pub fn new() -> Self { Self { _unused: () } }
    pub fn push(&mut self, _v: i64) {}
    pub fn pop(&mut self) -> Option<i64> { None }
    pub fn min(&self) -> Option<i64> { None }
    pub fn len(&self) -> usize { 0 }
}

pub struct RingBuffer {
    _unused: (),
}
impl RingBuffer {
    pub fn new(_cap: usize) -> Self { Self { _unused: () } }
    pub fn push(&mut self, _v: i64) {}
    pub fn pop(&mut self) -> Option<i64> { None }
    pub fn len(&self) -> usize { 0 }
}

#[test]
fn t_min_stack() {
    let mut s = MinStack::new();
    s.push(5);
    s.push(2);
    s.push(7);
    assert_eq!(s.min(), Some(2));
    assert_eq!(s.pop(), Some(7));
    assert_eq!(s.pop(), Some(2));
    assert_eq!(s.min(), Some(5));
    assert_eq!(s.len(), 1);
}

#[test]
fn t_ring() {
    let mut q = RingBuffer::new(2);
    q.push(1);
    q.push(2);
    q.push(3);
    assert_eq!(q.len(), 2);
    assert_eq!(q.pop(), Some(2));
    assert_eq!(q.pop(), Some(3));
    assert_eq!(q.pop(), None);
}
"#,
        )
        .unwrap();
        let receipt = try_symbolic_rust_repair(dir.path(), "Fix failing t_min_stack t_ring")
            .expect("should repair MinStack and RingBuffer ADTs");
        assert!(receipt.summary.contains("0 LLM tokens"), "{}", receipt.summary);
        assert!(receipt.summary.contains("MinStack"), "{}", receipt.summary);
        assert!(receipt.summary.contains("RingBuffer"), "{}", receipt.summary);
    }

    #[test]
    fn repairs_stubbed_str_parse_option_usize_whole_body_at_zero_tokens() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            r#"pub fn parse_port(s: &str) -> Option<usize> {
    None
}

#[test]
fn t_port_zero() {
    assert_eq!(parse_port("0"), None);
}
#[test]
fn t_port_min() {
    assert_eq!(parse_port("1"), Some(1));
}
#[test]
fn t_port_mid() {
    assert_eq!(parse_port("8080"), Some(8080));
}
#[test]
fn t_port_max() {
    assert_eq!(parse_port("65535"), Some(65535));
}
#[test]
fn t_port_hi() {
    assert_eq!(parse_port("65536"), None);
}
#[test]
fn t_port_bad() {
    assert_eq!(parse_port("abc"), None);
}
"#,
        )
        .unwrap();
        let receipt = try_symbolic_rust_repair(
            dir.path(),
            "Fix failing tests t_port_min and t_port_mid",
        )
        .expect("should synthesize parse_port whole body at 0 LLM tokens");
        assert!(receipt.summary.contains("0 LLM tokens"), "{}", receipt.summary);
        assert!(receipt.summary.contains("parse_port"), "{}", receipt.summary);
    }

    #[test]
    fn repairs_lru_cache_dsu_balanced_brackets_and_toposort_at_zero_tokens() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            r#"pub struct LruCache { _u: () }
impl LruCache {
    pub fn new(_cap: usize) -> Self { Self { _u: () } }
    pub fn get(&mut self, _k: i64) -> Option<i64> { None }
    pub fn put(&mut self, _k: i64, _v: i64) {}
    pub fn len(&self) -> usize { 0 }
}

pub struct DisjointSet { _u: () }
impl DisjointSet {
    pub fn new(_n: usize) -> Self { Self { _u: () } }
    pub fn union(&mut self, _a: usize, _b: usize) -> bool { false }
    pub fn connected(&mut self, _a: usize, _b: usize) -> bool { false }
    pub fn components(&self) -> usize { 0 }
}

pub fn balanced_brackets(s: &str) -> bool {
    false
}

pub fn toposort(n: usize, edges: &[(usize, usize)]) -> Option<Vec<usize>> {
    None
}

#[test]
fn t_lru() {
    let mut c = LruCache::new(2);
    c.put(1, 10);
    c.put(2, 20);
    assert_eq!(c.get(1), Some(10));
    c.put(3, 30);
    assert_eq!(c.get(2), None);
    assert_eq!(c.get(3), Some(30));
}

#[test]
fn t_dsu() {
    let mut d = DisjointSet::new(4);
    assert!(d.union(0, 1));
    assert!(d.union(1, 2));
    assert!(!d.union(0, 2));
    assert!(d.connected(0, 2));
    assert!(!d.connected(0, 3));
    assert_eq!(d.components(), 2);
}

#[test]
fn t_bal() {
    assert!(balanced_brackets("([{}])"));
    assert!(!balanced_brackets("(]"));
    assert!(!balanced_brackets("((("));
    assert!(balanced_brackets(""));
}

#[test]
fn t_topo() {
    assert_eq!(toposort(4, &[(0, 1), (0, 2), (1, 3), (2, 3)]), Some(vec![0, 1, 2, 3]));
    assert_eq!(toposort(2, &[(0, 1), (1, 0)]), None);
}
"#,
        )
        .unwrap();
        let receipt = try_symbolic_rust_repair(
            dir.path(),
            "Fix failing t_lru t_dsu t_bal t_topo",
        )
        .expect("should synthesize all 4 at 0 LLM tokens");
        assert!(receipt.summary.contains("0 LLM tokens"), "{}", receipt.summary);
        assert!(receipt.summary.contains("LruCache"), "{}", receipt.summary);
        assert!(receipt.summary.contains("DisjointSet"), "{}", receipt.summary);
        assert!(receipt.summary.contains("balanced_brackets"), "{}", receipt.summary);
        assert!(receipt.summary.contains("toposort"), "{}", receipt.summary);
    }

    #[test]
    fn repairs_multi_module_crate_with_compile_adt_and_fn_faults_in_one_pass() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"w12_multi\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            "pub mod cache;\npub mod net;\npub fn widen(x: i64) -> usize {\n    x\n}\n#[test]\nfn t_widen() { assert_eq!(widen(7), 7usize); }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/cache.rs"),
            r#"pub struct LruCache { _u: () }
impl LruCache {
    pub fn new(_cap: usize) -> Self { Self { _u: () } }
    pub fn get(&mut self, _k: i64) -> Option<i64> { None }
    pub fn put(&mut self, _k: i64, _v: i64) {}
}
#[test]
fn t_lru() {
    let mut c = LruCache::new(2);
    c.put(1, 10);
    c.put(2, 20);
    assert_eq!(c.get(1), Some(10));
    c.put(3, 30);
    assert_eq!(c.get(2), None);
}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("src/net.rs"),
            r#"pub fn parse_port(s: &str) -> Option<usize> {
    None
}
#[test]
fn t_port() {
    assert_eq!(parse_port("0"), None);
    assert_eq!(parse_port("1"), Some(1));
    assert_eq!(parse_port("8080"), Some(8080));
    assert_eq!(parse_port("65535"), Some(65535));
    assert_eq!(parse_port("65536"), None);
    assert_eq!(parse_port("abc"), None);
}
"#,
        )
        .unwrap();
        let receipt = try_symbolic_rust_repair(
            dir.path(),
            "Fix failing cargo test across lib.rs cache.rs net.rs",
        )
        .expect("should repair compile + ADT + parse_port across 3 files in one pass");
        assert!(receipt.summary.contains("0 LLM tokens"), "{}", receipt.summary);
        assert!(receipt.summary.contains("LruCache"), "{}", receipt.summary);
        assert!(receipt.summary.contains("parse_port"), "{}", receipt.summary);
    }

    #[test]
    fn repairs_lower_bound_kadane_gcd_and_is_prime_at_zero_tokens() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            r#"pub fn lower_bound(_xs: &[i64], _target: i64) -> usize { 0 }
pub fn max_subarray(_xs: &[i64]) -> i64 { 0 }
pub fn gcd(_a: u64, _b: u64) -> u64 { 0 }
pub fn is_prime(_n: u64) -> bool { false }

#[test]
fn t_lb() {
    assert_eq!(lower_bound(&[1, 2, 2, 5, 9], 2), 1);
    assert_eq!(lower_bound(&[1, 2, 2, 5, 9], 6), 4);
    assert_eq!(lower_bound(&[1, 2, 2, 5, 9], 0), 0);
}
#[test]
fn t_kd() {
    assert_eq!(max_subarray(&[-2, 1, -3, 4, -1, 2, 1, -5, 4]), 6);
    assert_eq!(max_subarray(&[-5, -2, -9]), -2);
}
#[test]
fn t_gcd() {
    assert_eq!(gcd(12, 18), 6);
    assert_eq!(gcd(7, 5), 1);
    assert_eq!(gcd(0, 9), 9);
}
#[test]
fn t_prime() {
    assert!(!is_prime(1));
    assert!(is_prime(2));
    assert!(!is_prime(9));
    assert!(is_prime(17));
}
"#,
        )
        .unwrap();
        let receipt = try_symbolic_rust_repair(
            dir.path(),
            "Fix failing t_lb t_kd t_gcd t_prime",
        )
        .expect("should repair lower_bound + kadane + gcd + is_prime at 0 LLM tokens");
        assert!(receipt.summary.contains("0 LLM tokens"), "{}", receipt.summary);
        assert!(receipt.summary.contains("lower_bound"), "{}", receipt.summary);
        assert!(receipt.summary.contains("max_subarray"), "{}", receipt.summary);
        assert!(receipt.summary.contains("gcd"), "{}", receipt.summary);
        assert!(receipt.summary.contains("is_prime"), "{}", receipt.summary);
    }
}
