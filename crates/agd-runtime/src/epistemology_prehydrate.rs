//! Step-0 epistemology pre-hydration: minimum-ground dependency slices and 4-valued Belnap
//! contract warnings (`Both` contradictions / `Neither` missing grounds).

use std::path::Path;

use aessence::code_epistemology::{
    check_belnap_contracts, extract_minimal_ground_slice, select_minimal_ground_turns,
};

const MAX_SCAN_FILES: usize = 64;
const MAX_SCAN_BYTES: usize = 512 * 1024;
const MAX_SLICE_CHARS: usize = 2_400;
const MAX_BELNAP_FINDINGS: usize = 6;

fn should_skip_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "target" | "node_modules" | "__pycache__" | ".venv" | "dist" | "build"
    )
}

fn is_code_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("rs" | "py" | "ts" | "tsx" | "js" | "jsx")
    )
}

fn collect_sources_rec(
    root: &Path,
    dir: &Path,
    total_bytes: &mut usize,
    out: &mut Vec<(String, String)>,
) {
    if out.len() >= MAX_SCAN_FILES || *total_bytes >= MAX_SCAN_BYTES {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if out.len() >= MAX_SCAN_FILES || *total_bytes >= MAX_SCAN_BYTES {
            return;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if path.is_dir() {
            if !should_skip_dir(&name_s) {
                collect_sources_rec(root, &path, total_bytes, out);
            }
        } else if is_code_file(&path)
            && let Ok(meta) = path.metadata()
            && meta.len() <= 64 * 1024
            && *total_bytes + meta.len() as usize <= MAX_SCAN_BYTES
            && let Ok(content) = std::fs::read_to_string(&path)
        {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            *total_bytes += content.len();
            out.push((rel, content));
        }
    }
}

/// Collect a bounded list of `(relative_path, utf8_source)` code files under `workspace_root`.
pub fn collect_workspace_sources(workspace_root: &Path) -> Vec<(String, String)> {
    let mut total_bytes = 0usize;
    let mut out = Vec::new();
    collect_sources_rec(workspace_root, workspace_root, &mut total_bytes, &mut out);
    out
}

/// Compute `(minimal_ground_block, belnap_contract_block)` for Step-0 pre-hydration.
/// Returns `None` for any block that finds no relevant symbols or no contract issues.
pub fn build_epistemology_pre_turn_blocks(
    workspace_root: &Path,
    user_text: &str,
    diagnostic: Option<&str>,
) -> (Option<String>, Option<String>) {
    let owned = collect_workspace_sources(workspace_root);
    if owned.is_empty() {
        return (None, None);
    }
    let refs: Vec<(&str, &str)> = owned
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    let minimal = extract_minimal_ground_slice(&refs, user_text, diagnostic, MAX_SLICE_CHARS)
        .map(|s| s.block);
    let belnap = check_belnap_contracts(&refs).format_compact_block(MAX_BELNAP_FINDINGS);
    (minimal, belnap)
}

/// Select the minimal-grounds subset of conversation turns needed to answer `query`
/// (retaining objective, latest diagnostic, final turn, and covering/defining turns).
pub fn prune_turns_by_minimal_grounds(
    turns: &[(&str, &str)],
    query: &str,
    max_turns: usize,
) -> Vec<usize> {
    select_minimal_ground_turns(turns, query, max_turns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_minimal_ground_and_belnap_blocks_from_workspace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/lib.rs"),
            "pub fn helper(n: i32) -> i32 {\n    n + 1\n}\n\npub fn compute(n: i32) -> i32 {\n    helper(n) * 2\n}\n\npub fn unrelated() -> i32 {\n    99\n}\n\n#[test]\nfn t_bad() {\n    assert_eq!(compute(1), 4);\n    assert_eq!(compute(1), 7);\n    assert_eq!(missing_sym(2), 5);\n}\n",
        )
        .unwrap();

        let (min_blk, belnap_blk) =
            build_epistemology_pre_turn_blocks(dir.path(), "Fix compute", None);
        let min_s = min_blk.expect("should produce minimal ground slice");
        assert!(min_s.contains("compute"), "{min_s}");
        assert!(min_s.contains("helper"), "{min_s}");
        assert!(!min_s.contains("unrelated"), "{min_s}");

        let bel_s = belnap_blk.expect("should flag Both and Neither");
        assert!(bel_s.contains("Both `compute`"), "{bel_s}");
        assert!(bel_s.contains("Neither `missing_sym`"), "{bel_s}");
    }

    #[test]
    fn prunes_unrelated_turns_using_minimal_grounds() {
        let turns = vec![
            ("user", "Fix computeTax rounding"),
            ("tool", "ls: README.md Cargo.toml"),
            ("tool", "pub fn computeTax(x: i32) -> i32 { x + 1 }"),
            ("tool", "random chatter unrelated to anything"),
            ("tool", "error[E0308]: mismatched types in computeTax"),
            ("assistant", "reviewing patch"),
        ];
        let keep = prune_turns_by_minimal_grounds(&turns, "computeTax", 4);
        assert!(keep.contains(&0));
        assert!(keep.contains(&2));
        assert!(keep.contains(&4));
        assert!(keep.contains(&5));
        assert!(!keep.contains(&3));
    }
}
