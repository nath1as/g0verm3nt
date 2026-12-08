//! The list of opened folders the mind is told about (`docs/specs/GOLEM-PERMISSIONS.md`,
//! section 2.1).
//!
//! Commands see only the opened folders, so the mind must know which ones they are. The list
//! comes from the effector (the permission engine's list for a local daemon, what golem sent for
//! a client effector) and is rendered into the stable head of the Tier 1 message, next to the
//! secret index: the standing instructions (tier 0 and the tool definitions) never change when a
//! folder is opened, only this text does.

use std::sync::Arc;

use agd_permissions::folders::render_opened;

use crate::effector::Effector;

/// Most folders listed besides the workspace.
const MAX_FOLDERS: usize = 16;

/// Where the daemon gets the list from.
#[derive(Clone)]
pub struct FolderIndexSource(Arc<dyn Effector>);

impl std::fmt::Debug for FolderIndexSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FolderIndexSource")
    }
}

impl FolderIndexSource {
    pub fn new(effector: Arc<dyn Effector>) -> Self {
        Self(effector)
    }

    /// The text for the prompt; `None` while no host is attached, and while the workspace is the
    /// only folder (nothing to disambiguate, and its path differs between otherwise identical
    /// sessions). A workspace mode other than the default `auto` is still told.
    pub fn render(&self) -> Option<String> {
        let host = self.0.host()?;
        let opened = self.0.opened_folders();
        let mode = self.0.workspace_mode();
        let only_workspace = opened.iter().all(|f| f.path == host.workspace_root);
        let mode_line = |mode: &str| {
            let mut line = format!("Golem workspace permission mode: {mode}.");
            if mode == "dangerzone" {
                line.push_str(" Use absolute paths directly. Resolve relative paths from the workspace. If a file is missing, list its parent to check the name.");
            }
            line
        };
        if only_workspace {
            return mode.filter(|m| m != "auto").map(|m| mode_line(&m));
        }
        // `folder_open` is not offered to the model by default; the harness opens folders the
        // user names itself, so the heading must not send the model looking for it.
        let mut text = render_opened(&opened, &host.workspace_root, &host.home, MAX_FOLDERS)
            .replacen(" open another with folder_open:", "", 1);
        if let Some(mode) = mode {
            text.push('\n');
            text.push_str(&mode_line(&mode));
        }
        Some(text)
    }
}

