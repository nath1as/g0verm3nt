//! Deterministic 0-LLM-token repairers for TypeScript and Python workspaces.
//!
//! Applies bounded compiler/lint/assertion repairs transactionally against the real workspace
//! verification oracle (`tsc --noEmit`, `pytest -q`, `mypy .`, or `python3 -m py_compile`)
//! with full byte-for-byte verbatim rollback if the oracle does not exit green.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};

use crate::cegar::strip_ansi;

const MAX_FILES: usize = 128;
const MAX_FILE_BYTES: u64 = 65_536;
const MAX_TS_PASSES: usize = 6;
const MAX_PY_IMPORT_PASSES: usize = 6;
const MAX_PY_MUTATION_ATTEMPTS: usize = 32;

/// Receipt returned when a deterministic 0-token polyglot repair brings the workspace oracle
/// from failing to 100% passing green.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolyglotRepairReceipt {
    pub language: &'static str,
    pub files_patched: Vec<String>,
    pub summary: String,
    pub verify_cmd: String,
    pub attempts: usize,
}

fn is_sensitive(rel: &str) -> bool {
    let l = rel.to_ascii_lowercase();
    l.contains(".env")
        || l.contains(".ssh")
        || l.contains("secret")
        || l.contains("credential")
        || l.contains("id_rsa")
}

fn is_skipped_dir(name: &str) -> bool {
    matches!(
        name,
        "node_modules"
            | ".git"
            | "dist"
            | "build"
            | "target"
            | ".venv"
            | "venv"
            | "__pycache__"
            | ".mypy_cache"
            | ".pytest_cache"
    )
}

fn collect_files_with_ext(root: &Path, ext: &str) -> BTreeMap<String, PathBuf> {
    let mut files = BTreeMap::new();
    for entry in walkdir::WalkDir::new(root)
        .max_depth(6)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                return !is_skipped_dir(&name);
            }
            true
        })
        .filter_map(Result::ok)
    {
        if files.len() >= MAX_FILES {
            break;
        }
        let p = entry.path();
        if !p.is_file() || p.extension().and_then(|s| s.to_str()) != Some(ext) {
            continue;
        }
        let rel = p
            .strip_prefix(root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/");
        if is_sensitive(&rel) {
            continue;
        }
        let Ok(meta) = fs::metadata(p) else {
            continue;
        };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        files.insert(rel, p.to_path_buf());
    }
    files
}

fn snapshot_files(files: &BTreeMap<String, PathBuf>) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut snap = BTreeMap::new();
    for path in files.values() {
        if let Ok(bytes) = fs::read(path) {
            snap.insert(path.clone(), bytes);
        }
    }
    snap
}

fn rollback_files(originals: &BTreeMap<PathBuf, Vec<u8>>) {
    for (path, bytes) in originals {
        let _ = fs::write(path, bytes);
    }
}

