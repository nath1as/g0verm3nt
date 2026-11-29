//! Retained-mode differential terminal UI (`Pi` pattern) and 3-lane attention view model
//! (`Aperture` pattern: `Now` / `Next` / `Ambient`).
//!
//! Renders [`TuiState`] into a fixed `(width, height)` grid of ANSI-styled lines and emits
//! cursor-move + line-clear escape sequences strictly for rows whose rendered line changed
//! since the previous frame.

use std::fmt::Write as _;
use std::ops::Range;

use agd_core::pricing::UsageReport;
use agd_core::schema::TaintLevel;
use serde::{Deserialize, Serialize};

/// Continuum execution state displayed in the `Ambient` status bar and used to route `Enter`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContinuumStatus {
    #[default]
    Idle,
    Active,
}

impl ContinuumStatus {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Active => "ACTIVE",
        }
    }
}

/// Mounted shard indicator displayed in the `Ambient` lane with `[PIN]`/`[STALE]` badges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountedShardBadge {
    pub name: String,
    pub pinned: bool,
    pub stale: bool,
    pub taint: TaintLevel,
}

impl MountedShardBadge {
    pub fn format_badge(&self) -> String {
        let mut flags = Vec::new();
        if self.pinned {
            flags.push("PIN");
        }
        if self.stale {
            flags.push("STALE");
        }
        if flags.is_empty() {
            self.name.clone()
        } else {
            format!("{}[{}]", self.name, flags.join(","))
        }
    }
}

/// Ambient awareness telemetry rendered on the top status bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AmbientTelemetry {
    pub status: ContinuumStatus,
    pub mounted_shards: Vec<MountedShardBadge>,
    pub active_workers: usize,
    pub effective_taint: TaintLevel,
    pub kv_cache_hit_pct: f64,
    pub total_billed_usd: f64,
    pub active_model: Option<String>,
}

impl Default for AmbientTelemetry {
    fn default() -> Self {
        Self {
            status: ContinuumStatus::Idle,
            mounted_shards: Vec::new(),
            active_workers: 0,
            effective_taint: TaintLevel::TrustedUser,
            kv_cache_hit_pct: 0.0,
            total_billed_usd: 0.0,
            active_model: None,
        }
    }
}

impl AmbientTelemetry {
    /// Update KV cache hit percentage and total billed USD from a provider [`UsageReport`].
    pub fn update_from_usage(&mut self, usage: &UsageReport, total_billed_usd: f64) {
        self.kv_cache_hit_pct = (usage.cache_hit_ratio() * 100.0).clamp(0.0, 100.0);
        self.total_billed_usd = total_billed_usd;
    }

    pub fn taint_badge(&self) -> &'static str {
        match self.effective_taint {
            TaintLevel::TrustedUser => "TRUSTED",
            TaintLevel::LocalRepo => "LOCAL",
            TaintLevel::UntrustedExternal => "UNTRUSTED",
        }
    }
}

/// Classification of an urgent blocking item in the `Now` attention lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NowKind {
    PolicyApproval {
        principal: String,
        tool: String,
        target: String,
        taint: TaintLevel,
    },
    Escalation {
        source: String,
        reason: String,
    },
    MergeConflict {
        worktree: String,
        files: Vec<String>,
    },
}

/// Blocking human-attention item (`Now` lane): policy approvals, escalations, or 3-way merge conflicts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NowItem {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub kind: NowKind,
}

/// Classification of a non-blocking item in the `Next` attention lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NextKind {
    SubagentResult {
        agent_id: String,
        role: String,
        summary: String,
    },
    SwarmResult {
        swarm_id: String,
        summary: String,
    },
    QueuedFollowUp {
        source: String,
        text: String,
    },
}

/// Non-blocking item queued in the `Next` lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextItem {
    pub id: String,
    pub kind: NextKind,
}

