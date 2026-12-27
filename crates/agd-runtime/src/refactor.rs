//! Deterministic transactional symbolic refactoring (`move_symbol`, `rename_symbol`).
//!
//! Uses `aessence::code_scope_polyglot::extract_polyglot_model` to locate exact symbol spans
//! across Rust, Python, and TypeScript/JavaScript, updates matching imports across the workspace,
//! snapshots all touched files for atomic rollback on failure, and optionally runs `verify_cmd`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use aessence::code_scope_polyglot::extract_polyglot_model;
use agd_core::schema::{TaintLevel, ToolDef};
use agd_proto::ActionCategory;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::engine::{DeferredToolSpec, EngineFuture, RawToolOutput, ToolExecutionContext, ToolExecutor};

/// Summary returned by [`move_symbol`] and [`rename_symbol`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefactorSummary {
    pub op: String,
    pub touched_files: Vec<String>,
    pub replacements: usize,
    pub verify_output: Option<String>,
}

struct SnapshotGuard {
    originals: BTreeMap<PathBuf, Option<Vec<u8>>>,
    committed: bool,
}

impl SnapshotGuard {
    fn new() -> Self {
        Self {
            originals: BTreeMap::new(),
            committed: false,
        }
    }

    fn record(&mut self, path: &Path) -> Result<(), String> {
        if self.originals.contains_key(path) {
            return Ok(());
        }
        let prev = if path.exists() {
            Some(std::fs::read(path).map_err(|e| format!("snapshot '{}': {e}", path.display()))?)
        } else {
            None
        };
        self.originals.insert(path.to_path_buf(), prev);
        Ok(())
    }

    fn commit(&mut self) {
        self.committed = true;
    }

    fn rollback(&mut self) {
        for (path, prev) in &self.originals {
            match prev {
                Some(bytes) => {
                    let _ = std::fs::write(path, bytes);
                }
                None => {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        self.committed = true;
    }
}

impl Drop for SnapshotGuard {
    fn drop(&mut self) {
        if !self.committed {
            self.rollback();
        }
    }
}

fn should_skip_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "target" | "node_modules" | "__pycache__" | ".venv" | "dist" | "build"
    )
}

fn is_source_ext(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("rs" | "py" | "ts" | "tsx" | "js" | "jsx")
    )
}

fn walk_source_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if path.is_dir() {
            if !should_skip_dir(&name_s) {
                walk_source_files(&path, out);
            }
        } else if is_source_ext(&path) {
            out.push(path);
        }
    }
}

fn validate_rel_path(workspace_root: &Path, rel: &str) -> Result<PathBuf, String> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return Err("path must be non-empty".to_string());
    }
    let p = Path::new(trimmed);
    if p.is_absolute()
        || p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!("refusing unsafe path '{rel}'"));
    }
    Ok(workspace_root.join(p))
}

fn module_name_from_rel(rel: &str) -> String {
    let normalized = rel.replace('\\', "/");
    let no_ext = normalized
        .rsplit_once('.')
        .map_or(normalized.as_str(), |(stem, _)| stem);
    let no_src = no_ext.strip_prefix("src/").unwrap_or(no_ext);
    no_src.trim_end_matches("/mod").trim_end_matches("/__init__").to_string()
}

fn symbol_tail(sym: &str) -> &str {
    let s = sym.rsplit("::").next().unwrap_or(sym);
    s.rsplit('.').next().unwrap_or(s)
}

fn expand_start_for_docs_and_decorators(lines: &[&str], start_idx_0: usize) -> usize {
    let mut s = start_idx_0;
    while s > 0 {
        let prev = lines[s - 1].trim();
        if prev.starts_with("///")
            || prev.starts_with("#[")
            || prev.starts_with('@')
            || prev.starts_with("//!")
        {
            s -= 1;
        } else {
            break;
        }
    }
    s
}

fn replace_word_boundary(src: &str, old: &str, new: &str) -> (String, usize) {
    if old.is_empty() || old == new {
        return (src.to_string(), 0);
    }
    let is_id = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut out = String::with_capacity(src.len());
    let mut count = 0usize;
    let mut rest = src;
    while let Some(pos) = rest.find(old) {
        let before_ok = rest[..pos].chars().next_back().is_none_or(|c| !is_id(c));
        let after_pos = pos + old.len();
        let after_ok = rest[after_pos..].chars().next().is_none_or(|c| !is_id(c));
        if before_ok && after_ok {
            out.push_str(&rest[..pos]);
            out.push_str(new);
            count += 1;
            rest = &rest[after_pos..];
        } else {
            out.push_str(&rest[..after_pos]);
            rest = &rest[after_pos..];
        }
    }
    out.push_str(rest);
    (out, count)
}

