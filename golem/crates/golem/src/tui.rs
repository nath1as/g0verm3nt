//! Retained-mode differential terminal UI (`Pi` pattern) and 3-lane attention view model
//! (`Aperture` pattern: `Now` / `Next` / `Ambient`).
//!
//! Renders [`TuiState`] into a fixed `(width, height)` grid of ANSI-styled lines and emits
//! cursor-move + line-clear escape sequences strictly for rows whose rendered line changed
//! since the previous frame.

use std::fmt::Write as _;
use std::ops::Range;

use crate::commands::{self, UiEffect};
use agd_proto::UsageReport;
use agd_proto::{Secret, TaintLevel};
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
    #[serde(default)]
    pub kv_history: Vec<u8>,
    /// The daemon connection is down and being re-established; shown instead of the status.
    #[serde(default)]
    pub reconnecting: bool,
    /// One-line connection problem (e.g. a hosted-access failure) shown in the bar.
    #[serde(default)]
    pub notice: Option<String>,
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
            kv_history: Vec::new(),
            reconnecting: false,
            notice: None,
        }
    }
}

impl AmbientTelemetry {
    /// Update KV cache hit percentage and total billed USD from a provider [`UsageReport`].
    pub fn update_from_usage(&mut self, usage: &UsageReport, total_billed_usd: f64) {
        let pct = (usage.cache_hit_ratio() * 100.0).clamp(0.0, 100.0);
        self.kv_cache_hit_pct = pct;
        self.total_billed_usd = total_billed_usd;
        self.push_kv_sample(pct);
    }

    /// Push a KV cache hit percentage sample (`0..=100`) into the bounded 8-sample history.
    pub fn push_kv_sample(&mut self, pct: f64) {
        let sample = pct.clamp(0.0, 100.0).round() as u8;
        if self.kv_history.len() >= 8 {
            let excess = self.kv_history.len() - 7;
            self.kv_history.drain(..excess);
        }
        self.kv_history.push(sample);
    }

