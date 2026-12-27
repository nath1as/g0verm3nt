//! Zero-schema `llama.cpp` GBNF line-addressed patch DSL (`F <path>\nL<n> <new_line>\nEND\n`).
//!
//! Eliminates both OpenAI `tools[]` JSON Schema overhead and repeated `FIND <old_line>` echoes
//! on local models. Every edit batch is applied transactionally, guarded by basic syntax/policy
//! invariants, verified against `verify_cmd`, and rolled back verbatim on any failure.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::lessons::PatchRecipe;

/// Concise GBNF grammar enforcing `F <path>\n(L<line> <new_line>|D<line>|I<line> <new_line>)\n...END\n`
/// (hyphenated rule names per `llama.cpp` GBNF spec; `I0 <new_line>` prepends at top of file).
pub const LINE_PATCH_GBNF: &str = "root ::= file-block+ \"END\\n\"\n\
file-block ::= \"F \" path \"\\n\" line-edit+\n\
line-edit ::= (\"L\" [0-9]+ \" \" line | \"D\" [0-9]+ | \"I\" [0-9]+ \" \" line) \"\\n\"\n\
path ::= [a-zA-Z0-9_./-]+\n\
line ::= [^\\n]*\n";

/// One 1-based line replacement, deletion, or insert-after parsed from the GBNF DSL.
/// For `insert_after == true`, `line_no == 0` prepends before line 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinePatch {
    pub path: String,
    pub line_no: usize,
    pub new_line: String,
    pub delete: bool,
    pub insert_after: bool,
}

/// Verified outcome of applying a transactional GBNF line-patch batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedLinePatches {
    pub files: Vec<String>,
    pub recipes: Vec<PatchRecipe>,
    pub summary: String,
}

/// Parse `F <path>` / `L<1based_line> <new_line>` / `END` output into structured patches.
pub fn parse_line_patch_dsl(text: &str) -> Vec<LinePatch> {
    let mut patches = Vec::new();
    let mut cur_path: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.trim() == "END" {
            break;
        }
        if let Some(p) = line.strip_prefix("F ") {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                cur_path = Some(trimmed.to_string());
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix('D')
            && let Some(ref path) = cur_path
            && let Ok(line_no) = rest.trim().parse::<usize>()
            && line_no > 0
        {
            patches.push(LinePatch {
                path: path.clone(),
                line_no,
                new_line: String::new(),
                delete: true,
                insert_after: false,
            });
            continue;
        }
        if let Some(rest) = line.strip_prefix('I')
            && let Some(ref path) = cur_path
            && let Some(space_idx) = rest.find(' ')
            && let Ok(line_no) = rest[..space_idx].parse::<usize>()
        {
            patches.push(LinePatch {
                path: path.clone(),
                line_no,
                new_line: rest[space_idx + 1..].to_string(),
                delete: false,
                insert_after: true,
            });
            continue;
        }
        if let Some(rest) = line.strip_prefix('L')
            && let Some(ref path) = cur_path
            && let Some(space_idx) = rest.find(' ')
            && let Ok(line_no) = rest[..space_idx].parse::<usize>()
            && line_no > 0
        {
            patches.push(LinePatch {
                path: path.clone(),
                line_no,
                new_line: rest[space_idx + 1..].to_string(),
                delete: false,
                insert_after: false,
            });
        }
    }
    patches
}

fn is_safe_relative_path(rel: &str) -> bool {
    let p = rel.trim();
    !p.is_empty()
        && !p.starts_with('/')
        && !p.contains("..")
        && !p.contains(".env")
        && !p.contains(".ssh")
        && !p.contains("credentials")
}

fn check_basic_invariants(src: &str, path: &str) -> std::result::Result<(), String> {
    if src.contains("unsafe ") {
        return Err(format!("policy guard rejected unsafe block in {path}"));
    }
    let mut braces = 0i32;
    let mut parens = 0i32;
    for ch in src.chars() {
        match ch {
            '{' => braces += 1,
            '}' => braces -= 1,
            '(' => parens += 1,
            ')' => parens -= 1,
            _ => {}
        }
        if braces < 0 || parens < 0 {
            return Err(format!("unbalanced closing delimiter in {path}"));
        }
    }
    if braces != 0 || parens != 0 {
        return Err(format!(
            "unbalanced delimiters in {path} (brace_delta={braces}, paren_delta={parens})"
        ));
    }
    Ok(())
}

fn restore_backups(workspace_root: &Path, backups: &BTreeMap<String, Vec<u8>>) {
    for (rel, bytes) in backups {
        let _ = fs::write(workspace_root.join(rel), bytes);
    }
}

