//! The transcript model: items, folds, selection, a wrap cache, search matches and the rules
//! that turn live events into items.
//!
//! The commit rules mirror the daemon's (`LiveStreamTracker` in `agd-runtime`), so a view built
//! from events and a view re-hydrated from a snapshot hold the same items:
//!
//! * reasoning is closed when the first answer-text delta arrives (duration = last reasoning
//!   delta - first, by event timestamps);
//! * the partial answer commits as one `Assistant` item at a tool start, a steer, the turn end
//!   or the next user message; `StopBlocked` discards it;
//! * a `Tool` item keeps its position and is updated in place; a tool still running at the turn
//!   end becomes an error "not run";
//! * `TurnEnd` carries the turn's accumulated usage, last model and duration.

use agd_proto::{
    ConversationNodeRef, MAX_TRANSCRIPT_ITEMS, NoticeKind, SequencedTurnEvent, ToolStatus, TranscriptItem,
    TurnEventKind, UsageReport, WorkerActivity,
};
use ratatui::text::Line;

use crate::items;
use crate::theme::Theme;

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Thread(agd_proto::ConversationThread),
    /// Something the daemon put in its transcript.
    Daemon(TranscriptItem),
    /// A notice that only this client knows about (connection lost, tools attached).
    Note { kind: NoticeKind, text: String },
    /// Multi-line output of a local command; not part of the conversation.
    Local(Vec<String>),
}

#[derive(Debug, Clone)]
struct RenderCache {
    focus_child: Option<ChildNode>,
    children: Vec<ChildRows>,
    part: PromptPart,
    width: usize,
    version: u64,
    expanded: bool,
    detailed: bool,
    selected_workflow: bool,
    lines: Vec<Line<'static>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttachedQuestion {
    pending: agd_proto::PendingQuestion,
    parent: Option<ChildNode>,
}

#[derive(Debug, Clone)]
pub struct Entry {
    questions: Vec<AttachedQuestion>,
    local_parent: Option<(usize, Option<ChildNode>)>,
    pub(crate) overview_thread: Option<String>,
    preview_active: bool,
    pub(crate) collapsed: bool,
    collapsed_children: std::collections::HashSet<ChildNode>,
    pub item: Item,
    version: u64,
    pub expanded: bool,
    cache: Option<RenderCache>,
    workers: Vec<WorkerActivity>,
    tasks: Vec<agd_proto::TaskActivity>,
    linked_launcher: bool,
}

impl Entry {
    fn new(item: Item, version: u64) -> Self {
        let expanded = false;
        Self {
            questions: Vec::new(),
            local_parent: None,
            overview_thread: None,
            preview_active: false,
            collapsed: false,
            collapsed_children: Default::default(),
            item,
            version,
            expanded,
            cache: None,
            workers: Vec::new(),
            tasks: Vec::new(),
            linked_launcher: false,
        }
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// Rendered lines at `width`, from the cache while the width, the item version and the
    /// fold state are unchanged.
    pub fn lines(&mut self, width: usize, theme: &Theme) -> &[Line<'static>] {
        self.display_lines(width, theme, true, false, PromptPart::default(), None)
    }

    fn display_lines(
        &mut self,
        width: usize,
        theme: &Theme,
        detailed: bool,
        selected: bool,
        part: PromptPart,
        focus_child: Option<&ChildNode>,
    ) -> &[Line<'static>] {
        let width = width.saturating_sub(part.indent);
        let selected_workflow = (selected || focus_child.is_some()) && !self.workers.is_empty();
        let stale = self.cache.as_ref().is_none_or(|c| {
            c.focus_child.as_ref() != focus_child
                || c.part != part
                || c.width != width
                || c.version != self.version
                || c.expanded != self.expanded
                || c.detailed != detailed
                || c.selected_workflow != selected_workflow
        });
        if stale {
            let mut lines = match &self.item {
                _ if focus_child.is_some() => Vec::new(),
                Item::Thread(thread) => items::thread_lines(thread, self.expanded, width, theme),
                Item::Daemon(TranscriptItem::User {
                    text,
                    source,
                    queue_mode,
                    ..
                }) if part.label.is_some() => items::labeled_user_lines(
                    text,
                    source,
                    *queue_mode,
                    width,
                    theme,
                    part.label.unwrap(),
                ),
                Item::Daemon(TranscriptItem::Tool { .. })
                    if !detailed && (!self.tasks.is_empty() || !self.workers.is_empty() || !self.questions.is_empty()) =>
                {
                    Vec::new()
                }
                Item::Daemon(TranscriptItem::Tool {
                    name,
                    summary: Some(s),
                    status,
                    ..
                }) if !detailed && matches!(name.as_str(), "subagent_spawn" | "swarm_run") => {
                    items::worker_snippet(s, *status, width, theme)
                }
                Item::Daemon(TranscriptItem::Tool {
                    summary: Some(s), ..
                }) if !detailed => items::notice_lines(
                    NoticeKind::Info,
                    items::operation_finding(s).unwrap_or(s),
                    width,
                    theme,
                ),
                Item::Daemon(item) => items::item_lines(item, self.expanded, width, theme),
                Item::Note { kind, text } => items::notice_lines(*kind, text, width, theme),
                Item::Local(lines) => items::local_lines(lines, self.expanded, width, theme),
            };
            if part.focus_root && focus_child.is_none() {
                remove_pinned_line(&mut lines);
            }
            let (mut lines, mut children) = if (self.workers.is_empty() && self.tasks.is_empty())
                || (!detailed && self.collapsed && !part.focus_root)
            {
                (lines, Vec::new())
            } else {
                let raw = std::collections::HashSet::new();
                let folds = if detailed {
                    &raw
                } else {
                    &self.collapsed_children
                };
                items::task_footer(
                    lines,
                    &self.tasks,
                    &self.workers,
                    selected_workflow,
                    focus_child,
                    folds,
                    width,
                    theme,
                )
            };
            if !self.questions.is_empty() && (!self.collapsed || detailed || part.focus_root) {
                if part.focus_root && lines.is_empty() { lines.push(Line::default()); }
                self.append_question_cards(&mut lines, &mut children, part.focus_root, focus_child, detailed, width, theme);
            }
            // The pinned header remains a keyboard stop even when it occupies no body rows.
            if part.focus_root && lines.is_empty() {
                lines.push(Line::default());
            }
            if self.collapsed && !detailed && !part.focus_root {
                if lines.is_empty() {
                    lines.push(Line::from("[+] Tasks"));
                }
                if let Some(cap) = lines.last_mut().filter(|l| items::is_frame_cap(l))
                    && width >= 15
                {
                    let border = theme.glyphs.border;
                    cap.spans[0].content = format!(
                        "{}{} collapsed {}{}",
                        border.bottom_left,
                        border.horizontal_bottom,
                        border.horizontal_bottom.repeat(width - 14),
                        border.bottom_right
                    )
                    .into();
                }
            }
            self.cache = Some(RenderCache {
                focus_child: focus_child.cloned(),
                children,
                part,
                selected_workflow,
                width,
                version: self.version,
                expanded: self.expanded,
                detailed,
                lines: indent_lines(lines, part.indent),
            });
        }
        &self.cache.as_ref().expect("filled above").lines
    }

    /// The selected worker or task, followed by its containing tasks.
    pub(crate) fn child_path(&self, child: &ChildNode) -> Vec<ChildNode> {
        let mut path = vec![child.clone()];
        if let ChildNode::Question(id) = child && let Some(parent) = self.questions.iter()
            .find(|a| a.pending.id == *id).and_then(|a| a.parent.as_ref()) {
            path.push(parent.clone());
        }
        while let Some(ChildNode::Task(id)) = path.last() {
            let Some(parent) = self
                .tasks
                .iter()
                .find(|t| t.id == *id)
                .and_then(|t| t.parent_id.as_ref())
            else {
                break;
            };
            let ancestor = ChildNode::Task(parent.clone());
            if path.contains(&ancestor) {
                break;
            }
            path.push(ancestor);
        }
        path
    }

    fn append_question_cards(
        &self,
        lines: &mut Vec<Line<'static>>,
        children: &mut Vec<ChildRows>,
        pinned: bool,
        focus_child: Option<&ChildNode>,
        detailed: bool,
        width: usize,
        theme: &Theme,
    ) {
        for attached in &self.questions {
            let child = ChildNode::Question(attached.pending.id.clone());
            let path = self.child_path(&child);
            if focus_child.is_some_and(|c| !path.contains(c)) {
                continue;
            }
            if !detailed
                && path
                    .iter()
                    .skip(1)
                    .any(|c| Some(c) != focus_child && self.collapsed_children.contains(c))
            {
                continue;
            }
            let direct = attached.parent.as_ref() == focus_child;
            let card = if pinned && direct {
                // F2 and node navigation can select the fixed card above the scrolling pane.
                vec![Line::default()]
            } else {
                let depth = focus_child
                    .and_then(|c| path.iter().position(|node| node == c))
                    .unwrap_or(path.len());
                let indent = (2 * depth).min(width.saturating_sub(12));
                indent_lines(
                    items::question_card(
                        &attached.pending.question,
                        !detailed && self.collapsed_children.contains(&child),
                        width - indent,
                        theme,
                    ),
                    indent,
                )
            };
            let at = if let Some(parent) = attached.parent.as_ref() {
                children
                    .iter()
                    .rfind(|r| r.node == *parent || self.child_path(&r.node).contains(parent))
                    .map_or(lines.len(), |r| r.end)
            } else {
                lines.len()
            };
            for range in children.iter_mut() {
                if range.start >= at {
                    range.start += card.len();
                    range.end += card.len();
                }
            }
            children.push(ChildRows {
                start: at,
                end: at + card.len(),
                node: child,
            });
            lines.splice(at..at, card);
            children.sort_by_key(|r| r.start);
        }
    }

    fn append_task_properties(&self, lines: &mut Vec<String>) {
        for task in &self.tasks {
            lines.push(format!(
                "{} · {}",
                items::task_state(&task.status),
                task.title
            ));
            if let Some(result) = &task.result {
                lines.push(result.clone());
            }
        }
        for worker in &self.workers {
            lines.push(String::new());
            lines.push(format!(
                "Interacted with {} · {}",
                crate::activity::worker_name(worker),
                crate::activity::worker_phase(worker)
            ));
            lines.push(worker.task.clone());
            lines.extend(
                worker
                    .progress
                    .iter()
                    .map(|p| format!("Step {} · {}", p.step, p.detail)),
            );
            if let Some(result) = &worker.latest_result {
                lines.push(format!("Latest result  {result}"));
            }
            if !worker.changed_files.is_empty() {
                lines.push(format!("Files  {}", worker.changed_files.join(", ")));
            }
            if let Some(u) = worker.usage {
                lines.push(format!(
                    "Worker usage  {} input · {} cached · {} output",
                    u.total_prompt_tokens(),
                    u.cached_input_tokens,
                    u.output_tokens
                ));
            }
        }
    }

    pub fn is_tool(&self) -> bool {
        matches!(self.item, Item::Daemon(TranscriptItem::Tool { .. }))
    }

    fn visual_only(&self) -> bool {
        if !self.questions.is_empty() { return false; }
        if let Item::Daemon(TranscriptItem::Tool {
            name,
            status,
            summary,
            ..
        }) = &self.item
        {
            if name == "ask_user" && *status != ToolStatus::Error { return true; }
            if !self.workers.is_empty() || !self.tasks.is_empty() { return false; }
            if self.linked_launcher { return true; }
            if summary.as_deref().and_then(items::operation_finding).is_some() { return false; }
            return *status == ToolStatus::Running
                || summary
                    .as_deref()
                    .is_none_or(|s| s.trim().is_empty() || s.trim() == "{")
                || !matches!(name.as_str(), "subagent_spawn" | "swarm_run");
        }
        matches!(
            self.item,
            Item::Daemon(TranscriptItem::Notice {
                kind: NoticeKind::Rebase,
                ..
            }) | Item::Note {
                kind: NoticeKind::Rebase,
                ..
            }
        )
    }

    fn is_notice(&self) -> bool {
        matches!(
            self.item,
            Item::Daemon(TranscriptItem::Notice { .. }) | Item::Note { .. }
        )
    }

    /// Whether `za` does anything for this item.
    pub fn foldable(&self) -> bool {
        match &self.item {
            Item::Daemon(TranscriptItem::Reasoning { .. } | TranscriptItem::Tool { .. }) => true,
            Item::Local(lines) => lines.len() > items::LOCAL_FOLD_LINES,
            _ => false,
        }
    }

    /// The text `yy` copies and the search looks through.
    pub fn text(&self) -> String {
        match &self.item {
            Item::Thread(thread) => match &thread.task_summary {
                Some(summary) => format!("{}\n{summary}", thread.title),
                None => thread.title.clone(),
            },
            Item::Daemon(t) => match t {
                TranscriptItem::User { text, .. } | TranscriptItem::Assistant { text, .. } => {
                    text.clone()
                }
                TranscriptItem::Reasoning { text, .. } => text.clone(),
                TranscriptItem::Tool {
                    name,
                    args_preview,
                    summary,
                    ..
                } => {
                    let mut s = name.clone();
                    if let Some(a) = args_preview {
                        s.push('(');
                        s.push_str(a);
                        s.push(')');
                    }
                    if let Some(sum) = summary {
                        s.push('\n');
                        s.push_str(sum);
                    }
                    s
                }
                TranscriptItem::Notice { text, .. } => text.clone(),
                TranscriptItem::TurnEnd {
                    outcome,
                    usage,
                    duration_ms,
                    ..
                } => items::turn_summary(outcome, usage, *duration_ms, "-"),
            },
            Item::Note { text, .. } => text.clone(),
            Item::Local(lines) => lines.join("\n"),
        }
    }
}

/// Partial output of the turn in progress and the turn's accumulators.
#[derive(Debug, Clone, Default)]
pub struct Live {
    pub text: String,
    pub reasoning: String,
    reasoning_first_ms: u64,
    reasoning_last_ms: u64,
    turn_started_ms: Option<u64>,
    usage: UsageReport,
    model: String,
}

#[derive(Debug, Clone, Default)]
struct LiveCache {
    part: PromptPart,
    width: usize,
    text_len: usize,
    reasoning_len: usize,
    lines: Vec<Line<'static>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct PromptPart {
    focus_root: bool,
    hidden: bool,
    pub(crate) parent: Option<usize>,
    pub(crate) indent: usize,
    label: Option<&'static str>,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(crate) enum ChildNode {
    Question(String),
    Task(String),
    Worker(String),
}

#[derive(Clone, Debug)]
pub(crate) struct ChildRows {
    pub start: usize,
    pub end: usize,
    pub node: ChildNode,
}

/// The first body line is rendered separately at the top of a focused view.
fn remove_pinned_line(lines: &mut Vec<Line<'static>>) {
    if let Some(first) = lines.iter().position(|line| !items::is_frame_cap(line)) {
        lines.remove(first);
    }
    if lines.iter().all(items::is_frame_cap) {
        lines.clear();
    }
}

pub(crate) fn indent_lines(mut lines: Vec<Line<'static>>, indent: usize) -> Vec<Line<'static>> {
    if indent > 0 {
        let padding = " ".repeat(indent);
        for line in &mut lines {
            if let Some(first) = line.spans.first_mut() {
                first.content = format!("{padding}{}", first.content).into();
            } else {
                line.spans
                    .push(crate::rowmark::gutter(ratatui::text::Span::raw(
                        padding.clone(),
                    )));
            }
        }
    }
    lines
}

/// A run of rows from one source entry. A reply can interrupt its parent's task footer.
#[derive(Clone, Debug)]
pub(crate) struct RowRun {
    pub(crate) slot: usize,
    pub(crate) start: usize,
    body_end: usize,
    end: usize,
    pub(crate) offset: usize,
    text_offset: usize,
}

#[derive(Default)]
struct EntryShape {
    height: usize,
    caps: Vec<usize>,
    children: Vec<ChildRows>,
}

/// Where every entry starts, in lines from the top of the transcript.
#[derive(Debug, Clone, Default)]
pub struct Layout {
    pub(crate) runs: Vec<RowRun>,
    pub(crate) focus: Option<(usize, Option<ChildNode>)>,
    pub(crate) children: Vec<ChildRows>,
    pub(crate) parts: Vec<PromptPart>,
    /// Screen rows occupied by the horizontal borders, in display order.
    pub frame_rows: Vec<usize>,
    pub show_details: bool,
    pub starts: Vec<usize>,
    pub total: usize,
    pub live_start: usize,
}

/// A position in the transcript that survives new output, folds and resizes: the item it is
/// in, how many rows below the item's first row, and the character column. `epoch` is the
/// number of items dropped from the front when it was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Anchor {
    /// Index of the item, or the item count for the live tail and pending prompts.
    pub slot: usize,
    pub off: usize,
    pub col: usize,
    pub epoch: usize,
}

impl Layout {
    pub(crate) fn child_at(&self, row: usize) -> Option<&ChildNode> {
        let last = self
            .children
            .partition_point(|c| c.start <= row)
            .checked_sub(1)?;
        let child = &self.children[last];
        (row < child.end).then_some(&child.node)
    }