    /// Render the recent KV-cache hit history as a Unicode block sparkline (`▁`..`█`).
    pub fn kv_sparkline(&self) -> String {
        const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        self.kv_history
            .iter()
            .map(|&sample| {
                let clamped = usize::from(sample.min(100));
                let idx = (clamped * 7 + 50) / 100;
                BARS[idx.min(7)]
            })
            .collect()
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
    /// golem's own guard asks before running a server-requested operation on this machine.
    /// Answered with `/approve <id>`, `/approve <id> always` or `/deny <id>`.
    GuardQuestion {
        operation: String,
        subject: String,
        why: String,
        /// Whether "always" is offered (commands only).
        can_always: bool,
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
    Tab,
    Up,
    Down,
    PageUp,
    PageDown,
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
    ApproveNow {
        id: String,
    },
    /// `/approve <id> always`: approve and remember (guard questions about commands).
    ApproveAlways {
        id: String,
    },
    DenyNow {
        id: String,
        note: String,
    },
    MountShard {
        shard: String,
        name: Option<String>,
        pin: bool,
    },
    UnmountShard {
        target: String,
    },
    RefreshShard {
        target: Option<String>,
    },
    ListShards,
    Status,
    ListIntentions,
    CancelIntention {
        id: String,
    },
    SwitchModel {
        model: String,
    },
    /// `/provider` with no argument: list the providers.
    ProviderList,
    /// `/provider remove <name>` / `/logout <name>`.
    ProviderRemove {
        name: String,
    },
    /// The key typed at the masked prompt. Deliberately not serialisable.
    #[serde(skip)]
    SetProviderKey {
        provider: String,
        secret: Secret,
    },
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

/// Masked entry of one provider's API key (`/provider add <name>`, `/login <name>`).
///
/// The typed characters live only here, never in [`TuiState::input_buffer`], so nothing that
/// reads the input line (the hint line, tab completion, command parsing, a debug dump of the
/// state) can see them. `Debug` shows the provider and the length, the buffer is zeroed on drop.
#[derive(Clone)]
pub struct SecretEntry {
    provider: String,
    buffer: zeroize::Zeroizing<String>,
}

impl SecretEntry {
    pub fn new(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            buffer: zeroize::Zeroizing::new(String::new()),
        }
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// How many characters were typed (what the prompt shows as bullets).
    pub fn len(&self) -> usize {
        self.buffer.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    fn push(&mut self, ch: char) {
        if !ch.is_control() {
            self.buffer.push(ch);
        }
    }

    fn pop(&mut self) -> bool {
        self.buffer.pop().is_some()
    }

    /// Move the typed text out, leaving the entry empty. `None` when nothing was typed.
    fn take_secret(&mut self) -> Option<Secret> {
        let text = std::mem::take(&mut *self.buffer);
        (!text.is_empty()).then(|| Secret::new(text))
    }
}

impl std::fmt::Debug for SecretEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretEntry")
            .field("provider", &self.provider)
            .field("typed_chars", &self.len())
            .finish()
    }
}

impl PartialEq for SecretEntry {
    /// Provider and length only: the content is never compared or exposed.
    fn eq(&self, other: &Self) -> bool {
        self.provider == other.provider && self.len() == other.len()
    }
}

/// Retained-mode 3-lane view model for the `agd` interactive terminal UI.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TuiState {
    pub now_lane: Vec<NowItem>,
    pub next_lane: Vec<NextItem>,
    pub ambient: AmbientTelemetry,
    pub stream_lines: Vec<String>,
    pub input_buffer: String,
    /// Masked secret entry in progress; while `Some`, keys go here and the input line shows
    /// bullets. Never serialised.
    #[serde(skip)]
    pub secret_entry: Option<SecretEntry>,
    pub scroll_offset: usize,
    #[serde(default)]
    pub inspector_open: bool,
    #[serde(default)]
    pub inspector_filter: Option<String>,
    provisional_start_line: Option<usize>,
    provisional_buffer: String,
    next_followup_seq: u64,
    /// Capabilities from the daemon's `Welcome`; `None` until known (all commands visible).
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
    /// The daemon's pending approvals as displayed, by id (what an approval is remembered
    /// against by the guard). Not part of the view.
    #[serde(skip)]
    pub approval_meta: std::collections::HashMap<String, agd_proto::PendingApproval>,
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
        use zeroize::Zeroize as _;
        let mut raw = std::mem::take(&mut self.input_buffer);
        let mut text = raw.trim().to_string();
        if text.is_empty() {
            return None;
        }

        // `//text` is the escape for a prompt that starts with a literal slash.
        let text = match text.strip_prefix('/') {
            Some(rest) if rest.starts_with('/') => rest.to_string(),
            Some(_) => {
                if mode == SubmitMode::Steer {
                    let action = commands::dispatch(self, &text);
                    // A command line may have carried a key by mistake: nothing keeps a copy.
                    text.zeroize();
                    raw.zeroize();
                    return action;
                }
                self.commit_line(
                    "[error] slash commands run with Enter (use // for a literal leading slash)",
                );
                return None;
            }
            None => text,
        };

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

    /// Apply the local effect of a slash command.
    pub fn apply_effect(&mut self, effect: UiEffect) {
        match effect {
            UiEffect::Nothing => {}
            UiEffect::Lines(lines) => {
                for line in lines {
                    self.commit_line(line);
                }
            }
            UiEffect::ToggleInspector => {
                self.inspector_open = !self.inspector_open;
                self.inspector_filter = None;
            }
            UiEffect::CloseInspector => {
                self.inspector_open = false;
                self.inspector_filter = None;
            }
            UiEffect::FilterInspector(filter) => {
                self.inspector_open = true;
                self.inspector_filter = Some(filter);
            }
            UiEffect::BeginSecretEntry(provider) => {
                self.secret_entry = Some(SecretEntry::new(provider));
            }
        }
    }

    /// Record the capabilities announced in the daemon's `Welcome`.
    pub fn set_capabilities(&mut self, capabilities: Vec<String>) {
        self.capabilities = Some(capabilities);
    }

    /// Process a single decoded [`KeyEvent`].
    pub fn handle_key(&mut self, key: KeyEvent) -> InputAction {
        if self.secret_entry.is_some() {
            return self.handle_secret_key(key);
        }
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
            KeyEvent::Enter => {
                let had_input = !self.input_buffer.is_empty();
                match self.handle_key_submit(SubmitMode::Steer) {
                    Some(action) => InputAction::Dispatch(action),
                    None if had_input => InputAction::Redraw,
                    None => InputAction::Noop,
                }
            }
            KeyEvent::AltEnter => {
                let had_input = !self.input_buffer.is_empty();
                match self.handle_key_submit(SubmitMode::FollowUp) {
                    Some(action) => InputAction::Dispatch(action),
                    None if had_input => InputAction::Redraw,
                    None => InputAction::Noop,
                }
            }
            KeyEvent::Tab => match commands::complete(self, &self.input_buffer) {
                Some(new) => {
                    self.input_buffer = new;
                    InputAction::Redraw
                }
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
            KeyEvent::PageUp => {
                self.scroll_offset = self.scroll_offset.saturating_add(10);
                InputAction::Dispatch(UserAction::ScrollUp(10))
            }
            KeyEvent::PageDown => {
                self.scroll_offset = self.scroll_offset.saturating_sub(10);
                InputAction::Dispatch(UserAction::ScrollDown(10))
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

    /// Keys while a secret is being typed: characters are collected (shown as bullets), Enter
    /// submits, Esc cancels. Nothing else is interpreted, so no command, completion or scroll
    /// can read or react to the key.
    fn handle_secret_key(&mut self, key: KeyEvent) -> InputAction {
        let Some(entry) = self.secret_entry.as_mut() else {
            return InputAction::Noop;
        };
        match key {
            KeyEvent::Char(ch) => {
                entry.push(ch);
                InputAction::Redraw
            }
            KeyEvent::Backspace => {
                if entry.pop() {
                    InputAction::Redraw
                } else {
                    InputAction::Noop
                }
            }
            KeyEvent::Enter => {
                let mut entry = self.secret_entry.take().expect("checked above");
                let provider = entry.provider().to_string();
                match entry.take_secret() {
                    Some(secret) => {
                        InputAction::Dispatch(UserAction::SetProviderKey { provider, secret })
                    }
                    None => {
                        self.commit_line(format!("{provider}: no key entered, cancelled"));
                        InputAction::Redraw
                    }
                }
            }
            KeyEvent::Esc => {
                let provider = entry.provider().to_string();
                // Dropping the entry zeroes the buffer.
                self.secret_entry = None;
                self.commit_line(format!("{provider}: cancelled"));
                InputAction::Redraw
            }
            KeyEvent::CtrlC => InputAction::Dispatch(UserAction::Quit),
            KeyEvent::AltEnter
            | KeyEvent::Tab
            | KeyEvent::Up
            | KeyEvent::Down
            | KeyEvent::PageUp
            | KeyEvent::PageDown => InputAction::Noop,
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
        b'\t' => Some((KeyEvent::Tab, 1)),
        0x1b => {
            if bytes.len() >= 2 && (bytes[1] == b'\r' || bytes[1] == b'\n') {
                Some((KeyEvent::AltEnter, 2))
            } else if bytes.len() >= 4 && bytes[1] == b'[' && bytes[3] == b'~' {
                match bytes[2] {
                    b'5' => Some((KeyEvent::PageUp, 4)),
                    b'6' => Some((KeyEvent::PageDown, 4)),
                    _ => Some((KeyEvent::Esc, 1)),
                }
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
            let changed = size_changed || self.prev_lines.get(idx).is_none_or(|prev| prev != line);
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

fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;

    for word in text.split_whitespace() {
        let word_len = word.chars().count();
        if count > 0 && count + 1 + word_len <= width {
            current.push(' ');
            current.push_str(word);
            count += 1 + word_len;
        } else if word_len <= width {
            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
            }
            current.push_str(word);
            count = word_len;
        } else {
            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                count = 0;
            }
            for ch in word.chars() {
                if count == width {
                    lines.push(std::mem::take(&mut current));
                    count = 0;
                }
                current.push(ch);
                count += 1;
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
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
    let kv_part = if ambient.kv_history.is_empty() {
        format!("KV:{:.1}%", ambient.kv_cache_hit_pct)
    } else {
        format!(
            "KV:{:.1}% {}",
            ambient.kv_cache_hit_pct,
            ambient.kv_sparkline()
        )
    };
    let notice_part = ambient
        .notice
        .as_deref()
        .map(|n| format!(" | {n}"))
        .unwrap_or_default();
    let plain = format!(
        " golem [{}] | {} | {} | ${:.4} | W:{}{} | shards: {}{} ",
        if ambient.reconnecting {
            "RECONNECTING"
        } else if ambient.notice.is_some() {
            "OFFLINE"
        } else {
            ambient.status.badge()
        },
        ambient.taint_badge(),
        kv_part,
        ambient.total_billed_usd,
        ambient.active_workers,
        model_part,
        shards,
        notice_part,
    );
    let bg = match ambient.effective_taint {
        TaintLevel::UntrustedExternal => "\x1b[1;41;37m",
        TaintLevel::LocalRepo => "\x1b[1;44;37m",
        TaintLevel::TrustedUser => "\x1b[1;42;30m",
    };
    format!("{bg}{}\x1b[0m", pad_plain(&plain, width))
}

fn render_now_header(count: usize, width: usize) -> String {
    let plain =
        format!(" ! NOW ATTENTION REQUIRED ({count}) — /approve <id> | /deny <id> <reason> ");
    format!("\x1b[1;43;30m{}\x1b[0m", pad_plain(&plain, width))
}

fn render_now_item(item: &NowItem, width: usize) -> String {
    let tag = match &item.kind {
        NowKind::PolicyApproval { tool, target, .. } => format!("APPROVE {tool}:{target}"),
        NowKind::Escalation { source, .. } => format!("ESCALATION {source}"),
        NowKind::MergeConflict { worktree, files } => {
            format!("CONFLICT {worktree} ({} files)", files.len())
        }
        NowKind::GuardQuestion {
            operation,
            subject,
            why,
            can_always,
        } => {
            let always = if *can_always {
                " | /approve <id> always"
            } else {
                ""
            };
            let plain = format!(
                " [{}] ASK {operation}: {subject} -- {why} (/approve <id> | /deny <id>{always})",
                item.id
            );
            return format!("\x1b[1;35m{}\x1b[0m", truncate_plain(&plain, width));
        }
    };
    let plain = format!(" [{}] {} — {} ({})", item.id, tag, item.title, item.detail);
    format!("\x1b[1;31m{}\x1b[0m", truncate_plain(&plain, width))
}

fn render_inspector_drawer(state: &TuiState, width: usize, max_rows: usize) -> Vec<String> {
    if max_rows == 0 || width == 0 {
        return Vec::new();
    }
    let header = match state.inspector_filter.as_deref() {
        Some(f) => format!(" [INSPECTOR filter={f} — /inspect off to close] "),
        None => " [INSPECTOR — /inspect off to close] ".to_string(),
    };
    let mut rows = Vec::with_capacity(max_rows);
    rows.push(format!("\x1b[1;44;37m{}\x1b[0m", pad_plain(&header, width)));
    if max_rows == 1 {
        return rows;
    }

    let filter = state.inspector_filter.as_deref();
    let matches_filter = |haystack: &str| filter.is_none_or(|f| haystack.contains(f));

    let mut entries = Vec::new();
    for item in &state.now_lane {
        let line = match &item.kind {
            NowKind::PolicyApproval {
                principal,
                tool,
                target,
                taint,
            } => format!(
                "NOW [{}] {} | principal={} tool={} taint={:?} target={} | {}",
                item.id, item.title, principal, tool, taint, target, item.detail
            ),
            NowKind::Escalation { source, reason } => format!(
                "NOW [{}] {} | source={} reason={} | {}",
                item.id, item.title, source, reason, item.detail
            ),
            NowKind::GuardQuestion {
                operation,
                subject,
                why,
                ..
            } => format!(
                "NOW [{}] guard asks to {} | {} | why: {}",
                item.id, operation, subject, why
            ),
            NowKind::MergeConflict { worktree, files } => format!(
                "NOW [{}] {} | worktree={} files=[{}] | {}",
                item.id,
                item.title,
                worktree,
                files.join(", "),
                item.detail
            ),
        };
        if matches_filter(&line) || matches_filter(&item.id) {
            entries.push(line);
        }
    }

    for item in &state.next_lane {
        let line = format!("NEXT [{}] {}", item.id, item.summary_line());
        if matches_filter(&line) {
            entries.push(line);
        }
    }

    for shard in &state.ambient.mounted_shards {
        let line = format!(
            "SHARD {} | taint={:?} pinned={} stale={}",
            shard.format_badge(),
            shard.taint,
            shard.pinned,
            shard.stale
        );
        if matches_filter(&line) {
            entries.push(line);
        }
    }

    if entries.is_empty() {
        entries.push(match filter {
            Some(f) => format!("(no matching Now/Next items or shards for '{f}')"),
            None => "(no Now/Next items or mounted shards)".to_string(),
        });
    }

    'outer: for entry in entries {
        for wrapped in wrap_plain(&entry, width) {
            rows.push(format!("\x1b[36m{wrapped}\x1b[0m"));
            if rows.len() >= max_rows {
                break 'outer;
            }
        }
    }

    rows
}

fn render_middle_pane(state: &TuiState, width: usize, height: usize) -> Vec<String> {
    let inspector_rows = if state.inspector_open && height >= 4 {
        let max_inspector = (height / 2).clamp(2, 8);
        render_inspector_drawer(state, width, max_inspector)
    } else {
        Vec::new()
    };
    let inspector_count = inspector_rows.len();
    let after_inspector = height.saturating_sub(inspector_count);

    let next_reserve = if state.next_lane.is_empty() || after_inspector < 3 {
        0
    } else {
        state.next_lane.len().min((after_inspector / 3).max(1))
    };
    let stream_height = after_inspector.saturating_sub(next_reserve);

    let total_stream = state.stream_lines.len();
    let max_scroll = total_stream.saturating_sub(stream_height);
    let clamped_scroll = state.scroll_offset.min(max_scroll);
    let end = total_stream.saturating_sub(clamped_scroll);
    let start = end.saturating_sub(stream_height);

    let provisional_range = state.provisional_range();
    let mut rows = Vec::with_capacity(height);
    rows.extend(inspector_rows);

    for (offset, raw) in state.stream_lines[start..end].iter().enumerate() {
        let idx = start + offset;
        let is_prov = provisional_range
            .as_ref()
            .is_some_and(|range| range.contains(&idx));
        if is_prov {
            let line = format!("[draft] {raw}");
            rows.push(format!(
                "\x1b[2;3;33m{}\x1b[0m",
                truncate_plain(&line, width)
            ));
        } else {
            rows.push(truncate_plain(raw, width));
        }
    }

    let target_before_next = inspector_count + stream_height;
    while rows.len() < target_before_next {
        rows.push(String::new());
    }

    if next_reserve > 0 {
        for item in state.next_lane.iter().take(next_reserve) {
            let summary = item.summary_line();
            rows.push(format!(
                "\x1b[36m{}\x1b[0m",
                truncate_plain(&summary, width)
            ));
        }
    }

    rows
}

fn render_input_line(state: &TuiState, width: usize) -> String {
    if let Some(entry) = &state.secret_entry {
        let prefix = format!("API key for {}: ", entry.provider());
        let available = width.saturating_sub(prefix.chars().count());
        let bullets: String = "•".repeat(entry.len().min(available));
        let plain = format!("{prefix}{bullets}");
        return format!("\x1b[1;33m{}\x1b[0m", truncate_plain(&plain, width));
    }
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

    if state.input_buffer.starts_with('/')
        && !state.input_buffer.chars().any(char::is_whitespace)
        && buf_chars < available
    {
        let matches = commands::hint_names(
            commands::COMMANDS,
            state.capabilities.as_deref(),
            &state.input_buffer,
        );
        if !matches.is_empty() {
            let used = prefix_chars + visible_input.chars().count();
            let remaining = width.saturating_sub(used);
            if remaining >= 4 {
                let hint = format!("  ({})", matches.join(" "));
                let hint_fit = truncate_plain(&hint, remaining);
                let plain_head = truncate_plain(&format!("{prefix}{visible_input}"), width);
                return format!("\x1b[1;37m{plain_head}\x1b[0m\x1b[2;37m{hint_fit}\x1b[0m");
            }
        }
    }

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
    fn key_sequence_parser_handles_alt_enter_arrows_page_keys_and_utf8() {
        assert_eq!(parse_key_sequence(b"\r"), Some((KeyEvent::Enter, 1)));
        assert_eq!(parse_key_sequence(b"\x1b\r"), Some((KeyEvent::AltEnter, 2)));
        assert_eq!(parse_key_sequence(b"\x1b[A"), Some((KeyEvent::Up, 3)));
        assert_eq!(parse_key_sequence(b"\x1b[B"), Some((KeyEvent::Down, 3)));
        assert_eq!(parse_key_sequence(b"\x1b[5~"), Some((KeyEvent::PageUp, 4)));
        assert_eq!(
            parse_key_sequence(b"\x1b[6~"),
            Some((KeyEvent::PageDown, 4))
        );
        assert_eq!(parse_key_sequence(b"\x7f"), Some((KeyEvent::Backspace, 1)));
        assert_eq!(
            parse_key_sequence("λ".as_bytes()),
            Some((KeyEvent::Char('λ'), 2))
        );
    }

    #[test]
    fn page_up_and_page_down_scroll_by_ten_lines() {
        let mut state = TuiState::new();
        assert_eq!(state.scroll_offset, 0);

        assert_eq!(
            state.handle_key(KeyEvent::PageUp),
            InputAction::Dispatch(UserAction::ScrollUp(10))
        );
        assert_eq!(state.scroll_offset, 10);

        assert_eq!(
            state.handle_key(KeyEvent::PageUp),
            InputAction::Dispatch(UserAction::ScrollUp(10))
        );
        assert_eq!(state.scroll_offset, 20);

        assert_eq!(
            state.handle_key(KeyEvent::PageDown),
            InputAction::Dispatch(UserAction::ScrollDown(10))
        );
        assert_eq!(state.scroll_offset, 10);

        assert_eq!(
            state.handle_key(KeyEvent::PageDown),
            InputAction::Dispatch(UserAction::ScrollDown(10))
        );
        assert_eq!(state.scroll_offset, 0);

        // Saturates at zero.
        assert_eq!(
            state.handle_key(KeyEvent::PageDown),
            InputAction::Dispatch(UserAction::ScrollDown(10))
        );
        assert_eq!(state.scroll_offset, 0);
    }

    #[test]
    fn slash_commands_mount_unmount_refresh_shards_model_quit_approve_and_help() {
        let mut state = TuiState::new();

        // Empty Enter remains Noop.
        assert_eq!(state.handle_key(KeyEvent::Enter), InputAction::Noop);

        // /mount with --pin and --name
        state.input_buffer = "/mount project:repo1 --pin --name core".into();
        assert_eq!(
            state.handle_key(KeyEvent::Enter),
            InputAction::Dispatch(UserAction::MountShard {
                shard: "project:repo1".into(),
                name: Some("core".into()),
                pin: true,
            })
        );

        // /unmount
        state.input_buffer = "/unmount core".into();
        assert_eq!(
            state.handle_key(KeyEvent::Enter),
            InputAction::Dispatch(UserAction::UnmountShard {
                target: "core".into(),
            })
        );

        // /refresh bare and targeted
        state.input_buffer = "/refresh".into();
        assert_eq!(
            state.handle_key(KeyEvent::Enter),
            InputAction::Dispatch(UserAction::RefreshShard { target: None })
        );
        state.input_buffer = "/refresh core".into();
        assert_eq!(
            state.handle_key(KeyEvent::Enter),
            InputAction::Dispatch(UserAction::RefreshShard {
                target: Some("core".into()),
            })
        );

        // /shards
        state.input_buffer = "/shards".into();
        assert_eq!(
            state.handle_key(KeyEvent::Enter),
            InputAction::Dispatch(UserAction::ListShards)
        );

        // /model updates ambient.active_model and emits SwitchModel
        state.input_buffer = "/model opus".into();
        assert_eq!(
            state.handle_key(KeyEvent::Enter),
            InputAction::Dispatch(UserAction::SwitchModel {
                model: "opus".into(),
            })
        );
        assert_eq!(state.ambient.active_model.as_deref(), Some("opus"));

        // Single-item /approve without explicit ID approves the sole Now item
        state.push_now(NowItem {
            id: "apr-1".into(),
            title: "Run shell".into(),
            detail: "cargo test".into(),
            kind: NowKind::PolicyApproval {
                principal: "continuum".into(),
                tool: "bash".into(),
                target: "cargo test".into(),
                taint: TaintLevel::LocalRepo,
            },
        });
        state.input_buffer = "/approve".into();
        assert_eq!(
            state.handle_key(KeyEvent::Enter),
            InputAction::Dispatch(UserAction::ApproveNow { id: "apr-1".into() })
        );
        assert!(state.now_lane.is_empty());

        // /help and /? commit lines and return Redraw
        let before_help = state.stream_lines.len();
        state.input_buffer = "/help".into();
        assert_eq!(state.handle_key(KeyEvent::Enter), InputAction::Redraw);
        assert!(state.stream_lines.len() > before_help);
        assert!(state.input_buffer.is_empty());

        let before_qmark = state.stream_lines.len();
        state.input_buffer = "/?".into();
        assert_eq!(state.handle_key(KeyEvent::Enter), InputAction::Redraw);
        assert!(state.stream_lines.len() > before_qmark);

        // /quit and /q
        state.input_buffer = "/quit".into();
        assert_eq!(
            state.handle_key(KeyEvent::Enter),
            InputAction::Dispatch(UserAction::Quit)
        );
        state.input_buffer = "/q".into();
        assert_eq!(
            state.handle_key(KeyEvent::Enter),
            InputAction::Dispatch(UserAction::Quit)
        );
    }

    #[test]
    fn live_slash_command_hint_renders_matching_suffix() {
        let mut state = TuiState::new();
        state.input_buffer = "/mo".into();
        let rendered = render_input_line(&state, 80);
        assert!(rendered.contains("/mo"));
        assert!(rendered.contains("/model"));
        assert!(rendered.contains("/mount"));
        assert!(!rendered.contains("/clean"));

        // Whitespace disables hint suffix
        state.input_buffer = "/model opus".into();
        let rendered_with_space = render_input_line(&state, 80);
        assert!(!rendered_with_space.contains("(/model"));
    }

    #[test]
    fn inspector_drawer_toggle_filter_rendering_and_diff_stability() {
        let mut state = TuiState::new();
        state.push_now(NowItem {
            id: "req-42".into(),
            title: "3-way merge conflict".into(),
            detail: "unresolved hunks".into(),
            kind: NowKind::MergeConflict {
                worktree: "wt-alpha".into(),
                files: vec!["crates/a.rs".into(), "crates/b.rs".into()],
            },
        });
        state.push_now(NowItem {
            id: "apr-9".into(),
            title: "Allow network".into(),
            detail: "fetch docs".into(),
            kind: NowKind::PolicyApproval {
                principal: "worker-1".into(),
                tool: "http".into(),
                target: "https://docs.example.org".into(),
                taint: TaintLevel::UntrustedExternal,
            },
        });
        state.next_lane.push(NextItem {
            id: "nxt-1".into(),
            kind: NextKind::SubagentResult {
                agent_id: "sub-1".into(),
                role: "research".into(),
                summary: "found 2 files".into(),
            },
        });
        state.ambient.mounted_shards.push(MountedShardBadge {
            name: "main".into(),
            pinned: true,
            stale: false,
            taint: TaintLevel::LocalRepo,
        });

        // Open inspector via /inspect
        state.input_buffer = "/inspect".into();
        assert_eq!(state.handle_key(KeyEvent::Enter), InputAction::Redraw);
        assert!(state.inspector_open);
        assert!(state.inspector_filter.is_none());

        let mut renderer = DiffRenderer::new();
        let frame1 = renderer.render(&state, 120, 24);
        assert!(frame1.contains("[INSPECTOR — /inspect off to close]"));
        assert!(frame1.contains("crates/a.rs, crates/b.rs"));
        assert!(frame1.contains("principal=worker-1 tool=http"));
        assert!(frame1.contains("https://docs.example.org"));
        assert!(frame1.contains("NEXT [nxt-1]"));
        assert!(frame1.contains("SHARD main[PIN]"));

        // Narrow terminal wraps long inspector details across multiple lines without `…` truncation.
        let narrow_lines = renderer.render_lines(&state, 40, 20).join("\n");
        assert!(narrow_lines.contains("crates/a.rs"));
        assert!(narrow_lines.contains("crates/b.rs"));

        // Differential stability: identical re-render emits 0 bytes.
        let frame2 = renderer.render(&state, 120, 24);
        assert!(frame2.is_empty());

        // Filter via /inspect req-42
        state.input_buffer = "/inspect req-42".into();
        assert_eq!(state.handle_key(KeyEvent::Enter), InputAction::Redraw);
        assert!(state.inspector_open);
        assert_eq!(state.inspector_filter.as_deref(), Some("req-42"));
        let lines_filtered = renderer.render_lines(&state, 80, 20).join("\n");
        assert!(lines_filtered.contains("wt-alpha"));
        assert!(!lines_filtered.contains("principal=worker-1"));

        // Close via /inspect off
        state.input_buffer = "/inspect off".into();
        assert_eq!(state.handle_key(KeyEvent::Enter), InputAction::Redraw);
        assert!(!state.inspector_open);
        assert!(state.inspector_filter.is_none());
        let lines_closed = renderer.render_lines(&state, 80, 20).join("\n");
        assert!(!lines_closed.contains("[INSPECTOR"));
    }

    #[test]
    fn ambient_kv_sparkline_tracks_last_eight_samples_and_renders() {
        let mut ambient = AmbientTelemetry::default();
        assert_eq!(ambient.kv_sparkline(), "");

        for pct in [0.0, 15.0, 30.0, 45.0, 60.0, 75.0, 90.0, 100.0, 92.5] {
            ambient.push_kv_sample(pct);
        }
        assert_eq!(ambient.kv_history.len(), 8);
        assert_eq!(ambient.kv_history, vec![15, 30, 45, 60, 75, 90, 100, 93]);

        let spark = ambient.kv_sparkline();
        assert_eq!(spark.chars().count(), 8);
        assert!(spark.chars().all(|c| "▁▂▃▄▅▆▇█".contains(c)));
        assert_eq!(spark.chars().nth(6), Some('█'));

        ambient.update_from_usage(
            &UsageReport {
                input_tokens: 8,
                cached_input_tokens: 92,
                cache_write_tokens: 0,
                output_tokens: 10,
                reasoning_tokens: 0,
                latency_ms: 5,
            },
            0.0123,
        );
        assert_eq!(ambient.kv_history.len(), 8);
        assert_eq!(*ambient.kv_history.last().unwrap(), 92);

        let bar = render_ambient_bar(&ambient, 120);
        let expected_spark = ambient.kv_sparkline();
        assert!(bar.contains(&format!(
            "KV:{:.1}% {expected_spark}",
            ambient.kv_cache_hit_pct
        )));
    }
}