fn combined_output(out: &Output) -> String {
    let raw = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    strip_ansi(&raw)
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn contains_whole_word(haystack: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut start = 0usize;
    while let Some(pos) = haystack[start..].find(word) {
        let abs = start + pos;
        let end = abs + word.len();
        let left_ok = abs == 0 || !is_ident_char(bytes[abs - 1]);
        let right_ok = end == bytes.len() || !is_ident_char(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

#[derive(Debug, Clone)]
struct TsDiagnostic {
    file: String,
    line: usize,
    col: usize,
    code: String,
    message: String,
}

fn run_tsc(workspace_root: &Path, has_tsconfig: bool, ts_files: &BTreeMap<String, PathBuf>) -> Result<Output, ErrorKind> {
    let mut cmd = Command::new("tsc");
    cmd.arg("--noEmit").arg("--pretty").arg("false");
    if !has_tsconfig {
        for rel in ts_files.keys() {
            cmd.arg(rel);
        }
    }
    cmd.current_dir(workspace_root)
        .output()
        .map_err(|e| e.kind())
}

fn parse_tsc_diagnostics(output: &str) -> Vec<TsDiagnostic> {
    let mut diags = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Format A: path(line,col): error TSxxxx: message
        if let Some(err_pos) = line.find("): error TS") {
            let prefix = &line[..err_pos];
            if let Some(open_paren) = prefix.rfind('(') {
                let file = prefix[..open_paren].trim().replace('\\', "/");
                let coords = &prefix[open_paren + 1..];
                if let Some((l_str, c_str)) = coords.split_once(',')
                    && let (Ok(ln), Ok(col)) = (l_str.trim().parse::<usize>(), c_str.trim().parse::<usize>())
                {
                    let after_err = &line[err_pos + "): error ".len()..];
                    if let Some((code, msg)) = after_err.split_once(':') {
                        diags.push(TsDiagnostic {
                            file,
                            line: ln,
                            col,
                            code: code.trim().to_string(),
                            message: msg.trim().to_string(),
                        });
                        continue;
                    }
                }
            }
        }
        // Format B: path:line:col - error TSxxxx: message
        if let Some(err_pos) = line.find(" - error TS") {
            let prefix = &line[..err_pos];
            let mut parts = prefix.rsplitn(3, ':');
            if let (Some(c_str), Some(l_str), Some(file_part)) =
                (parts.next(), parts.next(), parts.next())
                && let (Ok(ln), Ok(col)) = (l_str.trim().parse::<usize>(), c_str.trim().parse::<usize>())
            {
                let after_err = &line[err_pos + " - error ".len()..];
                if let Some((code, msg)) = after_err.split_once(':') {
                    diags.push(TsDiagnostic {
                        file: file_part.trim().replace('\\', "/"),
                        line: ln,
                        col,
                        code: code.trim().to_string(),
                        message: msg.trim().to_string(),
                    });
                }
            }
        }
    }
    diags
}

fn extract_single_quoted_ident(msg: &str) -> Option<String> {
    let start = msg.find('\'')? + 1;
    let rest = &msg[start..];
    let end = rest.find('\'')?;
    let ident = rest[..end].trim();
    if ident.is_empty() || !ident.bytes().all(is_ident_char) {
        return None;
    }
    Some(ident.to_string())
}

fn extract_ts_export_ident(after_kw: &str) -> Option<String> {
    let trimmed = after_kw.trim_start();
    let ident: String = trimmed
        .bytes()
        .take_while(|b| is_ident_char(*b))
        .map(|b| b as char)
        .collect();
    if ident.is_empty() { None } else { Some(ident) }
}

fn index_ts_exports(
    workspace_root: &Path,
    ts_files: &BTreeMap<String, PathBuf>,
) -> BTreeMap<String, Vec<String>> {
    let mut index: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (rel, path) in ts_files {
        let Ok(src) = fs::read_to_string(path) else {
            continue;
        };
        let norm_rel = path
            .strip_prefix(workspace_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let file_key = if rel.is_empty() { norm_rel } else { rel.clone() };

        let mut push_sym = |sym: String| {
            let entry = index.entry(sym).or_default();
            if !entry.contains(&file_key) {
                entry.push(file_key.clone());
            }
        };

        let mut in_brace_export = false;
        let mut brace_buf = String::new();

        for raw_line in src.lines() {
            let t = raw_line.trim();
            if in_brace_export {
                brace_buf.push(' ');
                brace_buf.push_str(t);
                if let Some(end_brace) = brace_buf.find('}') {
                    let inner = &brace_buf[..end_brace];
                    for part in inner.split(',') {
                        let p = part.trim();
                        if p.is_empty() {
                            continue;
                        }
                        let exported = if let Some((_, alias)) = p.split_once(" as ") {
                            alias.trim()
                        } else {
                            p
                        };
                        if let Some(sym) = extract_ts_export_ident(exported) {
                            push_sym(sym);
                        }
                    }
                    in_brace_export = false;
                    brace_buf.clear();
                }
                continue;
            }

            let Some(after_export) = t.strip_prefix("export ") else {
                continue;
            };
            let rest = after_export.trim_start();
            for prefix in [
                "async function ",
                "function ",
                "const ",
                "let ",
                "var ",
                "abstract class ",
                "class ",
                "interface ",
                "type ",
                "enum ",
            ] {
                if let Some(after_kw) = rest.strip_prefix(prefix)
                    && let Some(sym) = extract_ts_export_ident(after_kw)
                {
                    push_sym(sym);
                    break;
                }
            }
            if let Some(after_brace) = rest.strip_prefix('{') {
                if let Some(end_brace) = after_brace.find('}') {
                    let inner = &after_brace[..end_brace];
                    for part in inner.split(',') {
                        let p = part.trim();
                        if p.is_empty() {
                            continue;
                        }
                        let exported = if let Some((_, alias)) = p.split_once(" as ") {
                            alias.trim()
                        } else {
                            p
                        };
                        if let Some(sym) = extract_ts_export_ident(exported) {
                            push_sym(sym);
                        }
                    }
                } else {
                    in_brace_export = true;
                    brace_buf = after_brace.to_string();
                }
            }
        }
    }
    index
}

fn compute_ts_relative_import(from_rel: &str, to_rel: &str) -> String {
    let from_dir = Path::new(from_rel).parent().unwrap_or_else(|| Path::new(""));
    let to_no_ext = to_rel
        .strip_suffix(".tsx")
        .or_else(|| to_rel.strip_suffix(".ts"))
        .unwrap_or(to_rel);
    let to_clean = to_no_ext.strip_suffix("/index").unwrap_or(to_no_ext);
    let to_path = Path::new(to_clean);

    let from_comps: Vec<Component<'_>> = from_dir.components().collect();
    let to_comps: Vec<Component<'_>> = to_path.components().collect();

    let mut common = 0usize;
    while common < from_comps.len()
        && common < to_comps.len()
        && from_comps[common] == to_comps[common]
    {
        common += 1;
    }

    let mut parts: Vec<String> = Vec::new();
    for _ in common..from_comps.len() {
        parts.push("..".to_string());
    }
    for comp in &to_comps[common..] {
        parts.push(comp.as_os_str().to_string_lossy().into_owned());
    }
    let joined = parts.join("/");
    if joined.starts_with("../") || joined.starts_with("./") {
        joined
    } else {
        format!("./{joined}")
    }
}

fn resolve_ts_rel_path<'a>(
    diag_file: &str,
    workspace_root: &Path,
    ts_files: &'a BTreeMap<String, PathBuf>,
) -> Option<&'a String> {
    let cleaned = diag_file.replace('\\', "/");
    let root_str = workspace_root.to_string_lossy().replace('\\', "/");
    let stripped = cleaned
        .strip_prefix(&root_str)
        .map(|s| s.trim_start_matches('/'))
        .unwrap_or(&cleaned);
    let stripped = stripped.strip_prefix("./").unwrap_or(stripped);
    if let Some((k, _)) = ts_files.get_key_value(stripped) {
        return Some(k);
    }
    ts_files
        .keys()
        .find(|k| stripped.ends_with(k.as_str()) || k.ends_with(stripped))
}

fn insert_ts_import(src: &str, symbol: &str, rel_module: &str) -> Option<String> {
    if contains_whole_word(src, &format!("import {{ {symbol} }}")) {
        return None;
    }
    let import_line = format!("import {{ {symbol} }} from '{rel_module}';");
    let mut lines: Vec<String> = src.lines().map(ToOwned::to_owned).collect();

    // Check if an existing import from this exact module can be checked for duplicate symbol
    for line in &lines {
        let t = line.trim();
        if t.starts_with("import ")
            && (t.contains(&format!("'{rel_module}'")) || t.contains(&format!("\"{rel_module}\"")))
            && contains_whole_word(t, symbol)
        {
            return None;
        }
    }

    let mut insert_idx = 0usize;
    while insert_idx < lines.len() {
        let t = lines[insert_idx].trim();
        if t.is_empty()
            || t.starts_with("//")
            || t.starts_with("/*")
            || t.starts_with('*')
            || t.starts_with("\"use strict\"")
            || t.starts_with("'use strict'")
            || t.starts_with("import ")
        {
            insert_idx += 1;
        } else {
            break;
        }
    }
    lines.insert(insert_idx, import_line);
    let mut out = lines.join("\n");
    if src.ends_with('\n') || !out.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

fn char_col_to_byte_offset(line: &str, col_1idx: usize) -> Option<usize> {
    if col_1idx == 0 {
        return None;
    }
    let target = col_1idx - 1;
    for (idx, (byte_off, _)) in line.char_indices().enumerate() {
        if idx == target {
            return Some(byte_off);
        }
    }
    None
}

fn try_void_unused_local_on_line(line: &str, byte_off: usize, ident: &str) -> Option<String> {
    let prefix = line[..byte_off].trim_end();
    let is_local_decl = prefix.ends_with("const")
        || prefix.ends_with("let")
        || prefix.ends_with("var");
    if !is_local_decl {
        return None;
    }
    let kw_len = if prefix.ends_with("const") {
        5
    } else {
        3
    };
    let kw_start = prefix.len().checked_sub(kw_len)?;
    if kw_start > 0 && is_ident_char(prefix.as_bytes()[kw_start - 1]) {
        return None;
    }
    let void_marker = format!("void {ident}");
    if line.contains(&void_marker) {
        return None;
    }
    let semi_rel = line[byte_off + ident.len()..].find(';')?;
    let insert_at = byte_off + ident.len() + semi_rel + 1;
    let mut updated = String::with_capacity(line.len() + void_marker.len() + 2);
    updated.push_str(&line[..insert_at]);
    updated.push(' ');
    updated.push_str(&void_marker);
    updated.push(';');
    updated.push_str(&line[insert_at..]);
    Some(updated)
}

fn prefix_unused_ts_ident_on_line(line: &str, col_1idx: usize, ident: &str) -> Option<String> {
    if ident.starts_with('_') || line.trim_start().starts_with("import ") {
        return None;
    }
    if let Some(byte_off) = char_col_to_byte_offset(line, col_1idx)
        && line[byte_off..].starts_with(ident)
    {
        let left_ok = byte_off == 0 || !is_ident_char(line.as_bytes()[byte_off - 1]);
        let end = byte_off + ident.len();
        let right_ok = end == line.len() || !is_ident_char(line.as_bytes()[end]);
        if left_ok && right_ok {
            if let Some(voided) = try_void_unused_local_on_line(line, byte_off, ident) {
                return Some(voided);
            }
            let mut updated = String::with_capacity(line.len() + 1);
            updated.push_str(&line[..byte_off]);
            updated.push('_');
            updated.push_str(&line[byte_off..]);
            return Some(updated);
        }
    }
    // Fallback: unique whole-word match on the reported declaration line
    let bytes = line.as_bytes();
    let mut matches = Vec::new();
    let mut start = 0usize;
    while let Some(pos) = line[start..].find(ident) {
        let abs = start + pos;
        let end = abs + ident.len();
        let left_ok = abs == 0 || !is_ident_char(bytes[abs - 1]);
        let right_ok = end == bytes.len() || !is_ident_char(bytes[end]);
        let not_prop = abs == 0 || bytes[abs - 1] != b'.';
        if left_ok && right_ok && not_prop {
            matches.push(abs);
        }
        start = abs + 1;
    }
    if matches.len() == 1 {
        let abs = matches[0];
        if let Some(voided) = try_void_unused_local_on_line(line, abs, ident) {
            return Some(voided);
        }
        let mut updated = String::with_capacity(line.len() + 1);
        updated.push_str(&line[..abs]);
        updated.push('_');
        updated.push_str(&line[abs..]);
        return Some(updated);
    }
    None
}

fn insert_ts_undefined_guard(src: &str, line_1idx: usize, ident: &str) -> Option<String> {
    let idx = line_1idx.checked_sub(1)?;
    let mut lines: Vec<String> = src.lines().map(ToOwned::to_owned).collect();
    if idx >= lines.len() {
        return None;
    }
    let target = &lines[idx];
    let trimmed = target.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("function ")
        || trimmed.starts_with("export function ")
        || trimmed.starts_with("const ") && trimmed.ends_with('{')
    {
        return None;
    }
    let guard = format!("if ({ident} === undefined || {ident} === null) {{ return undefined; }}");
    if idx > 0 && lines[idx - 1].trim() == guard {
        return None;
    }
    let indent: String = target
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    lines.insert(idx, format!("{indent}{guard}"));
    let mut out = lines.join("\n");
    if src.ends_with('\n') || !out.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

/// Deterministically repair a failing TypeScript workspace (`TS2304`/`TS2552` missing workspace
/// imports, `TS6133` unused local/parameter `_` prefixing, and `TS2532`/`TS18048` null/undefined
/// guard insertion) verified by `tsc --noEmit`. Rolls back every file verbatim if `tsc` fails.
pub fn try_ts_zero_token_repair(workspace_root: &Path) -> Option<PolyglotRepairReceipt> {
    let has_tsconfig = workspace_root.join("tsconfig.json").is_file();
    let ts_files = collect_files_with_ext(workspace_root, "ts");
    if !has_tsconfig && ts_files.is_empty() {
        return None;
    }

    let initial_out = run_tsc(workspace_root, has_tsconfig, &ts_files).ok()?;
    if initial_out.status.success() {
        return None;
    }

    let originals = snapshot_files(&ts_files);
    let mut latest_text = combined_output(&initial_out);
    let mut patched: BTreeSet<String> = BTreeSet::new();
    let mut strategies: BTreeSet<&'static str> = BTreeSet::new();

    for pass in 1..=MAX_TS_PASSES {
        let diags = parse_tsc_diagnostics(&latest_text);
        if diags.is_empty() {
            break;
        }
        let symbol_index = index_ts_exports(workspace_root, &ts_files);
        let mut changed = false;

        // 1. Missing imports: TS2304 / TS2552
        let mut seen_imports: BTreeSet<(String, String)> = BTreeSet::new();
        for d in &diags {
            if d.code != "TS2304" && d.code != "TS2552" {
                continue;
            }
            let Some(rel) = resolve_ts_rel_path(&d.file, workspace_root, &ts_files) else {
                continue;
            };
            let Some(ident) = extract_single_quoted_ident(&d.message) else {
                continue;
            };
            if !seen_imports.insert((rel.clone(), ident.clone())) {
                continue;
            }
            let Some(cands) = symbol_index.get(&ident) else {
                continue;
            };
            let Some(target_rel) = cands.iter().find(|c| *c != rel) else {
                continue;
            };
            let mod_path = compute_ts_relative_import(rel, target_rel);
            let file_path = &ts_files[rel];
            let Ok(src) = fs::read_to_string(file_path) else {
                continue;
            };
            if let Some(updated) = insert_ts_import(&src, &ident, &mod_path)
                && fs::write(file_path, updated).is_ok()
            {
                patched.insert(rel.clone());
                strategies.insert("TS2304/TS2552 import");
                changed = true;
            }
        }

        // 2. Unused locals/params: TS6133 (apply right-to-left per file/line so columns stay valid)
        let mut unused_edits: Vec<(String, usize, usize, String)> = Vec::new();
        for d in &diags {
            if d.code != "TS6133" {
                continue;
            }
            let Some(rel) = resolve_ts_rel_path(&d.file, workspace_root, &ts_files) else {
                continue;
            };
            let Some(ident) = extract_single_quoted_ident(&d.message) else {
                continue;
            };
            unused_edits.push((rel.clone(), d.line, d.col, ident));
        }
        unused_edits.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| b.2.cmp(&a.2))
        });
        unused_edits.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1 && a.2 == b.2);

        for (rel, line_num, col_num, ident) in unused_edits {
            let file_path = &ts_files[&rel];
            let Ok(src) = fs::read_to_string(file_path) else {
                continue;
            };
            let mut lines: Vec<String> = src.lines().map(ToOwned::to_owned).collect();
            let Some(line_idx) = line_num.checked_sub(1) else {
                continue;
            };
            if line_idx >= lines.len() {
                continue;
            }
            if let Some(updated_line) =
                prefix_unused_ts_ident_on_line(&lines[line_idx], col_num, &ident)
            {
                lines[line_idx] = updated_line;
                let mut out = lines.join("\n");
                if src.ends_with('\n') || !out.ends_with('\n') {
                    out.push('\n');
                }
                if fs::write(file_path, out).is_ok() {
                    patched.insert(rel);
                    strategies.insert("TS6133 _prefix");
                    changed = true;
                }
            }
        }

        // 3. Possibly undefined/null: TS2532 / TS18048 (speculatively checked per candidate)
        let mut probed_next_text: Option<String> = None;
        if !changed {
            let current_diag_count = diags.len();
            for d in &diags {
                if d.code != "TS2532" && d.code != "TS18048" {
                    continue;
                }
                let Some(rel) = resolve_ts_rel_path(&d.file, workspace_root, &ts_files) else {
                    continue;
                };
                let Some(ident) = extract_single_quoted_ident(&d.message) else {
                    continue;
                };
                let file_path = &ts_files[rel];
                let Ok(before_bytes) = fs::read(file_path) else {
                    continue;
                };
                let Ok(src) = String::from_utf8(before_bytes.clone()) else {
                    continue;
                };
                let Some(updated) = insert_ts_undefined_guard(&src, d.line, &ident) else {
                    continue;
                };
                if fs::write(file_path, updated).is_err() {
                    continue;
                }
                let Ok(probe_out) = run_tsc(workspace_root, has_tsconfig, &ts_files) else {
                    let _ = fs::write(file_path, before_bytes);
                    continue;
                };
                let probe_text = combined_output(&probe_out);
                let probe_diags = parse_tsc_diagnostics(&probe_text);
                if probe_out.status.success() || probe_diags.len() < current_diag_count {
                    patched.insert(rel.clone());
                    strategies.insert("TS2532/TS18048 guard");
                    changed = true;
                    if probe_out.status.success() {
                        let summary_list: Vec<&str> = strategies.into_iter().collect();
                        return Some(PolyglotRepairReceipt {
                            language: "typescript",
                            files_patched: patched.into_iter().collect(),
                            summary: format!(
                                "Repaired TypeScript errors ({}) at 0 LLM tokens",
                                summary_list.join(", ")
                            ),
                            verify_cmd: "tsc --noEmit".to_string(),
                            attempts: pass,
                        });
                    }
                    probed_next_text = Some(probe_text);
                    break;
                } else {
                    let _ = fs::write(file_path, before_bytes);
                }
            }
        }

        if !changed {
            break;
        }

        if let Some(next_text) = probed_next_text {
            latest_text = next_text;
            continue;
        }

        let Ok(next_out) = run_tsc(workspace_root, has_tsconfig, &ts_files) else {
            break;
        };
        if next_out.status.success() {
            let summary_list: Vec<&str> = strategies.into_iter().collect();
            return Some(PolyglotRepairReceipt {
                language: "typescript",
                files_patched: patched.into_iter().collect(),
                summary: format!(
                    "Repaired TypeScript errors ({}) at 0 LLM tokens",
                    summary_list.join(", ")
                ),
                verify_cmd: "tsc --noEmit".to_string(),
                attempts: pass,
            });
        }
        latest_text = combined_output(&next_out);
    }

    rollback_files(&originals);
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PyOracle {
    Pytest,
    Mypy,
    PyCompile,
}

impl PyOracle {
    fn cmd_label(self) -> &'static str {
        match self {
            Self::Pytest => "pytest -q",
            Self::Mypy => "mypy .",
            Self::PyCompile => "python3 -m py_compile",
        }
    }

    fn run(self, workspace_root: &Path, py_files: &BTreeMap<String, PathBuf>) -> Result<Output, ErrorKind> {
        match self {
            Self::Pytest => Command::new("pytest")
                .arg("-q")
                .current_dir(workspace_root)
                .output()
                .map_err(|e| e.kind()),
            Self::Mypy => Command::new("mypy")
                .arg(".")
                .current_dir(workspace_root)
                .output()
                .map_err(|e| e.kind()),
            Self::PyCompile => {
                let mut cmd = Command::new("python3");
                cmd.args(["-m", "py_compile"]);
                for rel in py_files.keys() {
                    cmd.arg(rel);
                }
                cmd.current_dir(workspace_root)
                    .output()
                    .map_err(|e| e.kind())
            }
        }
    }
}

