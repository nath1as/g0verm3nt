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
    MAX_TRANSCRIPT_ITEMS, NoticeKind, SequencedTurnEvent, ToolStatus, TranscriptItem,
    TurnEventKind, UsageReport,
};
use ratatui::text::Line;

use crate::items;
use crate::theme::Theme;

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// Something the daemon put in its transcript.
    Daemon(TranscriptItem),
    /// A notice that only this client knows about (connection lost, tools attached).
    Note { kind: NoticeKind, text: String },
    /// Multi-line output of a local command; not part of the conversation.
    Local(Vec<String>),
}

#[derive(Debug, Clone)]
struct RenderCache {
    width: usize,
    version: u64,
    expanded: bool,
    lines: Vec<Line<'static>>,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub item: Item,
    version: u64,
    pub expanded: bool,
    cache: Option<RenderCache>,
}

impl Entry {
    fn new(item: Item, version: u64) -> Self {
        let expanded = false;
        Self {
            item,
            version,
            expanded,
            cache: None,
        }
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// Rendered lines at `width`, from the cache while the width, the item version and the
    /// fold state are unchanged.
    pub fn lines(&mut self, width: usize, theme: &Theme) -> &[Line<'static>] {
        let stale = self.cache.as_ref().is_none_or(|c| {
            c.width != width || c.version != self.version || c.expanded != self.expanded
        });
        if stale {
            let lines = match &self.item {
                Item::Daemon(item) => items::item_lines(item, self.expanded, width, theme),
                Item::Note { kind, text } => items::notice_lines(*kind, text, width, theme),
                Item::Local(lines) => items::local_lines(lines, self.expanded, width, theme),
            };
            self.cache = Some(RenderCache {
                width,
                version: self.version,
                expanded: self.expanded,
                lines,
            });
        }
        &self.cache.as_ref().expect("filled above").lines
    }

    pub fn is_tool(&self) -> bool {
        matches!(self.item, Item::Daemon(TranscriptItem::Tool { .. }))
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
            Item::Daemon(t) => match t {
                TranscriptItem::User { text, .. } | TranscriptItem::Assistant { text } => {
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
    width: usize,
    text_len: usize,
    reasoning_len: usize,
    lines: Vec<Line<'static>>,
}

/// Where every entry starts, in lines from the top of the transcript.
#[derive(Debug, Clone, Default)]
pub struct Layout {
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
    /// The rows `[start, end)` that belong to `slot` (the gap after an item counts as its).
    fn slot_range(&self, slot: usize, items: usize, total: usize) -> (usize, usize) {
        if slot < items {
            let start = self.starts.get(slot).copied().unwrap_or(self.live_start);
            let end = self
                .starts
                .get(slot + 1)
                .copied()
                .unwrap_or(self.live_start);
            (start, end.max(start))
        } else {
            (self.live_start, total.max(self.live_start))
        }
    }

    /// The anchor of row `row` (`items` entries, `dropped` items ever dropped from the front).
    pub fn anchor_of(&self, row: usize, col: usize, items: usize, dropped: usize) -> Anchor {
        if row < self.live_start && !self.starts.is_empty() {
            let slot = self.starts.partition_point(|&s| s <= row).saturating_sub(1);
            Anchor {
                slot,
                off: row - self.starts[slot],
                col,
                epoch: dropped,
            }
        } else {
            Anchor {
                slot: items,
                off: row.saturating_sub(self.live_start),
                col,
                epoch: dropped,
            }
        }
    }

    /// The row of an anchor in this layout (clamped into its item).
    pub fn row_of(&self, a: Anchor, items: usize, dropped: usize, total: usize) -> usize {
        let last = total.saturating_sub(1);
        let Some(slot) = a.slot.checked_sub(dropped.saturating_sub(a.epoch)) else {
            return 0;
        };
        let slot = slot.min(items);
        let (start, end) = self.slot_range(slot, items, total);
        (start + a.off)
            .min(end.saturating_sub(1).max(start))
            .min(last)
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
        let v = self.bump();
        self.entries.push(Entry::new(item, v));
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
                (c.width, c.lines.len())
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
                    .starts
                    .get(a.item + 1)
                    .copied()
                    .unwrap_or(layout.live_start)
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
        self.commit_reasoning();
        if self.live.text.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.live.text);
        self.push_daemon(TranscriptItem::Assistant { text });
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
                text,
                source,
                queue_mode,
            } => {
                self.live.turn_started_ms = Some(ts);
                self.live.usage = UsageReport::default();
                self.live.model.clear();
                self.flush_provisional();
                self.push_daemon(TranscriptItem::User {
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
                tool_call_id,
                tool_name,
                args_preview,
            } => {
                self.flush_provisional();
                self.push_daemon(TranscriptItem::Tool {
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

    pub fn running_tool_name(&self) -> Option<&str> {
        self.entries.iter().rev().find_map(|e| match &e.item {
            Item::Daemon(TranscriptItem::Tool {
                name,
                status: ToolStatus::Running,
                ..
            }) => Some(name.as_str()),
            _ => None,
        })
    }

    fn live_lines(&mut self, width: usize, theme: &Theme) -> &[Line<'static>] {
        let key_ok = self.live_cache.as_ref().is_some_and(|c| {
            c.width == width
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
            self.live_cache = Some(LiveCache {
                width,
                text_len: self.live.text.len(),
                reasoning_len: self.live.reasoning.len(),
                lines,
            });
        }
        &self.live_cache.as_ref().expect("filled above").lines
    }

    /// Blank lines after entry `i`: none between consecutive tool calls or notices.
    fn gap_after(&self, i: usize, has_live: bool) -> usize {
        match self.entries.get(i + 1) {
            Some(next) => {
                let this = &self.entries[i];
                usize::from(
                    !((this.is_tool() && next.is_tool()) || (this.is_notice() && next.is_notice())),
                )
            }
            None => usize::from(has_live),
        }
    }

    /// Heights of every entry at `width` (re-wrapping only what is stale).
    pub fn layout(&mut self, width: usize, theme: &Theme) -> Layout {
        let has_live = !self.live.text.is_empty() || !self.live.reasoning.is_empty();
        let mut starts = Vec::with_capacity(self.entries.len());
        let mut at = 0usize;
        for i in 0..self.entries.len() {
            starts.push(at);
            let h = self.entries[i].lines(width, theme).len();
            at += h + self.gap_after(i, has_live);
        }
        let live_start = at;
        let live_h = if has_live {
            self.live_lines(width, theme).len()
        } else {
            0
        };
        Layout {
            starts,
            total: at + live_h,
            live_start,
        }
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
        let first = layout
            .starts
            .partition_point(|&s| s <= top)
            .saturating_sub(1);
        let mut at = layout
            .starts
            .get(first)
            .copied()
            .unwrap_or(layout.live_start);
        for i in first..self.entries.len() {
            if at >= bottom {
                break;
            }
            let lines = self.entries[i].lines(width, theme).to_vec();
            for l in lines {
                if at >= top && at < bottom {
                    out.push((l, Some(i)));
                }
                at += 1;
            }
            let gap = self.gap_after(i, layout.total > layout.live_start);
            for _ in 0..gap {
                if at >= top && at < bottom {
                    out.push((Line::default(), None));
                }
                at += 1;
            }
        }
        if at < bottom {
            let live = self.live_lines(width, theme).to_vec();
            for l in live {
                if at >= top && at < bottom {
                    out.push((l, None));
                }
                at += 1;
            }
        }
        out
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
        for (li, line) in entry.lines(width, theme).iter().enumerate() {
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
        for (li, line) in entry.lines(width, theme).iter().enumerate() {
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
    fn layout_is_cached_until_width_or_version_changes() {
        let theme = Theme::new(false, true);
        let mut t = Transcript::new();
        for i in 0..50 {
            t.push_daemon(TranscriptItem::Assistant {
                text: format!("answer {i} {}", "word ".repeat(40)),
            });
        }
        let l1 = t.layout(80, &theme);
        assert!(
            t.entries
                .iter()
                .all(|e| e.cache.as_ref().is_some_and(|c| c.width == 80))
        );
        // Poison the cache of entry 3: an unchanged width and version must not recompute it.
        let h3 = l1.starts[4] - l1.starts[3] - 1;
        t.entries[3].cache.as_mut().unwrap().lines = vec![Line::from("poisoned")];
        let l2 = t.layout(80, &theme);
        assert_eq!(l2.total, l1.total - h3 + 1);
        // A new width recomputes everything.
        let l3 = t.layout(60, &theme);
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
