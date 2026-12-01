//! The index of secrets the mind may use by name (`docs/specs/GOLEM-PERMISSIONS.md`, section 5).
//!
//! Names and descriptions only, never values. A local daemon reads it from its permission
//! engine; with a client effector, golem sends it (`Request::SecretIndex`) after attaching and
//! whenever it changes. It is rendered once per prompt into the stable head of the Tier 1
//! message and is byte-identical until the index changes, so a turn without a change keeps every
//! earlier cache breakpoint identical.

use std::sync::{Arc, Mutex};

use agd_proto::SecretEntry;

use crate::effector::GuardedEffector;

/// Most entries the index lists (a client could send more; the rest are dropped).
const MAX_ENTRIES: usize = 64;
const MAX_DESCRIPTION_CHARS: usize = 120;

/// Where the daemon gets the index from.
#[derive(Clone)]
pub enum SecretIndexSource {
    /// A local daemon: the permission engine's secrets file, reloaded when it changes.
    Local(Arc<GuardedEffector>),
    /// A client effector: the newest list golem sent.
    Sent(SentIndex),
}

impl std::fmt::Debug for SecretIndexSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local(_) => f.write_str("SecretIndexSource::Local"),
            Self::Sent(_) => f.write_str("SecretIndexSource::Sent"),
        }
    }
}

impl SecretIndexSource {
    /// The entries now, sorted by name.
    pub fn entries(&self) -> Vec<SecretEntry> {
        match self {
            Self::Local(g) => g.secret_index(),
            Self::Sent(s) => s.get(),
        }
    }

    /// The text for the prompt, `None` when there are no secrets.
    pub fn render(&self) -> Option<String> {
        render(&self.entries())
    }
}

/// The list a client effector sent.
#[derive(Debug, Clone, Default)]
pub struct SentIndex(Arc<Mutex<Vec<SecretEntry>>>);

impl SentIndex {
    /// Replaces the list: names that are not plain identifiers are dropped, descriptions are
    /// cut to one short line, the list is sorted and capped.
    pub fn set(&self, entries: Vec<SecretEntry>) {
        let mut clean: Vec<SecretEntry> = entries
            .into_iter()
            .filter(|e| valid_name(&e.name))
            .map(|e| SecretEntry {
                name: e.name,
                description: one_line(&e.description),
            })
            .collect();
        clean.sort_by(|a, b| a.name.cmp(&b.name));
        clean.dedup_by(|a, b| a.name == b.name);
        clean.truncate(MAX_ENTRIES);
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = clean;
    }

    pub fn get(&self) -> Vec<SecretEntry> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn one_line(text: &str) -> String {
    let collapsed: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    collapsed.chars().take(MAX_DESCRIPTION_CHARS).collect()
}

/// The prompt text for `entries` (already sorted by the sources; sorted again here so the text
/// is stable whatever the source order).
pub fn render(entries: &[SecretEntry]) -> Option<String> {
    if entries.is_empty() {
        return None;
    }
    let mut sorted: Vec<&SecretEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut out = String::from(
        "[secrets]\nSecrets you can use but never see. Name one in bash's `secrets` to get it as an environment variable of that command (the user is asked unless a rule allows it):",
    );
    for e in sorted.into_iter().take(MAX_ENTRIES) {
        let d = one_line(&e.description);
        if d.is_empty() {
            out.push_str(&format!("\n- {}", e.name));
        } else {
            out.push_str(&format!("\n- {}: {d}", e.name));
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(name: &str, d: &str) -> SecretEntry {
        SecretEntry {
            name: name.into(),
            description: d.into(),
        }
    }

    #[test]
    fn no_secrets_means_no_text() {
        assert_eq!(render(&[]), None);
    }

    #[test]
    fn the_text_is_sorted_and_stable_whatever_the_order() {
        let a = render(&[e("B_KEY", "second"), e("A_KEY", "first")]).unwrap();
        let b = render(&[e("A_KEY", "first"), e("B_KEY", "second")]).unwrap();
        assert_eq!(a, b);
        assert!(a.find("A_KEY").unwrap() < a.find("B_KEY").unwrap());
    }

    #[test]
    fn a_sent_list_is_cleaned() {
        let s = SentIndex::default();
        s.set(vec![
            e("OK_NAME", "line one\nline two\u{7}"),
            e("bad name", "x"),
            e("", "x"),
            e("OK_NAME", "duplicate"),
        ]);
        let got = s.get();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].description, "line one line two");
    }
}
