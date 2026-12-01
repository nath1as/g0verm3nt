//! `/permissions`: the data of the overlay, its interface state and its text, in the words of
//! ownership (spec `GOLEM-PERMISSIONS.md` sections 2 and 4). Pure: nothing here reads a file or
//! a clock; the session loop fetches [`PermData`] from the engine ([`crate::perms`]).

use std::path::Path;

use agd_permissions::audit::AuditLine;
use agd_permissions::{Action, Mode, ModeInfo, ModeSource, Rule, RuleDecision};
use ratatui::text::{Line, Span};

use crate::input::InputBuf;
use crate::markdown::{text_width, wrap_plain};
use crate::theme::Theme;

/// What the status line needs: the mode in force for golem's workspace and whether commands can
/// be confined at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermStatus {
    pub mode: Mode,
    /// The mode comes from the system-wide setting (not a folder's own).
    pub system: bool,
    /// The host cannot confine commands (no working bwrap).
    pub no_sandbox: bool,
}

/// Where a rule applies, for grouping in the overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RuleGroup {
    ThisFolder,
    System,
    OtherFolder,
}

/// One opened folder (besides the workspace) for the overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderRow {
    /// Canonical path (what close and mode changes take).
    pub path: String,
    /// `~/Code/other`.
    pub shown: String,
    pub mode: Mode,
    /// Recorded in `permissions.toml`, or open until golem ends.
    pub persisted: bool,
}

impl FolderRow {
    pub fn source_text(&self) -> &'static str {
        if self.persisted { "kept" } else { "for now" }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleRow {
    /// Index into the configuration's rule list (what edit and delete take).
    pub index: usize,
    pub group: RuleGroup,
    pub text: String,
    pub rule: Rule,
}

/// One decision of the audit log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionRow {
    /// `12:01:02` (UTC), from the RFC 3339 time of the line.
    pub time: String,
    pub kind: String,
    pub decision: String,
    pub decided_by: String,
    pub target: String,
}

impl From<AuditLine> for DecisionRow {
    fn from(l: AuditLine) -> Self {
        let time = l
            .time
            .split('T')
            .nth(1)
            .map_or(l.time.clone(), |t| t.trim_end_matches('Z').to_string());
        Self {
            time,
            kind: l.kind,
            decision: l.decision,
            decided_by: l.decided_by,
            target: l.target,
        }
    }
}

/// One journalled file change, for the `/undo list` picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoRow {
    pub id: u64,
    /// Unix seconds.
    pub time: u64,
    pub path: String,
    pub kind: String,
    pub size: u64,
}

/// What the overlay shows, as the engine reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermData {
    /// `auto · works within this folder · from ~/Code/proj`.
    pub mode_text: String,
    pub status: PermStatus,
    pub workspace: String,
    /// The folders open besides the workspace, by path.
    pub folders: Vec<FolderRow>,
    /// Rules in display order: this folder, the system, other folders.
    pub rules: Vec<RuleRow>,
    /// The last twenty decisions, newest first.
    pub decisions: Vec<DecisionRow>,
}

/// A rule being added or edited through the guided flow.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RuleDraft {
    /// `Some(index)` when editing an existing rule.
    pub edit: Option<usize>,
    pub action: Option<Action>,
    pub pattern: Option<String>,
    pub decision: Option<RuleDecision>,
    /// The rule being edited (scope, sandbox and command binding are kept).
    pub base: Option<Rule>,
}

/// The overlay's interface state.
#[derive(Debug, Clone)]
pub struct PermView {
    pub data: PermData,
    pub selected: usize,
    /// The audit log, when `l` showed it.
    pub log: Option<Vec<DecisionRow>>,
    /// The text field of the guided flow (the rule's match), when it is open.
    pub field: Option<InputBuf>,
    pub draft: RuleDraft,
    /// `d` was pressed: a second one deletes the selected rule.
    pub d_pending: bool,
}

