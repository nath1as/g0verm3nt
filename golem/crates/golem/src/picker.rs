//! The picker: a command run without its argument lists every valid value (spec section 4.1).
//!
//! This module is pure state and the conversions from daemon lists to rows; it knows nothing
//! about any particular command. What a command offers is declared by its argument's
//! [`Choices`] source in the registry ([`crate::commands`]), so a new command with a choices
//! source needs no code here or in the view.

use std::time::Instant;

use agd_proto::{Intention, ModelInfo, ProviderStatus};

use crate::app::Mode;
use crate::commands::Choices;

/// A list only the daemon can supply. Fetched when a picker opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteList {
    Models,
    Providers,
    Intentions,
    /// Recent journalled file changes (read from golem's own journal, not the daemon).
    Undo,
    /// Stored secrets (names only, from golem's own secrets file).
    Secrets,
    /// The opened folders (from golem's own engine).
    Folders,
}

/// One row of a picker (or one completion of an argument).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// What the command receives when the row is chosen.
    pub value: String,
    /// One dim line after the value.
    pub description: String,
    /// Header the row is listed under (the provider of a model).
    pub group: Option<String>,
    /// Other names that the filter matches.
    pub aliases: Vec<String>,
    /// Marked as the current value (the active model).
    pub current: bool,
    /// Not selectable; shown dim with this reason (`no key`).
    pub disabled: Option<String>,
    /// A dim right-hand column (a model's price and context size); empty when there is none.
    /// The picker drops it before it would crowd the value and description.
    pub right: String,
}

impl Choice {
    pub fn new(value: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            description: description.into(),
            group: None,
            aliases: Vec::new(),
            current: false,
            disabled: None,
            right: String::new(),
        }
    }

    pub fn selectable(&self) -> bool {
        self.disabled.is_none()
    }

    /// Case-insensitive substring over the value, the aliases and the description.
    pub fn matches(&self, filter: &str) -> bool {
        if filter.is_empty() {
            return true;
        }
        let f = filter.to_lowercase();
        self.value.to_lowercase().contains(&f)
            || self.description.to_lowercase().contains(&f)
            || self.aliases.iter().any(|a| a.to_lowercase().contains(&f))
    }
}

/// An open picker.
#[derive(Debug, Clone)]
pub struct Picker {
    /// The command line the chosen value is appended to (`/model`, `/provider add`); also the
    /// title.
    pub command: String,
    pub choices: Choices,
    /// `None` while a daemon list is being fetched.
    pub items: Option<Vec<Choice>>,
    pub filter: String,
    /// Index into `items` of the selected row.
    pub selected: Option<usize>,
    /// The mode to go back to when the picker closes.
    pub return_mode: Mode,
    /// Enter does nothing until this moment (set for approvals, whose list can change under
    /// the user's hand).
    pub locked_until: Option<Instant>,
}

impl Picker {
    pub fn new(command: String, choices: Choices, return_mode: Mode) -> Self {
        Self {
            command,
            choices,
            items: None,
            filter: String::new(),
            selected: None,
            return_mode,
            locked_until: None,
        }
    }

    /// Indices into `items` of the rows the filter lets through, in order.
    pub fn visible(&self) -> Vec<usize> {
        match &self.items {
            Some(items) => items
                .iter()
                .enumerate()
                .filter(|(_, c)| c.matches(&self.filter))
                .map(|(i, _)| i)
                .collect(),
            None => Vec::new(),
        }
    }

    fn selectable(&self) -> Vec<usize> {
        let Some(items) = &self.items else {
            return Vec::new();
        };
        self.visible()
            .into_iter()
            .filter(|i| items[*i].selectable())
            .collect()
    }

    /// Put the selection on the current value when it is visible, else on the first
    /// selectable row.
    pub fn reselect(&mut self) {
        let sel = self.selectable();
        let current = self
            .items
            .as_ref()
            .and_then(|items| sel.iter().copied().find(|i| items[*i].current));
        self.selected = current.or_else(|| sel.first().copied());
    }

    pub fn set_items(&mut self, items: Vec<Choice>) {
        self.items = Some(items);
        self.reselect();
    }

    pub fn selected_choice(&self) -> Option<&Choice> {
        let i = self.selected?;
        self.items.as_ref()?.get(i)
    }

    pub fn push_filter(&mut self, c: char) {
        if !c.is_control() {
            self.filter.push(c);
            self.reselect_first();
        }
    }

    pub fn pop_filter(&mut self) {
        self.filter.pop();
        self.reselect_first();
    }

    pub fn clear_filter(&mut self) {
        self.filter.clear();
        self.reselect_first();
    }

    fn reselect_first(&mut self) {
        self.selected = self.selectable().first().copied();
    }