fn rewrite_python_imports(content: &str, old_mod: &str, new_mod: &str, sym: &str) -> (String, bool) {
    let old_dot = old_mod.replace('/', ".");
    let new_dot = new_mod.replace('/', ".");
    let mut changed = false;
    let mut out = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        let prefix = format!("from {old_dot} import ");
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            let items: Vec<&str> = rest.split(',').map(str::trim).collect();
            if items.contains(&sym) {
                changed = true;
                let kept: Vec<&str> = items.into_iter().filter(|&i| i != sym).collect();
                let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
                if !kept.is_empty() {
                    out.push(format!("{indent}from {old_dot} import {}", kept.join(", ")));
                }
                out.push(format!("{indent}from {new_dot} import {sym}"));
                continue;
            }
        }
        out.push(line.to_string());
    }
    if changed {
        let mut s = out.join("\n");
        if content.ends_with('\n') {
            s.push('\n');
        }
        (s, true)
    } else {
        (content.to_string(), false)
    }
}

fn rewrite_rust_imports(content: &str, old_mod: &str, new_mod: &str, sym: &str) -> (String, bool) {
    let old_path = format!("crate::{}::{sym}", old_mod.replace('/', "::"));
    let new_path = format!("crate::{}::{sym}", new_mod.replace('/', "::"));
    if content.contains(&old_path) {
        (content.replace(&old_path, &new_path), true)
    } else {
        (content.to_string(), false)
    }
}

fn rewrite_ts_imports(content: &str, old_mod: &str, new_mod: &str, sym: &str) -> (String, bool) {
    let old_leaf = old_mod.rsplit('/').next().unwrap_or(old_mod);
    let new_leaf = new_mod.rsplit('/').next().unwrap_or(new_mod);
    let mut changed = false;
    let mut out = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("import ")
            && trimmed.contains('{')
            && trimmed.contains('}')
            && (trimmed.contains(&format!("./{old_leaf}'"))
                || trimmed.contains(&format!("./{old_leaf}\"")))
            && let (Some(lbrace), Some(rbrace)) = (line.find('{'), line.find('}'))
        {
            let inner = &line[lbrace + 1..rbrace];
            let items: Vec<&str> = inner
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if items.contains(&sym) {
                changed = true;
                let kept: Vec<&str> = items.into_iter().filter(|&i| i != sym).collect();
                if !kept.is_empty() {
                    let rebuilt = format!(
                        "{}{{ {} }}{}",
                        &line[..lbrace],
                        kept.join(", "),
                        &line[rbrace + 1..]
                    );
                    out.push(rebuilt);
                }
                let quote = if line.contains('\'') { '\'' } else { '"' };
                out.push(format!("import {{ {sym} }} from {quote}./{new_leaf}{quote};"));
                continue;
            }
        }
        out.push(line.to_string());
    }
    if changed {
        let mut s = out.join("\n");
        if content.ends_with('\n') {
            s.push('\n');
        }
        (s, true)
    } else {
        (content.to_string(), false)
    }
}

fn run_optional_verify(workspace_root: &Path, verify_cmd: Option<&str>) -> Result<Option<String>, String> {
    let Some(cmd) = verify_cmd.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let out = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(workspace_root)
        .output()
        .map_err(|e| format!("verify_cmd spawn failed: {e}"))?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        return Err(format!(
            "verify_cmd failed (exit {}):\n{}",
            out.status.code().unwrap_or(-1),
            combined.chars().take(1200).collect::<String>()
        ));
    }
    Ok(Some(combined))
}