impl PermView {
    pub fn new(data: PermData) -> Self {
        Self {
            data,
            selected: 0,
            log: None,
            field: None,
            draft: RuleDraft::default(),
            d_pending: false,
        }
    }

    /// New data from the engine: the selection stays where it can.
    pub fn set_data(&mut self, data: PermData) {
        self.selected = self
            .selected
            .min((data.folders.len() + data.rules.len()).saturating_sub(1));
        self.data = data;
    }

    /// Rows the selection moves over: the opened folders, then the rules.
    pub fn rows(&self) -> usize {
        self.data.folders.len() + self.data.rules.len()
    }

    pub fn selected_rule(&self) -> Option<&RuleRow> {
        self.selected
            .checked_sub(self.data.folders.len())
            .and_then(|i| self.data.rules.get(i))
    }

    pub fn selected_folder(&self) -> Option<&FolderRow> {
        self.data.folders.get(self.selected)
    }

    pub fn step(&mut self, delta: isize) {
        let n = self.rows();
        if n == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).clamp(0, n as isize - 1) as usize;
    }
}

// ---------------------------------------------------------------------------- the words

/// The mode in the words of ownership: `auto · works within this folder · from ~/Code/proj`,
/// `dangerzone · owns this folder`, `dangerzone · owns the system`, `readonly · observes`.
pub fn mode_words(info: &ModeInfo, home: Option<&Path>) -> String {
    let system = matches!(info.source, ModeSource::System);
    let ownership = match (info.mode, system) {
        (Mode::Readonly, _) => "observes",
        (Mode::Auto, _) => "works within this folder",
        (Mode::Dangerzone, true) => "owns the system",
        (Mode::Dangerzone, false) => "owns this folder",
    };
    let mut s = format!("{} · {ownership}", info.mode);
    if info.mode != Mode::Dangerzone {
        match &info.source {
            ModeSource::Folder(p) => s.push_str(&format!(" · from {}", shown(p, home))),
            ModeSource::System => s.push_str(" · system-wide"),
        }
    }
    s
}

fn shown(p: &Path, home: Option<&Path>) -> String {
    match home.and_then(|h| p.strip_prefix(h).ok()) {
        Some(rel) if rel.as_os_str().is_empty() => "~".to_string(),
        Some(rel) => format!("~/{}", rel.display()),
        None => p.display().to_string(),
    }
}

/// The one-line meaning of each mode, for the mode picker.
pub const MODE_CHOICES: &[(&str, &str)] = &[
    (
        "readonly",
        "observes: reads this folder, changes nothing, commands run read-only",
    ),
    (
        "auto",
        "works within this folder: writes here, commands confined, asks before destruction",
    ),
    (
        "dangerzone",
        "owns it: no sandbox, no questions (you will type the word dangerzone)",
    ),
];

/// The modes an opened folder can be given from the overlay (dangerzone is turned on with its
/// confirmation word, for the folder golem runs in).
pub const FOLDER_MODE_CHOICES: &[(&str, &str)] = &[
    (
        "readonly",
        "observes: reads it, changes nothing, commands run read-only",
    ),
    ("auto", "works within it: writes there, commands confined"),
];

/// Where a mode applies, for the scope picker.
pub const SCOPE_CHOICES: &[(&str, &str)] = &[
    (
        "folder",
        "this folder: golem's workspace and what is inside it",
    ),
    (
        "system",
        "the system: every folder without a mode of its own",
    ),
];

pub const ACTION_CHOICES: &[(&str, &str)] = &[
    ("exec", "run a command (match: the command text)"),
    ("write", "write a file (match: a path)"),
    ("delete", "delete a file (match: a path)"),
    ("read", "read a file (match: a path)"),
    (
        "network",
        "use the network (match: a command; empty means every command)",
    ),
    ("secret", "use a secret (match: its name)"),
];