fn is_py_test_path(rel: &str) -> bool {
    let file_name = Path::new(rel)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    file_name.starts_with("test_")
        || file_name.ends_with("_test.py")
        || file_name == "conftest.py"
        || rel.starts_with("tests/")
        || rel.starts_with("test/")
        || rel.contains("/tests/")
        || rel.contains("/test/")
}

fn command_exists(bin: &str, arg: &str, cwd: &Path) -> bool {
    Command::new(bin)
        .arg(arg)
        .current_dir(cwd)
        .output()
        .is_ok()
}

fn python_stdlib_import_for(symbol: &str) -> Option<&'static str> {
    match symbol {
        "Any" => Some("from typing import Any"),
        "Optional" => Some("from typing import Optional"),
        "List" => Some("from typing import List"),
        "Dict" => Some("from typing import Dict"),
        "Tuple" => Some("from typing import Tuple"),
        "Set" => Some("from typing import Set"),
        "Iterable" => Some("from typing import Iterable"),
        "Callable" => Some("from typing import Callable"),
        "Sequence" => Some("from typing import Sequence"),
        "Mapping" => Some("from typing import Mapping"),
        "Union" => Some("from typing import Union"),
        "Literal" => Some("from typing import Literal"),
        "dataclass" => Some("from dataclasses import dataclass"),
        "field" => Some("from dataclasses import field"),
        "Path" => Some("from pathlib import Path"),
        "json" => Some("import json"),
        "re" => Some("import re"),
        "math" => Some("import math"),
        "os" => Some("import os"),
        "sys" => Some("import sys"),
        "time" => Some("import time"),
        "functools" => Some("import functools"),
        "itertools" => Some("import itertools"),
        "defaultdict" => Some("from collections import defaultdict"),
        "Counter" => Some("from collections import Counter"),
        "deque" => Some("from collections import deque"),
        _ => None,
    }
}