/// Move a top-level function/symbol from `from_rel` to `to_rel` (Rust, Python, or TS/JS),
/// updating imports across `workspace_root` transactionally.
pub fn move_symbol(
    workspace_root: &Path,
    from_rel: &str,
    to_rel: &str,
    symbol: &str,
    verify_cmd: Option<&str>,
) -> Result<RefactorSummary, String> {
    let from_abs = validate_rel_path(workspace_root, from_rel)?;
    let to_abs = validate_rel_path(workspace_root, to_rel)?;
    if !from_abs.exists() {
        return Err(format!("source file '{from_rel}' not found"));
    }
    if from_abs == to_abs {
        return Err("source and destination files must differ".to_string());
    }

    let from_src = std::fs::read_to_string(&from_abs)
        .map_err(|e| format!("read '{from_rel}': {e}"))?;
    let model = extract_polyglot_model(&[(from_rel, &from_src)]);
    let sym_tail = symbol_tail(symbol);
    let found = model
        .functions
        .iter()
        .find(|f| f.symbol == symbol || symbol_tail(&f.symbol) == sym_tail)
        .ok_or_else(|| format!("symbol '{symbol}' not found in '{from_rel}'"))?;

    let src_lines: Vec<&str> = from_src.lines().collect();
    if found.start_line == 0 || found.start_line > src_lines.len() {
        return Err(format!("invalid span for symbol '{symbol}' in '{from_rel}'"));
    }
    let start_0 = expand_start_for_docs_and_decorators(&src_lines, found.start_line - 1);
    let end_excl = found.end_line.max(found.start_line).min(src_lines.len());
    let moved_block = src_lines[start_0..end_excl].join("\n");

    let mut remaining_lines = Vec::with_capacity(src_lines.len());
    remaining_lines.extend_from_slice(&src_lines[..start_0]);
    remaining_lines.extend_from_slice(&src_lines[end_excl..]);
    let mut new_from = remaining_lines.join("\n");
    if from_src.ends_with('\n') && !new_from.ends_with('\n') {
        new_from.push('\n');
    }

    let existing_to = if to_abs.exists() {
        std::fs::read_to_string(&to_abs).map_err(|e| format!("read '{to_rel}': {e}"))?
    } else {
        String::new()
    };
    let mut new_to = if existing_to.trim().is_empty() {
        format!("{moved_block}\n")
    } else {
        format!("{}\n\n{moved_block}\n", existing_to.trim_end())
    };

    let mut guard = SnapshotGuard::new();
    guard.record(&from_abs)?;
    guard.record(&to_abs)?;

    if let Some(parent) = to_abs.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir '{}': {e}", parent.display()))?;
    }
    std::fs::write(&from_abs, &new_from).map_err(|e| format!("write '{from_rel}': {e}"))?;
    std::fs::write(&to_abs, &new_to).map_err(|e| format!("write '{to_rel}': {e}"))?;

    let mut touched = vec![from_rel.to_string(), to_rel.to_string()];
    let mut replacements = 1usize;

    let old_mod = module_name_from_rel(from_rel);
    let new_mod = module_name_from_rel(to_rel);
    let ext = from_abs.extension().and_then(|e| e.to_str()).unwrap_or("");
    let mut all_files = Vec::new();
    walk_source_files(workspace_root, &mut all_files);
    for file_path in all_files {
        if file_path == to_abs {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&file_path) else {
            continue;
        };
        let (updated, changed) = match ext {
            "py" => rewrite_python_imports(&content, &old_mod, &new_mod, sym_tail),
            "rs" => rewrite_rust_imports(&content, &old_mod, &new_mod, sym_tail),
            "ts" | "tsx" | "js" | "jsx" => {
                rewrite_ts_imports(&content, &old_mod, &new_mod, sym_tail)
            }
            _ => (content.clone(), false),
        };
        if changed {
            guard.record(&file_path)?;
            std::fs::write(&file_path, &updated)
                .map_err(|e| format!("write '{}': {e}", file_path.display()))?;
            let rel = file_path
                .strip_prefix(workspace_root)
                .unwrap_or(&file_path)
                .to_string_lossy()
                .to_string();
            if !touched.contains(&rel) {
                touched.push(rel);
            }
            replacements += 1;
        }
    }
    let _ = &mut new_to;

    let verify_output = run_optional_verify(workspace_root, verify_cmd)?;
    guard.commit();
    Ok(RefactorSummary {
        op: format!("move_symbol({sym_tail}: {from_rel} -> {to_rel})"),
        touched_files: touched,
        replacements,
        verify_output,
    })
}