pub const DECISION_CHOICES: &[(&str, &str)] = &[
    ("allow", "go ahead without asking"),
    ("ask", "always ask first"),
    ("deny", "never, and nothing can unlock it"),
];

pub fn parse_action(s: &str) -> Option<Action> {
    Some(match s {
        "read" => Action::Read,
        "write" => Action::Write,
        "delete" => Action::Delete,
        "exec" => Action::Exec,
        "network" => Action::Network,
        "secret" => Action::Secret,
        _ => return None,
    })
}

pub fn parse_decision(s: &str) -> Option<RuleDecision> {
    Some(match s {
        "allow" => RuleDecision::Allow,
        "ask" => RuleDecision::Ask,
        "deny" => RuleDecision::Deny,
        _ => return None,
    })
}

pub fn parse_mode(s: &str) -> Option<Mode> {
    Some(match s {
        "readonly" => Mode::Readonly,
        "auto" => Mode::Auto,
        "dangerzone" => Mode::Dangerzone,
        _ => return None,
    })
}

/// A rule in one line without its scope: `allow exec "cargo test*" sandbox=confined`.
pub fn rule_words(rule: &Rule, home: Option<&Path>) -> String {
    let _ = home;
    rule.words()
}

/// The exact rule an answer will create, with where it applies (the approval box's extra line).
pub fn rule_line(rule: &Rule, home: Option<&Path>) -> String {
    rule.line(home)
}

// ---------------------------------------------------------------------------- the overlay