    pub(crate) fn child_start(&self, child: &ChildNode, slot: usize) -> Option<usize> {
        self.children
            .iter()
            .find(|c| &c.node == child && self.run_at(c.start).is_some_and(|r| r.slot == slot))
            .map(|c| c.start)
    }

    pub(crate) fn run_at(&self, row: usize) -> Option<&RowRun> {
        if row >= self.total {
            return None;
        }
        self.runs.get(self.runs.partition_point(|r| r.end <= row))
    }

    pub(crate) fn live_row(&self, row: usize) -> bool {
        self.run_at(row)
            .is_some_and(|r| r.slot + 1 == self.parts.len() && row < r.body_end)
    }

    pub(crate) fn navigation_starts(&self) -> impl Iterator<Item = usize> + '_ {
        self.runs
            .iter()
            .filter(|r| r.offset == 0 && r.start < r.body_end)
            .map(|r| r.start)
    }

    pub(crate) fn follow_row(&self, total: usize) -> usize {
        if total > self.total {
            return total.saturating_sub(1);
        }
        self.runs
            .iter()
            .max_by_key(|r| (r.slot, r.offset))
            .map_or(total.saturating_sub(1), |r| r.body_end.saturating_sub(1))
    }

    pub fn text_row(&self, screen: usize) -> usize {
        screen - self.frame_rows.partition_point(|&r| r < screen)
    }

    pub fn screen_row(&self, text: usize) -> usize {
        // Each earlier border shifts this text row down one screen row.
        let mut lo = 0;
        let mut hi = self.frame_rows.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.frame_rows[mid] - mid <= text {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        text + lo
    }

    pub fn into_text_layout(mut self) -> Self {
        for child in &mut self.children {
            child.start -= self.frame_rows.partition_point(|r| *r < child.start);
            child.end -= self.frame_rows.partition_point(|r| *r < child.end);
        }
        for run in &mut self.runs {
            for at in [&mut run.start, &mut run.body_end, &mut run.end] {
                *at -= self.frame_rows.partition_point(|&r| r < *at);
            }
            run.offset = run.text_offset;
        }
        self.total = self.text_row(self.total);
        self.live_start = self.text_row(self.live_start);
        for start in &mut self.starts {
            *start -= self.frame_rows.partition_point(|r| r < start);
        }
        self
    }

    /// Columns are anchored relative to the node so switching to the raw Visual view
    /// preserves the character under the cursor.
    pub(crate) fn screen_col(&self, anchor: Anchor, dropped: usize) -> usize {
        let slot = anchor
            .slot
            .saturating_sub(dropped.saturating_sub(anchor.epoch));
        anchor.col + self.parts.get(slot).map_or(0, |part| part.indent)
    }

    /// The anchor of row `row` (`items` entries, `dropped` items ever dropped from the front).
    pub fn anchor_of(&self, row: usize, col: usize, items: usize, dropped: usize) -> Anchor {
        let (slot, off) = if let Some(run) = self.run_at(row) {
            (run.slot, run.offset + row - run.start)
        } else {
            let tail_len = self
                .runs
                .iter()
                .rev()
                .find(|r| r.slot == items)
                .map_or(0, |r| r.offset + r.end - r.start);
            (items, tail_len + row.saturating_sub(self.total))
        };
        Anchor {
            slot,
            off,
            col: col.saturating_sub(self.parts.get(slot).map_or(0, |p| p.indent)),
            epoch: dropped,
        }
    }

    pub fn row_of(&self, a: Anchor, items: usize, dropped: usize, total: usize) -> usize {
        let last = total.saturating_sub(1);
        let Some(slot) = a.slot.checked_sub(dropped.saturating_sub(a.epoch)) else {
            return 0;
        };
        let slot = slot.min(items);
        let first = self.starts.get(slot).copied().unwrap_or(self.live_start);
        if let Some(run) = self.run_at(first)
            && run.slot == slot
            && a.off < run.body_end - run.start
        {
            return (first + a.off).min(last);
        }
        let mut last_run = None;
        for run in self.runs.iter().filter(|run| run.slot == slot) {
            if (run.offset..run.offset + run.body_end - run.start).contains(&a.off) {
                return (run.start + a.off - run.offset).min(last);
            }
            last_run = Some(run);
        }
        if let Some(run) = last_run {
            let off = a.off.saturating_sub(run.offset);
            if slot == items && off >= run.end - run.start {
                return (self.total + off - (run.end - run.start)).min(last);
            }
            return (run.start + off).min(run.end.saturating_sub(1)).min(last);
        }
        if slot == items {
            (self.total + a.off).min(last)
        } else {
            self.starts.get(slot).copied().unwrap_or(0).min(last)
        }
    }
}

/// Where Ctrl-L cleared the view: the boundary `line` lines below the start of entry `item`
/// (`item == entries.len()` means "at the end", where the next item will land). Lines above the
/// boundary are scrolled off; nothing is deleted. `width` is the wrap width `line` was measured
/// at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearAnchor {
    pub item: usize,
    pub line: usize,
    pub width: usize,
}