/// Apply `patches` transactionally inside `workspace_root`, preserving original indentation when
/// `new_line` omits leading spaces. Pass `Some("")` to skip shell verification in pure unit tests.
pub fn apply_line_patches_transactional(
    workspace_root: &Path,
    patches: &[LinePatch],
    verify_cmd: Option<&str>,
) -> std::result::Result<AppliedLinePatches, String> {
    if patches.is_empty() {
        return Err("no line patches parsed".to_string());
    }

    let mut by_file: BTreeMap<String, Vec<&LinePatch>> = BTreeMap::new();
    for p in patches {
        if !is_safe_relative_path(&p.path) {
            return Err(format!("unsafe patch path: {}", p.path));
        }
        by_file.entry(p.path.clone()).or_default().push(p);
    }

    let effective_verify = match verify_cmd {
        Some(cmd) => {
            let trimmed = cmd.trim();
            (!trimmed.is_empty()).then_some(trimmed.to_string())
        }
        None if workspace_root.join("Cargo.toml").exists() => {
            Some("cargo test --no-fail-fast".to_string())
        }
        None => None,
    };

    let mut backups: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut staged: BTreeMap<String, String> = BTreeMap::new();
    let mut recipes: Vec<PatchRecipe> = Vec::new();
    let mut files: Vec<String> = Vec::new();

    for (rel, edits) in by_file {
        let full = workspace_root.join(&rel);
        let raw_bytes = fs::read(&full).map_err(|e| format!("failed to read {rel}: {e}"))?;
        let orig = String::from_utf8(raw_bytes.clone())
            .map_err(|_| format!("non-UTF-8 file {rel}"))?;
        let had_trailing_nl = orig.ends_with('\n');
        let mut lines: Vec<String> = orig.lines().map(ToOwned::to_owned).collect();

        let mut deletions: Vec<usize> = Vec::new();
        let mut insertions: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for edit in edits {
            if edit.insert_after {
                if edit.line_no > lines.len() {
                    return Err(format!(
                        "insert line {} out of bounds for {rel} ({} lines)",
                        edit.line_no,
                        lines.len()
                    ));
                }
                let anchor_indent = if edit.line_no == 0 {
                    ""
                } else {
                    let prev = &lines[edit.line_no - 1];
                    let len = prev.len() - prev.trim_start().len();
                    &prev[..len]
                };
                let ins_line = if !edit.new_line.is_empty()
                    && !edit.new_line.starts_with(' ')
                    && !edit.new_line.starts_with('\t')
                    && !anchor_indent.is_empty()
                {
                    format!("{anchor_indent}{}", edit.new_line)
                } else {
                    edit.new_line.clone()
                };
                recipes.push(PatchRecipe {
                    path: rel.clone(),
                    find: if edit.line_no == 0 {
                        lines.first().cloned().unwrap_or_default()
                    } else {
                        lines[edit.line_no - 1].clone()
                    },
                    replace: ins_line.clone(),
                    verify_cmd: effective_verify.clone(),
                });
                insertions.entry(edit.line_no).or_default().push(ins_line);
                continue;
            }
            if edit.line_no == 0 || edit.line_no > lines.len() {
                return Err(format!(
                    "line {} out of bounds for {rel} ({} lines)",
                    edit.line_no,
                    lines.len()
                ));
            }
            let old_line = lines[edit.line_no - 1].clone();
            if edit.delete {
                recipes.push(PatchRecipe {
                    path: rel.clone(),
                    find: old_line,
                    replace: String::new(),
                    verify_cmd: effective_verify.clone(),
                });
                deletions.push(edit.line_no);
                continue;
            }
            let replacement = if !edit.new_line.starts_with(' ')
                && !edit.new_line.starts_with('\t')
                && (old_line.starts_with(' ') || old_line.starts_with('\t'))
            {
                let indent: String = old_line
                    .chars()
                    .take_while(|c| *c == ' ' || *c == '\t')
                    .collect();
                format!("{indent}{}", edit.new_line)
            } else {
                edit.new_line.clone()
            };
            if old_line != replacement {
                recipes.push(PatchRecipe {
                    path: rel.clone(),
                    find: old_line,
                    replace: replacement.clone(),
                    verify_cmd: effective_verify.clone(),
                });
                lines[edit.line_no - 1] = replacement;
            }
        }
        deletions.sort_unstable();
        deletions.dedup();
        // Rebuild lines applying deletions and ordered insert-after operations in one pass.
        if !deletions.is_empty() || !insertions.is_empty() {
            let del_set: std::collections::BTreeSet<usize> = deletions.into_iter().collect();
            let mut rebuilt: Vec<String> =
                Vec::with_capacity(lines.len() + insertions.values().map(Vec::len).sum::<usize>());
            if let Some(top) = insertions.remove(&0) {
                rebuilt.extend(top);
            }
            for (idx, line) in lines.into_iter().enumerate() {
                let lno = idx + 1;
                if !del_set.contains(&lno) {
                    rebuilt.push(line);
                }
                if let Some(after) = insertions.remove(&lno) {
                    rebuilt.extend(after);
                }
            }
            lines = rebuilt;
        }

        let mut updated = lines.join("\n");
        if had_trailing_nl {
            updated.push('\n');
        }
        check_basic_invariants(&updated, &rel)?;
        backups.insert(rel.clone(), raw_bytes);
        staged.insert(rel.clone(), updated);
        files.push(rel);
    }

    for (rel, content) in &staged {
        if let Err(e) = fs::write(workspace_root.join(rel), content.as_bytes()) {
            restore_backups(workspace_root, &backups);
            return Err(format!("failed to write {rel}: {e}"));
        }
    }

    if let Some(ref cmd) = effective_verify {
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(workspace_root)
            .status();
        let ok = status.is_ok_and(|s| s.success());
        if !ok {
            restore_backups(workspace_root, &backups);
            return Err(format!("verify_cmd `{cmd}` failed; rolled back verbatim"));
        }
    }

    let summary = format!(
        "Applied zero-schema GBNF line patch to {}{} (1 LLM call).",
        files.join(", "),
        effective_verify
            .as_deref()
            .map(|c| format!("; passed `{c}`"))
            .unwrap_or_default()
    );
    Ok(AppliedLinePatches {
        files,
        recipes,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_apply_line_patches_preserves_indent_and_extracts_recipes() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let parser = src_dir.join("parser.rs");
        fs::write(
            &parser,
            "pub fn parse_limit(s: &str) -> Option<usize> {\n    let n: usize = s.parse().ok()?;\n    if n <= 1 { return None; }\n    Some(n)\n}\n",
        )
        .unwrap();

        let dsl = "F src/parser.rs\nL3 if n == 0 { return None; }\nEND\n";
        let patches = parse_line_patch_dsl(dsl);
        assert_eq!(patches.len(), 1);
        let applied = apply_line_patches_transactional(dir.path(), &patches, Some("")).unwrap();
        assert_eq!(applied.files, vec!["src/parser.rs".to_string()]);
        assert_eq!(applied.recipes.len(), 1);
        assert_eq!(applied.recipes[0].find, "    if n <= 1 { return None; }");
        assert_eq!(applied.recipes[0].replace, "    if n == 0 { return None; }");
        let updated = fs::read_to_string(&parser).unwrap();
        assert!(updated.contains("    if n == 0 { return None; }"));
    }

    #[test]
    fn apply_line_patches_rolls_back_verbatim_on_failed_verify() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let f = src_dir.join("a.rs");
        let orig = "pub fn x() -> u32 {\n    1\n}\n";
        fs::write(&f, orig).unwrap();

        let patches = parse_line_patch_dsl("F src/a.rs\nL2 2\nEND\n");
        let err = apply_line_patches_transactional(dir.path(), &patches, Some("false"));
        assert!(err.is_err());
        assert_eq!(fs::read_to_string(&f).unwrap(), orig);
    }

    #[test]
    fn parse_and_apply_supports_line_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let f = src_dir.join("clamp.rs");
        fs::write(
            &f,
            "pub fn clamp_pct(pct: u64) -> u64 {\n    if pct > 100 { return 100; }\n    if pct == 0 { return 1; }\n    pct\n}\n",
        )
        .unwrap();

        let patches = parse_line_patch_dsl("F src/clamp.rs\nD3\nEND\n");
        assert_eq!(patches.len(), 1);
        assert!(patches[0].delete);
        let applied = apply_line_patches_transactional(dir.path(), &patches, Some("")).unwrap();
        assert_eq!(applied.files, vec!["src/clamp.rs".to_string()]);
        let updated = fs::read_to_string(&f).unwrap();
        assert!(!updated.contains("if pct == 0"));
        assert!(updated.contains("    pct\n"));
    }

    #[test]
    fn parse_and_apply_supports_insert_top_and_insert_after_mixed() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let f = src_dir.join("guard.rs");
        fs::write(
            &f,
            "pub fn safe_div(a: i64, b: i64) -> Option<i64> {\n    let x = a;\n    Some(x / b)\n}\n",
        )
        .unwrap();

        let dsl = "F src/guard.rs\nI0 // header\nI1 if b == 0 { return None; }\nD2\nL3 Some(a / b)\nEND\n";
        let patches = parse_line_patch_dsl(dsl);
        assert_eq!(patches.len(), 4);
        assert!(patches[0].insert_after && patches[0].line_no == 0);
        assert!(patches[1].insert_after && patches[1].line_no == 1);
        assert!(patches[2].delete && patches[2].line_no == 2);
        let applied = apply_line_patches_transactional(dir.path(), &patches, Some("")).unwrap();
        assert_eq!(applied.files, vec!["src/guard.rs".to_string()]);
        let updated = fs::read_to_string(&f).unwrap();
        assert_eq!(
            updated,
            "// header\npub fn safe_div(a: i64, b: i64) -> Option<i64> {\nif b == 0 { return None; }\n    Some(a / b)\n}\n"
        );
    }

    #[test]
    fn insert_after_out_of_bounds_returns_err() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let f = src_dir.join("tiny.rs");
        fs::write(&f, "fn f() {}\n").unwrap();
        let patches = parse_line_patch_dsl("F src/tiny.rs\nI99 // bad\nEND\n");
        assert!(apply_line_patches_transactional(dir.path(), &patches, Some("")).is_err());
    }
}