fn extract_missing_python_names(diag: &str) -> Vec<(Option<String>, String)> {
    let mut out = Vec::new();
    let mut last_file: Option<String> = None;
    let lines: Vec<&str> = diag.lines().collect();

    for (i, raw_line) in lines.iter().enumerate() {
        let t = raw_line.trim();
        // Traceback format: File ".../foo.py", line 12, in ...
        if let Some(after_file) = t.strip_prefix("File \"")
            && let Some(end_q) = after_file.find('"')
        {
            last_file = Some(after_file[..end_q].replace('\\', "/"));
        }
        // Pytest short traceback format: foo.py:12: in func / foo.py:12: NameError
        if let Some(py_pos) = t.find(".py:") {
            let candidate = t[..py_pos + 3].trim();
            if !candidate.contains(' ') && !candidate.is_empty() {
                last_file = Some(candidate.replace('\\', "/"));
            }
        }
        // Pytest prints `E       NameError: name 'X' is not defined` immediately before `<file>.py:<line>: NameError`
        let next_file = lines
            .get(i + 2)
            .or_else(|| lines.get(i + 1))
            .and_then(|_| {
                for look in 1..=3 {
                    if let Some(nl) = lines.get(i + look) {
                        let nt = nl.trim();
                        if let Some(py_pos) = nt.find(".py:") {
                            let cand = nt[..py_pos + 3].trim();
                            if !cand.contains(' ') && !cand.is_empty() {
                                return Some(cand.replace('\\', "/"));
                            }
                        }
                    }
                }
                None
            });
        let preferred_file = next_file.or_else(|| last_file.clone());

        if let Some(idx) = t.find("NameError: name '") {
            let rest = &t[idx + "NameError: name '".len()..];
            if let Some(end_q) = rest.find('\'') {
                let sym = rest[..end_q].trim().to_string();
                if !sym.is_empty() {
                    out.push((preferred_file.clone(), sym));
                }
            }
        }
        if let Some(idx) = t.find("Name \"") {
            let rest = &t[idx + "Name \"".len()..];
            if let Some(end_q) = rest.find("\" is not defined") {
                let sym = rest[..end_q].trim().to_string();
                if !sym.is_empty() {
                    out.push((preferred_file.clone(), sym));
                }
            }
        }
        if t.contains("F821")
            && let Some(idx) = t.find("Undefined name `")
        {
            let rest = &t[idx + "Undefined name `".len()..];
            if let Some(end_q) = rest.find('`') {
                let sym = rest[..end_q].trim().to_string();
                if !sym.is_empty() {
                    out.push((preferred_file, sym));
                }
            }
        }
    }
    out
}