#[derive(Debug, Clone, Default)]
pub struct Transcript {
    pub(crate) selected_child: Option<ChildNode>,
    pub entries: Vec<Entry>,
    /// The clear point, if the view was cleared.
    pub clear: Option<ClearAnchor>,
    next_version: u64,
    /// Items ever dropped from the front (the item cap): anchors use it to stay on their item.
    pub dropped: usize,
    pub live: Live,
    live_cache: Option<LiveCache>,
    pub selected: Option<usize>,
}

impl Transcript {
    pub(crate) fn child_active(&self, slot: usize, node: &ChildNode) -> bool {
        self.entries.get(slot).is_some_and(|e| match node {
            ChildNode::Question(_) => true,
            ChildNode::Task(id) => e.tasks.iter().any(|t| t.id == *id && t.status == "in_progress"),
            ChildNode::Worker(id) => e.workers.iter().any(|w| (w.run_id == *id || w.run_id.is_empty() && w.id == *id) && w.outcome.is_none()),
        })
    }

    pub(crate) fn selected_properties(&self) -> Option<Vec<String>> {
        let slot = self.selected?;
        let entry = self.entries.get(slot)?;
        match self.selected_child.as_ref() {
            Some(ChildNode::Question(id)) => {
                let question = self.question_for_node(slot, self.selected_child.as_ref())?;
                Some(vec!["Pending question".into(), question.question.clone(), format!("ID  {id}"), "F2 to answer".into()])
            }
            Some(ChildNode::Task(id)) => {
                let task = entry.tasks.iter().find(|t| t.id == *id)?;
                let mut lines = vec![
                    "Task".into(),
                    task.title.clone(),
                    format!("Status  {}", items::task_state(&task.status)),
                    format!("ID  {id}"),
                ];
                if let Some(parent) = &task.parent_id {
                    lines.push(format!("Parent  {parent}"));
                }
                if let Some(result) = &task.result {
                    lines.push(format!("Result  {result}"));
                }
                Some(lines)
            }
            Some(ChildNode::Worker(id)) => {
                let worker = entry
                    .workers
                    .iter()
                    .find(|w| w.run_id == *id || w.run_id.is_empty() && w.id == *id)?;
                let mut lines = vec![
                    format!("Worker  {}", crate::activity::worker_name(worker)),
                    worker.task.clone(),
                    format!("Status  {}", crate::activity::worker_phase(worker)),
                ];
                if let Some(result) = &worker.latest_result {
                    lines.push(format!("Result  {result}"));
                }
                if !worker.changed_files.is_empty() {
                    lines.push(format!("Files  {}", worker.changed_files.join(", ")));
                }
                if let Some(u) = worker.usage {
                    lines.push(format!(
                        "Tokens  {} input · {} output",
                        u.total_prompt_tokens(),
                        u.output_tokens
                    ));
                }
                lines.extend(
                    worker
                        .progress
                        .iter()
                        .map(|p| format!("Step {} · {}", p.step, p.detail)),
                );
                Some(lines)
            }
            None => self.node_properties(slot),
        }
    }