    /// Move to the next (`delta` > 0) or previous selectable row, wrapping.
    pub fn step(&mut self, delta: isize) {
        let sel = self.selectable();
        if sel.is_empty() {
            self.selected = None;
            return;
        }
        let pos = self
            .selected
            .and_then(|s| sel.iter().position(|i| *i == s))
            .map_or(if delta > 0 { sel.len() - 1 } else { 0 }, |p| p);
        let n = sel.len() as isize;
        let next = (pos as isize + delta).rem_euclid(n) as usize;
        self.selected = Some(sel[next]);
    }

    /// Move `rows` selectable rows down or up without wrapping.
    pub fn page(&mut self, rows: isize) {
        let sel = self.selectable();
        if sel.is_empty() {
            self.selected = None;
            return;
        }
        let pos = self
            .selected
            .and_then(|s| sel.iter().position(|i| *i == s))
            .unwrap_or(0) as isize;
        let next = (pos + rows).clamp(0, sel.len() as isize - 1) as usize;
        self.selected = Some(sel[next]);
    }

    /// The rows as drawn: group headers between runs of rows of the same group. Returns the
    /// lines and the line index of the selected row.
    pub fn layout(&self) -> (Vec<PickerLine>, Option<usize>) {
        let mut lines = Vec::new();
        let mut selected_line = None;
        let Some(items) = &self.items else {
            return (lines, None);
        };
        let mut group: Option<&str> = None;
        for i in self.visible() {
            let c = &items[i];
            if let Some(g) = c.group.as_deref()
                && group != Some(g)
            {
                lines.push(PickerLine::Header(g.to_string()));
                group = Some(g);
            }
            if self.selected == Some(i) {
                selected_line = Some(lines.len());
            }
            lines.push(PickerLine::Row(i));
        }
        (lines, selected_line)
    }
}

/// One drawn line of a picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerLine {
    Header(String),
    /// Index into the picker's items.
    Row(usize),
}

// ---------------------------------------------------------------------------- daemon lists

/// `$0.10 / $0.50 per Mtok · 196k`: the list prices and the context size, whichever the
/// catalogue carries. Empty when it carries none.
pub fn model_facts(m: &ModelInfo) -> String {
    let usd = |v: f64| {
        if v > 0.0 && v < 0.01 {
            format!("${v:.3}")
        } else {
            format!("${v:.2}")
        }
    };
    let mut parts = Vec::new();
    if let (Some(i), Some(o)) = (m.input_per_mtok_usd, m.output_per_mtok_usd) {
        parts.push(format!("{} / {} per Mtok", usd(i), usd(o)));
    }
    if let Some(c) = m.context_length {
        parts.push(crate::agatho::fmt_tokens(c));
    }
    parts.join(" · ")
}

/// Rows for `/model`: grouped by provider, the active model marked, models of a provider
/// without a key dim and not selectable.
pub fn model_choices(active: &str, models: &[ModelInfo]) -> Vec<Choice> {
    models
        .iter()
        .map(|m| {
            let mut parts: Vec<String> = Vec::new();
            if !m.aliases.is_empty() {
                parts.push(m.aliases.join(", "));
            }
            if m.is_default {
                parts.push("default".into());
            }
            if let Some(note) = &m.note {
                parts.push(note.clone());
            }
            Choice {
                value: m.spec.clone(),
                description: parts.join(" · "),
                group: Some(m.provider.clone()),
                aliases: m.aliases.clone(),
                current: m.spec == active,
                disabled: (!m.available).then(|| "no key".to_string()),
                right: model_facts(m),
            }
        })
        .collect()
}

/// Rows for the provider commands: the provider and where its key comes from.
pub fn provider_choices(providers: &[ProviderStatus]) -> Vec<Choice> {
    providers
        .iter()
        .map(|p| {
            let description = match (&p.source, p.configured) {
                (Some(source), true) => format!("key from {source}"),
                _ => "no key".to_string(),
            };
            Choice::new(p.id.clone(), description)
        })
        .collect()
}

/// A span of milliseconds as `in 5m` / `overdue`.
fn relative(delta_ms: i64) -> String {
    if delta_ms <= 0 {
        return "due now".into();
    }
    let secs = delta_ms / 1000;
    let text = match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    };
    format!("in {text}")
}