fn resolve_py_rel_path<'a>(
    hint: &str,
    workspace_root: &Path,
    py_files: &'a BTreeMap<String, PathBuf>,
) -> Option<&'a String> {
    let cleaned = hint.replace('\\', "/");
    let root_str = workspace_root.to_string_lossy().replace('\\', "/");
    let stripped = cleaned
        .strip_prefix(&root_str)
        .map(|s| s.trim_start_matches('/'))
        .unwrap_or(&cleaned);
    let stripped = stripped.strip_prefix("./").unwrap_or(stripped);
    if let Some((k, _)) = py_files.get_key_value(stripped) {
        return Some(k);
    }
    py_files
        .keys()
        .find(|k| stripped.ends_with(k.as_str()) || k.ends_with(stripped))
}

fn insert_python_import(src: &str, import_stmt: &str, symbol: &str) -> Option<String> {
    for line in src.lines() {
        let t = line.trim();
        if (t.starts_with("import ") || t.starts_with("from ")) && contains_whole_word(t, symbol) {
            return None;
        }
    }
    let mut lines: Vec<String> = src.lines().map(ToOwned::to_owned).collect();
    let mut insert_idx = 0usize;

    // Skip shebang / encoding / blank / comments
    while insert_idx < lines.len() {
        let t = lines[insert_idx].trim();
        if t.is_empty() || t.starts_with('#') {
            insert_idx += 1;
        } else {
            break;
        }
    }
    // Skip module docstring if present
    if insert_idx < lines.len() {
        let t = lines[insert_idx].trim();
        for quote in ["\"\"\"", "'''"] {
            if let Some(after) = t.strip_prefix(quote) {
                insert_idx += 1;
                if !after.contains(quote) {
                    while insert_idx < lines.len() {
                        let inner = lines[insert_idx].trim();
                        insert_idx += 1;
                        if inner.contains(quote) {
                            break;
                        }
                    }
                }
                break;
            }
        }
    }
    // Place after `from __future__` and existing top-level imports
    while insert_idx < lines.len() {
        let t = lines[insert_idx].trim();
        if t.is_empty()
            || t.starts_with("from __future__")
            || t.starts_with("import ")
            || t.starts_with("from ")
        {
            insert_idx += 1;
        } else {
            break;
        }
    }

    lines.insert(insert_idx, import_stmt.to_string());
    let mut out = lines.join("\n");
    if src.ends_with('\n') || !out.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

fn find_operator_positions_outside_quotes(line: &str, op: &str) -> Vec<usize> {
    let mut positions = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if (in_single || in_double) && b == b'\\' {
            i += 2;
            continue;
        }
        if !in_double && b == b'\'' {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if !in_single && b == b'"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double && b == b'#' {
            break;
        }
        if !in_single && !in_double && line[i..].starts_with(op) {
            let prev = if i > 0 { Some(bytes[i - 1]) } else { None };
            let next = bytes.get(i + op.len()).copied();
            let valid = match op {
                "<" => !matches!(prev, Some(b'<') | Some(b'=')) && !matches!(next, Some(b'=') | Some(b'<') | Some(b'>')),
                ">" => !matches!(prev, Some(b'>') | Some(b'-') | Some(b'=')) && !matches!(next, Some(b'=') | Some(b'>')),
                "<=" => !matches!(prev, Some(b'<')) && !matches!(next, Some(b'=')),
                ">=" => !matches!(prev, Some(b'>')) && !matches!(next, Some(b'=')),
                "==" => !matches!(prev, Some(b'=')) && !matches!(next, Some(b'=')),
                "!=" => !matches!(next, Some(b'=')),
                _ => true,
            };
            if valid {
                positions.push(i);
                i += op.len();
                continue;
            }
        }
        i += 1;
    }
    positions
}