/// The head of the Tier 1 message: the secret index, then the opened folders.
pub fn tier1_head(
    secrets: Option<&crate::secret_index::SecretIndexSource>,
    folders: Option<&FolderIndexSource>,
) -> Option<String> {
    let parts: Vec<String> = [
        secrets.and_then(|s| s.render()),
        folders.and_then(|f| f.render()),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effector::testing::RecordingEffector;
    use agd_core::resolve::{MaterializeInput, Resolve};
    use agd_core::schema::{ModelId, ProviderId, ToolDef};

    fn input(preface: Option<String>) -> MaterializeInput {
        MaterializeInput {
            now_ms: 100_000,
            last_turn_ms: Some(90_000),
            target_model: ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6"),
            last_model: Some(ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6")),
            supports_vision: false,
            budget_tokens: 100_000,
            chars_per_token: 4.0,
            frozen_tools: vec![ToolDef {
                name: "bash".into(),
                description: "run".into(),
                input_schema: serde_json::json!({"type": "object"}),
            }],
            tier0_core: vec![("identity".into(), "x".repeat(4_200))],
            tier1_preface: preface,
            tier1_mounts: Vec::new(),
            tier1_stale_tokens: 0,
            max_single_file_diffs: None,
            security_ejection_pending: false,
            wake_pending: false,
            focus_switched: false,
            clean_requested: false,
            tier2_exchanges: Vec::new(),
            unmount_tombstones: Vec::new(),
            partial_gaps: Vec::new(),
            absent_gaps: Vec::new(),
        }
    }

    #[test]
    fn the_list_lives_in_tier1_and_opening_a_folder_leaves_tier0_and_the_tools_untouched() {
        let rec = Arc::new(RecordingEffector::new(&[]));
        let source = FolderIndexSource::new(rec.clone());
        // The workspace alone is not worth a block.
        assert_eq!(source.render(), None);
        rec.set_opened(&["/home/tester/Code/a"]);
        let before = source.render().unwrap();
        assert!(before.starts_with("[folders]\n"), "{before}");
        assert!(before.contains("- /ws (workspace)"), "{before}");
        assert!(!before.contains("folder_open"), "{before}");

        let resolve = Resolve::default();
        let p0 = resolve.materialize(&input(Some(before.clone()))).unwrap();
        rec.set_opened(&["/home/tester/Code/a", "/home/tester/Code/b"]);
        let after = source.render().unwrap();
        assert!(after.contains("- ~/Code/b"), "{after}");
        let p1 = resolve.materialize(&input(Some(after))).unwrap();

        // Tier 0 and the tools are byte-identical, and the Tier 0 cache breakpoint is where it
        // was; Tier 1 carries the new list.
        let bytes = |v: &dyn erased::Ser| v.bytes();
        assert_eq!(bytes(&p0.system_blocks), bytes(&p1.system_blocks));
        assert_eq!(bytes(&p0.tools), bytes(&p1.tools));
        assert!(p0.bp1_active && p1.bp1_active);
        assert_ne!(bytes(&p0.messages[0]), bytes(&p1.messages[0]));
        let text = format!("{:?}", p1.messages[0]);
        assert!(text.contains("~/Code/b"), "{text}");

        // With the secret index: secrets first, then the folders.
        let both = tier1_head(
            Some(&crate::secret_index::SecretIndexSource::Sent({
                let s = crate::secret_index::SentIndex::default();
                s.set(vec![agd_proto::SecretEntry {
                    name: "GITHUB_TOKEN".into(),
                    description: "gh".into(),
                }]);
                s
            })),
            Some(&source),
        )
        .unwrap();
        assert!(both.starts_with("[secrets]"), "{both}");
        assert!(both.contains("\n\n[folders]\n"), "{both}");
    }

    #[test]
    fn a_sole_workspace_sends_only_a_non_default_mode() {
        let rec = Arc::new(RecordingEffector::new(&[]));
        let source = FolderIndexSource::new(rec.clone());
        rec.set_workspace_mode("auto");
        assert_eq!(source.render(), None);
        rec.set_workspace_mode("dangerzone");
        let text = source.render().unwrap();
        assert!(text.starts_with("Golem workspace permission mode: dangerzone."), "{text}");
        assert!(!text.contains("[folders]") && !text.contains("/ws"), "{text}");
        rec.set_opened(&["/home/tester/Code/b"]);
        assert!(source.render().unwrap().contains("[folders]"));
    }

    mod erased {
        pub trait Ser {
            fn bytes(&self) -> Vec<u8>;
        }
        impl<T: serde::Serialize> Ser for T {
            fn bytes(&self) -> Vec<u8> {
                serde_json::to_vec(self).unwrap()
            }
        }
    }

    #[test]
    fn a_read_only_folder_is_marked_and_the_list_is_capped_and_sorted() {
        let list = |folders: Vec<agd_proto::effect::FolderEntry>| {
            render_opened(&folders, "/ws", "/home/u", 2)
        };
        let f = |p: &str, m: &str| agd_proto::effect::FolderEntry {
            path: p.into(),
            mode: m.into(),
        };
        let text = list(vec![
            f("/home/u/z", "auto"),
            f("/home/u/a", "readonly"),
            f("/home/u/m", "auto"),
        ]);
        assert!(text.contains("- ~/a (read-only)\n- ~/m"), "{text}");
        assert!(!text.contains("~/z"), "capped: {text}");
    }
}