/// Title, lines and the index of the selected rule's line.
pub fn overlay_lines(
    view: &PermView,
    inner_w: usize,
    theme: &Theme,
) -> (String, Vec<Line<'static>>, Option<usize>) {
    let dim = theme.dim();
    let w = inner_w.max(20);
    let mut out: Vec<Line<'static>> = Vec::new();
    if let Some(log) = &view.log {
        if log.is_empty() {
            out.push(Line::from(Span::styled("(the audit log is empty)", dim)));
        }
        for r in log {
            out.push(Line::from(vec![
                Span::styled(format!("{} ", r.time), dim),
                Span::raw(format!("{:<8}{:<9}", r.kind, r.decision)),
                Span::styled(format!("{}  ", r.decided_by), dim),
                Span::raw(r.target.clone()),
            ]));
        }
        return (" Permissions · audit log ".to_string(), out, None);
    }
    let d = &view.data;
    let mode_style = match d.status.mode {
        Mode::Dangerzone => theme.error().patch(theme.bold()),
        Mode::Readonly => theme.warn(),
        Mode::Auto => theme.bold(),
    };
    out.push(Line::from(vec![
        Span::styled("mode  ", dim),
        Span::styled(d.mode_text.clone(), mode_style),
    ]));
    let sandbox = if d.status.no_sandbox {
        "no sandbox on this machine: every command asks"
    } else if d.status.mode == Mode::Dangerzone {
        "commands run unconfined"
    } else {
        "commands run confined (the sandbox is the boundary)"
    };
    out.push(Line::from(Span::styled(
        format!("      {} {} {sandbox}", d.workspace, theme.glyphs.sep),
        dim,
    )));
    if let Some(buf) = &view.field {
        out.push(Line::default());
        let what = view.draft.action.map_or("rule", Action::as_str);
        let verb = if view.draft.edit.is_some() {
            "edit"
        } else {
            "new"
        };
        out.push(Line::from(vec![
            Span::styled(format!("{verb} {what} rule · match: "), theme.warn()),
            Span::raw(buf.text().to_string()),
            Span::styled("▏", dim),
        ]));
        out.push(Line::from(Span::styled(
            "      enter continues · esc cancels",
            dim,
        )));
    }
    let mut sel_line = None;
    let bar = theme.glyphs.bar == "|";
    if !d.folders.is_empty() {
        out.push(Line::default());
        out.push(Line::from(Span::styled(
            "Opened folders (the agent works within these as well; x closes, m changes the mode)",
            theme.bold(),
        )));
        for (i, f) in d.folders.iter().enumerate() {
            let selected = i == view.selected;
            if selected {
                sel_line = Some(out.len());
            }
            let marker = match (selected, bar) {
                (true, true) => ">",
                (true, false) => "▸",
                _ => " ",
            };
            let style = if selected {
                theme.highlight()
            } else {
                ratatui::style::Style::new()
            };
            out.push(Line::from(vec![
                Span::styled(format!("   {marker} "), dim),
                Span::styled(f.shown.clone(), style),
                Span::styled(format!("  {} · {}", f.mode, f.source_text()), dim),
            ]));
        }
    }
    out.push(Line::default());
    out.push(Line::from(Span::styled("Rules", theme.bold())));
    if d.rules.is_empty() {
        out.push(Line::from(Span::styled(
            "  none: the mode decides everything (a adds one)",
            dim,
        )));
    }
    let mut last: Option<RuleGroup> = None;
    for (i, r) in d.rules.iter().enumerate() {
        if last != Some(r.group) {
            last = Some(r.group);
            let name = match r.group {
                RuleGroup::ThisFolder => format!("this folder ({})", d.workspace),
                RuleGroup::System => "system".to_string(),
                RuleGroup::OtherFolder => "other folders".to_string(),
            };
            out.push(Line::from(Span::styled(format!("  {name}"), dim)));
        }
        let selected = i + d.folders.len() == view.selected;
        if selected {
            sel_line = Some(out.len());
        }
        let marker = if selected { "▸" } else { " " };
        let marker = if theme.glyphs.bar == "|" {
            if selected { ">" } else { " " }
        } else {
            marker
        };
        let style = if selected {
            theme.highlight()
        } else {
            ratatui::style::Style::new()
        };
        let text = if r.group == RuleGroup::OtherFolder {
            format!(
                "{} · in {}",
                r.text,
                r.rule.folder.clone().unwrap_or_default()
            )
        } else {
            r.text.clone()
        };
        for (n, piece) in wrap_plain(&text, w.saturating_sub(10))
            .into_iter()
            .enumerate()
        {
            let head = if n == 0 {
                format!("   {marker} {:>2}  ", r.index + 1)
            } else {
                " ".repeat(9)
            };
            out.push(Line::from(vec![
                Span::styled(head, dim),
                Span::styled(piece, style),
            ]));
        }
    }
    out.push(Line::default());
    out.push(Line::from(Span::styled(
        "Last decisions (newest first, what decided each)",
        theme.bold(),
    )));
    if d.decisions.is_empty() {
        out.push(Line::from(Span::styled("  none yet", dim)));
    }
    for r in &d.decisions {
        let target_w = w
            .saturating_sub(text_width(&r.time) + 1 + 7 + 10 + 2)
            .max(10);
        let head = format!("  {} {:<7}{:<10}", r.time, r.kind, r.decision);
        let mut spans = vec![Span::styled(head, dim)];
        let decided = format!("{} · ", r.decided_by);
        let room = target_w.saturating_sub(text_width(&r.target));
        if text_width(&decided) <= room {
            spans.push(Span::styled(decided, dim));
            spans.push(Span::raw(r.target.clone()));
            out.push(Line::from(spans));
        } else {
            // Long: the target first, then what decided it on the next line.
            spans.push(Span::raw(truncate(&r.target, target_w, theme)));
            out.push(Line::from(spans));
            out.push(Line::from(Span::styled(
                format!(
                    "      {}",
                    truncate(&r.decided_by, w.saturating_sub(8), theme)
                ),
                dim,
            )));
        }
    }
    (" Permissions ".to_string(), out, sel_line)
}

fn truncate(s: &str, w: usize, theme: &Theme) -> String {
    if text_width(s) <= w {
        return s.to_string();
    }
    let mut out: String = s.chars().take(w.saturating_sub(1)).collect();
    out.push_str(theme.glyphs.ellipsis);
    out
}