impl NextItem {
    pub fn summary_line(&self) -> String {
        match &self.kind {
            NextKind::SubagentResult {
                agent_id,
                role,
                summary,
            } => format!("[NEXT subagent:{agent_id} ({role})] {summary}"),
            NextKind::SwarmResult { swarm_id, summary } => {
                format!("[NEXT swarm:{swarm_id}] {summary}")
            }
            NextKind::QueuedFollowUp { source, text } => {
                format!("[FOLLOW-UP {source}] {text}")
            }
        }
    }
}

/// Two-queue input submission mode (`Pi` pattern).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitMode {
    /// `Enter`: steer an active turn, start a new turn if idle, or dispatch `/clean`.
    Steer,
    /// `Alt+Enter`: queue a follow-up prompt to execute after the active loop settles.
    FollowUp,
}

/// Terminal key event decoded from raw stdin bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyEvent {
    Char(char),
    Backspace,
    Enter,
    AltEnter,
    Up,
    Down,
    Esc,
    CtrlC,
}

/// Semantic user actions emitted by the TUI toward `agathodaemond` or the local viewport.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum UserAction {
    StartTurn(String),
    Steer(String),
    FollowUp(String),
    Clean,
    ApproveNow { id: String },
    DenyNow { id: String, note: String },
    ScrollUp(usize),
    ScrollDown(usize),
    Quit,
}

/// Result of handling a [`KeyEvent`] against [`TuiState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputAction {
    /// Local UI buffer or scroll state changed; redraw without sending an IPC action.
    Redraw,
    /// Key had no effect.
    Noop,
    /// Emit a semantic [`UserAction`].
    Dispatch(UserAction),
}

/// Retained-mode 3-lane view model for the `agd` interactive terminal UI.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TuiState {
    pub now_lane: Vec<NowItem>,
    pub next_lane: Vec<NextItem>,
    pub ambient: AmbientTelemetry,
    pub stream_lines: Vec<String>,
    pub input_buffer: String,
    pub scroll_offset: usize,
    provisional_start_line: Option<usize>,
    provisional_buffer: String,
    next_followup_seq: u64,
}