fn generate_python_line_mutations(src: &str) -> Vec<String> {
    let lines: Vec<&str> = src.lines().collect();
    let mut candidates = Vec::new();
    let op_pairs = [
        ("<=", "<"),
        ("<", "<="),
        (">=", ">"),
        (">", ">="),
        ("==", "!="),
        ("!=", "=="),
    ];

    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.is_empty()
            || t.starts_with('#')
            || t.starts_with("def ")
            || t.starts_with("class ")
            || t.starts_with("import ")
            || t.starts_with("from ")
            || t.starts_with("assert ")
        {
            continue;
        }
        for (from_op, to_op) in op_pairs {
            for pos in find_operator_positions_outside_quotes(line, from_op) {
                let mut mutated_line = String::with_capacity(line.len() + 2);
                mutated_line.push_str(&line[..pos]);
                mutated_line.push_str(to_op);
                mutated_line.push_str(&line[pos + from_op.len()..]);
                let mut new_lines: Vec<String> = lines.iter().map(|s| (*s).to_string()).collect();
                new_lines[idx] = mutated_line;
                let mut joined = new_lines.join("\n");
                if src.ends_with('\n') || !joined.ends_with('\n') {
                    joined.push('\n');
                }
                candidates.push(joined);
            }
        }
        // Empty / len guard flips
        if t.starts_with("if ") || t.starts_with("elif ") {
            let guard_swaps = [
                ("len(", ") == 0", ") > 0"),
                ("len(", ") <= 0", ") == 0"),
                ("if not ", "if not ", "if "),
                ("elif not ", "elif not ", "elif "),
            ];
            for (marker, from_pat, to_pat) in guard_swaps {
                if line.contains(marker) && line.contains(from_pat) {
                    let mutated_line = line.replacen(from_pat, to_pat, 1);
                    if mutated_line != *line {
                        let mut new_lines: Vec<String> =
                            lines.iter().map(|s| (*s).to_string()).collect();
                        new_lines[idx] = mutated_line;
                        let mut joined = new_lines.join("\n");
                        if src.ends_with('\n') || !joined.ends_with('\n') {
                            joined.push('\n');
                        }
                        candidates.push(joined);
                    }
                }
            }
        }
    }
    candidates
}