/// Word-boundary identifier rename across `.rs`/`.py`/`.ts`/`.tsx`/`.js`/`.jsx` files under
/// `workspace_root` (or `path_filter`), with atomic rollback if `verify_cmd` fails.
pub fn rename_symbol(
    workspace_root: &Path,
    old_name: &str,
    new_name: &str,
    path_filter: Option<&str>,
    verify_cmd: Option<&str>,
) -> Result<RefactorSummary, String> {
    if old_name.trim().is_empty() || new_name.trim().is_empty() {
        return Err("old_name and new_name must be non-empty".to_string());
    }
    if old_name == new_name {
        return Err("old_name and new_name must differ".to_string());
    }
    let scan_root = match path_filter {
        Some(rel) => validate_rel_path(workspace_root, rel)?,
        None => workspace_root.to_path_buf(),
    };
    let mut files = Vec::new();
    if scan_root.is_file() {
        files.push(scan_root);
    } else {
        walk_source_files(&scan_root, &mut files);
    }

    let mut guard = SnapshotGuard::new();
    let mut touched = Vec::new();
    let mut replacements = 0usize;
    for path in files {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let (updated, count) = replace_word_boundary(&content, old_name, new_name);
        if count > 0 {
            guard.record(&path)?;
            std::fs::write(&path, &updated)
                .map_err(|e| format!("write '{}': {e}", path.display()))?;
            let rel = path
                .strip_prefix(workspace_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            touched.push(rel);
            replacements += count;
        }
    }
    if replacements == 0 {
        return Err(format!("no occurrences of '{old_name}' found"));
    }

    let verify_output = run_optional_verify(workspace_root, verify_cmd)?;
    guard.commit();
    Ok(RefactorSummary {
        op: format!("rename_symbol({old_name} -> {new_name})"),
        touched_files: touched,
        replacements,
        verify_output,
    })
}

fn find_matching_paren_idx(s: &str, open_idx: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_str: Option<char> = None;
    let mut escaped = false;
    for (rel, ch) in s[open_idx..].char_indices() {
        if let Some(q) = in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_str = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_str = Some(ch),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open_idx + rel);
                }
            }
            _ => {}
        }
    }
    None
}

fn append_arg_to_calls(line: &str, sym: &str, arg: &str) -> (String, usize) {
    let is_id = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let needle = format!("{sym}(");
    let mut out = String::with_capacity(line.len() + arg.len() + 4);
    let mut count = 0usize;
    let mut pos = 0usize;
    while let Some(rel) = line[pos..].find(&needle) {
        let abs = pos + rel;
        let before_ok = line[..abs].chars().next_back().is_none_or(|c| !is_id(c));
        let open_paren = abs + sym.len();
        if before_ok
            && let Some(close_paren) = find_matching_paren_idx(line, open_paren)
        {
            out.push_str(&line[pos..close_paren]);
            let inner = line[open_paren + 1..close_paren].trim();
            if inner.is_empty() {
                out.push_str(arg);
            } else {
                out.push_str(", ");
                out.push_str(arg);
            }
            out.push(')');
            pos = close_paren + 1;
            count += 1;
        } else {
            out.push_str(&line[pos..open_paren + 1]);
            pos = open_paren + 1;
        }
    }
    out.push_str(&line[pos..]);
    (out, count)
}