impl TuiState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_active(&mut self, active: bool) {
        self.ambient.status = if active {
            ContinuumStatus::Active
        } else {
            ContinuumStatus::Idle
        };
    }

    pub fn push_now(&mut self, item: NowItem) {
        self.now_lane.push(item);
    }

    /// Approve a blocking `Now` item by ID, removing it from `now_lane`.
    pub fn approve_now(&mut self, id: &str) -> Option<UserAction> {
        let idx = self.now_lane.iter().position(|item| item.id == id)?;
        let removed = self.now_lane.remove(idx);
        Some(UserAction::ApproveNow { id: removed.id })
    }

    /// Deny a blocking `Now` item with a reason note routed inline back to the model.
    pub fn deny_now_with_note(&mut self, id: &str, note: impl Into<String>) -> Option<UserAction> {
        let idx = self.now_lane.iter().position(|item| item.id == id)?;
        let removed = self.now_lane.remove(idx);
        Some(UserAction::DenyNow {
            id: removed.id,
            note: note.into(),
        })
    }

    /// Begin buffering provisional assistant output (awaiting final `Stop` hook approval).
    pub fn begin_provisional_draft(&mut self) {
        if self.provisional_start_line.is_none() {
            self.provisional_start_line = Some(self.stream_lines.len());
            self.provisional_buffer.clear();
        }
    }

    /// Append a streamed token/chunk into the provisional assistant draft, updating
    /// `stream_lines` in place so unchanged prefix lines stay untouched for [`DiffRenderer`].
    pub fn append_provisional_delta(&mut self, delta: &str) {
        if self.provisional_start_line.is_none() {
            self.begin_provisional_draft();
        }
        self.provisional_buffer.push_str(delta);
        self.sync_provisional_lines();
    }

    /// Replace the active provisional draft (for example after a `Stop` hook veto retry).
    pub fn replace_provisional_draft(&mut self, text: impl Into<String>) {
        if self.provisional_start_line.is_none() {
            self.begin_provisional_draft();
        }
        self.provisional_buffer = text.into();
        self.sync_provisional_lines();
    }

    /// Discard the active provisional draft without committing it to `stream_lines`.
    pub fn discard_provisional_draft(&mut self) {
        if let Some(start) = self.provisional_start_line.take() {
            self.stream_lines.truncate(start);
        }
        self.provisional_buffer.clear();
    }

    /// Commit the provisional draft once all `Stop` hooks pass.
    pub fn commit_provisional_draft(&mut self) {
        self.provisional_start_line = None;
        self.provisional_buffer.clear();
    }

    /// Append a permanently committed line to `stream_lines`.
    pub fn commit_line(&mut self, line: impl Into<String>) {
        if self.provisional_start_line.is_some() {
            self.commit_provisional_draft();
        }
        self.stream_lines.push(line.into());
    }

    pub fn is_provisional(&self) -> bool {
        self.provisional_start_line.is_some()
    }

    pub fn provisional_range(&self) -> Option<Range<usize>> {
        self.provisional_start_line
            .map(|start| start..self.stream_lines.len())
    }

    /// Submit `input_buffer` under two-queue semantics (`Enter` = Steer/Start/Clean, `Alt+Enter` = FollowUp).
    pub fn handle_key_submit(&mut self, mode: SubmitMode) -> Option<UserAction> {
        let raw = std::mem::take(&mut self.input_buffer);
        let text = raw.trim().to_string();
        if text.is_empty() {
            return None;
        }

        if mode == SubmitMode::Steer {
            if text == "/clean" {
                return Some(UserAction::Clean);
            }
            if let Some(rest) = text.strip_prefix("/approve ") {
                let id = rest.trim();
                if !id.is_empty() {
                    return self.approve_now(id);
                }
            }
            if let Some(rest) = text.strip_prefix("/deny ") {
                let mut parts = rest.trim().splitn(2, char::is_whitespace);
                if let Some(id) = parts.next().filter(|s| !s.is_empty()) {
                    let note = parts.next().unwrap_or("denied by user").trim();
                    return self.deny_now_with_note(id, note);
                }
            }
        }

        match mode {
            SubmitMode::Steer => match self.ambient.status {
                ContinuumStatus::Active => Some(UserAction::Steer(text)),
                ContinuumStatus::Idle => Some(UserAction::StartTurn(text)),
            },
            SubmitMode::FollowUp => {
                self.next_followup_seq += 1;
                self.next_lane.push(NextItem {
                    id: format!("followup-{}", self.next_followup_seq),
                    kind: NextKind::QueuedFollowUp {
                        source: "tui".to_string(),
                        text: text.clone(),
                    },
                });
                Some(UserAction::FollowUp(text))
            }
        }
    }

    /// Process a single decoded [`KeyEvent`].
    pub fn handle_key(&mut self, key: KeyEvent) -> InputAction {
        match key {
            KeyEvent::Char(ch) => {
                self.input_buffer.push(ch);
                InputAction::Redraw
            }
            KeyEvent::Backspace => {
                if self.input_buffer.pop().is_some() {
                    InputAction::Redraw
                } else {
                    InputAction::Noop
                }
            }
            KeyEvent::Enter => match self.handle_key_submit(SubmitMode::Steer) {
                Some(action) => InputAction::Dispatch(action),
                None => InputAction::Noop,
            },
            KeyEvent::AltEnter => match self.handle_key_submit(SubmitMode::FollowUp) {
                Some(action) => InputAction::Dispatch(action),
                None => InputAction::Noop,
            },
            KeyEvent::Up => {
                self.scroll_offset = self.scroll_offset.saturating_add(1);
                InputAction::Dispatch(UserAction::ScrollUp(1))
            }
            KeyEvent::Down => {
                self.scroll_offset = self.scroll_offset.saturating_sub(1);
                InputAction::Dispatch(UserAction::ScrollDown(1))
            }
            KeyEvent::Esc => {
                if self.input_buffer.is_empty() {
                    InputAction::Noop
                } else {
                    self.input_buffer.clear();
                    InputAction::Redraw
                }
            }
            KeyEvent::CtrlC => InputAction::Dispatch(UserAction::Quit),
        }
    }

    fn sync_provisional_lines(&mut self) {
        let Some(start) = self.provisional_start_line else {
            return;
        };
        self.stream_lines.truncate(start);
        if self.provisional_buffer.is_empty() {
            return;
        }
        for line in self.provisional_buffer.split('\n') {
            self.stream_lines.push(line.to_string());
        }
    }
}