    pub(crate) fn toggle_branch(&mut self, slot: usize, child: Option<&ChildNode>, layout: &Layout) {
        let has_replies = child.and_then(|node| self.node_ref(slot, Some(node))).is_some_and(|target|
            self.entries.iter().zip(&layout.parts).any(|(e, part)| part.parent == Some(slot)
                && matches!(&e.item, Item::Daemon(TranscriptItem::User { reply_to: Some(address), .. }) if *address == target)));
        let Some(entry) = self.entries.get_mut(slot) else {
            return;
        };
        match child {
            Some(ChildNode::Task(id))
                if !has_replies
                    && !entry.questions.iter().any(|q| q.parent.as_ref() == child)
                    && !entry.tasks.iter().any(|t| {
                        (t.id == *id && t.result.is_some()) || t.parent_id.as_ref() == Some(id)
                    }) =>
            {
                return;
            }
            Some(child) => {
                if !entry.collapsed_children.remove(child) {
                    entry.collapsed_children.insert(child.clone());
                }
            }
            None if !entry.questions.is_empty() || !entry.tasks.is_empty()
                || !entry.workers.is_empty()
                || layout.parts.iter().any(|p| p.parent == Some(slot)) =>
            {
                entry.collapsed = !entry.collapsed;
            }
            None => return,
        }
        entry.cache = None;
    }
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.live.text.is_empty() && self.live.reasoning.is_empty()
    }

    fn bump(&mut self) -> u64 {
        self.next_version += 1;
        self.next_version
    }

    pub fn push(&mut self, item: Item) {
        self.push_to(item, None);
    }

    pub(crate) fn push_to(&mut self, item: Item, parent: Option<&(usize, Option<ChildNode>)>) {
        let version = self.bump();
        let mut entry = Entry::new(item, version);
        entry.local_parent = parent.filter(|(slot, _)| *slot < self.entries.len())
            .map(|(slot, child)| (self.dropped + slot, child.clone()));
        self.entries.push(entry);
        if self.entries.len() > MAX_TRANSCRIPT_ITEMS {
            let excess = self.entries.len() - MAX_TRANSCRIPT_ITEMS;
            self.entries.drain(..excess);
            self.dropped += excess;
            self.selected = self.selected.and_then(|s| s.checked_sub(excess));
            // The item the clear point hangs on was dropped: back to the ordinary view.
            self.clear = self.clear.and_then(|a| {
                a.item
                    .checked_sub(excess)
                    .map(|item| ClearAnchor { item, ..a })
            });
        }
    }

    pub fn push_note(&mut self, kind: NoticeKind, text: impl Into<String>) {
        self.push(Item::Note {
            kind,
            text: text.into(),
        });
    }

    pub fn push_local(&mut self, lines: Vec<String>) {
        self.push(Item::Local(lines));
    }

    pub(crate) fn thread_slot(&self, id: &str) -> Option<usize> {
        self.entries.iter().position(|e| matches!(&e.item, Item::Thread(t) if t.id == id))
    }

    pub(crate) fn entry_active(&self, index: usize, active_prompt: Option<usize>) -> bool {
        let Some(entry) = self.entries.get(index) else { return true };
        entry.preview_active || active_prompt == Some(index)
            || entry.tasks.iter().any(|t| t.status == "in_progress")
            || entry.workers.iter().any(|w| w.outcome.is_none())
            || matches!(&entry.item, Item::Thread(t) if t.running)
            || matches!(&entry.item, Item::Daemon(TranscriptItem::Tool { status: agd_proto::ToolStatus::Running, .. }))
    }

    pub(crate) fn active_prompt(&self) -> Option<usize> {
        self.entries.iter().enumerate().rev().take_while(|(_, e)| !matches!(e.item, Item::Daemon(TranscriptItem::TurnEnd { .. })))
            .find_map(|(i, e)| matches!(e.item, Item::Daemon(TranscriptItem::User { .. })).then_some(i))
    }

    pub(crate) fn set_thread_nodes(
        &mut self,
        threads: &[agd_proto::ConversationThread],
        previews: &std::collections::HashMap<String, agd_proto::StreamSnapshotData>,
    ) {
        // Indices shift as earlier threads grow. Keep selection and folds relative to each thread.
        let mut old_groups: std::collections::HashMap<String, Vec<Entry>> = Default::default();
        let mut notices = Vec::new();
        let mut selected = None;
        for (i, entry) in std::mem::take(&mut self.entries).into_iter().enumerate() {
            let id = match &entry.item {
                Item::Thread(t) => Some(&t.id),
                _ => entry.overview_thread.as_ref(),
            };
            if let Some(id) = id {
                let group = old_groups.entry(id.clone()).or_default();
                if self.selected == Some(i) { selected = Some((Some(id.clone()), group.len())); }
                group.push(entry);
            } else {
                if self.selected == Some(i) { selected = Some((None, notices.len())); }
                notices.push(entry);
            }
        }
        self.selected = None;
        for thread in threads {
            let start = self.entries.len();
            let mut root = thread.clone();
            let mut projected = Transcript::new();
            let mut opening_questions = Vec::new();
            if let Some(snap) = previews.get(&thread.id) {
                projected.load_snapshot(&snap.transcript, None, None);
                if let Some(text) = snap.partial_text.as_ref().filter(|s| !s.is_empty()) {
                    let node = projected.next_response_ref();
                    projected.push(Item::Daemon(TranscriptItem::Assistant { text: text.clone(), node }));
                    projected.entries.last_mut().unwrap().preview_active = true;
                }
                projected.sync_activity(&snap.status.worker_activity, &snap.status.recent_workers, &snap.status.tasks);
                projected.sync_questions(&snap.status.pending_questions);
                if thread.running && let Some(prompt) = projected.active_prompt() {
                    projected.entries[prompt].preview_active = true;
                }
                // The opening prompt is already represented by the overview card.
                if let Some(Entry { item: Item::Daemon(TranscriptItem::User { text, .. }), .. }) = projected.entries.first() {
                    root.title = text.clone();
                    opening_questions = projected.entries.remove(0).questions;
                }
            }
            let version = self.bump();
            let mut card = Entry::new(Item::Thread(root), version);
            card.expanded = previews.contains_key(&thread.id);
            card.questions = opening_questions;
            self.entries.push(card);
            for mut entry in projected.entries {
                entry.overview_thread = Some(thread.id.clone());
                self.entries.push(entry);
            }
            if let Some(old) = old_groups.get(&thread.id) {
                for (entry, prior) in self.entries[start..].iter_mut().zip(old) {
                    if entry.item == prior.item {
                        entry.collapsed = prior.collapsed;
                        entry.collapsed_children.clone_from(&prior.collapsed_children);
                    }
                }
            }
            if let Some((Some(id), off)) = &selected && id == &thread.id {
                self.selected = Some((start + off).min(self.entries.len()-1));
            }
        }
        if let Some((None, off)) = selected { self.selected = Some(self.entries.len() + off); }
        self.entries.append(&mut notices);
    }

    /// Replace everything with the daemon's items and its partial output.
    pub fn load_snapshot(
        &mut self,
        items: &[TranscriptItem],
        partial_text: Option<&str>,
        partial_reasoning: Option<&str>,
    ) {
        let clear = self.clear;
        self.reset();
        let from = items.len().saturating_sub(MAX_TRANSCRIPT_ITEMS);
        for item in &items[from..] {
            self.push(Item::Daemon(item.clone()));
        }
        self.live.text = partial_text.unwrap_or_default().to_string();
        self.live.reasoning = partial_reasoning.unwrap_or_default().to_string();
        // Keep the clear point while the item it hangs on (or the end) is still there.
        self.clear = clear.filter(|a| a.item <= self.entries.len());
    }

    /// Fallback for a daemon without `transcript.v1`: the pre-rendered lines as plain notices.
    pub fn load_lines(&mut self, lines: &[String], provisional: &str) {
        self.reset();
        for line in lines {
            self.push_note(NoticeKind::Info, line.clone());
        }
        self.live.text = provisional.to_string();
    }

    /// Clear the view (Ctrl-L): the boundary goes to the current end of the transcript, so the
    /// next output starts at the top of the area.
    pub fn clear_view(&mut self) {
        if self.is_empty() {
            return;
        }
        let (width, line) = match &self.live_cache {
            Some(c) if !self.live.text.is_empty() || !self.live.reasoning.is_empty() => {
                (c.width + c.part.indent, c.lines.len())
            }
            _ => (0, 0),
        };
        self.clear = Some(ClearAnchor {
            item: self.entries.len(),
            line,
            width,
        });
    }

    /// The clear point as a line in `layout`, re-attached to the same item boundary when the
    /// wrap width changed. `None` when the view was not cleared.
    pub fn clear_pos(&mut self, layout: &Layout, width: usize) -> Option<usize> {
        let mut a = self.clear?;
        let n = self.entries.len();
        let base = layout
            .starts
            .get(a.item)
            .copied()
            .unwrap_or(layout.live_start);
        if a.width != width && a.line > 0 {
            // Re-wrapping changed what an offset means: the boundary stays at the end of what
            // existed at the item, not at a raw line number.
            let end = if a.item < n {
                layout
                    .runs
                    .iter()
                    .rfind(|r| r.slot == a.item)
                    .map_or(base, |r| r.end)
            } else {
                layout.total
            };
            a.line = end.saturating_sub(base);
        }
        a.width = width;
        self.clear = Some(a);
        Some((base + a.line).min(layout.total))
    }

    fn reset(&mut self) {
        self.entries.clear();
        self.live = Live::default();
        self.live_cache = None;
        self.selected_child = None;
        self.selected = None;
        self.clear = None;
    }

    /// The daemon's items as this view holds them (for comparing with a snapshot).
    pub fn daemon_items(&self) -> Vec<TranscriptItem> {
        self.entries
            .iter()
            .filter_map(|e| match &e.item {
                Item::Daemon(i) => Some(i.clone()),
                _ => None,
            })
            .collect()
    }

    fn push_daemon(&mut self, item: TranscriptItem) {
        self.push(Item::Daemon(item));
    }

    fn commit_reasoning(&mut self) {
        if self.live.reasoning.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.live.reasoning);
        let duration_ms = self
            .live
            .reasoning_last_ms
            .saturating_sub(self.live.reasoning_first_ms);
        self.push_daemon(TranscriptItem::Reasoning { text, duration_ms });
    }

    fn flush_provisional(&mut self) {
        self.live_cache = None;
        self.commit_reasoning();
        if self.live.text.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.live.text);
        let node = self.next_response_ref();
        self.push_daemon(TranscriptItem::Assistant { text, node });
    }

    fn notice(&mut self, kind: NoticeKind, text: String) {
        self.push_daemon(TranscriptItem::Notice { kind, text });
    }

    /// Apply one event. Returns whether anything visible may have changed.
    pub fn apply_event(&mut self, ev: &SequencedTurnEvent) -> bool {
        let ts = ev.timestamp_ms;
        match &ev.kind {
            TurnEventKind::TurnStarted { .. } => {
                self.live.turn_started_ms.get_or_insert(ts);
            }
            TurnEventKind::UserMessage {
                node_id,
                reply_to,
                text,
                source,
                queue_mode,
            } => {
                self.live.turn_started_ms = Some(ts);
                self.live.usage = UsageReport::default();
                self.live.model.clear();
                self.flush_provisional();
                self.push_daemon(TranscriptItem::User {
                    node_id: node_id.clone(),
                    reply_to: reply_to.clone(),
                    text: text.clone(),
                    source: source.clone(),
                    queue_mode: *queue_mode,
                    ts_ms: ts,
                });
            }
            TurnEventKind::ReasoningDelta { text } => {
                if self.live.reasoning.is_empty() {
                    self.live.reasoning_first_ms = ts;
                }
                self.live.reasoning_last_ms = ts;
                self.live.reasoning.push_str(text);
            }
            TurnEventKind::Usage { model, usage } => {
                self.live.usage.accumulate(usage);
                self.live.model = model.clone();
            }
            TurnEventKind::ModelChanged { model } => {
                self.notice(
                    NoticeKind::ModelChanged,
                    format!("model changed to {model}"),
                );
            }
            TurnEventKind::RebasePerformed { trigger } => {
                self.notice(NoticeKind::Rebase, format!("context rebased ({trigger})"));
            }
            TurnEventKind::TextDelta { text } => {
                self.commit_reasoning();
                self.live.text.push_str(text);
            }
            TurnEventKind::ToolCallStarted {
                follows_response,
                tool_call_id,
                tool_name,
                args_preview,
            } => {
                self.flush_provisional();
                self.push_daemon(TranscriptItem::Tool {
                    follows_response: *follows_response,
                    tool_call_id: tool_call_id.clone(),
                    name: tool_name.clone(),
                    args_preview: args_preview.clone(),
                    status: ToolStatus::Running,
                    summary: None,
                });
            }
            TurnEventKind::ToolCallFinished {
                tool_call_id,
                is_error,
                summary,
            } => {
                let v = self.bump();
                let found = self.entries.iter_mut().rev().find(|e| {
                    matches!(&e.item, Item::Daemon(TranscriptItem::Tool { tool_call_id: id, .. }) if id == tool_call_id)
                });
                if let Some(entry) = found
                    && let Item::Daemon(TranscriptItem::Tool {
                        status, summary: s, ..
                    }) = &mut entry.item
                {
                    *status = if *is_error {
                        ToolStatus::Error
                    } else {
                        ToolStatus::Ok
                    };
                    *s = summary.clone();
                    entry.version = v;
                }
            }
            TurnEventKind::StopBlocked { reason, .. } => {
                self.live_cache = None;
                self.live.text.clear();
                self.commit_reasoning();
                self.notice(NoticeKind::StopBlocked, format!("stop blocked: {reason}"));
            }
            TurnEventKind::SteerInjected { message } => {
                self.flush_provisional();
                self.notice(NoticeKind::Steer, message.clone());
            }
            TurnEventKind::AttentionUpdate { summary, .. } => {
                self.notice(NoticeKind::Attention, summary.clone());
            }
            TurnEventKind::TurnFinished { outcome } => {
                self.flush_provisional();
                let v = self.bump();
                for entry in self.entries.iter_mut().rev() {
                    if let Item::Daemon(TranscriptItem::Tool {
                        status, summary, ..
                    }) = &mut entry.item
                        && *status == ToolStatus::Running
                    {
                        *status = ToolStatus::Error;
                        *summary = Some("not run".to_string());
                        entry.version = v;
                    }
                }
                let started = self.live.turn_started_ms.take().unwrap_or(ts);
                let usage = std::mem::take(&mut self.live.usage);
                let model = std::mem::take(&mut self.live.model);
                self.push_daemon(TranscriptItem::TurnEnd {
                    outcome: outcome.clone(),
                    usage,
                    model,
                    duration_ms: ts.saturating_sub(started),
                });
            }
            TurnEventKind::StatusChanged { .. }
            | TurnEventKind::ApprovalRequested { .. }
            | TurnEventKind::ApprovalResolved { .. }
            | TurnEventKind::Gap { .. } => return false,
        }
        true
    }

    pub fn any_tool_running(&self) -> bool {
        self.entries.iter().any(|e| {
            matches!(
                &e.item,
                Item::Daemon(TranscriptItem::Tool {
                    status: ToolStatus::Running,
                    ..
                })
            )
        })
    }

    fn live_lines(&mut self, width: usize, theme: &Theme, part: PromptPart) -> &[Line<'static>] {
        let width = width.saturating_sub(part.indent);
        let key_ok = self.live_cache.as_ref().is_some_and(|c| {
            c.part == part
                && c.width == width
                && c.text_len == self.live.text.len()
                && c.reasoning_len == self.live.reasoning.len()
        });
        if !key_ok {
            let mut lines = Vec::new();
            if !self.live.reasoning.is_empty() {
                lines.extend(items::live_reasoning_lines(
                    &self.live.reasoning,
                    width,
                    theme,
                ));
            }
            if !self.live.text.is_empty() {
                if !lines.is_empty() {
                    lines.push(Line::default());
                }
                lines.extend(items::assistant_lines(&self.live.text, width, theme));
            }
            if part.focus_root {
                remove_pinned_line(&mut lines);
                if lines.is_empty() {
                    lines.push(Line::default());
                }
            }
            self.live_cache = Some(LiveCache {
                part,
                width,
                text_len: self.live.text.len(),
                reasoning_len: self.live.reasoning.len(),
                lines: indent_lines(lines, part.indent),
            });
        }
        &self.live_cache.as_ref().expect("filled above").lines
    }

    fn gap_between(&self, before: usize, after: usize) -> usize {
        if before == after {
            return 0;
        }
        let (Some(a), Some(b)) = (self.entries.get(before), self.entries.get(after)) else {
            return 1;
        };
        usize::from(!((a.is_tool() && b.is_tool()) || (a.is_notice() && b.is_notice())))
    }

    /// Heights of every entry at `width` (re-wrapping only what is stale).
    pub fn layout(&mut self, width: usize, theme: &Theme, show_details: bool) -> Layout {
        self.focused_layout(width, theme, show_details, None)
    }

    pub(crate) fn focused_layout(
        &mut self,
        width: usize,
        theme: &Theme,
        show_details: bool,
        focus: Option<&(usize, Option<ChildNode>)>,
    ) -> Layout {
        let parts = self.prompt_parts(show_details, width, focus);
        let has_live = !parts[self.entries.len()].hidden
            && (!self.live.text.is_empty() || !self.live.reasoning.is_empty());
        let n = self.entries.len();
        let mut shapes = Vec::with_capacity(n + 1);
        for (i, entry) in self.entries.iter_mut().enumerate() {
            if parts[i].hidden || (!show_details && entry.visual_only()) {
                shapes.push(EntryShape::default());
                continue;
            }
            let lines = entry.display_lines(
                width,
                theme,
                show_details,
                self.selected == Some(i),
                parts[i],
                focus
                    .filter(|(slot, _)| *slot == i)
                    .and_then(|(_, child)| child.as_ref()),
            );
            let height = lines.len();
            let caps = lines.iter().enumerate().filter_map(|(i,l)| items::is_frame_cap(l).then_some(i)).collect();
            let children = if show_details {
                Vec::new()
            } else {
                entry
                    .cache
                    .as_ref()
                    .map(|c| c.children.clone())
                    .unwrap_or_default()
            };
            shapes.push(EntryShape {
                height,
                caps,
                children,
            });
        }
        let live = if has_live {
            let lines = self.live_lines(width, theme, parts[n]);
            EntryShape {
                height: lines.len(),
                caps: lines
                    .iter()
                    .enumerate()
                    .filter_map(|(i, l)| items::is_frame_cap(l).then_some(i))
                    .collect(),
                children: Vec::new(),
            }
        } else {
            EntryShape::default()
        };
        shapes.push(live);
        let mut runs = Vec::<RowRun>::new();
        let mut frame_rows = Vec::new();
        let mut children = Vec::new();
        let mut starts = vec![usize::MAX; n];
        let mut at = 0;
        let mut live_start = None;
        for (slot, range) in shapes.iter().enumerate().filter(|(_, s)| s.height > 0)
            .map(|(slot, shape)| (slot, 0..shape.height))
        {
            let shape = &shapes[slot];
            if let Some(prev) = runs.last_mut() {
                at += self.gap_between(prev.slot, slot);
                prev.end = at;
            }
            if slot < n {
                starts[slot] = starts[slot].min(at);
            } else {
                live_start.get_or_insert(at);
            }
            frame_rows.extend(
                shape
                    .caps
                    .iter()
                    .filter(|r| range.contains(r))
                    .map(|r| at + r - range.start),
            );
            children.extend(
                shape
                    .children
                    .iter()
                    .filter(|c| range.contains(&c.start))
                    .cloned()
                    .map(|mut c| {
                        c.start = at + c.start - range.start;
                        c.end = at + c.end - range.start;
                        c
                    }),
            );
            let end = at + range.len();
            runs.push(RowRun {
                slot,
                start: at,
                offset: range.start,
                text_offset: range.start - shape.caps.partition_point(|r| *r < range.start),
                body_end: end,
                end,
            });
            at = end;
        }
        let live_start = live_start.unwrap_or(at);
        let mut next = live_start;
        for start in starts.iter_mut().rev() {
            if *start == usize::MAX {
                *start = next;
            } else {
                next = *start;
            }
        }
        Layout {
            runs,
            focus: focus.cloned(),
            children,
            parts,
            frame_rows,
            show_details,
            starts,
            total: at,
            live_start,
        }
    }

    fn prompt_parts(
        &self,
        detailed: bool,
        width: usize,
        focus: Option<&(usize, Option<ChildNode>)>,
    ) -> Vec<PromptPart> {
        let n = self.entries.len();
        let mut parts = vec![PromptPart::default(); n + 1];
        if detailed && focus.is_none() {
            return parts;
        }
        let max_indent = width.saturating_sub(14);
        let mut root = None;
        let mut prompt = None;
        let mut response = None;
        // Update the lookup in transcript order so an overview projection cannot attach a
        // reply to an identically named task in a different thread.
        let mut targets =
            std::collections::HashMap::<ConversationNodeRef, (usize, Option<ChildNode>)>::new();
        let has_links = self.entries.iter().any(|e| {
            matches!(
                e.item,
                Item::Daemon(TranscriptItem::User {
                    reply_to: Some(_),
                    ..
                })
            )
        });
        for i in 0..=n {
            let item = self.entries.get(i).map(|e| &e.item);
            let mut child_path = Vec::new();
            let parent = match item {
                Some(Item::Thread(_)) => {
                    targets.clear();
                    root = Some(i);
                    prompt = Some(i);
                    response = None;
                    None
                }
                Some(Item::Daemon(TranscriptItem::User { reply_to, .. })) => {
                    let target = reply_to
                        .as_ref()
                        .and_then(|reference| targets.get(reference));
                    let parent = target.map(|(slot, _)| *slot).or(root);
                    if let Some((owner, Some(child))) = target {
                        child_path = self.entries[*owner].child_path(child);
                    }
                    parts[i].label = Some(if root.is_some() { "Reply" } else { "Prompt" });
                    root.get_or_insert(i);
                    prompt = Some(i);
                    response = None;
                    parent
                }
                Some(Item::Daemon(TranscriptItem::Assistant { .. })) => {
                    response = Some(i);
                    prompt
                }
                Some(Item::Daemon(
                    TranscriptItem::Tool {
                        follows_response: true,
                        ..
                    }
                    | TranscriptItem::TurnEnd { .. },
                )) => response.or(prompt),
                None if self.live.text.is_empty() && self.live.reasoning.is_empty() => None,
                Some(Item::Daemon(_)) | None => prompt,
                Some(Item::Note { .. } | Item::Local(_)) => {
                    self.entries[i].local_parent.as_ref().and_then(|(absolute, child)| {
                        let owner = absolute.checked_sub(self.dropped).filter(|p| *p < i)?;
                        if let Some(node) = child { child_path = self.entries[owner].child_path(node); }
                        Some(owner)
                    })
                }
            };
            let (focused, focused_child) = focus.map_or((None, None), |(s, c)| (Some(*s), c.as_ref()));
            if focused == Some(i) {
                parts[i].focus_root = true;
            } else if let Some(p) = parent {
                // In the thread feed every conversation entry hangs from the first prompt.
                // Keep the actual reply target available for focused filtering and submission.
                let visible_parent = if focused.is_none() { root.unwrap_or(p) } else { p };
                parts[i].parent = Some(visible_parent);
                let owner = &self.entries[p];
                let focused_ancestor = (focused == Some(p)).then_some(focused_child).flatten();
                let child_depth = child_path.iter().position(|c| Some(c) == focused_ancestor);
                let path_depth = child_depth.unwrap_or(child_path.len());
                parts[i].hidden = if let Some(focus_root) = focused {
                    let hidden = parts[p].hidden
                    || (focused_ancestor.is_some() && child_depth.is_none())
                    || (!detailed
                        && ((focused != Some(p) && owner.collapsed)
                            || child_path
                                .iter()
                                .take(path_depth)
                                .any(|c| owner.collapsed_children.contains(c))));
                    parts[i].parent = Some(focus_root);
                    hidden
                } else {
                    parts[visible_parent].hidden || self.entries[visible_parent].collapsed
                };
                parts[i].indent = 2.min(max_indent);
            } else {
                parts[i].hidden = focused.is_some();
            }
            if has_links && let Some(entry) = self.entries.get(i) {
                if let Some(node) = self.node_ref(i, None) {
                    targets.insert(node, (i, None));
                }
                for task in &entry.tasks {
                    targets.insert(
                        ConversationNodeRef::Task {
                            id: task.id.clone(),
                        },
                        (i, Some(ChildNode::Task(task.id.clone()))),
                    );
                }
                for worker in &entry.workers {
                    if !worker.run_id.is_empty() {
                        targets.insert(
                            ConversationNodeRef::Worker {
                                run_id: worker.run_id.clone(),
                            },
                            (i, Some(ChildNode::Worker(worker.run_id.clone()))),
                        );
                    }
                }
            }
        }
        parts
    }

    fn next_response_ref(&self) -> Option<ConversationNodeRef> {
        let mut next = 0;
        for entry in self.entries.iter().rev() {
            match &entry.item {
                Item::Daemon(TranscriptItem::Assistant {
                    node: Some(ConversationNodeRef::Response { prompt_id, index }),
                    ..
                }) => {
                    return Some(ConversationNodeRef::Response {
                        prompt_id: prompt_id.clone(),
                        index: index.saturating_add(1 + next),
                    });
                }
                Item::Daemon(TranscriptItem::Assistant { .. }) => next += 1,
                Item::Daemon(TranscriptItem::User { node_id, .. }) => {
                    return Some(ConversationNodeRef::Response {
                        prompt_id: node_id.clone()?,
                        index: next,
                    });
                }
                Item::Thread(_) => break,
                _ => {}
            }
        }
        None
    }

    pub(crate) fn node_ref(
        &self,
        slot: usize,
        child: Option<&ChildNode>,
    ) -> Option<ConversationNodeRef> {
        let Some(entry) = self.entries.get(slot) else {
            return (slot == self.entries.len() && !self.live.text.is_empty())
                .then(|| self.next_response_ref())
                .flatten();
        };
        match child {
            Some(ChildNode::Task(id)) => Some(ConversationNodeRef::Task { id: id.clone() }),
            Some(ChildNode::Worker(run_id)) if !run_id.is_empty() => {
                Some(ConversationNodeRef::Worker {
                    run_id: run_id.clone(),
                })
            }
            Some(_) => None,
            None => match &entry.item {
                Item::Daemon(TranscriptItem::User {
                    node_id: Some(id), ..
                }) => Some(ConversationNodeRef::Prompt { id: id.clone() }),
                Item::Daemon(TranscriptItem::Assistant { node, .. }) => node.clone(),
                _ => None,
            },
        }
    }

    pub(crate) fn resolve_node_ref(
        &self,
        node: &ConversationNodeRef,
    ) -> Option<(usize, Option<ChildNode>)> {
        for (slot, entry) in self.entries.iter().enumerate() {
            match node {
                ConversationNodeRef::Task { id } if entry.tasks.iter().any(|t| t.id == *id) => {
                    return Some((slot, Some(ChildNode::Task(id.clone()))));
                }
                ConversationNodeRef::Worker { run_id }
                    if entry.workers.iter().any(|w| w.run_id == *run_id) =>
                {
                    return Some((slot, Some(ChildNode::Worker(run_id.clone()))));
                }
                _ if self.node_ref(slot, None).as_ref() == Some(node) => return Some((slot, None)),
                _ => {}
            }
        }
        let tail = self.entries.len();
        (self.node_ref(tail, None).as_ref() == Some(node)).then_some((tail, None))
    }

    pub(crate) fn focus_kind(&self, slot: usize, child: Option<&ChildNode>) -> &'static str {
        match child {
            Some(ChildNode::Question(_)) => "Pending question",
            Some(ChildNode::Task(_)) => "Task",
            Some(ChildNode::Worker(_)) => "Worker",
            None => match self.entries.get(slot).map(|e| &e.item) {
                Some(Item::Daemon(TranscriptItem::User { .. })) => "Prompt",
                Some(Item::Daemon(TranscriptItem::Assistant { .. })) | None => "Golem",
                Some(Item::Daemon(TranscriptItem::Tool { .. })) => "Result",
                Some(Item::Daemon(TranscriptItem::TurnEnd { .. })) => "Turn",
                _ => "Thread",
            },
        }
    }

    pub(crate) fn focus_title(&self, slot: usize, child: Option<&ChildNode>) -> Option<String> {
        let Some(entry) = self.entries.get(slot) else {
            return (slot == self.entries.len()).then(|| {
                self.live
                    .text
                    .lines()
                    .next()
                    .unwrap_or("Response")
                    .to_owned()
            });
        };
        let text = match child {
            Some(ChildNode::Question(id)) => entry.questions.iter().find(|q| q.pending.id == *id)?.pending.question.clone(),
            Some(ChildNode::Task(id)) => entry.tasks.iter().find(|t| t.id == *id)?.title.clone(),
            Some(ChildNode::Worker(id)) => entry
                .workers
                .iter()
                .find(|w| w.run_id == *id || w.run_id.is_empty() && w.id == *id)?
                .task
                .clone(),
            None => entry.text(),
        };
        text.lines()
            .find(|s| !s.trim().is_empty())
            .map(|s| s.trim().to_owned())
    }

    /// The lines `top..top + height`, each with the entry it belongs to (`None` for blank gaps
    /// and the live tail). `layout` must be current.
    pub fn visible(
        &mut self,
        layout: &Layout,
        top: usize,
        height: usize,
        width: usize,
        theme: &Theme,
    ) -> Vec<(Line<'static>, Option<usize>)> {
        let bottom = (top + height).min(layout.total);
        let mut out = Vec::with_capacity(height);
        if top >= bottom {
            return out;
        }
        let first = layout.runs.partition_point(|r| r.end <= top);
        for run in &layout.runs[first..] {
            if run.start >= bottom {
                break;
            }
            let i = run.slot;
            let source = if i < self.entries.len() {
                self.entries[i].display_lines(
                    width,
                    theme,
                    layout.show_details,
                    self.selected == Some(i),
                    layout.parts[i],
                    layout
                        .focus
                        .as_ref()
                        .filter(|(slot, _)| *slot == i)
                        .and_then(|(_, child)| child.as_ref()),
                )
            } else {
                self.live_lines(width, theme, layout.parts[i])
            };
            let start = top.max(run.start);
            let stop = bottom.min(run.body_end);
            if start < stop {
                let offset = run.offset + start - run.start;
                out.extend(
                    source[offset..offset + stop - start]
                        .iter()
                        .cloned()
                        .map(|l| (l, (i + 1 < layout.parts.len()).then_some(i))),
                );
            }
            let gap = bottom.min(run.end).saturating_sub(top.max(run.body_end));
            out.extend((0..gap).map(|_| (Line::default(), None)));
        }
        out
    }

    pub(crate) fn question_owner(&self, id: &str) -> Option<(usize, Option<ChildNode>)> {
        self.entries.iter().enumerate().find_map(|(slot, entry)| {
            entry
                .questions
                .iter()
                .find(|q| q.pending.id == id)
                .map(|q| (slot, q.parent.clone()))
        })
    }

    pub(crate) fn unfold_question(&mut self, slot: usize, question: &ChildNode) {
        let root = self.entries.iter().position(|entry| matches!(entry.item,
            Item::Daemon(TranscriptItem::User { .. })));
        if let Some(root) = root {
            self.entries[root].collapsed = false;
            self.entries[root].cache = None;
        }
        let entry = &mut self.entries[slot];
        entry.collapsed = false;
        for node in entry.child_path(question) {
            entry.collapsed_children.remove(&node);
        }
        entry.cache = None;
    }

    pub(crate) fn questions_for_node<'a>(
        &'a self,
        slot: usize,
        child: Option<&ChildNode>,
    ) -> impl Iterator<Item = &'a agd_proto::PendingQuestion> + use<'a> {
        let child = child.cloned();
        self.entries
            .get(slot)
            .into_iter()
            .flat_map(|e| &e.questions)
            .filter(move |a| {
                matches!(child.as_ref(), Some(ChildNode::Question(id)) if a.pending.id == *id)
                    || a.parent == child
            })
            .map(|a| &a.pending)
    }

    pub(crate) fn question_for_node(
        &self,
        slot: usize,
        child: Option<&ChildNode>,
    ) -> Option<&agd_proto::PendingQuestion> {
        let entry = self.entries.get(slot)?;
        entry
            .questions
            .iter()
            .find(|a| {
                matches!(child, Some(ChildNode::Question(id)) if a.pending.id == *id)
                    || a.parent.as_ref() == child
            })
            .map(|a| &a.pending)
    }

    /// Legacy questions kept their ID only in the ask_user tool receipt.
    fn question_call_owner(
        &self,
        q: &agd_proto::PendingQuestion,
    ) -> Option<(usize, Option<ChildNode>)> {
        let mut prompt = None;
        let mut response = None;
        for (i, e) in self.entries.iter().enumerate() {
            match &e.item {
                Item::Daemon(TranscriptItem::User { .. }) => {
                    prompt = Some(i);
                    response = None;
                }
                Item::Daemon(TranscriptItem::Assistant { .. }) => response = Some(i),
                Item::Daemon(TranscriptItem::TurnEnd { .. }) | Item::Thread(_) => {
                    prompt = None;
                    response = None;
                }
                Item::Daemon(TranscriptItem::Tool {
                    tool_call_id,
                    name,
                    summary,
                    follows_response,
                    ..
                }) if q.origin_tool_call_id.as_ref() == Some(tool_call_id)
                    || (q.origin_tool_call_id.is_none()
                        && name == "ask_user"
                        && summary.as_deref().is_some_and(|receipt| {
                            receipt
                                .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
                                .any(|token| token == q.id)
                        })) =>
                {
                    let owner = if *follows_response {
                        response.or(prompt)
                    } else {
                        prompt
                    };
                    return Some((owner.unwrap_or(i), None));
                }
                _ => {}
            }
        }
        None
    }

    pub(crate) fn sync_questions(&mut self, pending: &[agd_proto::PendingQuestion]) {
        if pending.is_empty() && self.entries.iter().all(|e| e.questions.is_empty()) {
            return;
        }
        let mut assignments = std::collections::HashMap::<usize, Vec<AttachedQuestion>>::new();
        for q in pending {
            let owner = q
                .owner
                .as_ref()
                .and_then(|r| self.resolve_node_ref(r))
                .filter(|(i, _)| *i < self.entries.len())
                .or_else(|| self.question_call_owner(q));
            if let Some((slot, parent)) = owner {
                assignments.entry(slot).or_default().push(AttachedQuestion {
                    pending: q.clone(),
                    parent,
                });
            }
        }
        for (i, entry) in self.entries.iter_mut().enumerate() {
            let questions = assignments.remove(&i).unwrap_or_default();
            if entry.questions != questions {
                entry.collapsed_children.retain(|node| !matches!(node, ChildNode::Question(id) if !questions.iter().any(|q| q.pending.id == *id)));
                entry.questions = questions;
                entry.cache = None;
            }
        }
        if let Some(ChildNode::Question(id)) = &self.selected_child {
            if let Some((slot, _)) = self.question_owner(id) {
                self.selected = Some(slot);
            } else {
                self.selected_child = None;
            }
        }
    }

    pub fn sync_activity(
        &mut self,
        live: &[WorkerActivity],
        recent: &[WorkerActivity],
        tasks: &[agd_proto::TaskActivity],
    ) {
        if live.is_empty() && recent.is_empty() && tasks.is_empty() {
            return;
        }
        // Match the exact launch call even when status and tool-start events arrive out of order.
        let mut launches = std::collections::HashMap::new();
        let mut response = None;
        for (i, entry) in self.entries.iter().enumerate() {
            match &entry.item {
                Item::Daemon(TranscriptItem::Assistant { .. }) => response = Some(i),
                Item::Daemon(TranscriptItem::User { .. } | TranscriptItem::TurnEnd { .. }) => {
                    response = None
                }
                Item::Daemon(TranscriptItem::Tool {
                    tool_call_id,
                    follows_response,
                    ..
                }) => {
                    let owner = if *follows_response {
                        response.unwrap_or(i)
                    } else {
                        i
                    };
                    launches.insert(tool_call_id.clone(), (i, owner));
                }
                _ => {}
            }
        }
        let previous_locations: std::collections::HashMap<_, _> = self
            .entries
            .iter()
            .enumerate()
            .flat_map(|(i, e)| e.tasks.iter().map(move |t| (t.id.clone(), i)))
            .collect();
        let task_owners: std::collections::HashMap<_, _> = self
            .entries
            .iter()
            .flat_map(|e| e.tasks.iter())
            .chain(tasks.iter())
            .map(|t| {
                (
                    t.id.clone(),
                    (t.parent_id.clone(), t.origin_tool_call_id.clone()),
                )
            })
            .collect();
        for task in tasks {
            let Some(&(launcher, mut owner)) = launches.get(&task.origin_tool_call_id) else {
                continue;
            };
            let mut parent = task.parent_id.as_ref();
            let mut seen = std::collections::HashSet::new();
            while let Some(id) = parent {
                if !seen.insert(id) {
                    break;
                }
                let Some((ancestor, origin)) = task_owners.get(id) else {
                    break;
                };
                if let Some((_, parent_owner)) = launches.get(origin) {
                    owner = *parent_owner;
                }
                parent = ancestor.as_ref();
            }
            if let Some(&old) = previous_locations.get(&task.id)
                && old != owner
            {
                self.entries[old].tasks.retain(|t| t.id != task.id);
                self.entries[old].cache = None;
            }
            if launcher != owner {
                self.entries[launcher].linked_launcher = true;
            }
            let entry = &mut self.entries[owner];
            if let Some(existing) = entry.tasks.iter_mut().find(|t| t.id == task.id) {
                if existing == task {
                    continue;
                }
                existing.clone_from(task);
            } else {
                entry.tasks.push(task.clone());
            }
            entry.cache = None;
        }
        for worker in recent.iter().chain(live) {
            let Some(&(launcher, owner)) = worker
                .origin_tool_call_id
                .as_ref()
                .and_then(|id| launches.get(id))
            else {
                continue;
            };
            if launcher != owner && !self.entries[launcher].linked_launcher {
                self.entries[launcher].linked_launcher = true;
                self.entries[launcher].cache = None;
            }
            let entry = &mut self.entries[owner];
            if let Some(prev) = entry.workers.iter_mut().find(|w| w.run_id == worker.run_id) {
                if prev == worker {
                    continue;
                }
                prev.clone_from(worker);
            } else {
                entry.workers.push(worker.clone());
            }
            entry.cache = None;
        }
    }

    pub fn node_properties(&self, index: usize) -> Option<Vec<String>> {
        let entry = self.entries.get(index)?;
        let mut lines = match &entry.item {
            Item::Thread(thread) => vec!["Conversation thread".into(), thread.title.clone()],
            Item::Daemon(TranscriptItem::User {
                source,
                queue_mode,
                ts_ms,
                ..
            }) => vec![
                "User prompt".into(),
                format!("Source  {source}"),
                format!("Delivery  {queue_mode:?}"),
                format!("Timestamp  {ts_ms} ms since epoch"),
            ],
            Item::Daemon(TranscriptItem::Assistant { .. }) => vec!["Assistant response".into()],
            Item::Daemon(TranscriptItem::Tool {
                name,
                tool_call_id,
                status,
                ..
            }) => vec![
                format!("Tool  {name}"),
                format!("Call  {tool_call_id}"),
                format!("Status  {status:?}"),
            ],
            Item::Daemon(TranscriptItem::Reasoning { duration_ms, .. }) => {
                vec![format!("Reasoning  {duration_ms} ms")]
            }
            Item::Daemon(TranscriptItem::TurnEnd { .. }) => vec!["Turn summary".into()],
            Item::Daemon(TranscriptItem::Notice { kind, .. }) | Item::Note { kind, .. } => {
                vec![format!("Notice  {kind:?}")]
            }
            Item::Local(_) => vec!["Local command output".into()],
        };
        if let Some(TranscriptItem::TurnEnd {
            model,
            usage,
            duration_ms,
            ..
        }) = self.entries[index..]
            .iter()
            .enumerate()
            .take_while(|(offset, e)| {
                *offset == 0 || !matches!(e.item, Item::Daemon(TranscriptItem::User { .. }))
            })
            .find_map(|(_, e)| match &e.item {
                Item::Daemon(end @ TranscriptItem::TurnEnd { .. }) => Some(end),
                _ => None,
            })
        {
            if !model.is_empty() {
                lines.push(format!("Turn’s final model  {model}"));
            }
            lines.push(format!(
                "Turn usage  {} input · {} cached · {} output · {duration_ms} ms",
                usage.total_prompt_tokens(),
                usage.cached_input_tokens,
                usage.output_tokens
            ));
        }
        entry.append_task_properties(&mut lines);
        lines.push(String::new());
        if let Item::Daemon(TranscriptItem::Tool { args_preview, summary, .. }) = &entry.item {
            if let Some(args) = args_preview { lines.push(format!("Arguments preview  {args}")); }
            if let Some(text) = summary {
                lines.push("Output preview".into());
                lines.extend(text.lines().map(str::to_string));
            }
        } else {
            lines.extend(entry.text().lines().map(str::to_string));
        }
        if matches!(entry.item, Item::Daemon(TranscriptItem::User { .. })) {
            let mut active_tail = true;
            for child in &self.entries[index + 1..] {
                match &child.item {
                    Item::Daemon(TranscriptItem::User { .. } | TranscriptItem::TurnEnd { .. }) => {
                        active_tail = false;
                        break;
                    }
                    Item::Daemon(TranscriptItem::Assistant { text, .. }) => {
                        lines.push(String::new());
                        lines.push("Assistant response".into());
                        lines.extend(text.lines().map(str::to_owned));
                    }
                    Item::Daemon(TranscriptItem::Tool { summary: Some(result), .. }) if !child.visual_only() => {
                        lines.push(format!("Finding  {}", items::operation_finding(result).unwrap_or(result)));
                    }
                    _ => {}
                }
                child.append_task_properties(&mut lines);
            }
            if active_tail && !self.live.text.is_empty() {
                lines.push(String::new());
                lines.push("Assistant response · streaming".into());
                lines.extend(self.live.text.lines().map(str::to_owned));
            }
        }
        Some(lines)
    }

    pub fn select_prev(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        self.selected = Some(match self.selected {
            Some(s) => s.saturating_sub(1),
            None => self.entries.len() - 1,
        });
    }

    pub fn select_next(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        self.selected = Some(match self.selected {
            Some(s) => (s + 1).min(self.entries.len() - 1),
            None => self.entries.len() - 1,
        });
    }

    pub fn toggle_fold(&mut self, idx: usize) -> bool {
        match self.entries.get_mut(idx) {
            Some(e) if e.foldable() => {
                e.expanded = !e.expanded;
                true
            }
            _ => false,
        }
    }

    pub fn set_all_expanded(&mut self, expanded: bool) {
        for e in &mut self.entries {
            if e.foldable() {
                e.expanded = expanded;
            }
        }
    }

    /// Case-insensitive occurrences of `query`, as `(entry, nth occurrence in that entry)`.
    pub fn search(&self, query: &str) -> Vec<(usize, usize)> {
        let q = query.to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (i, e) in self.entries.iter().enumerate() {
            let text = e.text().to_lowercase();
            for n in 0..text.matches(&q).count() {
                out.push((i, n));
            }
        }
        out
    }

    /// Row offset and character column of the `nth` occurrence of `query` in the entry.
    pub fn match_pos(
        &mut self,
        idx: usize,
        nth: usize,
        query: &str,
        width: usize,
        theme: &Theme,
    ) -> (usize, usize) {
        let Some(entry) = self.entries.get_mut(idx) else {
            return (0, 0);
        };
        let mut seen = 0;
        for (li, line) in entry
            .lines(width, theme)
            .iter()
            .filter(|l| !items::is_frame_cap(l))
            .enumerate()
        {
            let cols = crate::vim::motion::find_in_line(&items::plain_text(line), query);
            if seen + cols.len() > nth {
                return (li, cols[nth - seen]);
            }
            seen += cols.len();
        }
        (0, 0)
    }

    /// Line offset (within the entry's rendered lines) of its `nth` occurrence of `query`.
    pub fn match_line(
        &mut self,
        idx: usize,
        nth: usize,
        query: &str,
        width: usize,
        theme: &Theme,
    ) -> usize {
        let q = query.to_lowercase();
        let Some(entry) = self.entries.get_mut(idx) else {
            return 0;
        };
        let mut seen = 0;
        for (li, line) in entry
            .lines(width, theme)
            .iter()
            .filter(|l| !items::is_frame_cap(l))
            .enumerate()
        {
            let n = items::plain_text(line).to_lowercase().matches(&q).count();
            if seen + n > nth {
                return li;
            }
            seen += n;
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(ts: u64, kind: TurnEventKind) -> SequencedTurnEvent {
        SequencedTurnEvent {
            event_id: ts,
            timestamp_ms: ts,
            kind,
        }
    }

    #[test]
    fn concurrent_footers_stay_with_their_response_and_show_workflow_on_selection() {
        let theme = Theme::new(false, true);
        let mut t = Transcript::new();
        let launch = |id: &str, follows_response| TranscriptItem::Tool {
            tool_call_id: id.into(), follows_response, name: "swarm_run".into(),
            args_preview: None, status: ToolStatus::Running, summary: None,
        };
        let items = vec![
            TranscriptItem::Assistant { node: None, text: "Check the parser.".into() }, launch("a", true),
            TranscriptItem::Assistant { node: None, text: "Check rendering.".into() }, launch("b", true),
            launch("c", false),
        ];
        t.load_snapshot(&items, None, None);
        let worker = |id: &str, origin: &str| WorkerActivity {
            id: id.into(), run_id: id.into(), origin_tool_call_id: Some(origin.into()),
            step: 2, tools: vec!["fs_read".into()],
            progress: vec![agd_proto::WorkerProgress { step: 1, detail: format!("{id} inspected code") }],
            ..Default::default()
        };
        let a = worker("parser", "a");
        let sibling = worker("review", "a");
        let b = worker("render", "b");
        let c = worker("standalone", "c");
        t.sync_activity(&[a.clone(), sibling.clone(), b.clone(), c.clone()], &[], &[]);
        let render = |t: &mut Transcript, slot| {
            let layout = t.layout(100, &theme, false);
            t.visible(&layout, 0, layout.total, 100, &theme).into_iter()
                .filter(|(_, idx)| *idx == Some(slot)).map(|(line, _)| items::plain_text(&line))
                .collect::<Vec<_>>().join("\n")
        };
        let first = render(&mut t, 0);
        assert!(first.contains("parser · Reading file") && first.contains("review · Reading file"));
        assert!(!first.contains("render ·") && !first.contains("inspected code"));
        assert!(!render(&mut t, 2).contains("standalone"));
        assert!(render(&mut t, 4).contains("standalone"));
        assert!(render(&mut t, 1).is_empty());
        t.selected = Some(0);
        assert!(render(&mut t, 0).contains("parser inspected code"));
        let failed = WorkerActivity { outcome: Some("failed".into()), latest_result: Some("test_parse failed".into()), ..a };
        t.sync_activity(&[sibling, b, c], &[failed], &[]);
        let detail = t.node_properties(0).unwrap().join("\n");
        assert!(detail.contains("test_parse failed") && detail.contains("review inspected code"));
        assert!(render(&mut t, 0).contains("parser · failed"));
    }

    #[test]
    fn a_task_updates_on_its_original_node_and_preserves_a_separate_followup() {
        let mut t = Transcript::new();
        let launch = |id: &str| TranscriptItem::Tool {
            follows_response: true, tool_call_id: id.into(), name: "task_update".into(),
            args_preview: None, status: ToolStatus::Ok, summary: None,
        };
        t.load_snapshot(&[
            TranscriptItem::Assistant { node: None, text: "Check the output.".into() }, launch("start"),
            TranscriptItem::Assistant { node: None, text: "Tests finished.".into() }, launch("finish"),
        ], None, None);
        let mut task = agd_proto::TaskActivity {
            parent_id: None,
            id: "check".into(), title: "Verify output".into(), status: "in_progress".into(),
            result: None, origin_tool_call_id: "start".into(),
        };
        t.sync_activity(&[], &[], std::slice::from_ref(&task));
        assert!(t.node_properties(0).unwrap().iter().any(|l| l.contains("[>] In progress · Verify output")));
        task.status = "completed".into();
        task.result = Some("6 tests passed".into());
        t.sync_activity(&[], &[], &[task]);
        let detail = t.node_properties(0).unwrap().join("\n");
        assert_eq!(detail.matches("Verify output").count(), 1);
        assert!(detail.contains("[x] Completed") && detail.contains("6 tests passed"));
        assert!(!t.node_properties(2).unwrap().join("\n").contains("Verify output"));
        let worker = WorkerActivity { id: "/root/worker_ui".into(), ..Default::default() };
        assert_eq!(crate::activity::worker_name(&worker), "worker_ui");
    }

    #[test]
    fn replies_to_tasks_keep_their_parent_in_focused_views_and_folds() {
        let prompt = |text: &str, reply_to| TranscriptItem::User {
            node_id: Some(text.into()),
            reply_to,
            text: text.into(),
            source: "user".into(),
            queue_mode: agd_proto::SubmitQueueMode::StartOrSteer,
            ts_ms: 0,
        };
        let response = ConversationNodeRef::Response {
            prompt_id: "root".into(),
            index: 0,
        };
        let task_ref = ConversationNodeRef::Task { id: "child".into() };
        let items = [
            prompt("root", None),
            TranscriptItem::Assistant {
                text: "Owner response".into(),
                node: Some(response.clone()),
            },
            TranscriptItem::Tool {
                follows_response: true,
                tool_call_id: "tasks".into(),
                name: "task_update".into(),
                status: ToolStatus::Ok,
                summary: None,
                args_preview: None,
            },
            prompt("other reply", None),
            prompt("continue child", Some(task_ref.clone())),
            TranscriptItem::Assistant {
                node: None,
                text: "child answer".into(),
            },
            prompt("continue response", Some(response)),
        ];
        let tasks = [
            ("parent", None),
            ("child", Some("parent")),
            ("sibling", None),
        ]
        .map(|(id, parent)| agd_proto::TaskActivity {
            id: id.into(),
            parent_id: parent.map(str::to_owned),
            status: "in_progress".into(),
            title: format!("Task {id}"),
            result: None,
            origin_tool_call_id: "tasks".into(),
        });
        let mut t = Transcript::new();
        t.load_snapshot(&items, None, None);
        t.sync_activity(&[], &[], &tasks);
        let theme = Theme::new(false, true);
        let focus = t.resolve_node_ref(&task_ref).unwrap();
        t.push_to(Item::Local(vec!["Thread report".into()]), Some(&focus));
        assert_eq!(t.node_ref(focus.0, focus.1.as_ref()), Some(task_ref));
        let layout = t.focused_layout(80, &theme, false, Some(&focus));
        let body = t
            .visible(&layout, 0, layout.total, 80, &theme)
            .into_iter()
            .map(|(line, _)| items::plain_text(&line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            body.contains("continue child")
                && body.contains("child answer")
                && body.contains("Thread report"),
            "{body}"
        );
        for hidden in [
            "Task parent",
            "Task child",
            "Task sibling",
            "other reply",
            "Owner response",
            "continue response",
        ] {
            assert!(!body.contains(hidden), "{body}");
        }
        let layout = t.layout(80, &theme, false);
        let entire = t
            .visible(&layout, 0, layout.total, 80, &theme)
            .into_iter()
            .map(|(line, _)| items::plain_text(&line))
            .collect::<Vec<_>>()
            .join("\n");
        let labels = [
            "Task child",
            "Task sibling",
            "other reply",
            "continue child",
            "child answer",
            "continue response",
        ];
        let offsets = labels.map(|label| entire.find(label).unwrap());
        assert!(offsets.windows(2).all(|p| p[0] < p[1]), "{entire}");
        t.toggle_branch(focus.0, focus.1.as_ref(), &layout);
        let layout = t.layout(80, &theme, false);
        assert!(!layout.parts[4].hidden && !layout.parts[5].hidden);
        assert!(!layout.parts[3].hidden && !layout.parts[6].hidden);
    }

    #[test]
    fn expanded_overview_cards_keep_questions_owned_by_the_projected_opening_prompt() {
        let q = agd_proto::PendingQuestion {
            id: "q-first".into(),
            question: "Keep both exports?".into(),
            origin_tool_call_id: None,
            owner: Some(ConversationNodeRef::Prompt {
                id: "opening".into(),
            }),
        };
        let snapshot: agd_proto::StreamSnapshotData = serde_json::from_value(serde_json::json!({
            "committed_lines": [], "status": {
                "continuum_idle": true, "active_model": "test", "effective_taint": agd_proto::TaintLevel::TrustedUser,
                "kv_cache_hit_pct":0.0, "total_billed_usd":0.0, "active_workers":0, "pending_questions":[q],
                "pending_approvals":[], "queued_steers":0, "queued_follow_ups":0, "shards":[], "intentions_count":0, "sleep_triggers":0
            }, "transcript":[{"type":"user","node_id":"opening","text":"Publish exports","source":"user","queue_mode":"start_or_steer","ts_ms":0}]
        })).unwrap();
        let card = agd_proto::ConversationThread {
            id: "work".into(),
            title: "Export".into(),
            running: false,
            latest_event_id: Some(1),
            task_summary: None,
            pending_question_count: 1,
        };
        let mut t = Transcript::new();
        let theme = Theme::new(false, true);
        t.set_thread_nodes(
            std::slice::from_ref(&card),
            &[(card.id.clone(), snapshot)].into(),
        );
        let layout = t.layout(80, &theme, false);
        let rows = t.visible(&layout, 0, layout.total, 80, &theme);
        let question_row = rows
            .iter()
            .position(|(l, _)| items::plain_text(l).contains("Keep both exports?"))
            .unwrap();
        assert_eq!(
            layout.child_at(question_row),
            Some(&ChildNode::Question("q-first".into()))
        );
        assert_eq!(t.question_owner("q-first"), Some((0, None)));
        t.set_thread_nodes(&[card], &Default::default());
        assert!(t.question_owner("q-first").is_none());
    }

    #[test]
    fn layout_is_cached_until_width_or_version_changes() {
        let theme = Theme::new(false, true);
        let mut t = Transcript::new();
        for i in 0..50 {
            t.push_daemon(TranscriptItem::Assistant {
                node: None,
                text: format!("answer {i} {}", "word ".repeat(40)),
            });
        }
        let l1 = t.layout(80, &theme, true);
        assert!(
            t.entries
                .iter()
                .all(|e| e.cache.as_ref().is_some_and(|c| c.width == 80))
        );
        // Poison the cache of entry 3: an unchanged width and version must not recompute it.
        let h3 = l1.starts[4] - l1.starts[3] - 1;
        t.entries[3].cache.as_mut().unwrap().lines = vec![Line::from("poisoned")];
        let l2 = t.layout(80, &theme, true);
        assert_eq!(l2.total, l1.total - h3 + 1);
        // A new width recomputes everything.
        let l3 = t.layout(60, &theme, true);
        assert!(
            t.entries
                .iter()
                .all(|e| e.cache.as_ref().is_some_and(|c| c.width == 60))
        );
        assert!(l3.total > l1.total);
        // An update bumps only that entry's version.
        t.apply_event(&ev(
            1,
            TurnEventKind::ToolCallFinished {
                tool_call_id: "x".into(),
                is_error: false,
                summary: None,
            },
        ));
        assert_eq!(t.daemon_items().len(), 50);
    }
}