/// Transactional multi-file signature migration: updates `symbol`'s definition line in
/// `file_rel` to `new_signature`, optionally appends `append_arg` to every call site across
/// workspace source files, and rolls back atomically on error or failed `verify_cmd`.
pub fn change_signature(
    workspace_root: &Path,
    file_rel: &str,
    symbol: &str,
    new_signature: &str,
    append_arg: Option<&str>,
    verify_cmd: Option<&str>,
) -> Result<RefactorSummary, String> {
    let def_abs = validate_rel_path(workspace_root, file_rel)?;
    if !def_abs.exists() {
        return Err(format!("file '{file_rel}' not found"));
    }
    let sym_tail = symbol_tail(symbol);
    let def_src =
        std::fs::read_to_string(&def_abs).map_err(|e| format!("read '{file_rel}': {e}"))?;
    let model = extract_polyglot_model(&[(file_rel, &def_src)]);
    let found = model
        .functions
        .iter()
        .find(|f| f.symbol == symbol || symbol_tail(&f.symbol) == sym_tail)
        .ok_or_else(|| format!("symbol '{symbol}' not found in '{file_rel}'"))?;
    let def_line_idx = found.start_line.saturating_sub(1);

    let mut guard = SnapshotGuard::new();
    let mut touched = Vec::new();
    let mut replacements = 0usize;

    let arg_trimmed = append_arg.map(str::trim).filter(|s| !s.is_empty());
    let mut files = vec![def_abs.clone()];
    if arg_trimmed.is_some() {
        walk_source_files(workspace_root, &mut files);
    }
    let mut seen = std::collections::BTreeSet::new();
    for path in files {
        if !seen.insert(path.clone()) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut changed = false;
        let mut new_lines = Vec::new();
        for (idx, line) in content.lines().enumerate() {
            if path == def_abs && idx == def_line_idx {
                let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
                new_lines.push(format!("{indent}{}", new_signature.trim()));
                changed = true;
                replacements += 1;
                continue;
            }
            if let Some(arg) = arg_trimmed {
                let (updated, c) = append_arg_to_calls(line, sym_tail, arg);
                if c > 0 {
                    changed = true;
                    replacements += c;
                }
                new_lines.push(updated);
            } else {
                new_lines.push(line.to_string());
            }
        }
        if changed {
            guard.record(&path)?;
            let mut out = new_lines.join("\n");
            if content.ends_with('\n') {
                out.push('\n');
            }
            std::fs::write(&path, &out)
                .map_err(|e| format!("write '{}': {e}", path.display()))?;
            let rel = path
                .strip_prefix(workspace_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            touched.push(rel);
        }
    }

    let verify_output = run_optional_verify(workspace_root, verify_cmd)?;
    guard.commit();
    Ok(RefactorSummary {
        op: format!("change_signature({sym_tail} in {file_rel})"),
        touched_files: touched,
        replacements,
        verify_output,
    })
}

/// Deferred runtime tool wrapping [`move_symbol`], [`rename_symbol`], and [`change_signature`].
pub struct CodeRefactorTool {
    workspace_root: PathBuf,
}

impl CodeRefactorTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self { workspace_root }
    }

    pub fn deferred_tool_spec(self: Arc<Self>) -> DeferredToolSpec {
        let def = ToolDef {
            name: "code_refactor".to_string(),
            description: "Transactional symbolic refactor (move_symbol, rename_symbol, or change_signature) with import/call-site updates and optional verify_cmd rollback.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "op": { "type": "string", "enum": ["move_symbol", "rename_symbol", "change_signature"] },
                    "from": { "type": "string" },
                    "to": { "type": "string" },
                    "file": { "type": "string" },
                    "symbol": { "type": "string" },
                    "old_name": { "type": "string" },
                    "new_name": { "type": "string" },
                    "new_signature": { "type": "string" },
                    "append_arg": { "type": "string" },
                    "path_filter": { "type": "string" },
                    "verify_cmd": { "type": "string" }
                },
                "required": ["op"]
            }),
        };
        let executor: Arc<dyn ToolExecutor> = self;
        DeferredToolSpec::new("refactor", def, ActionCategory::WorktreeEdit, executor)
            .with_default_taint(TaintLevel::LocalRepo)
    }
}