/// Decode one [`KeyEvent`] from a raw terminal byte slice, returning `(event, bytes_consumed)`.
pub fn parse_key_sequence(bytes: &[u8]) -> Option<(KeyEvent, usize)> {
    let &first = bytes.first()?;
    match first {
        0x03 => Some((KeyEvent::CtrlC, 1)),
        b'\r' | b'\n' => Some((KeyEvent::Enter, 1)),
        0x7f | 0x08 => Some((KeyEvent::Backspace, 1)),
        0x1b => {
            if bytes.len() >= 2 && (bytes[1] == b'\r' || bytes[1] == b'\n') {
                Some((KeyEvent::AltEnter, 2))
            } else if bytes.len() >= 3 && bytes[1] == b'[' {
                match bytes[2] {
                    b'A' => Some((KeyEvent::Up, 3)),
                    b'B' => Some((KeyEvent::Down, 3)),
                    _ => Some((KeyEvent::Esc, 1)),
                }
            } else {
                Some((KeyEvent::Esc, 1))
            }
        }
        _ => {
            let s = std::str::from_utf8(bytes).ok()?;
            let ch = s.chars().next()?;
            Some((KeyEvent::Char(ch), ch.len_utf8()))
        }
    }
}

/// Differential ANSI line renderer comparing each virtual frame against the previous frame
/// and emitting cursor-move + line-clear sequences strictly for changed rows.
#[derive(Debug, Clone, Default)]
pub struct DiffRenderer {
    prev_lines: Vec<String>,
    prev_width: u16,
    prev_height: u16,
}

impl DiffRenderer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop cached frame state so the next [`Self::render`] emits every row.
    pub fn invalidate(&mut self) {
        self.prev_lines.clear();
        self.prev_width = 0;
        self.prev_height = 0;
    }

    pub fn last_frame_lines(&self) -> &[String] {
        &self.prev_lines
    }

    /// Build the `(width, height)` grid of ANSI-styled lines without mutating diff state.
    pub fn render_lines(&self, state: &TuiState, width: u16, height: u16) -> Vec<String> {
        let w = usize::from(width);
        let h = usize::from(height);
        if w == 0 || h == 0 {
            return Vec::new();
        }

        let mut rows = Vec::with_capacity(h);

        // Row 0: Ambient status bar (always present).
        rows.push(render_ambient_bar(&state.ambient, w));
        if h == 1 {
            return rows;
        }

        // Bottom row reserved for input prompt.
        let input_row = render_input_line(state, w);
        let remaining_after_top_and_bottom = h.saturating_sub(2);

        // Optional Now urgent banner immediately below Ambient when non-empty.
        let mut now_rows = Vec::new();
        if !state.now_lane.is_empty() && remaining_after_top_and_bottom > 0 {
            let max_now_rows = (remaining_after_top_and_bottom / 3)
                .max(1)
                .min(state.now_lane.len() + 1)
                .min(remaining_after_top_and_bottom);
            now_rows.push(render_now_header(state.now_lane.len(), w));
            for item in state.now_lane.iter().take(max_now_rows.saturating_sub(1)) {
                now_rows.push(render_now_item(item, w));
            }
        }
        let now_count = now_rows.len();
        rows.extend(now_rows);

        // Middle pane: scrollable Stream + Next lane.
        let middle_height = remaining_after_top_and_bottom.saturating_sub(now_count);
        if middle_height > 0 {
            let middle_rows = render_middle_pane(state, w, middle_height);
            rows.extend(middle_rows);
        }

        // Bottom row: input prompt.
        rows.push(input_row);
        rows
    }

    /// Render `state` into `(width, height)` and emit ANSI escape sequences ONLY for lines
    /// that changed compared to the previous rendered frame.
    ///
    /// Returns an empty `String` (`0` bytes) when the rendered frame is identical to the
    /// previous frame.
    pub fn render(&mut self, state: &TuiState, width: u16, height: u16) -> String {
        let next_lines = self.render_lines(state, width, height);
        let size_changed = self.prev_width != width || self.prev_height != height;

        let mut out = String::new();
        for (idx, line) in next_lines.iter().enumerate() {
            let changed = size_changed
                || self
                    .prev_lines
                    .get(idx)
                    .is_none_or(|prev| prev != line);
            if changed {
                let row_1based = idx + 1;
                let _ = write!(out, "\x1b[{row_1based};1H\x1b[2K{line}");
            }
        }

        self.prev_lines = next_lines;
        self.prev_width = width;
        self.prev_height = height;
        out
    }
}