/// Rows for `/intention-cancel`: the id, the next run and the prompt.
pub fn intention_choices(intentions: &[Intention], now_ms: u64) -> Vec<Choice> {
    intentions
        .iter()
        .map(|i| {
            let next = i.schedule.next_fire_ms() as i64 - now_ms as i64;
            let when = if i.enabled {
                format!("next {}", relative(next))
            } else {
                "disabled".to_string()
            };
            let prompt: String = i
                .prompt
                .chars()
                .filter(|c| !c.is_control())
                .take(60)
                .collect();
            Choice::new(i.id.clone(), format!("{when} · {prompt}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<Choice> {
        let mut a = Choice::new("alpha", "first one");
        a.group = Some("g1".into());
        let mut b = Choice::new("beta", "second");
        b.group = Some("g1".into());
        b.disabled = Some("no key".into());
        let mut c = Choice::new("gamma", "third");
        c.group = Some("g2".into());
        c.aliases = vec!["Shorty".into()];
        c.current = true;
        vec![a, b, c]
    }

    fn picker() -> Picker {
        let mut p = Picker::new("/x".into(), Choices::Models, Mode::Insert);
        p.set_items(rows());
        p
    }

    #[test]
    fn selection_starts_on_the_current_value_and_skips_unselectable_rows() {
        let mut p = picker();
        assert_eq!(p.selected, Some(2));
        p.step(1);
        assert_eq!(p.selected, Some(0), "wraps");
        p.step(1);
        assert_eq!(p.selected, Some(2), "beta is skipped");
        p.step(-1);
        assert_eq!(p.selected, Some(0));
    }

    #[test]
    fn filter_matches_value_alias_and_description_ignoring_case() {
        let mut p = picker();
        for c in "SHORT".chars() {
            p.push_filter(c);
        }
        assert_eq!(p.visible(), vec![2]);
        p.clear_filter();
        for c in "SECOND".chars() {
            p.push_filter(c);
        }
        assert_eq!(p.visible(), vec![1]);
        assert_eq!(p.selected, None, "only an unselectable row matches");
        p.clear_filter();
        p.push_filter('i');
        assert_eq!(p.visible(), vec![0, 2]);
    }

    #[test]
    fn layout_puts_a_header_before_each_group_with_visible_rows() {
        let mut p = picker();
        let (lines, sel) = p.layout();
        assert_eq!(
            lines,
            vec![
                PickerLine::Header("g1".into()),
                PickerLine::Row(0),
                PickerLine::Row(1),
                PickerLine::Header("g2".into()),
                PickerLine::Row(2)
            ]
        );
        assert_eq!(sel, Some(4));
        p.push_filter('g');
        p.push_filter('a');
        let (lines, _) = p.layout();
        assert_eq!(
            lines,
            vec![PickerLine::Header("g2".into()), PickerLine::Row(2)],
            "only gamma matches, and only its group header is drawn"
        );
        p.clear_filter();
        for c in "zzz".chars() {
            p.push_filter(c);
        }
        assert!(p.layout().0.is_empty());
    }

    #[test]
    fn pages_clamp_and_do_not_wrap() {
        let mut p = picker();
        p.page(-10);
        assert_eq!(p.selected, Some(0));
        p.page(10);
        assert_eq!(p.selected, Some(2));
    }
}

/// Rows of `/undo list`: when, what kind of change, how big and which file. The value is the
/// journal entry (`#id`), so the row restores that change even if newer ones came since.
pub fn undo_choices(rows: &[crate::permissions::UndoRow]) -> Vec<Choice> {
    rows.iter()
        .map(|r| {
            let when = agd_permissions::rfc3339(r.time);
            // `2026-12-01T12:00:00Z` -> `12-01 12:00:00`
            let when = format!("{} {}", &when[5..10], &when[11..19]);
            let mut c = Choice::new(
                format!("#{}", r.id),
                format!("{when}  {:<8} {:>8}  {}", r.kind, bytes(r.size), r.path),
            );
            c.aliases = vec![r.path.clone(), r.kind.clone()];
            c
        })
        .collect()
}

/// Rows of `/secret remove`: the names, with their descriptions.
pub fn secret_choices(list: &[(String, String, Option<String>)]) -> Vec<Choice> {
    list.iter()
        .map(|(name, description, provider)| {
            let mut d = description.clone();
            if let Some(p) = provider {
                if !d.is_empty() {
                    d.push_str(" · ");
                }
                d.push_str(&format!("key for {p}"));
            }
            Choice::new(name.clone(), d)
        })
        .collect()
}

/// Rows of `/folder close`: the opened folders with their modes.
pub fn folder_choices(rows: &[crate::permissions::FolderRow]) -> Vec<Choice> {
    rows.iter()
        .map(|r| Choice::new(r.path.clone(), format!("{} · {}", r.mode, r.source_text())))
        .collect()
}

fn bytes(n: u64) -> String {
    match n {
        0..=999 => format!("{n} B"),
        1000..=999_999 => format!("{:.1} kB", n as f64 / 1000.0),
        _ => format!("{:.1} MB", n as f64 / 1_000_000.0),
    }
}