impl ToolExecutor for CodeRefactorTool {
    fn execute<'a>(
        &'a self,
        _tool_name: &'a str,
        args: Value,
        _ctx: &'a ToolExecutionContext,
    ) -> EngineFuture<'a, crate::engine::Result<RawToolOutput>> {
        let root = self.workspace_root.clone();
        Box::pin(async move {
            let op = args.get("op").and_then(Value::as_str).unwrap_or("");
            let verify_cmd = args.get("verify_cmd").and_then(Value::as_str);
            let res = match op {
                "move_symbol" => {
                    let from = args.get("from").and_then(Value::as_str).unwrap_or("");
                    let to = args.get("to").and_then(Value::as_str).unwrap_or("");
                    let sym = args.get("symbol").and_then(Value::as_str).unwrap_or("");
                    move_symbol(&root, from, to, sym, verify_cmd)
                }
                "rename_symbol" => {
                    let old_n = args.get("old_name").and_then(Value::as_str).unwrap_or("");
                    let new_n = args.get("new_name").and_then(Value::as_str).unwrap_or("");
                    let filter = args.get("path_filter").and_then(Value::as_str);
                    rename_symbol(&root, old_n, new_n, filter, verify_cmd)
                }
                "change_signature" => {
                    let file = args.get("file").and_then(Value::as_str).unwrap_or("");
                    let sym = args.get("symbol").and_then(Value::as_str).unwrap_or("");
                    let sig = args.get("new_signature").and_then(Value::as_str).unwrap_or("");
                    let append = args.get("append_arg").and_then(Value::as_str);
                    change_signature(&root, file, sym, sig, append, verify_cmd)
                }
                _ => Err(format!("unsupported code_refactor op '{op}'")),
            };
            match res {
                Ok(summary) => Ok(RawToolOutput::ok(
                    serde_json::to_string_pretty(&summary).unwrap_or_else(|_| summary.op),
                )),
                Err(msg) => Ok(RawToolOutput::err(msg)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_symbol_python_updates_importers_and_handles_missing_symbol() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("cli.py"),
            "def parse_duration(s):\n    return int(s)\n\ndef main():\n    return parse_duration('5')\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("app.py"),
            "from cli import parse_duration, main\n\nval = parse_duration('10')\n",
        )
        .unwrap();

        let err = move_symbol(dir.path(), "cli.py", "durations.py", "no_such_fn", None);
        assert!(err.is_err());
        assert!(!dir.path().join("durations.py").exists());

        let summary = move_symbol(dir.path(), "cli.py", "durations.py", "parse_duration", None)
            .expect("should move parse_duration");
        assert!(summary.touched_files.contains(&"durations.py".to_string()));
        let dur = std::fs::read_to_string(dir.path().join("durations.py")).unwrap();
        let cli = std::fs::read_to_string(dir.path().join("cli.py")).unwrap();
        let app = std::fs::read_to_string(dir.path().join("app.py")).unwrap();
        assert!(dur.contains("def parse_duration(s):"), "{dur}");
        assert!(!cli.contains("def parse_duration(s):"), "{cli}");
        assert!(app.contains("from durations import parse_duration"), "{app}");
        assert!(app.contains("from cli import main"), "{app}");
    }

    #[test]
    fn rename_symbol_rust_respects_word_boundaries_and_rolls_back_on_failed_verify() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        let orig = "pub fn rate() -> u64 { 1 }\npub fn rate_limit() -> u64 { rate() * 2 }\n";
        std::fs::write(dir.path().join("src/lib.rs"), orig).unwrap();

        let fail = rename_symbol(dir.path(), "rate", "quota", None, Some("false"));
        assert!(fail.is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap(),
            orig,
            "failed verify_cmd must roll back file"
        );

        let ok = rename_symbol(dir.path(), "rate", "quota", None, Some("true")).unwrap();
        assert_eq!(ok.replacements, 2);
        let updated = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap();
        assert!(updated.contains("pub fn quota()"));
        assert!(updated.contains("rate_limit"));
    }

    #[test]
    fn change_signature_migrates_definition_and_call_sites_with_rollback() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        let lib_orig = "pub fn fetch(id: u64) -> u64 {\n    id\n}\n";
        let main_orig = "fn run() -> u64 {\n    fetch(1) + fetch(2)\n}\n";
        std::fs::write(dir.path().join("src/lib.rs"), lib_orig).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), main_orig).unwrap();

        let err = change_signature(
            dir.path(),
            "src/lib.rs",
            "fetch",
            "pub fn fetch(id: u64, timeout_ms: u64) -> u64 {",
            Some("500"),
            Some("false"),
        );
        assert!(err.is_err());
        assert_eq!(std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap(), lib_orig);
        assert_eq!(std::fs::read_to_string(dir.path().join("src/main.rs")).unwrap(), main_orig);

        let sum = change_signature(
            dir.path(),
            "src/lib.rs",
            "fetch",
            "pub fn fetch(id: u64, timeout_ms: u64) -> u64 {",
            Some("500"),
            Some("true"),
        )
        .unwrap();
        assert_eq!(sum.replacements, 3);
        let lib_new = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap();
        let main_new = std::fs::read_to_string(dir.path().join("src/main.rs")).unwrap();
        assert!(lib_new.contains("timeout_ms: u64"));
        assert!(main_new.contains("fetch(1, 500) + fetch(2, 500)"));
    }
}