fn truncate_plain(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn pad_plain(text: &str, width: usize) -> String {
    let truncated = truncate_plain(text, width);
    let len = truncated.chars().count();
    if len < width {
        let mut out = truncated;
        out.extend(std::iter::repeat_n(' ', width - len));
        out
    } else {
        truncated
    }
}

fn render_ambient_bar(ambient: &AmbientTelemetry, width: usize) -> String {
    let shards = if ambient.mounted_shards.is_empty() {
        "none".to_string()
    } else {
        ambient
            .mounted_shards
            .iter()
            .map(MountedShardBadge::format_badge)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let model_part = ambient
        .active_model
        .as_deref()
        .map(|m| format!(" | {m}"))
        .unwrap_or_default();
    let plain = format!(
        " agd [{}] | {} | KV:{:.1}% | ${:.4} | W:{}{} | shards: {} ",
        ambient.status.badge(),
        ambient.taint_badge(),
        ambient.kv_cache_hit_pct,
        ambient.total_billed_usd,
        ambient.active_workers,
        model_part,
        shards,
    );
    let bg = match ambient.effective_taint {
        TaintLevel::UntrustedExternal => "\x1b[1;41;37m",
        TaintLevel::LocalRepo => "\x1b[1;44;37m",
        TaintLevel::TrustedUser => "\x1b[1;42;30m",
    };
    format!("{bg}{}\x1b[0m", pad_plain(&plain, width))
}

fn render_now_header(count: usize, width: usize) -> String {
    let plain = format!(
        " ! NOW ATTENTION REQUIRED ({count}) — /approve <id> | /deny <id> <reason> "
    );
    format!("\x1b[1;43;30m{}\x1b[0m", pad_plain(&plain, width))
}

fn render_now_item(item: &NowItem, width: usize) -> String {
    let tag = match &item.kind {
        NowKind::PolicyApproval { tool, target, .. } => format!("APPROVE {tool}:{target}"),
        NowKind::Escalation { source, .. } => format!("ESCALATION {source}"),
        NowKind::MergeConflict { worktree, files } => {
            format!("CONFLICT {worktree} ({} files)", files.len())
        }
    };
    let plain = format!(" [{}] {} — {} ({})", item.id, tag, item.title, item.detail);
    format!("\x1b[1;31m{}\x1b[0m", truncate_plain(&plain, width))
}

fn render_middle_pane(state: &TuiState, width: usize, height: usize) -> Vec<String> {
    let next_reserve = if state.next_lane.is_empty() || height < 3 {
        0
    } else {
        state.next_lane.len().min((height / 3).max(1))
    };
    let stream_height = height.saturating_sub(next_reserve);

    let total_stream = state.stream_lines.len();
    let max_scroll = total_stream.saturating_sub(stream_height);
    let clamped_scroll = state.scroll_offset.min(max_scroll);
    let end = total_stream.saturating_sub(clamped_scroll);
    let start = end.saturating_sub(stream_height);

    let provisional_range = state.provisional_range();
    let mut rows = Vec::with_capacity(height);

    for (offset, raw) in state.stream_lines[start..end].iter().enumerate() {
        let idx = start + offset;
        let is_prov = provisional_range
            .as_ref()
            .is_some_and(|range| range.contains(&idx));
        if is_prov {
            let line = format!("[draft] {raw}");
            rows.push(format!("\x1b[2;3;33m{}\x1b[0m", truncate_plain(&line, width)));
        } else {
            rows.push(truncate_plain(raw, width));
        }
    }

    while rows.len() < stream_height {
        rows.push(String::new());
    }

    if next_reserve > 0 {
        for item in state.next_lane.iter().take(next_reserve) {
            let summary = item.summary_line();
            rows.push(format!("\x1b[36m{}\x1b[0m", truncate_plain(&summary, width)));
        }
    }

    rows
}

fn render_input_line(state: &TuiState, width: usize) -> String {
    let prefix = match state.ambient.status {
        ContinuumStatus::Active => "[STEER] > ",
        ContinuumStatus::Idle => "[IDLE]  > ",
    };
    let prefix_chars = prefix.chars().count();
    let available = width.saturating_sub(prefix_chars);
    let buf_chars = state.input_buffer.chars().count();
    let visible_input: String = if buf_chars > available {
        state
            .input_buffer
            .chars()
            .skip(buf_chars - available)
            .collect()
    } else {
        state.input_buffer.clone()
    };
    let plain = format!("{prefix}{visible_input}");
    format!("\x1b[1;37m{}\x1b[0m", truncate_plain(&plain, width))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_emits_start_turn_when_idle_and_steer_when_active() {
        let mut state = TuiState::new();
        state.input_buffer = "inspect workspace".to_string();
        let act = state.handle_key_submit(SubmitMode::Steer);
        assert_eq!(act, Some(UserAction::StartTurn("inspect workspace".into())));
        assert!(state.input_buffer.is_empty());

        state.set_active(true);
        state.input_buffer = "focus on tests".to_string();
        let act2 = state.handle_key_submit(SubmitMode::Steer);
        assert_eq!(act2, Some(UserAction::Steer("focus on tests".into())));
        assert!(state.input_buffer.is_empty());
    }

    #[test]
    fn alt_enter_emits_follow_up_and_queues_next_item() {
        let mut state = TuiState::new();
        state.set_active(true);
        state.input_buffer = "run clippy afterwards".to_string();

        let act = state.handle_key(KeyEvent::AltEnter);
        assert_eq!(
            act,
            InputAction::Dispatch(UserAction::FollowUp("run clippy afterwards".into()))
        );
        assert!(state.input_buffer.is_empty());
        assert_eq!(state.next_lane.len(), 1);
        assert!(matches!(
            &state.next_lane[0].kind,
            NextKind::QueuedFollowUp { text, .. } if text == "run clippy afterwards"
        ));
    }

    #[test]
    fn slash_clean_dispatches_clean_action() {
        let mut state = TuiState::new();
        state.set_active(true);
        state.input_buffer = " /clean ".to_string();

        let act = state.handle_key(KeyEvent::Enter);
        assert_eq!(act, InputAction::Dispatch(UserAction::Clean));
        assert!(state.input_buffer.is_empty());
    }

    #[test]
    fn provisional_draft_streaming_replacement_and_commit() {
        let mut state = TuiState::new();
        state.commit_line("User: check status");
        state.begin_provisional_draft();
        state.append_provisional_delta("Drafting");
        state.append_provisional_delta(" response");

        assert!(state.is_provisional());
        assert_eq!(state.provisional_range(), Some(1..2));
        assert_eq!(
            state.stream_lines,
            vec!["User: check status", "Drafting response"]
        );

        // Simulate Stop hook veto replacement before commit.
        state.replace_provisional_draft("Revised line 1\nRevised line 2");
        assert!(state.is_provisional());
        assert_eq!(state.provisional_range(), Some(1..3));
        assert_eq!(
            state.stream_lines,
            vec!["User: check status", "Revised line 1", "Revised line 2"]
        );

        state.commit_provisional_draft();
        assert!(!state.is_provisional());
        assert_eq!(state.provisional_range(), None);
        assert_eq!(
            state.stream_lines,
            vec!["User: check status", "Revised line 1", "Revised line 2"]
        );
    }

    #[test]
    fn now_lane_approve_and_deny_with_note() {
        let mut state = TuiState::new();
        state.push_now(NowItem {
            id: "req-1".into(),
            title: "Allow network egress".into(),
            detail: "curl https://example.com".into(),
            kind: NowKind::PolicyApproval {
                principal: "continuum".into(),
                tool: "bash".into(),
                target: "https://example.com".into(),
                taint: TaintLevel::UntrustedExternal,
            },
        });
        state.push_now(NowItem {
            id: "req-2".into(),
            title: "3-way merge conflict".into(),
            detail: "src/main.rs".into(),
            kind: NowKind::MergeConflict {
                worktree: "agent-1".into(),
                files: vec!["src/main.rs".into()],
            },
        });

        assert_eq!(
            state.approve_now("req-1"),
            Some(UserAction::ApproveNow { id: "req-1".into() })
        );
        assert_eq!(state.now_lane.len(), 1);

        assert_eq!(
            state.deny_now_with_note("req-2", "resolve manually"),
            Some(UserAction::DenyNow {
                id: "req-2".into(),
                note: "resolve manually".into(),
            })
        );
        assert!(state.now_lane.is_empty());
    }

    #[test]
    fn diff_renderer_first_frame_all_rows_identical_zero_bytes_and_single_line_diff() {
        let mut state = TuiState::new();
        state.ambient.mounted_shards.push(MountedShardBadge {
            name: "project:agd".into(),
            pinned: true,
            stale: false,
            taint: TaintLevel::LocalRepo,
        });
        state.ambient.effective_taint = TaintLevel::LocalRepo;
        state.commit_line("line zero");
        state.begin_provisional_draft();
        state.append_provisional_delta("streaming");

        let mut renderer = DiffRenderer::new();

        // First frame emits all 12 rows (1-based rows 1..=12).
        let frame1 = renderer.render(&state, 80, 12);
        for row in 1..=12 {
            let marker = format!("\x1b[{row};1H\x1b[2K");
            assert!(
                frame1.contains(&marker),
                "first frame missing cursor update for row {row}"
            );
        }

        // Second identical frame emits 0 bytes.
        let frame2 = renderer.render(&state, 80, 12);
        assert!(
            frame2.is_empty(),
            "identical frame should emit 0 bytes, got {} bytes",
            frame2.len()
        );

        // Streaming 1 line update on the second stream line (row 3 in 1-based terminal coords:
        // row 1 = Ambient bar, row 2 = "line zero", row 3 = "[draft] streaming").
        state.append_provisional_delta(" +token");
        let frame3 = renderer.render(&state, 80, 12);
        assert!(!frame3.is_empty());

        let updates: Vec<_> = frame3.match_indices(";1H\x1b[2K").collect();
        assert_eq!(
            updates.len(),
            1,
            "expected exactly 1 changed row update, got {}: {frame3:?}",
            updates.len()
        );
        assert!(
            frame3.starts_with("\x1b[3;1H\x1b[2K"),
            "expected update strictly on row 3, got: {frame3:?}"
        );
        assert!(frame3.contains("[draft] streaming +token"));
    }

    #[test]
    fn key_sequence_parser_handles_alt_enter_arrows_and_utf8() {
        assert_eq!(parse_key_sequence(b"\r"), Some((KeyEvent::Enter, 1)));
        assert_eq!(parse_key_sequence(b"\x1b\r"), Some((KeyEvent::AltEnter, 2)));
        assert_eq!(parse_key_sequence(b"\x1b[A"), Some((KeyEvent::Up, 3)));
        assert_eq!(parse_key_sequence(b"\x1b[B"), Some((KeyEvent::Down, 3)));
        assert_eq!(parse_key_sequence(b"\x7f"), Some((KeyEvent::Backspace, 1)));
        assert_eq!(parse_key_sequence("λ".as_bytes()), Some((KeyEvent::Char('λ'), 2)));
    }
}