/// Deterministically repair a failing Python workspace (`ruff check --fix`, missing stdlib imports
/// on `NameError`/`F821`/`mypy` errors, and bounded single-line guard/boundary mutations on
/// failing `pytest` assertions). Rolls back every file verbatim if the oracle does not pass green.
pub fn try_python_zero_token_repair(workspace_root: &Path) -> Option<PolyglotRepairReceipt> {
    let py_files = collect_files_with_ext(workspace_root, "py");
    if py_files.is_empty() {
        return None;
    }

    let has_pytest_tests = py_files.keys().any(|rel| is_py_test_path(rel));
    let oracle = if has_pytest_tests {
        PyOracle::Pytest
    } else if command_exists("mypy", "--version", workspace_root) {
        PyOracle::Mypy
    } else {
        PyOracle::PyCompile
    };

    let initial_out = oracle.run(workspace_root, &py_files).ok()?;
    if initial_out.status.success() {
        return None;
    }

    let originals = snapshot_files(&py_files);
    let mut latest_text = combined_output(&initial_out);
    let mut patched: BTreeSet<String> = BTreeSet::new();
    let mut strategies: BTreeSet<&'static str> = BTreeSet::new();
    let mut attempts = 0usize;

    // Pass 1: optional ruff autofix (gracefully skipped if ruff is not installed)
    if let Ok(ruff_out) = Command::new("ruff")
        .args(["check", "--fix", "--exit-zero", "."])
        .current_dir(workspace_root)
        .output()
        && ruff_out.status.success()
    {
        for (rel, path) in &py_files {
            if let (Ok(now), Some(orig)) = (fs::read(path), originals.get(path))
                && now != *orig
            {
                patched.insert(rel.clone());
                strategies.insert("ruff --fix");
            }
        }
        if !patched.is_empty() {
            attempts += 1;
            if let Ok(out) = oracle.run(workspace_root, &py_files) {
                if out.status.success() {
                    let s: Vec<&str> = strategies.into_iter().collect();
                    return Some(PolyglotRepairReceipt {
                        language: "python",
                        files_patched: patched.into_iter().collect(),
                        summary: format!(
                            "Repaired Python errors ({}) at 0 LLM tokens",
                            s.join(", ")
                        ),
                        verify_cmd: oracle.cmd_label().to_string(),
                        attempts,
                    });
                }
                latest_text = combined_output(&out);
            }
        }
    }

    // Pass 2: missing Python stdlib imports from NameError / mypy / F821
    for _ in 0..MAX_PY_IMPORT_PASSES {
        let missing = extract_missing_python_names(&latest_text);
        if missing.is_empty() {
            break;
        }
        let mut changed = false;
        for (file_hint, sym) in missing {
            let Some(import_stmt) = python_stdlib_import_for(&sym) else {
                continue;
            };
            let mut targets: Vec<String> = Vec::new();
            if let Some(hint) = file_hint
                && let Some(rel) = resolve_py_rel_path(&hint, workspace_root, &py_files)
                && let Ok(src) = fs::read_to_string(&py_files[rel])
                && contains_whole_word(&src, &sym)
            {
                targets.push(rel.clone());
            }
            if targets.is_empty() {
                for (rel, path) in &py_files {
                    if let Ok(src) = fs::read_to_string(path)
                        && contains_whole_word(&src, &sym)
                    {
                        targets.push(rel.clone());
                    }
                }
            }
            for rel in targets {
                let path = &py_files[&rel];
                let Ok(src) = fs::read_to_string(path) else {
                    continue;
                };
                if !contains_whole_word(&src, &sym) {
                    continue;
                }
                if let Some(updated) = insert_python_import(&src, import_stmt, &sym)
                    && fs::write(path, updated).is_ok()
                {
                    patched.insert(rel);
                    strategies.insert("stdlib import");
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
        attempts += 1;
        let Ok(out) = oracle.run(workspace_root, &py_files) else {
            break;
        };
        if out.status.success() {
            let s: Vec<&str> = strategies.into_iter().collect();
            return Some(PolyglotRepairReceipt {
                language: "python",
                files_patched: patched.into_iter().collect(),
                summary: format!("Repaired Python errors ({}) at 0 LLM tokens", s.join(", ")),
                verify_cmd: oracle.cmd_label().to_string(),
                attempts,
            });
        }
        latest_text = combined_output(&out);
    }

    // Pass 3: bounded single-line guard/boundary mutations on failing pytest assertions
    if oracle == PyOracle::Pytest
        && (latest_text.contains("AssertionError") || latest_text.contains("FAILED"))
    {
        let mut impl_files: Vec<String> = py_files
            .keys()
            .filter(|rel| !is_py_test_path(rel))
            .cloned()
            .collect();
        impl_files.sort_by_key(|rel| (!latest_text.contains(rel.as_str()), rel.clone()));

        let mut mut_trials = 0usize;
        for rel in impl_files {
            if mut_trials >= MAX_PY_MUTATION_ATTEMPTS {
                break;
            }
            let path = &py_files[&rel];
            let Ok(before_bytes) = fs::read(path) else {
                continue;
            };
            let Ok(src) = String::from_utf8(before_bytes.clone()) else {
                continue;
            };
            for candidate in generate_python_line_mutations(&src) {
                if mut_trials >= MAX_PY_MUTATION_ATTEMPTS {
                    break;
                }
                mut_trials += 1;
                attempts += 1;
                if fs::write(path, candidate).is_err() {
                    continue;
                }
                if let Ok(out) = oracle.run(workspace_root, &py_files)
                    && out.status.success()
                {
                    patched.insert(rel);
                    strategies.insert("guard/boundary mutation");
                    let s: Vec<&str> = strategies.into_iter().collect();
                    return Some(PolyglotRepairReceipt {
                        language: "python",
                        files_patched: patched.into_iter().collect(),
                        summary: format!(
                            "Repaired Python errors ({}) at 0 LLM tokens",
                            s.join(", ")
                        ),
                        verify_cmd: oracle.cmd_label().to_string(),
                        attempts,
                    });
                }
                let _ = fs::write(path, &before_bytes);
            }
        }
    }

    rollback_files(&originals);
    None
}

/// Try TypeScript 0-token repair, then Python 0-token repair, returning the first verified
/// green [`PolyglotRepairReceipt`].
pub fn try_polyglot_zero_token_repair(workspace_root: &Path) -> Option<PolyglotRepairReceipt> {
    try_ts_zero_token_repair(workspace_root).or_else(|| try_python_zero_token_repair(workspace_root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ts_zero_token_repair_fixes_missing_import_and_unused_local() {
        if !command_exists("tsc", "--version", Path::new(".")) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("tsconfig.json"),
            r#"{
  "compilerOptions": {
    "target": "ES2020",
    "lib": ["ES2020"],
    "types": [],
    "noUnusedLocals": true,
    "noUnusedParameters": true,
    "strict": true
  }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("src/math.ts"),
            "export function add(a: number, b: number): number {\n  return a + b;\n}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/app.ts"),
            "export function compute(x: number, unusedParam: number): number {\n  return add(x, 1);\n}\n",
        )
        .unwrap();

        let receipt = try_polyglot_zero_token_repair(dir.path())
            .expect("should repair TS2304 + TS6133 to tsc green");
        assert_eq!(receipt.language, "typescript");
        assert_eq!(receipt.verify_cmd, "tsc --noEmit");
        assert!(receipt.files_patched.contains(&"src/app.ts".to_string()));
        assert!(receipt.summary.contains("0 LLM tokens"));

        let app_after = fs::read_to_string(dir.path().join("src/app.ts")).unwrap();
        assert!(app_after.contains("import { add } from './math';"), "{app_after}");
        assert!(app_after.contains("_unusedParam"), "{app_after}");

        let verify = Command::new("tsc")
            .args(["--noEmit", "--pretty", "false"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(verify.status.success(), "{}", combined_output(&verify));
    }

    #[test]
    fn ts_zero_token_repair_fixes_possibly_undefined_guard() {
        if !command_exists("tsc", "--version", Path::new(".")) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("tsconfig.json"),
            r#"{"compilerOptions":{"target":"ES2020","lib":["ES2020"],"types":[],"strict":true}}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("guard.ts"),
            "export function strLen(x?: string): number | undefined {\n  return x.length;\n}\n",
        )
        .unwrap();

        let receipt = try_ts_zero_token_repair(dir.path())
            .expect("should insert undefined/null guard for TS18048/TS2532");
        assert_eq!(receipt.language, "typescript");
        assert_eq!(receipt.verify_cmd, "tsc --noEmit");
        let after = fs::read_to_string(dir.path().join("guard.ts")).unwrap();
        assert!(
            after.contains("if (x === undefined || x === null) { return undefined; }"),
            "{after}"
        );
    }

    #[test]
    fn python_zero_token_repair_fixes_missing_stdlib_import_and_off_by_one_guard() {
        if !command_exists("pytest", "--version", Path::new(".")) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("tests")).unwrap();
        fs::write(dir.path().join("tests/__init__.py"), "").unwrap();
        let pkg_src = r#"def has_file(p: str) -> bool:
    return Path(p).exists()

def in_open_range(x: int, limit: int) -> bool:
    return x <= limit
"#;
        let test_src = r#"from app import has_file, in_open_range

def test_has_file(tmp_path):
    f = tmp_path / "ok.txt"
    f.write_text("hi")
    assert has_file(str(f)) is True

def test_in_open_range():
    assert in_open_range(4, 5) is True
    assert in_open_range(5, 5) is False
"#;
        fs::write(dir.path().join("app.py"), pkg_src).unwrap();
        fs::write(dir.path().join("tests/test_app.py"), test_src).unwrap();

        let receipt = try_polyglot_zero_token_repair(dir.path())
            .expect("should repair NameError Path import + <= vs < off-by-one");
        assert_eq!(receipt.language, "python");
        assert_eq!(receipt.verify_cmd, "pytest -q");
        assert!(receipt.files_patched.contains(&"app.py".to_string()));
        assert!(receipt.summary.contains("0 LLM tokens"));

        let verify = Command::new("pytest")
            .arg("-q")
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(verify.status.success(), "{}", combined_output(&verify));
    }

    #[test]
    fn polyglot_repair_rolls_back_verbatim_when_unfixable() {
        if command_exists("tsc", "--version", Path::new(".")) {
            let ts_dir = tempfile::tempdir().unwrap();
            fs::write(
                ts_dir.path().join("tsconfig.json"),
                r#"{"compilerOptions":{"target":"ES2020","lib":["ES2020"],"types":[],"noUnusedLocals":true,"strict":true}}"#,
            )
            .unwrap();
            let orig_ts = b"export function bad(unusedX: number): number {\n  return completelyMissingSymbol();\n}\n";
            fs::write(ts_dir.path().join("broken.ts"), orig_ts).unwrap();
            assert!(try_ts_zero_token_repair(ts_dir.path()).is_none());
            assert_eq!(
                fs::read(ts_dir.path().join("broken.ts")).unwrap(),
                orig_ts,
                "unfixable TS file must be rolled back byte-for-byte"
            );
        }

        if command_exists("pytest", "--version", Path::new(".")) {
            let py_dir = tempfile::tempdir().unwrap();
            let orig_py = b"def bad_fn(x: int) -> int:\n    return unknown_non_stdlib_symbol + x\n";
            let orig_test = b"from broken import bad_fn\n\ndef test_bad():\n    assert bad_fn(1) == 2\n";
            fs::write(py_dir.path().join("broken.py"), orig_py).unwrap();
            fs::write(py_dir.path().join("test_broken.py"), orig_test).unwrap();
            assert!(try_python_zero_token_repair(py_dir.path()).is_none());
            assert_eq!(
                fs::read(py_dir.path().join("broken.py")).unwrap(),
                orig_py,
                "unfixable Python file must be rolled back byte-for-byte"
            );
            assert_eq!(
                fs::read(py_dir.path().join("test_broken.py")).unwrap(),
                orig_test
            );
        }
    }

    #[test]
    fn ts_zero_token_repair_fixes_unused_const_local_under_no_unused_locals() {
        if !command_exists("tsc", "--version", Path::new(".")) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("tsconfig.json"),
            r#"{"compilerOptions":{"target":"ES2020","module":"ESNext","lib":["ES2020"],"types":[],"strict":true,"noUnusedLocals":true,"noUnusedParameters":true}}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("math.ts"),
            "export function add(a: number, b: number): number { return a + b; }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("app.ts"),
            "export function run(x: number): number { const unused = 1; return add(x, 2); }\n",
        )
        .unwrap();

        let receipt = try_ts_zero_token_repair(dir.path())
            .expect("should repair TS2304 import + TS6133 unused const local");
        assert_eq!(receipt.language, "typescript");
        let after = fs::read_to_string(dir.path().join("app.ts")).unwrap();
        assert!(after.contains("import { add } from './math';"), "{after}");
        assert!(after.contains("void unused;"), "{after}");
    }
}
