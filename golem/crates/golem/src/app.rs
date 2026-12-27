//! The interface core: [`App`] state and a pure update function.
//!
//! Nothing here does I/O or reads a clock: a key, a paste or a daemon event goes in (with the
//! time as an argument), state changes, and a list of [`Action`]s comes out for the session
//! loop to carry out. The key tables are in [`crate::keymap`]; drawing is in [`crate::view`].

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use agd_proto::{
    ActionCategory, AgathoReport, AgathoWindow, CAPABILITY_TRANSCRIPT_V1, DaemonStatusSnapshot,
    NoticeKind, PendingApproval, SequencedTurnEvent, StreamSnapshotData, SubmitQueueMode,
    TaintLevel, TurnEventKind,
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::agatho::{self, AgathoState, AgathoView};
use crate::commands;
use crate::input::InputBuf;
use crate::keymap::{self, Act, Key, Lookup, Scope};
use crate::permissions::{PermData, PermStatus, PermView};
use crate::picker::{Choice, Picker, RemoteList};
use crate::theme::Theme;
use crate::transcript::{Anchor, Transcript};
use crate::tui::{SecretEntry, SecretPurpose, SecretStage, UserAction};
use crate::vim::{self, Pos, VKey, VKind, VMode, Vim, Window};
use agd_permissions::paths::sanitize;
use agd_permissions::{Answer, Question};

mod vimwin;
pub use vimwin::TWin;

/// Approval keys are ignored for this long after a box appears or changes.
pub const APPROVAL_GUARD: Duration = Duration::from_millis(400);
/// How long a one-line result or error stays on the message line.
pub const MESSAGE_TTL: Duration = Duration::from_secs(5);
/// Window for the second Ctrl-C.
pub const CTRL_C_WINDOW: Duration = Duration::from_secs(1);
/// How long a lone `q` waits for the second one.
pub const Q_WINDOW: Duration = Duration::from_secs(1);
const HISTORY_MAX: usize = 200;
/// The approval box shows this many wrapped lines of the command before it says "truncated".
pub const BOX_SUBJECT_LINES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Insert,
    Normal,
    Visual,
    VisualLine,
    VisualBlock,
    Replace,
    Command,
    Search,
    Secret,
    /// A confirmation prompt (dangerzone, undoing a file that changed).
    Confirm,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Insert => "INSERT",
            Mode::Normal => "NORMAL",
            Mode::Visual => "VISUAL",
            Mode::VisualLine => "V-LINE",
            Mode::VisualBlock => "V-BLOCK",
            Mode::Replace => "REPLACE",
            Mode::Command => "COMMAND",
            Mode::Search => "SEARCH",
            Mode::Secret => "SECRET",
            Mode::Confirm => "CONFIRM",
        }
    }

    pub fn shows_transcript_details(self) -> bool {
        matches!(self, Mode::Visual | Mode::VisualLine | Mode::VisualBlock)
    }

    /// NORMAL or one of the VISUAL modes: a Vim cursor in a window, keys are commands.
    pub fn is_command_mode(self) -> bool {
        matches!(
            self,
            Mode::Normal | Mode::Visual | Mode::VisualLine | Mode::VisualBlock
        )
    }

    /// The modes in which typed text goes into the prompt.
    pub fn is_typing(self) -> bool {
        matches!(self, Mode::Insert | Mode::Replace)
    }

    fn of(w: VMode) -> Mode {
        match w {
            VMode::Normal => Mode::Normal,
            VMode::Visual(VKind::Char) => Mode::Visual,
            VMode::Visual(VKind::Line) => Mode::VisualLine,
            VMode::Visual(VKind::Block) => Mode::VisualBlock,
            VMode::Insert => Mode::Insert,
            VMode::Replace => Mode::Replace,
        }
    }
}

/// Which window has the keyboard in NORMAL mode: the transcript, the prompt (input box) or the
/// approval box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Transcript,
    Prompt,
    Approval,
}

/// What the session loop must do after an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// A request for the daemon or the loop.
    User(UserAction),
    /// Put this text on the clipboard (OSC 52).
    Copy(String),
    /// Suspend the process like any terminal program (Ctrl-z).
    Suspend,
}

/// The five answers of this machine's own questions (the engine offers some of them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardAnswer {
    /// `y`
    Once,
    /// `a`: a rule for this folder
    Here,
    /// `A`: a system rule
    Everywhere,
    /// `n`
    No,
    /// `N`: a deny rule
    Never,
}

impl GuardAnswer {
    pub fn key(self) -> char {
        match self {
            GuardAnswer::Once => 'y',
            GuardAnswer::Here => 'a',
            GuardAnswer::Everywhere => 'A',
            GuardAnswer::No => 'n',
            GuardAnswer::Never => 'N',
        }
    }

    /// The wire form of the answer (`ResolveApproval.answer`).
    pub fn to_wire(self) -> agd_proto::ApprovalAnswer {
        use agd_proto::ApprovalAnswer as W;
        match self {
            GuardAnswer::Once => W::Once,
            GuardAnswer::Here => W::Here,
            GuardAnswer::Everywhere => W::Everywhere,
            GuardAnswer::No => W::No,
            GuardAnswer::Never => W::Never,
        }
    }

    pub fn from_wire(a: agd_proto::ApprovalAnswer) -> Self {
        use agd_proto::ApprovalAnswer as W;
        match a {
            W::Once => GuardAnswer::Once,
            W::Here => GuardAnswer::Here,
            W::Everywhere => GuardAnswer::Everywhere,
            W::No => GuardAnswer::No,
            W::Never => GuardAnswer::Never,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            GuardAnswer::Once => "yes once",
            GuardAnswer::Here => "always here",
            GuardAnswer::Everywhere => "always everywhere",
            GuardAnswer::No => "no",
            GuardAnswer::Never => "never",
        }
    }

    /// Whether the answer creates a rule (the box shows it before it is applied).
    pub fn makes_rule(self) -> bool {
        matches!(
            self,
            GuardAnswer::Here | GuardAnswer::Everywhere | GuardAnswer::Never
        )
    }
}

/// An answer the engine offers for a question, with the exact rule it creates (if any).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardChoice {
    pub answer: GuardAnswer,
    /// The rule in words (`allow exec "cargo test" sandbox=confined · in ~/proj`).
    pub rule: Option<String>,
}

/// The five answers with sample rules, for tests and snapshots of the approval box.
pub fn sample_answers() -> Vec<GuardChoice> {
    let rule = |r: &str| Some(r.to_string());
    vec![
        GuardChoice {
            answer: GuardAnswer::Once,
            rule: None,
        },
        GuardChoice {
            answer: GuardAnswer::Here,
            rule: rule("allow exec \"make\" sandbox=confined · in ~/proj"),
        },
        GuardChoice {
            answer: GuardAnswer::Everywhere,
            rule: rule("allow exec \"make\" sandbox=confined · everywhere"),
        },
        GuardChoice {
            answer: GuardAnswer::No,
            rule: None,
        },
        GuardChoice {
            answer: GuardAnswer::Never,
            rule: rule("deny exec \"make\" · everywhere"),
        },
    ]
}

/// A question waiting for the user: a daemon approval or this machine's own guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approval {
    pub id: String,
    /// What is being done, for example `run command`.
    pub operation: String,
    /// The command or path, already sanitised.
    pub subject: String,
    pub why: String,
    pub taint: TaintLevel,
    /// The answers this machine's engine offers (empty for a daemon approval, which has `y` and
    /// `n`).
    pub answers: Vec<GuardChoice>,
    /// From golem's own guard (answered locally) rather than the daemon.
    pub guard: bool,
}

impl Approval {
    /// The offered choice for `answer`.
    pub fn choice(&self, answer: GuardAnswer) -> Option<&GuardChoice> {
        self.answers.iter().find(|c| c.answer == answer)
    }

    /// Whether the approval brings its own answers (this machine's guard, or a local daemon's
    /// permission engine) rather than the plain yes and no of the daemon's policy layer.
    pub fn has_offered_answers(&self) -> bool {
        self.guard || !self.answers.is_empty()
    }

    /// Whether `answer` can be given to this approval.
    pub fn offers(&self, answer: GuardAnswer) -> bool {
        // An approval that carries its own offered answers (this machine's guard, or a local
        // daemon's permission engine) offers exactly those; any other daemon approval has
        // `y` and `n`.
        if self.has_offered_answers() {
            self.choice(answer).is_some()
        } else {
            matches!(answer, GuardAnswer::Once | GuardAnswer::No)
        }
    }
}

fn category_text(c: ActionCategory) -> &'static str {
    match c {
        ActionCategory::Read => "read",
        ActionCategory::WorktreeEdit => "edit files in the worktree",
        ActionCategory::WorktreeTest => "run tests",
        ActionCategory::HostShell => "run command",
        ActionCategory::NetworkEgress => "use the network",
        ActionCategory::CredentialPath => "access a credential path",
        ActionCategory::CoreProtected => "change protected files",
        ActionCategory::DesktopInput => "control the desktop",
        ActionCategory::IntentionSet => "schedule an intention",
        ActionCategory::McpDiscovery => "discover tools",
        ActionCategory::Other => "perform an action",
    }
}

impl Approval {
    pub fn from_daemon(p: &PendingApproval) -> Self {
        // A question of a local daemon's permission engine brings its own words and the five
        // answers with the rule each creates; show it exactly like this machine's own guard
        // questions (same keys, same box).
        let answers: Vec<GuardChoice> = p
            .offered
            .iter()
            .map(|o| GuardChoice {
                answer: GuardAnswer::from_wire(o.answer),
                rule: o.rule.as_deref().map(sanitize),
            })
            .collect();
        Self {
            id: p.id.clone(),
            operation: p
                .operation
                .as_deref()
                .map(sanitize)
                .unwrap_or_else(|| category_text(p.category).to_string()),
            subject: sanitize(&p.target),
            why: sanitize(p.why.as_deref().unwrap_or(&p.reason)),
            taint: p.taint,
            answers,
            guard: false,
        }
    }

    pub fn from_guard(id: String, q: &Question) -> Self {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let rule_text = |r: &Option<agd_permissions::Rule>| {
            r.as_ref()
                .map(|r| crate::permissions::rule_line(r, home.as_deref()))
        };
        let o = &q.offered;
        let answers = o
            .answers()
            .into_iter()
            .map(|a| match a {
                Answer::YesOnce => GuardChoice {
                    answer: GuardAnswer::Once,
                    rule: None,
                },
                Answer::AlwaysHere => GuardChoice {
                    answer: GuardAnswer::Here,
                    rule: o.always_text.clone().or_else(|| rule_text(&o.always_here)),
                },
                Answer::AlwaysEverywhere => GuardChoice {
                    answer: GuardAnswer::Everywhere,
                    rule: rule_text(&o.always_everywhere),
                },
                Answer::No => GuardChoice {
                    answer: GuardAnswer::No,
                    rule: None,
                },
                Answer::Never => GuardChoice {
                    answer: GuardAnswer::Never,
                    rule: rule_text(&o.never),
                },
            })
            .collect();
        Self {
            id,
            operation: sanitize(&q.operation),
            subject: sanitize(&q.subject),
            why: sanitize(&q.why),
            taint: TaintLevel::TrustedUser,
            answers,
            guard: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum NodeReply {
    #[default]
    Inactive,
    Editing,
    FromOverview,
    Collapsed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    Help,
    /// Pending approvals and queues, optionally filtered.
    Inspector(Option<String>),
    Node(Vec<String>),
    Worker,
    /// One approval's command in full.
    Approval(String),
    /// `:registers`.
    Registers,
    /// `/agatho`: the measured, estimated and verified figures (state in [`App::agatho`]).
    Agatho,
    /// `/permissions`: the mode in force, the rules and the last decisions (state in
    /// [`App::perm`]).
    Permissions,
}

/// A prompt that must be answered at the keyboard, in its own window: nothing but the keys typed
/// there can advance it (not a command argument, not a paste).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirm {
    /// Turning on dangerzone: the word `dangerzone` typed once for a folder, twice for the
    /// system.
    Danger {
        system: bool,
        /// The words accepted so far.
        typed: Vec<String>,
        buffer: String,
    },
    /// Restoring a file that changed since golem wrote it: `y` restores, anything else cancels.
    Undo { id: u64, text: String },
}

/// The word that turns dangerzone on.
pub const DANGER_WORD: &str = "dangerzone";

#[derive(Debug, Clone)]
pub struct Message {
    pub text: String,
    pub error: bool,
    pub expires: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingKind {
    Start,
    Steer,
    FollowUp,
}

/// A prompt this golem sent that the daemon has not yet taken into the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub kind: PendingKind,
    pub text: String,
}

#[derive(Debug, Default)]
struct ThreadComposer {
    draft: InputBuf,
    history: Vec<String>,
    pending: Vec<Pending>,
}

#[derive(Debug, Clone, Default)]
pub struct Ambient {
    pub model: Option<String>,
    pub taint: Option<TaintLevel>,
    pub total_usage: Option<agd_proto::UsageReport>,
    pub kv_pct: f64,
    pub billed_usd: f64,
    pub savings_pct: Option<f64>,
    pub workers: usize,
    pub worker_activity: Vec<agd_proto::WorkerActivity>,
    pub recent_workers: Vec<agd_proto::WorkerActivity>,
    pub tasks: Vec<agd_proto::TaskActivity>,
    pub pending_questions: Vec<agd_proto::PendingQuestion>,
    pub queued_follow_ups: usize,
}

/// Where this session is connected and working, for the welcome block and the status line.
#[derive(Debug, Clone, Default)]
pub struct ConnInfo {
    /// `local socket ~/.run/...` or `hosted`.
    pub target: String,
    /// Short label for the status line (`local`, `hosted`).
    pub short: String,
    pub workspace: String,
    pub version: String,
}

/// One entry of the command menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuEntry {
    /// The command line this entry completes to (with its trailing space when it takes an
    /// argument).
    pub fill: String,
    /// What the menu shows.
    pub label: String,
    pub summary: String,
    /// The command name or argument itself, to tell "exactly typed" from "completed".
    pub name: String,
    /// Selecting it runs the command (it takes no argument).
    pub runs: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SearchState {
    pub query: String,
    pub matches: Vec<(usize, usize)>,
    pub cur: Option<usize>,
}

/// Geometry the last draw produced, read by scrolling keys.
#[derive(Debug, Clone, Copy, Default)]
pub struct ViewGeom {
    pub width: usize,
    pub height: usize,
    pub total: usize,
    pub view_h: usize,
    /// Top of the transcript area's bottom view when it is anchored below the ordinary bottom:
    /// the clear point, while less than a screenful follows it (0 when the view is not cleared).
    pub floor: usize,
}

#[derive(Debug)]
pub struct App {
    pub conn: ConnInfo,
    /// Capabilities from the daemon's `Welcome`; `None` until known (all commands visible).
    pub capabilities: Option<Vec<String>>,
    pub ambient: Ambient,
    answered_questions: HashSet<String>,
    pub reconnecting: bool,
    pub notice: Option<String>,

    pub transcript: Transcript,
    /// None selects the thread overview and its new-query composer.
    pub thread_id: Option<String>,
    pub(crate) node_focus_ref: Option<agd_proto::ConversationNodeRef>,
    pub(crate) reply_target: Option<agd_proto::ConversationNodeRef>,
    pub(crate) focus_main_prompt: bool,
    pub(crate) node_focus: Option<(usize, Option<crate::transcript::ChildNode>)>,
    pub(crate) threads: Vec<agd_proto::ConversationThread>,
    thread_picker_after_load: Option<commands::Choices>,
    pub(crate) thread_previews: HashMap<String, StreamSnapshotData>,
    preview_reply_origin: Option<(usize, usize, Option<crate::transcript::ChildNode>)>,
    thread_composers: HashMap<Option<String>, ThreadComposer>,
    /// The turn state as the daemon reports it.
    pub running: bool,
    pub turn_started: Option<Instant>,
    pub turn_in: u64,
    pub turn_out: u64,
    /// The daemon has no `transcript.v1`: the transcript is plain lines.
    pub legacy: bool,

    pub approvals: Vec<Approval>,
    /// What the daemon's approvals looked like when shown (the guard remembers an approval
    /// against it).
    pub approval_meta: HashMap<String, PendingApproval>,
    pub approval_cursor: usize,
    approval_focus: Option<String>,
    approval_guard_until: Option<Instant>,

    pub mode: Mode,
    /// The window NORMAL and VISUAL keys act in.
    pub focus: Focus,
    pub(crate) node_reply: NodeReply,
    /// Vim state shared by the windows: registers, last search, dot-repeat.
    pub vim: Vim,
    /// The prompt window's cursor, mode, marks and undo.
    pub pwin: Window,
    /// The transcript window (a cursor anchored to an item).
    pub twin: TWin,
    /// Only the glyph set matters here: row text must be the same as what is drawn.
    pub theme: Theme,
    search_fwd: bool,
    q_until: Option<Instant>,
    /// `Ctrl-r` was pressed in INSERT: the next key names a register.
    reg_pending: bool,
    pub input: InputBuf,
    pub cmdline: InputBuf,
    pub secret: Option<SecretEntry>,
    /// An open confirmation prompt (dangerzone, an undo that needs a yes).
    pub confirm: Option<Confirm>,
    /// The `/permissions` overlay's state (set while [`Overlay::Permissions`] is open).
    pub perm: Option<PermView>,
    /// The mode in force for golem's workspace, for the status line (`None`: no engine).
    pub perms_status: Option<PermStatus>,
    /// An `a` / `A` / `N` answer shown but not yet applied: pressing the same key again applies
    /// it. The box shows the exact rule meanwhile.
    pub armed: Option<(String, GuardAnswer)>,
    pub(crate) armed_before: Option<(String, GuardAnswer)>,
    /// An open picker: a command run without its argument, listing the choices.
    pub picker: Option<Picker>,
    /// The last list fetched from the daemon for each remote source (completion uses it).
    pub choice_cache: HashMap<RemoteList, Vec<Choice>>,
    history: Vec<String>,
    hist_idx: Option<usize>,
    hist_draft: String,
    pub menu_selected: usize,
    menu_dismissed: bool,
    prefix: Vec<Key>,

    pub overlay: Option<Overlay>,
    /// Identity of the selected run in the process tray, retained when it finishes.
    pub(crate) selected_run: Option<String>,
    pub overlay_scroll: usize,
    /// `g` was pressed in an overlay: a second one scrolls to the top.
    overlay_g: bool,
    /// The agatho overlay's window and answer (set while [`Overlay::Agatho`] is open).
    pub agatho: Option<AgathoView>,
    pub msg: Option<Message>,
    ctrl_c_until: Option<Instant>,

    pub pending: Vec<Pending>,
    pub search: Option<SearchState>,
    search_origin: Option<vimwin::SearchOrigin>,

    pub top: usize,
    pub follow: bool,
    pub seen_bottom: usize,
    pub geom: ViewGeom,
    pub now: Instant,
}

impl Default for App {
    fn default() -> Self {
        Self::new(Instant::now())
    }
}

impl App {
    pub fn new(now: Instant) -> Self {
        Self {
            conn: ConnInfo::default(),
            capabilities: None,
            ambient: Ambient::default(),
            answered_questions: HashSet::new(),
            reconnecting: false,
            notice: None,
            transcript: Transcript::new(),
            thread_id: None,
            node_focus: None,
            node_focus_ref: None,
            reply_target: None,
            focus_main_prompt: false,
            threads: Vec::new(),
            thread_picker_after_load: None,
            thread_composers: HashMap::new(),
            thread_previews: HashMap::new(),
            preview_reply_origin: None,
            running: false,
            turn_started: None,
            turn_in: 0,
            turn_out: 0,
            legacy: false,
            approvals: Vec::new(),
            approval_meta: HashMap::new(),
            approval_cursor: 0,
            approval_focus: None,
            approval_guard_until: None,
            mode: Mode::Normal,
            focus: Focus::Transcript,
            node_reply: NodeReply::Inactive,
            vim: Vim::new(),
            pwin: Window::new(),
            twin: TWin::new(),
            theme: Theme::new(false, true),
            search_fwd: true,
            q_until: None,
            reg_pending: false,
            input: InputBuf::new(),
            cmdline: InputBuf::new(),
            secret: None,
            confirm: None,
            perm: None,
            perms_status: None,
            armed: None,
            armed_before: None,
            picker: None,
            choice_cache: HashMap::new(),
            history: Vec::new(),
            hist_idx: None,
            hist_draft: String::new(),
            menu_selected: 0,
            menu_dismissed: false,
            prefix: Vec::new(),
            overlay: None,
            selected_run: None,
            overlay_scroll: 0,
            overlay_g: false,
            agatho: None,
            msg: None,
            ctrl_c_until: None,
            pending: Vec::new(),
            search: None,
            search_origin: None,
            top: 0,
            follow: true,
            seen_bottom: 0,
            geom: ViewGeom {
                width: 80,
                height: 24,
                total: 0,
                view_h: 16,
                floor: 0,
            },
            now,
        }
    }

    // ------------------------------------------------------------------ state queries

    /// The mode shown in the status line.
    pub fn current_mode(&self) -> Mode {
        if self.secret.is_some() {
            Mode::Secret
        } else if self.confirm.is_some() {
            Mode::Confirm
        } else {
            self.mode
        }
    }

    pub fn set_capabilities(&mut self, capabilities: Vec<String>) {
        self.capabilities = Some(capabilities);
    }

    /// Whether the daemon announced `capability` in its `Welcome` (false before it is known).
    pub fn has_capability(&self, capability: &str) -> bool {
        self.capabilities
            .as_ref()
            .is_some_and(|c| c.iter().any(|c| c == capability))
    }

    pub fn history(&self) -> &[String] {
        &self.history
    }

    pub(crate) fn thread_overview(&self) -> bool {
        self.has_capability(agd_proto::CAPABILITY_THREADS) && self.thread_id.is_none()
    }

    pub(crate) fn update_threads(&mut self, threads: Vec<agd_proto::ConversationThread>) {
        if self.threads != threads {
            self.threads = threads;
            if self.thread_overview() {
                self.show_thread_nodes();
                self.refresh_picker();
            }
        }
    }

    fn toggle_thread_preview(&mut self, id: String) -> Vec<Action> {
        self.transcript.selected = self.transcript.thread_slot(&id);
        self.twin.at_end = false;
        self.transcript.selected_child = None;
        self.follow = false;
        if self.thread_previews.remove(&id).is_some() {
            self.show_thread_nodes();
            self.twin.cur.off = 0;
            Vec::new()
        } else {
            vec![Action::User(UserAction::PreviewThread(id))]
        }
    }

    pub(crate) fn show_thread_nodes(&mut self) {
        self.transcript.set_thread_nodes(&self.threads, &self.thread_previews);
        if let Some(slot) = self.transcript.selected {
            self.twin.cur.slot = slot;
        }
    }

    pub(crate) fn switch_thread(&mut self, id: Option<String>) {
        self.switch_thread_view(id, true);
    }

    fn switch_thread_view(&mut self, id: Option<String>, edit: bool) {
        if self.thread_id == id {
            return;
        }
        self.thread_picker_after_load = None;
        self.node_focus = id.as_ref().map(|_| (0, None));
        self.focus_main_prompt = id.is_some();
        self.node_focus_ref = None;
        self.reply_target = None;
        let previous = std::mem::replace(&mut self.thread_id, id);
        let composer = ThreadComposer {
            draft: std::mem::take(&mut self.input),
            history: std::mem::take(&mut self.history),
            pending: std::mem::take(&mut self.pending),
        };
        if !composer.draft.is_empty()
            || !composer.history.is_empty()
            || !composer.pending.is_empty()
        {
            self.thread_composers.insert(previous, composer);
        }
        let restored = self
            .thread_composers
            .remove(&self.thread_id)
            .unwrap_or_default();
        self.input = restored.draft;
        self.history = restored.history;
        self.pending = restored.pending;
        self.input_changed();
        self.pwin = Window::new();
        self.twin.reset();
        self.vim.cancel_pending();
        self.search = None;
        self.follow = true;
        self.selected_run = None;
        self.armed = None;
        self.armed_before = None;
        self.ambient.tasks.clear();
        self.ambient.worker_activity.clear();
        self.ambient.recent_workers.clear();
        self.ambient.pending_questions.clear();
        self.answered_questions.clear();
        self.ambient.queued_follow_ups = 0;
        self.ambient.workers = 0;
        self.approvals.retain(|a| a.guard);
        self.approval_meta.clear();
        self.set_running(false, self.now);
        self.transcript = Transcript::new();
        if self.thread_overview() {
            self.show_thread_nodes();
        }
        self.mode = Mode::Normal;
        if edit {
            self.focus = Focus::Prompt;
            self.node_reply = if self.thread_id.is_some() { NodeReply::Editing } else { NodeReply::Inactive };
            self.begin_thread_input();
        } else {
            self.focus = Focus::Transcript;
            self.node_reply = NodeReply::Collapsed;
        }
    }

    fn show_questions(&mut self, select_one: bool) -> Vec<Action> {
        self.selected_run = None;
        if self.thread_overview() {
            self.open_picker(commands::PickerSpec {
                command: "Questions".into(),
                choices: commands::Choices::ThreadsWithQuestions,
            });
            return Vec::new();
        }
        if select_one && self.ambient.pending_questions.len() == 1 {
            self.apply_effect(commands::UiEffect::ComposeAnswer(self.ambient.pending_questions[0].id.clone()));
            return Vec::new();
        }
        self.run_command_line("/answer")
    }

    fn show_workers(&mut self) {
        if self.thread_overview() {
            self.open_picker(commands::PickerSpec {
                command: "Workers".into(),
                choices: commands::Choices::RunningThreads,
            });
        } else if self.selected_run.is_none() {
            self.select_worker(0);
            if self.selected_run.is_none() {
                self.flash("No workers in this thread");
            }
        }
    }

    pub fn current_approval(&self) -> Option<&Approval> {
        self.approvals.get(self.approval_cursor)
    }

    /// Whether the approval box would show the command cut short (`o` opens it in full).
    pub fn approval_truncated(&self) -> bool {
        let Some(a) = self.current_approval() else {
            return false;
        };
        let inner = self.geom.width.saturating_sub(8).max(8);
        let lines = crate::markdown::wrap_plain(&a.subject, inner);
        lines.len() > BOX_SUBJECT_LINES
            || a.subject.ends_with("...") && a.subject.chars().count() > 400
    }

    /// Whether the guard window after a box appeared is still running.
    pub fn approval_keys_locked(&self, now: Instant) -> bool {
        self.approval_guard_until.is_some_and(|t| now < t)
    }

    /// The spinner runs only while a turn does.
    pub fn spinner_active(&self) -> bool {
        self.running
    }

    /// The next moment the app wants to be woken (message expiry, the end of the approval
    /// guard window, the second-Ctrl-C window), `None` when idle.
    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.msg.as_ref().map(|m| m.expires),
            self.approval_guard_until.filter(|t| *t > self.now),
            self.ctrl_c_until,
            self.q_until,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Time passes: expire the message and the guard window. Returns whether to redraw.
    pub fn tick(&mut self, now: Instant) -> bool {
        self.now = now;
        let mut changed = false;
        if self.msg.as_ref().is_some_and(|m| now >= m.expires) {
            self.msg = None;
            changed = true;
        }
        if self.ctrl_c_until.is_some_and(|t| now >= t) {
            self.ctrl_c_until = None;
        }
        if self.q_until.is_some_and(|t| now >= t) {
            // The second `q` did not come: forget the first.
            self.q_until = None;
            if self.vim.quit_pending() {
                self.vim.cancel_pending();
            }
            changed = true;
        }
        if self.approval_guard_until.is_some_and(|t| now >= t) {
            self.approval_guard_until = None;
            changed = true;
        }
        changed || self.spinner_active()
    }

    /// Whether the last `/` or `?` search ran forward.
    pub fn search_forward(&self) -> bool {
        self.search_fwd
    }

    /// The keys of the command being typed, as Vim's `showcmd` shows them (`2d`, `"ay`, `q-`).
    pub fn pending_keys(&self) -> String {
        self.vim.pending_text()
    }

    pub fn message_text(&self) -> Option<&str> {
        self.msg.as_ref().map(|m| m.text.as_str())
    }

    /// Every line of local output, oldest first (tests and diagnostics).
    pub fn local_lines(&self) -> Vec<String> {
        self.transcript
            .entries
            .iter()
            .filter_map(|e| match &e.item {
                crate::transcript::Item::Local(l) => Some(l.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    // ------------------------------------------------------------------ messages and output

    pub fn flash(&mut self, text: impl Into<String>) {
        self.msg = Some(Message {
            text: text.into(),
            error: false,
            expires: self.now + MESSAGE_TTL,
        });
    }

    pub fn flash_error(&mut self, text: impl Into<String>) {
        self.msg = Some(Message {
            text: text.into(),
            error: true,
            expires: self.now + MESSAGE_TTL,
        });
    }

    /// Output of a local command: one line goes to the message line, more become a block in the
    /// transcript (outside the conversation).
    pub fn local_output(&mut self, lines: Vec<String>) {
        match lines.len() {
            0 => {}
            1 => self.flash(lines.into_iter().next().unwrap_or_default()),
            _ => {
                self.transcript.push_to(crate::transcript::Item::Local(lines), self.node_focus.as_ref());
                self.follow = true;
            }
        }
    }

    /// A notice that stays in the transcript (connection changes, tools attached).
    pub fn note(&mut self, kind: NoticeKind, text: impl Into<String>) {
        if self.thread_overview() {
            if kind == NoticeKind::Error { self.flash_error(text); } else { self.flash(text); }
        } else {
            self.transcript.push_to(crate::transcript::Item::Note { kind, text: text.into() }, self.node_focus.as_ref());
        }
    }

    /// Apply the local effect of a slash command.
    pub fn apply_effect(&mut self, effect: commands::UiEffect) {
        use commands::UiEffect;
        match effect {
            UiEffect::Nothing => {}
            UiEffect::ComposeAnswer(id) => {
                self.reveal_question(&id);
                self.mode = Mode::Command;
                self.cmdline.set(&format!("answer {id} "));
                self.menu_dismissed = true;
            }
            UiEffect::Lines(lines) => {
                self.transcript.push_to(crate::transcript::Item::Local(lines), self.node_focus.as_ref());
                self.follow = true;
            }
            UiEffect::ToggleInspector => {
                self.overlay = match self.overlay {
                    Some(Overlay::Inspector(_)) => None,
                    _ => Some(Overlay::Inspector(None)),
                };
                self.overlay_scroll = 0;
            }
            UiEffect::CloseInspector => {
                if matches!(self.overlay, Some(Overlay::Inspector(_))) {
                    self.overlay = None;
                }
            }
            UiEffect::FilterInspector(filter) => {
                self.overlay = Some(Overlay::Inspector(Some(filter)));
                self.overlay_scroll = 0;
            }
            UiEffect::BeginSecretEntry(provider) => {
                self.secret = Some(SecretEntry::new(provider));
            }
            UiEffect::BeginNamedSecret(name) => {
                self.secret = Some(SecretEntry::named(name));
            }
            UiEffect::BeginDangerzone { system } => {
                self.confirm = Some(Confirm::Danger {
                    system,
                    typed: Vec::new(),
                    buffer: String::new(),
                });
            }
        }
    }

    // ------------------------------------------------------------------ approvals

    fn refocus(&mut self) {
        if self.approval_cursor >= self.approvals.len() {
            self.approval_cursor = self.approvals.len().saturating_sub(1);
        }
        let cur = self
            .approvals
            .get(self.approval_cursor)
            .map(|a| a.id.clone());
        if cur != self.approval_focus {
            // A different box is on screen: its keys stay quiet for a moment, so a key meant for
            // the previous one cannot answer it.
            self.approval_guard_until = cur.as_ref().map(|_| self.now + APPROVAL_GUARD);
            self.approval_focus = cur;
            self.armed = None;
        }
        if self.approvals.is_empty() && matches!(self.overlay, Some(Overlay::Approval(_))) {
            self.overlay = None;
        }
        if self.approvals.is_empty() && self.focus == Focus::Approval {
            self.focus = if self.input.is_empty() {
                Focus::Transcript
            } else {
                Focus::Prompt
            };
        }
        self.refresh_picker();
    }

    pub fn push_approval(&mut self, a: Approval) {
        let new = !self.approvals.iter().any(|x| x.id == a.id);
        if new {
            self.approvals.push(a);
        }
        self.refocus();
        // An approval never takes the keyboard by itself: in NORMAL mode it says how to reach it.
        if new && self.mode.is_command_mode() && self.focus != Focus::Approval {
            self.flash("approval needed · ga");
        }
    }

    /// The approval box gains the keyboard: its keys stay quiet for a moment.
    pub fn focus_approval(&mut self) {
        self.focus = Focus::Approval;
        self.approval_guard_until = Some(self.now + APPROVAL_GUARD);
    }

    pub fn remove_approval(&mut self, id: &str) {
        self.approvals.retain(|a| a.id != id);
        self.refocus();
    }

    pub fn remove_approvals_where(&mut self, f: impl Fn(&Approval) -> bool) {
        self.approvals.retain(|a| !f(a));
        self.refocus();
    }

    /// Approve by id, removing it from the list.
    pub fn approve_now(&mut self, id: &str) -> Option<UserAction> {
        self.answer_approval(id, GuardAnswer::Once)
    }

    /// Answer approval `id` and remove it from the list. `None` when there is no such approval
    /// or it does not offer `answer`.
    pub fn answer_approval(&mut self, id: &str, answer: GuardAnswer) -> Option<UserAction> {
        let idx = self.approvals.iter().position(|a| a.id == id)?;
        if !self.approvals[idx].offers(answer) {
            return None;
        }
        let removed = self.approvals.remove(idx);
        self.armed = None;
        self.refocus();
        let id = removed.id;
        Some(match answer {
            GuardAnswer::Once => UserAction::ApproveNow { id },
            GuardAnswer::Here => UserAction::ApproveAlways { id },
            GuardAnswer::Everywhere => UserAction::ApproveEverywhere { id },
            GuardAnswer::No => UserAction::DenyNow {
                id,
                note: "denied by user".to_string(),
            },
            GuardAnswer::Never => UserAction::DenyNever { id },
        })
    }

    /// Deny by id with a note routed back to the model.
    pub fn deny_now_with_note(&mut self, id: &str, note: impl Into<String>) -> Option<UserAction> {
        let idx = self.approvals.iter().position(|a| a.id == id)?;
        let removed = self.approvals.remove(idx);
        self.armed = None;
        self.refocus();
        Some(UserAction::DenyNow {
            id: removed.id,
            note: note.into(),
        })
    }

    fn approval_act(&mut self, act: Act, now: Instant) -> Option<Vec<Action>> {
        let cur = self.current_approval()?.clone();
        let answer = match act {
            Act::Yes => Some(GuardAnswer::Once),
            Act::AlwaysHere => Some(GuardAnswer::Here),
            Act::AlwaysEverywhere => Some(GuardAnswer::Everywhere),
            Act::No => Some(GuardAnswer::No),
            Act::Never => Some(GuardAnswer::Never),
            _ => None,
        };
        let available = match act {
            _ if answer.is_some() => cur.offers(answer?),
            Act::OpenFull => self.approval_truncated(),
            Act::NextApproval | Act::PrevApproval => self.approvals.len() > 1,
            _ => true,
        };
        if !available {
            return None;
        }
        if self.approval_keys_locked(now) {
            return Some(Vec::new());
        }
        let out = match act {
            Act::Yes | Act::No => answer
                .and_then(|a| self.answer_approval(&cur.id, a))
                .map(Action::User),
            Act::AlwaysHere | Act::AlwaysEverywhere | Act::Never => {
                let a = answer?;
                // A rule is created only by the second press: the first shows it.
                if self.armed_before == Some((cur.id.clone(), a)) {
                    self.answer_approval(&cur.id, a).map(Action::User)
                } else {
                    self.armed = Some((cur.id.clone(), a));
                    None
                }
            }
            Act::OpenFull => {
                self.overlay = Some(Overlay::Approval(cur.id.clone()));
                self.overlay_scroll = 0;
                None
            }
            Act::NextApproval => {
                self.approval_cursor = (self.approval_cursor + 1) % self.approvals.len();
                self.approval_guard_until = Some(now + APPROVAL_GUARD);
                self.approval_focus = self.current_approval().map(|a| a.id.clone());
                None
            }
            Act::PrevApproval => {
                self.approval_cursor =
                    (self.approval_cursor + self.approvals.len() - 1) % self.approvals.len();
                self.approval_guard_until = Some(now + APPROVAL_GUARD);
                self.approval_focus = self.current_approval().map(|a| a.id.clone());
                None
            }
            _ => None,
        };
        Some(out.into_iter().collect())
    }

    // ------------------------------------------------------------------ daemon data

    fn use_transcript(&self, snap: &StreamSnapshotData) -> bool {
        match &self.capabilities {
            Some(caps) => caps.iter().any(|c| c == CAPABILITY_TRANSCRIPT_V1),
            None => !snap.transcript.is_empty(),
        }
    }

    fn resolve_focused_node(&mut self, snapshot: bool) {
        if self.node_focus.is_none() { return; }
        if self.focus_main_prompt {
            if let Some(slot) = self.transcript.entries.iter().position(|e| matches!(e.item,
                crate::transcript::Item::Daemon(agd_proto::TranscriptItem::User { .. }))) {
                self.node_focus = Some((slot, None));
                self.node_focus_ref = self.transcript.node_ref(slot, None);
                self.focus_main_prompt = false;
            }
        } else if let Some(reference) = &self.node_focus_ref {
            if let Some(node) = self.transcript.resolve_node_ref(reference) {
                self.node_focus = Some(node);
            } else if snapshot && !self.transcript.entries.is_empty() {
                self.node_focus = None;
                self.node_focus_ref = None;
                self.reply_target = None;
                self.flash("This node is outside the available history");
            }
        } else if let Some((slot, child)) = &self.node_focus {
            self.node_focus_ref = self.transcript.node_ref(*slot, child.as_ref());
        }
    }

    /// Replace the transcript and status with a snapshot's (keeping what is being typed).
    pub fn load_snapshot(&mut self, snap: &StreamSnapshotData, now: Instant) {
        self.now = now;
        self.legacy = !self.use_transcript(snap);
        if self.legacy {
            self.transcript
                .load_lines(&snap.committed_lines, &snap.provisional_buffer);
        } else {
            self.transcript.load_snapshot(
                &snap.transcript,
                snap.partial_text.as_deref(),
                snap.partial_reasoning.as_deref(),
            );
        }
        self.transcript.sync_activity(&snap.status.worker_activity, &snap.status.recent_workers, &snap.status.tasks);
        self.resolve_focused_node(true);
        self.search = None;
        self.follow = true;
        self.twin.reset();
        self.apply_status(&snap.status, now);
        match self.thread_picker_after_load.take() {
            Some(commands::Choices::ThreadsWithQuestions) => { self.show_questions(true); }
            Some(commands::Choices::RunningThreads) => self.show_workers(),
            _ => {
                if self.mode == Mode::Command
                    && let Some(id) = self.cmdline.text().strip_prefix("answer ")
                        .and_then(|line| line.split_whitespace().next()).map(str::to_owned)
                {
                    self.reveal_question(&id);
                }
            }
        }
        if self.thread_id.is_some() {
            // Repeat subscriptions hydrate delivered messages. Keep only the newest local
            // queue entries that the daemon still reports as waiting.
            let mut steers = snap.status.queued_steers;
            let mut followups = snap.status.queued_follow_ups;
            self.pending.reverse();
            self.pending.retain(|entry| {
                let remaining = match entry.kind {
                    PendingKind::Steer => &mut steers,
                    PendingKind::FollowUp => &mut followups,
                    PendingKind::Start => return false,
                };
                if *remaining == 0 { return false; }
                *remaining -= 1;
                true
            });
            self.pending.reverse();
        }
        // A rebuilt view starts at its end in the transcript window; the approval box takes the
        // keyboard when NORMAL mode is entered with one pending. Typing is not disturbed.
        if self.mode == Mode::Normal && !self.vim.has_pending() {
            if self.approvals.is_empty() {
                self.focus = Focus::Transcript;
            } else {
                self.focus_approval();
            }
        }
    }

    pub(crate) fn composer_question(&self) -> Option<&agd_proto::PendingQuestion> {
        if self.thread_overview() {
            return None;
        }
        let (slot, child) = self.transcript.resolve_node_ref(self.reply_target.as_ref()?)?;
        let mut questions = self.transcript.questions_for_node(slot, child.as_ref());
        let question = questions.next()?;
        questions.next().is_none().then_some(question)
    }

    pub(crate) fn dismiss_question(&mut self, id: String) {
        self.ambient.pending_questions.retain(|q| q.id != id);
        self.transcript.sync_questions(&self.ambient.pending_questions);
        if let Some(thread_id) = &self.thread_id {
            if let Some(thread) = self.threads.iter_mut().find(|t| &t.id == thread_id) {
                thread.pending_question_count = self.ambient.pending_questions.len();
            }
            if let Some(snapshot) = self.thread_previews.get_mut(thread_id) {
                snapshot.status.pending_questions.retain(|q| q.id != id);
            }
        }
        self.answered_questions.insert(id);
        self.refresh_picker();
    }

    pub fn apply_status(&mut self, status: &DaemonStatusSnapshot, now: Instant) {
        self.now = now;
        self.set_running(!status.continuum_idle, now);
        self.ambient.model = Some(status.active_model.clone());
        self.ambient.taint = Some(status.effective_taint);
        self.ambient.total_usage = Some(status.total_usage);
        self.ambient.kv_pct = status.kv_cache_hit_pct;
        self.ambient.billed_usd = status.total_billed_usd;
        // Events buffered before the answer acknowledgement may still list the question.
        self.answered_questions.retain(|id| status.pending_questions.iter().any(|q| &q.id == id));
        self.ambient.pending_questions.clone_from(&status.pending_questions);
        self.ambient.pending_questions.retain(|q| !self.answered_questions.contains(&q.id));
        self.ambient.workers = status.active_workers;
        if self.ambient.worker_activity != status.worker_activity || self.ambient.recent_workers != status.recent_workers || self.ambient.tasks != status.tasks {
            self.transcript.sync_activity(&status.worker_activity, &status.recent_workers, &status.tasks);
            self.ambient.tasks.clone_from(&status.tasks);
        }
        self.transcript.sync_questions(&self.ambient.pending_questions);
        self.ambient.worker_activity.clone_from(&status.worker_activity);
        self.ambient.recent_workers.clone_from(&status.recent_workers);
        if self.selected_run.is_some() && self.selected_worker().is_none() {
            if self.overlay == Some(Overlay::Worker) {
                self.close_overlay();
            }
            self.select_worker(0);
        }
        self.ambient.queued_follow_ups = status.queued_follow_ups;
        self.approval_meta = status
            .pending_approvals
            .iter()
            .map(|p| (p.id.clone(), p.clone()))
            .collect();
        // Keep this machine's own guard questions: they never come from the daemon.
        let guards: Vec<Approval> = self.approvals.iter().filter(|a| a.guard).cloned().collect();
        self.approvals = status
            .pending_approvals
            .iter()
            .map(Approval::from_daemon)
            .collect();
        self.approvals.extend(guards);
        self.refocus();
    }

    pub fn set_running(&mut self, running: bool, now: Instant) {
        if running && !self.running {
            self.turn_started = Some(now);
            self.turn_in = 0;
            self.turn_out = 0;
        }
        if !running {
            self.turn_started = None;
        }
        self.running = running;
    }

    /// Forget a prompt whose submission failed.
    pub fn drop_pending(&mut self, text: &str) {
        if let Some(i) = self.pending.iter().position(|p| p.text == text) {
            self.pending.remove(i);
        }
    }

    fn reconcile_user(&mut self, text: &str, mode: agd_proto::SubmitQueueMode) {
        let eligible = |p: &Pending| match mode {
            agd_proto::SubmitQueueMode::Steer => p.kind == PendingKind::Steer,
            agd_proto::SubmitQueueMode::FollowUp => p.kind == PendingKind::FollowUp,
            agd_proto::SubmitQueueMode::StartOrSteer => p.kind != PendingKind::Steer,
        };
        // Redaction can change the echoed text. In that case settle the oldest matching delivery.
        let pos = self.pending.iter().position(|p| eligible(p) && p.text == text)
            .or_else(|| self.pending.iter().position(eligible));
        if let Some(i) = pos { self.pending.remove(i); }
    }

    /// Apply one event from the daemon (already past the `last_seen` check).
    pub fn on_turn_event(&mut self, ev: &SequencedTurnEvent, now: Instant) {
        self.now = now;
        match &ev.kind {
            TurnEventKind::TurnStarted { .. } => {
                if !self.running {
                    self.set_running(true, now);
                }
                if self.legacy
                    && let Some(i) = self
                        .pending
                        .iter()
                        .position(|p| p.kind != PendingKind::Steer)
                {
                    let p = self.pending.remove(i);
                    self.transcript.push(crate::transcript::Item::Daemon(
                        agd_proto::TranscriptItem::User {
                            node_id: None,
                            reply_to: None,
                            text: p.text,
                            source: "user".into(),
                            queue_mode: SubmitQueueMode::StartOrSteer,
                            ts_ms: ev.timestamp_ms,
                        },
                    ));
                }
            }
            TurnEventKind::UserMessage { text, source, queue_mode, .. } => {
                if source == "user" || source == "tui" {
                    self.reconcile_user(text, *queue_mode);
                }
                if !self.running {
                    self.set_running(true, now);
                }
            }
            TurnEventKind::SteerInjected { message } => {
                if let Some(i) = self.pending.iter().position(|p| {
                    p.kind == PendingKind::Steer
                        && (message == &p.text || message.ends_with(&p.text))
                }) {
                    self.pending.remove(i);
                }
            }
            TurnEventKind::Usage { usage, .. } => {
                self.turn_in += usage.total_prompt_tokens();
                self.turn_out += usage.output_tokens;
            }
            TurnEventKind::TurnFinished { outcome } => {
                if *outcome != agd_proto::TurnOutcome::CancelledBySteer {
                    self.pending.retain(|p| p.kind == PendingKind::FollowUp);
                }
                self.set_running(false, now);
            }
            TurnEventKind::StatusChanged { status } => self.apply_status(status, now),
            TurnEventKind::ApprovalRequested { approval } => {
                self.approval_meta
                    .insert(approval.id.clone(), approval.clone());
                self.push_approval(Approval::from_daemon(approval));
            }
            TurnEventKind::ApprovalResolved { id, .. } => self.remove_approval(id),
            TurnEventKind::ModelChanged { model } => self.ambient.model = Some(model.clone()),
            _ => {}
        }
        let before = self.transcript.entries.len();
        let dropped = self.transcript.dropped;
        self.transcript.apply_event(ev);
        if self.transcript.dropped != dropped || (self.node_focus_ref.is_none() && self.transcript.entries.len() != before) {
            self.resolve_focused_node(false);
        }
        if matches!(ev.kind, TurnEventKind::ToolCallStarted { .. }) {
            self.transcript.sync_activity(&self.ambient.worker_activity, &self.ambient.recent_workers, &self.ambient.tasks);
        }
        if !self.ambient.pending_questions.is_empty()
            && matches!(ev.kind, TurnEventKind::ToolCallStarted { .. } | TurnEventKind::ToolCallFinished { .. })
        {
            self.transcript.sync_questions(&self.ambient.pending_questions);
        }
    }

    // ------------------------------------------------------------------ scrolling

    /// The top line of the bottom view: the last screenful, or the clear point while less than
    /// a screenful of output follows it.
    fn max_top(&self) -> usize {
        self.geom
            .total
            .saturating_sub(self.geom.view_h)
            .max(self.geom.floor.min(self.geom.total))
    }

    fn current_top(&self) -> usize {
        if self.follow {
            self.max_top()
        } else {
            self.top.min(self.max_top())
        }
    }

    pub fn scroll_by(&mut self, delta: isize) {
        let max_top = self.max_top();
        let cur = self.current_top();
        let new = if delta < 0 {
            cur.saturating_sub(delta.unsigned_abs())
        } else {
            (cur + delta as usize).min(max_top)
        };
        self.top = new;
        self.follow = new >= max_top;
        if !self.follow {
            self.seen_bottom = self.seen_bottom.max(new + self.geom.view_h);
        }
    }

    // ------------------------------------------------------------------ key handling

    /// A pasted text: inserted into the active line, never submitted.
    pub fn on_paste(&mut self, text: &str, now: Instant) -> Vec<Action> {
        self.now = now;
        if self.confirm.is_some() {
            // A confirmation is typed, key by key: a paste (of any length) never confirms.
            self.flash_error("a paste cannot confirm: type it");
            return Vec::new();
        }
        if let Some(entry) = self.secret.as_mut() {
            for ch in text.chars() {
                entry.push(ch);
            }
            return Vec::new();
        }
        if self.selected_run.is_some() {
            return Vec::new();
        }
        if let Some(buf) = self.perm.as_mut().and_then(|p| p.field.as_mut())
            && self.overlay == Some(Overlay::Permissions)
        {
            buf.insert_str(&text.replace('\n', " "));
            return Vec::new();
        }
        match self.mode {
            Mode::Insert | Mode::Replace => {
                let clean = vimwin::clean_paste(text);
                self.type_text(&clean);
            }
            Mode::Command => {
                self.cmdline.insert_str(&text.replace('\n', " "));
                self.menu_selected = 0;
            }
            Mode::Search => {
                self.cmdline.insert_str(&text.replace('\n', " "));
                self.search_changed();
            }
            _ => {}
        }
        Vec::new()
    }

    pub(crate) fn reply_gutter(&self) -> u16 {
        if self.thread_id.is_some() && self.secret.is_none() && self.confirm.is_none() && self.geom.width >= 6 { 2 } else { 0 }
    }

    pub(crate) fn transcript_width(&self) -> usize {
        self.geom.width.saturating_sub(usize::from(self.reply_gutter())).max(1)
    }

    pub fn on_resize(&mut self, width: usize, height: usize) {
        self.geom.width = width;
        self.geom.height = height;
    }

    pub fn on_key(&mut self, ev: KeyEvent, now: Instant) -> Vec<Action> {
        self.now = now;
        if ev.kind == KeyEventKind::Release {
            return Vec::new();
        }
        let key = Key::norm(ev);
        let ctrl_c = key.code == KeyCode::Char('c') && key.mods == KeyModifiers::CONTROL;
        let armed = self.ctrl_c_until.is_some_and(|t| now < t);
        if !ctrl_c {
            self.ctrl_c_until = None;
        }
        self.msg = None;

        if self.secret.is_some() {
            // Masked entry is outside Vim: no commands, no registers, nothing but its own keys.
            return self.secret_key(key, ev);
        }
        if self.confirm.is_some() {
            // A confirmation prompt is outside Vim too: only the keys typed here advance it.
            return self.confirm_key(key, ev);
        }
        if key.mods == KeyModifiers::ALT && self.has_capability(agd_proto::CAPABILITY_THREADS)
            && matches!(key.code, KeyCode::Char('1' | '2' | '3'))
            && self.overlay.is_none() && !matches!(self.mode, Mode::Search | Mode::Command)
        {
            self.close_picker();
            match key.code {
                KeyCode::Char('1') => {
                    self.selected_run = None;
                    if self.thread_id.is_some() {
                        self.return_to_thread_list();
                    } else if self.mode.is_typing() {
                        return self.leave_insert(true);
                    }
                }
                KeyCode::Char('2') => return self.show_questions(false),
                KeyCode::Char('3') => self.show_workers(),
                _ => {}
            }
            return Vec::new();
        }
        if key.code == KeyCode::F(2)
            && self.picker.is_none()
            && self.overlay.is_none()
            && (!self.ambient.pending_questions.is_empty() || self.thread_overview())
            && !matches!(self.mode, Mode::Command | Mode::Search)
        {
            return self.show_questions(true);
        }
        if key.code == KeyCode::Char('z') && key.mods == KeyModifiers::CONTROL {
            return vec![Action::Suspend];
        }
        if self.picker.is_some() {
            return self.picker_key(key, ev);
        }
        if self.overlay.is_some() {
            return self.overlay_key(key);
        }
        if self.thread_id.is_some() && self.mode.is_typing() && key.mods.is_empty()
            && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        {
            let page = self.geom.view_h.saturating_sub(2).max(1) as isize;
            self.scroll_by(if key.code == KeyCode::PageUp { -page } else { page });
            return Vec::new();
        }
        if key == Key::new(KeyCode::F(3)) && !matches!(self.mode, Mode::Command | Mode::Search) {
            if self.selected_run.take().is_none() {
                self.show_workers();
            }
            return Vec::new();
        }
        if self.selected_run.is_some() {
            let index = self.selected_worker().map_or(0, |(index, _)| index);
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => self.selected_run = None,
                KeyCode::Enter => {
                    self.overlay = Some(Overlay::Worker);
                    self.overlay_scroll = 0;
                }
                KeyCode::Up | KeyCode::Char('k') => self.select_worker(index.saturating_sub(1)),
                KeyCode::Down | KeyCode::Char('j') => {
                    if self.workers().nth(index + 1).is_some() {
                        self.select_worker(index + 1);
                    }
                }
                _ => {}
            }
            return Vec::new();
        }
        if self.reg_pending {
            self.reg_pending = false;
            return self.insert_register(key);
        }
        match self.mode {
            Mode::Insert | Mode::Replace => self.insert_key(key, ev, armed),
            Mode::Normal | Mode::Visual | Mode::VisualLine | Mode::VisualBlock => {
                self.normal_key(key, armed)
            }
            Mode::Command | Mode::Search => self.line_key(key, ev),
            Mode::Secret | Mode::Confirm => Vec::new(),
        }
    }

    /// Ctrl-L: scroll everything so far off the top of the view. Nothing is deleted or sent.
    fn clear_view(&mut self) {
        if self.menu_open() {
            self.menu_dismissed = true;
        }
        self.transcript.clear_view();
        self.follow = true;
        self.seen_bottom = self.geom.total;
    }

    fn ctrl_c_quit(&mut self, armed: bool) -> Vec<Action> {
        if armed {
            return vec![Action::User(UserAction::Quit)];
        }
        self.ctrl_c_until = Some(self.now + CTRL_C_WINDOW);
        self.msg = Some(Message {
            text: "press ctrl-c again to quit".into(),
            error: false,
            expires: self.now + CTRL_C_WINDOW,
        });
        Vec::new()
    }

    fn input_changed(&mut self) {
        self.menu_selected = 0;
        self.menu_dismissed = false;
        self.hist_idx = None;
    }

    // ---- overlays

    pub(crate) fn workers(&self) -> impl Iterator<Item = &agd_proto::WorkerActivity> {
        self.ambient.worker_activity.iter().chain(self.ambient.recent_workers.iter().rev())
    }

    fn run_key(worker: &agd_proto::WorkerActivity) -> &str {
        if worker.run_id.is_empty() { &worker.id } else { &worker.run_id }
    }

    fn select_worker(&mut self, index: usize) {
        let run = self.workers().nth(index).map(|w| Self::run_key(w).to_owned());
        self.selected_run = run;
    }

    pub(crate) fn selected_worker(&self) -> Option<(usize, &agd_proto::WorkerActivity)> {
        let run = self.selected_run.as_deref()?;
        self.workers().enumerate().find(|(_, w)| Self::run_key(w) == run)
    }

    fn close_overlay(&mut self) {
        self.perm = None;
        self.overlay = None;
        self.overlay_scroll = 0;
        self.overlay_g = false;
        self.agatho = None;
    }

    fn overlay_key(&mut self, key: Key) -> Vec<Action> {
        if self.overlay == Some(Overlay::Permissions) && self.perm.is_some() {
            return self.perm_key(key);
        }
        let page = self.geom.height.saturating_sub(6).max(1);
        let half = (page / 2).max(1);
        let seq: Vec<Key> = if self.overlay_g {
            vec![Key::new(KeyCode::Char('g')), key]
        } else {
            vec![key]
        };
        self.overlay_g = false;
        let mut found = keymap::lookup(Scope::Overlay, &seq);
        if found == Lookup::None && seq.len() == 2 {
            found = keymap::lookup(Scope::Overlay, &[key]);
        }
        match found {
            Lookup::Pending => self.overlay_g = true,
            Lookup::Act(Act::CloseOverlay) => self.close_overlay(),
            Lookup::Act(Act::OverlayDown) => self.overlay_scroll += 1,
            Lookup::Act(Act::OverlayUp) => {
                self.overlay_scroll = self.overlay_scroll.saturating_sub(1)
            }
            Lookup::Act(Act::OverlayPageDown) => self.overlay_scroll += page,
            Lookup::Act(Act::OverlayPageUp) => {
                self.overlay_scroll = self.overlay_scroll.saturating_sub(page)
            }
            Lookup::Act(Act::OverlayHalfDown) => self.overlay_scroll += half,
            Lookup::Act(Act::OverlayHalfUp) => {
                self.overlay_scroll = self.overlay_scroll.saturating_sub(half)
            }
            Lookup::Act(Act::OverlayTop) => self.overlay_scroll = 0,
            Lookup::Act(Act::OverlayBottom) => self.overlay_scroll = usize::MAX / 2,
            Lookup::Act(act @ (Act::AgathoWindow | Act::AgathoRefresh | Act::AgathoCopy))
                if self.overlay == Some(Overlay::Agatho) =>
            {
                return self.agatho_key(act);
            }
            _ => {}
        }
        Vec::new()
    }

    // ---- /agatho

    /// Open the agatho overlay on `window`, waiting for the answer. The caller sends
    /// `UserAction::AgathoReport { window }`.
    pub fn open_agatho(&mut self, window: AgathoWindow) {
        self.agatho = Some(AgathoView {
            window,
            state: AgathoState::Loading,
        });
        self.overlay = Some(Overlay::Agatho);
        self.overlay_scroll = 0;
        self.overlay_g = false;
    }

    fn agatho_key(&mut self, act: Act) -> Vec<Action> {
        let Some(view) = self.agatho.as_mut() else {
            return Vec::new();
        };
        match act {
            Act::AgathoWindow | Act::AgathoRefresh => {
                if act == Act::AgathoWindow {
                    view.window = agatho::next_window(view.window);
                }
                view.state = AgathoState::Loading;
                let window = view.window;
                self.overlay_scroll = 0;
                vec![Action::User(UserAction::AgathoReport { window })]
            }
            _ => match &view.state {
                AgathoState::Ready(report) => match serde_json::to_string_pretty(report) {
                    Ok(json) => {
                        self.flash("copied the report as JSON");
                        vec![Action::Copy(json)]
                    }
                    Err(e) => {
                        self.flash_error(format!("could not copy the report: {e}"));
                        Vec::new()
                    }
                },
                _ => {
                    self.flash("nothing to copy yet");
                    Vec::new()
                }
            },
        }
    }

    /// The daemon's report arrived. Dropped when the overlay was closed or has moved on to
    /// another window since the request.
    pub fn agatho_loaded(&mut self, report: AgathoReport) {
        self.ambient.savings_pct = report
            .savings
            .figures
            .iter()
            .find(|f| f.name == "cost")
            .or_else(|| {
                report
                    .savings
                    .figures
                    .iter()
                    .find(|f| f.name == "input_tokens")
            })
            .map(|f| f.percent);
        if let Some(view) = self.agatho.as_mut()
            && view.window == report.window
            && matches!(view.state, AgathoState::Loading)
        {
            view.state = AgathoState::Ready(Box::new(report));
        }
    }

    /// Asking for the report failed: the overlay shows the error, `r` asks again.
    pub fn agatho_failed(&mut self, window: AgathoWindow, message: impl Into<String>) {
        if let Some(view) = self.agatho.as_mut()
            && view.window == window
            && matches!(view.state, AgathoState::Loading)
        {
            view.state = AgathoState::Failed(message.into());
        }
    }

    // ---- secret entry

    fn secret_key(&mut self, key: Key, ev: KeyEvent) -> Vec<Action> {
        match keymap::lookup(Scope::Secret, &[key]) {
            Lookup::Act(Act::Submit) => {
                let Some(mut entry) = self.secret.take() else {
                    return Vec::new();
                };
                let name = entry.provider().to_string();
                match (entry.purpose(), entry.stage()) {
                    (SecretPurpose::ProviderKey, _) => match entry.take_secret() {
                        Some(secret) => {
                            return vec![Action::User(UserAction::SetProviderKey {
                                provider: name,
                                secret,
                            })];
                        }
                        None => self.flash(format!("{name}: no key entered, cancelled")),
                    },
                    (SecretPurpose::Named, SecretStage::Value) => {
                        if entry.hold_value() {
                            // On to the optional description; the value is held, not shown.
                            self.secret = Some(entry);
                        } else {
                            self.flash(format!("{name}: no value entered, cancelled"));
                        }
                    }
                    (SecretPurpose::Named, SecretStage::Description) => {
                        if let Some((secret, description)) = entry.take_named() {
                            return vec![Action::User(UserAction::SecretStore {
                                name,
                                secret,
                                description: description.trim().to_string(),
                            })];
                        }
                    }
                }
            }
            Lookup::Act(Act::CancelSecret) => {
                let provider = self.secret.as_ref().map(|e| e.provider().to_string());
                // Dropping the entry zeroes the buffer.
                self.secret = None;
                if let Some(p) = provider {
                    self.flash(format!("{p}: cancelled"));
                }
            }
            Lookup::Act(Act::Backspace) => {
                if let Some(e) = self.secret.as_mut() {
                    e.pop();
                }
            }
            _ => {
                if let KeyCode::Char(c) = ev.code
                    && !ev.modifiers.contains(KeyModifiers::CONTROL)
                    && !ev.modifiers.contains(KeyModifiers::ALT)
                    && let Some(e) = self.secret.as_mut()
                {
                    e.push(c);
                }
            }
        }
        Vec::new()
    }

    // ---- confirmation prompts

    fn confirm_key(&mut self, key: Key, ev: KeyEvent) -> Vec<Action> {
        let Some(confirm) = self.confirm.take() else {
            return Vec::new();
        };
        let cancel = matches!(
            keymap::lookup(Scope::Confirm, &[key]),
            Lookup::Act(Act::CancelSecret)
        );
        match confirm {
            Confirm::Danger {
                system,
                mut typed,
                mut buffer,
            } => {
                if cancel {
                    self.flash("dangerzone cancelled: nothing changed");
                    return Vec::new();
                }
                match keymap::lookup(Scope::Confirm, &[key]) {
                    Lookup::Act(Act::Submit) => {
                        if buffer == DANGER_WORD {
                            typed.push(std::mem::take(&mut buffer));
                            let needed = if system { 2 } else { 1 };
                            if typed.len() >= needed {
                                return vec![Action::User(UserAction::PermSetMode {
                                    mode: agd_permissions::Mode::Dangerzone,
                                    system,
                                    typed,
                                })];
                            }
                        } else {
                            self.flash_error(format!(
                                "that was not the word {DANGER_WORD}: dangerzone was not turned on"
                            ));
                            return Vec::new();
                        }
                    }
                    Lookup::Act(Act::Backspace) => {
                        buffer.pop();
                    }
                    _ => {
                        if let KeyCode::Char(c) = ev.code
                            && !ev.modifiers.contains(KeyModifiers::CONTROL)
                            && !ev.modifiers.contains(KeyModifiers::ALT)
                            && !c.is_control()
                        {
                            buffer.push(c);
                        }
                    }
                }
                self.confirm = Some(Confirm::Danger {
                    system,
                    typed,
                    buffer,
                });
                Vec::new()
            }
            Confirm::Undo { id, text } => match key.code {
                KeyCode::Char('y') if key.mods.is_empty() => {
                    vec![Action::User(UserAction::Undo {
                        target: crate::perms::UndoTarget::Id(id),
                        force: true,
                    })]
                }
                _ => {
                    let _ = text;
                    self.flash("undo cancelled: the file was left as it is");
                    Vec::new()
                }
            },
        }
    }

    /// The file `/undo` is about changed since golem wrote it: ask before restoring over it.
    pub fn confirm_undo(&mut self, id: u64, text: String) {
        self.confirm = Some(Confirm::Undo { id, text });
    }

    // ---- /permissions

    /// The engine's data for the overlay arrived: open it, or refresh it after a change.
    pub fn perm_loaded(&mut self, data: PermData) {
        self.perms_status = Some(data.status);
        match self.perm.as_mut() {
            Some(view) if self.overlay == Some(Overlay::Permissions) => view.set_data(data),
            _ => {
                self.perm = Some(PermView::new(data));
                self.overlay = Some(Overlay::Permissions);
                self.overlay_scroll = 0;
                self.overlay_g = false;
            }
        }
    }

    /// The data changed (a rule, the mode): refresh the overlay if it is open, and the status
    /// line.
    pub fn perm_refresh(&mut self, data: PermData) {
        self.perms_status = Some(data.status);
        if self.overlay == Some(Overlay::Permissions)
            && let Some(view) = self.perm.as_mut()
        {
            view.set_data(data);
        }
    }

    /// The audit log arrived (`l`).
    pub fn perm_log_loaded(&mut self, rows: Vec<crate::permissions::DecisionRow>) {
        if let Some(view) = self.perm.as_mut() {
            view.log = Some(rows);
            self.overlay_scroll = 0;
        }
    }

    /// The status line follows the mode in force.
    pub fn set_perms_status(&mut self, status: PermStatus) {
        self.perms_status = Some(status);
    }

    /// Starts the guided rule flow: a new rule (the action picker comes first) or the edit of
    /// the selected one (the match field comes first).
    fn perm_begin(&mut self, edit: bool) -> Vec<Action> {
        let Some(view) = self.perm.as_mut() else {
            return Vec::new();
        };
        view.draft = crate::permissions::RuleDraft::default();
        if edit {
            let Some(row) = view.selected_rule().cloned() else {
                self.flash("no rule selected");
                return Vec::new();
            };
            view.draft.edit = Some(row.index);
            view.draft.action = Some(row.rule.action);
            view.draft.base = Some(row.rule.clone());
            let mut buf = InputBuf::new();
            buf.set(row.rule.pattern.as_deref().unwrap_or(""));
            view.field = Some(buf);
            return Vec::new();
        }
        self.open_perm_picker(
            "/permissions pick-action",
            crate::permissions::ACTION_CHOICES,
        )
    }

    /// Opens a static picker of the guided flow.
    pub fn open_perm_picker(
        &mut self,
        command: &str,
        list: &'static [(&'static str, &'static str)],
    ) -> Vec<Action> {
        self.open_picker(commands::PickerSpec {
            command: command.to_string(),
            choices: commands::Choices::Static(list),
        })
        .map(|a| vec![Action::User(a)])
        .unwrap_or_default()
    }

    /// The match field of the guided flow, after the action was chosen.
    pub fn perm_open_field(&mut self, action: agd_permissions::Action) -> bool {
        let Some(view) = self.perm.as_mut() else {
            return false;
        };
        view.draft.action = Some(action);
        view.field = Some(InputBuf::new());
        true
    }

    fn perm_field_key(&mut self, key: Key) -> Vec<Action> {
        let Some(view) = self.perm.as_mut() else {
            return Vec::new();
        };
        let Some(buf) = view.field.as_mut() else {
            return Vec::new();
        };
        match key.code {
            KeyCode::Esc => {
                view.field = None;
                view.draft = crate::permissions::RuleDraft::default();
                self.flash("rule cancelled");
            }
            KeyCode::Enter => {
                let text = buf.text().trim().to_string();
                let network = view.draft.action == Some(agd_permissions::Action::Network);
                if text.is_empty() && !network {
                    self.flash_error("a rule needs a match (esc cancels)");
                    return Vec::new();
                }
                view.draft.pattern = (!text.is_empty()).then_some(text);
                view.field = None;
                return self.open_perm_picker(
                    "/permissions pick-decision",
                    crate::permissions::DECISION_CHOICES,
                );
            }
            KeyCode::Backspace => {
                buf.backspace();
            }
            KeyCode::Left => buf.left(),
            KeyCode::Right => buf.right(),
            KeyCode::Char('u') if key.mods == KeyModifiers::CONTROL => buf.clear(),
            KeyCode::Char(c)
                if !key.mods.contains(KeyModifiers::CONTROL)
                    && !key.mods.contains(KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                buf.insert_char(c);
            }
            _ => {}
        }
        Vec::new()
    }

    fn perm_key(&mut self, key: Key) -> Vec<Action> {
        if self.perm.as_ref().is_some_and(|v| v.field.is_some()) {
            return self.perm_field_key(key);
        }
        let page = self.geom.height.saturating_sub(6).max(1);
        if self.perm.as_ref().is_some_and(|v| v.log.is_some()) {
            match (key.code, key.mods.is_empty()) {
                (KeyCode::Char('q' | 'l') | KeyCode::Esc, _) => {
                    if let Some(v) = self.perm.as_mut() {
                        v.log = None;
                    }
                    self.overlay_scroll = 0;
                }
                (KeyCode::Char('j') | KeyCode::Down, _) => self.overlay_scroll += 1,
                (KeyCode::Char('k') | KeyCode::Up, _) => {
                    self.overlay_scroll = self.overlay_scroll.saturating_sub(1)
                }
                (KeyCode::Char('d'), false) | (KeyCode::PageDown, _) => self.overlay_scroll += page,
                (KeyCode::Char('u'), false) | (KeyCode::PageUp, _) => {
                    self.overlay_scroll = self.overlay_scroll.saturating_sub(page)
                }
                (KeyCode::Char('G'), _) => self.overlay_scroll = usize::MAX / 2,
                (KeyCode::Char('g'), _) => self.overlay_scroll = 0,
                _ => {}
            }
            return Vec::new();
        }
        let Some(view) = self.perm.as_mut() else {
            return Vec::new();
        };
        let d_key = Key::new(KeyCode::Char('d'));
        let g_key = Key::new(KeyCode::Char('g'));
        let seq: Vec<Key> = if view.d_pending {
            vec![d_key, key]
        } else if self.overlay_g {
            vec![g_key, key]
        } else {
            vec![key]
        };
        view.d_pending = false;
        self.overlay_g = false;
        let mut found = keymap::lookup(Scope::Perms, &seq);
        if found == Lookup::None && seq.len() == 2 {
            found = keymap::lookup(Scope::Perms, &[key]);
        }
        match found {
            Lookup::Pending => {
                if key == d_key {
                    view.d_pending = true;
                } else {
                    self.overlay_g = true;
                }
            }
            Lookup::Act(Act::CloseOverlay) => self.close_overlay(),
            Lookup::Act(Act::PermNext) => view.step(1),
            Lookup::Act(Act::PermPrev) => view.step(-1),
            Lookup::Act(Act::PermTop) => view.selected = 0,
            Lookup::Act(Act::PermBottom) => {
                view.selected = view.rows().saturating_sub(1);
            }
            Lookup::Act(Act::PermMode) => {
                if view.selected_folder().is_some() {
                    return self.open_perm_picker(
                        "/permissions pick-folder-mode",
                        crate::permissions::FOLDER_MODE_CHOICES,
                    );
                }
                return self
                    .open_perm_picker("/permissions pick-mode", crate::permissions::MODE_CHOICES);
            }
            Lookup::Act(Act::PermClose) => match view.selected_folder() {
                Some(f) => {
                    return vec![Action::User(UserAction::FolderClose {
                        path: f.path.clone(),
                    })];
                }
                None => self.flash("select an opened folder to close it (dd deletes a rule)"),
            },
            Lookup::Act(Act::PermAdd) => return self.perm_begin(false),
            Lookup::Act(Act::PermEdit) => return self.perm_begin(true),
            Lookup::Act(Act::PermDelete) => match view.selected_rule() {
                Some(row) => {
                    return vec![Action::User(UserAction::PermDeleteRule {
                        index: row.index,
                    })];
                }
                None => {
                    let msg = if view.selected_folder().is_some() {
                        "x closes an opened folder (dd deletes a rule)"
                    } else {
                        "no rule selected"
                    };
                    self.flash(msg);
                }
            },
            Lookup::Act(Act::PermUndo) => return vec![Action::User(UserAction::PermUndoConfig)],
            Lookup::Act(Act::PermLog) => return vec![Action::User(UserAction::PermAuditLog)],
            _ => {}
        }
        Vec::new()
    }

    // ---- INSERT

    fn insert_key(&mut self, key: Key, ev: KeyEvent, armed: bool) -> Vec<Action> {
        if key.code == KeyCode::Esc && matches!(self.node_reply, NodeReply::Editing | NodeReply::FromOverview) {
            self.menu_dismissed = true;
            return self.leave_insert(true);
        }
        if self.menu_open()
            && let Lookup::Act(act) = keymap::lookup(Scope::Menu, &[key])
        {
            return self.menu_act(act);
        }
        match keymap::lookup(Scope::Insert, &[key]) {
            Lookup::Act(act) => self.insert_act(act, ev, armed),
            _ => {
                if let KeyCode::Char(c) = ev.code
                    && !ev.modifiers.contains(KeyModifiers::CONTROL)
                    && !ev.modifiers.contains(KeyModifiers::ALT)
                {
                    self.type_ch(c);
                }
                Vec::new()
            }
        }
    }

    fn insert_act(&mut self, act: Act, ev: KeyEvent, armed: bool) -> Vec<Action> {
        match act {
            Act::Submit => return self.submit(false),
            Act::Queue => return self.submit(true),
            Act::Newline => self.type_ch('\n'),
            Act::Up => {
                if !self.input.is_multiline() {
                    self.history_prev();
                } else {
                    self.input.up();
                }
            }
            Act::Down => {
                if !self.input.is_multiline() {
                    self.history_next();
                } else {
                    self.input.down();
                }
            }
            Act::ToNormal => {
                if self.menu_open() {
                    self.menu_dismissed = true;
                } else {
                    return self.leave_insert(true);
                }
            }
            Act::InsertRegister => self.reg_pending = true,
            Act::InsertOnce => {
                self.sync_prompt_in();
                self.vim.ctrl_o(&mut self.pwin, &mut self.input);
                self.sync_prompt_out();
                self.focus = Focus::Prompt;
                self.mode = Mode::of(self.pwin.mode);
            }
            Act::CtrlC => {
                if self.input.is_empty() {
                    return self.ctrl_c_quit(armed);
                }
                self.input.clear();
                self.input_changed();
            }
            Act::CtrlD => {
                if self.input.is_empty() {
                    return vec![Action::User(UserAction::Quit)];
                }
                self.input.delete_forward();
                self.input_changed();
            }
            Act::ClearView => self.clear_view(),
            Act::Help => {
                if self.input.is_empty() {
                    self.open_help();
                } else if let KeyCode::Char(c) = ev.code {
                    self.type_ch(c);
                }
            }
            Act::SlashMenu => self.type_ch('/'),
            Act::Paste => {}
            Act::Backspace => {
                self.sync_prompt_in();
                self.vim.type_backspace(&mut self.pwin, &mut self.input);
                self.sync_prompt_out();
                self.input_changed();
            }
            edit => {
                self.sync_prompt_in();
                self.edit(edit, false);
                self.vim.break_insert(&mut self.pwin);
                if matches!(
                    edit,
                    Act::DeleteForward
                        | Act::DeleteWordBack
                        | Act::DeleteToStart
                        | Act::DeleteToEnd
                ) {
                    self.input_changed();
                }
            }
        }
        Vec::new()
    }

    /// Cursor and deletion keys on the input (or the command line when `line`).
    fn edit(&mut self, act: Act, line: bool) {
        let buf = if line {
            &mut self.cmdline
        } else {
            &mut self.input
        };
        match act {
            Act::Left => buf.left(),
            Act::Right => buf.right(),
            Act::WordLeft => buf.word_left(),
            Act::WordRight => buf.word_right(),
            Act::LineHome => buf.line_home(),
            Act::LineEnd => buf.line_end_key(),
            Act::Backspace => {
                buf.backspace();
            }
            Act::DeleteForward => {
                buf.delete_forward();
            }
            Act::DeleteWordBack => buf.delete_word_back(),
            Act::DeleteToStart => buf.delete_to_line_start(),
            Act::DeleteToEnd => buf.delete_to_line_end(),
            _ => {}
        }
    }

    fn open_help(&mut self) {
        self.overlay = Some(Overlay::Help);
        self.overlay_scroll = 0;
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let idx = match self.hist_idx {
            None => {
                self.hist_draft = self.input.text().to_string();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.hist_idx = Some(idx);
        let text = self.history[idx].clone();
        self.input.set(&text);
        self.pwin.reset_text_state();
        self.menu_selected = 0;
        self.menu_dismissed = true;
    }

    fn history_next(&mut self) {
        let Some(i) = self.hist_idx else {
            return;
        };
        if i + 1 < self.history.len() {
            self.hist_idx = Some(i + 1);
            let text = self.history[i + 1].clone();
            self.input.set(&text);
        } else {
            self.hist_idx = None;
            let draft = std::mem::take(&mut self.hist_draft);
            self.input.set(&draft);
        }
        self.pwin.reset_text_state();
        self.menu_selected = 0;
        self.menu_dismissed = true;
    }

    fn remember(&mut self, text: &str) {
        let first = text
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(
            first.as_str(),
            "/provider" | "/login" | "/logout" | "/secret"
        ) {
            return;
        }
        if self.history.last().map(String::as_str) != Some(text) {
            self.history.push(text.to_string());
            if self.history.len() > HISTORY_MAX {
                self.history.remove(0);
            }
        }
        self.hist_idx = None;
    }

    /// Enter / Alt-Enter on the prompt.
    fn submit(&mut self, queue: bool) -> Vec<Action> {
        use zeroize::Zeroize as _;
        let mut raw = self.input.take();
        self.pwin.reset_text_state();
        self.input_changed();
        let mut text = raw.trim().to_string();
        // `/undo ` with a trailing space lists the recent changes (the space asks for the choices).
        if text == "/undo" && raw.ends_with(' ') {
            text = "/undo list".to_string();
        }
        raw.zeroize();
        if text.is_empty() {
            return Vec::new();
        }
        let out = match text.strip_prefix('/') {
            // `//text` is the escape for a prompt that starts with a literal slash.
            Some(rest) if rest.starts_with('/') => {
                let literal = rest.to_string();
                self.remember(&text);
                self.send_prompt(literal, queue)
            }
            Some(_) => {
                if queue {
                    self.flash_error("[error] slash commands run with Enter (use // for a literal leading slash)");
                    Vec::new()
                } else {
                    self.remember(&text);
                    self.run_command_line(&text)
                }
            }
            None => {
                self.remember(&text);
                self.send_prompt(text.clone(), queue)
            }
        };
        // A command line may have carried a key by mistake: nothing keeps a copy.
        text.zeroize();
        out
    }

    fn run_command_line(&mut self, line: &str) -> Vec<Action> {
        commands::dispatch(self, line)
            .map(|a| vec![Action::User(a)])
            .unwrap_or_default()
    }

    pub(crate) fn reply_sent(&mut self) {
        if self.mode.is_typing() {
            self.leave_insert(false);
        }
        self.reply_target = None;
        self.follow_reply();
    }

    pub(crate) fn follow_reply(&mut self) {
        self.follow = true;
        self.twin.at_end = true;
        self.transcript.selected_child = None;
    }

    fn send_prompt(&mut self, text: String, queue: bool) -> Vec<Action> {
        self.follow_reply();
        if self.thread_overview() {
            return vec![Action::User(UserAction::NewThread(text))];
        }
        if !queue && let Some(question) = self.composer_question() {
            return vec![Action::User(UserAction::AnswerQuestion { id: question.id.clone(), answer: text })];
        }
        if queue || (self.running && self.thread_id.is_some() && self.reply_target.is_none()) {
            self.pending.push(Pending {
                kind: PendingKind::FollowUp,
                text: text.clone(),
            });
            vec![Action::User(UserAction::FollowUp(text))]
        } else if self.running {
            self.pending.push(Pending {
                kind: PendingKind::Steer,
                text: text.clone(),
            });
            vec![Action::User(UserAction::Steer(text))]
        } else {
            self.pending.push(Pending {
                kind: PendingKind::Start,
                text: text.clone(),
            });
            vec![Action::User(UserAction::StartTurn(text))]
        }
    }

    // ---- pickers

    /// Open a picker for a command that needs its argument. Returns the request for the
    /// daemon's list when the choices are not held locally.
    pub fn open_picker(&mut self, spec: commands::PickerSpec) -> Option<UserAction> {
        let mut picker = Picker::new(spec.command, spec.choices, self.mode);
        let action = match spec.choices.remote() {
            Some(list) => Some(UserAction::LoadChoices(list)),
            None => {
                picker.set_items(spec.choices.items(self));
                None
            }
        };
        if spec.choices == commands::Choices::PendingApprovals {
            picker.locked_until = Some(self.now + APPROVAL_GUARD);
        }
        self.menu_dismissed = true;
        self.picker = Some(picker);
        action
    }

    /// A daemon list arrived. Remembered for completion; shown if a picker is waiting for it.
    pub fn picker_loaded(&mut self, list: RemoteList, items: Vec<Choice>) {
        self.choice_cache.insert(list, items.clone());
        if let Some(p) = self.picker.as_mut()
            && p.items.is_none()
            && p.choices.remote() == Some(list)
        {
            p.set_items(items);
        }
    }

    /// Fetching a daemon list failed: the picker waiting for it closes and the error goes to
    /// the message line.
    pub fn picker_failed(&mut self, list: RemoteList, message: impl Into<String>) {
        if self
            .picker
            .as_ref()
            .is_some_and(|p| p.items.is_none() && p.choices.remote() == Some(list))
        {
            self.close_picker();
            self.flash_error(message);
        }
    }

    fn close_picker(&mut self) {
        if let Some(p) = self.picker.take() {
            self.mode = p.return_mode;
        }
        self.menu_dismissed = false;
        self.menu_selected = 0;
    }

    /// The data a held-locally picker lists changed (an approval came or went, a shard was
    /// mounted): list it again. When the approvals change under an open picker the selection
    /// restarts and Enter is locked for a moment, so an Enter meant for one row cannot answer
    /// another.
    fn refresh_picker(&mut self) {
        let Some(p) = self.picker.as_ref() else {
            return;
        };
        let choices = p.choices;
        if choices.remote().is_some() || matches!(choices, commands::Choices::Static(_)) {
            return;
        }
        let Some(old) = p.items.as_ref() else {
            return;
        };
        let items = choices.items(self);
        if old
            .iter()
            .map(|c| &c.value)
            .eq(items.iter().map(|c| &c.value))
        {
            return;
        }
        if items.is_empty() {
            let text = choices.empty_text();
            self.close_picker();
            self.flash(format!("[picker] {text}"));
            return;
        }
        let now = self.now;
        if let Some(p) = self.picker.as_mut() {
            p.set_items(items);
            if choices == commands::Choices::PendingApprovals {
                p.locked_until = Some(now + APPROVAL_GUARD);
            }
        }
    }

    fn picker_key(&mut self, key: Key, ev: KeyEvent) -> Vec<Action> {
        let page = self.geom.height.saturating_div(2).saturating_sub(2).max(1) as isize;
        let Some(p) = self.picker.as_mut() else {
            return Vec::new();
        };
        match keymap::lookup(Scope::Picker, &[key]) {
            Lookup::Act(Act::PickerNext) => p.step(1),
            Lookup::Act(Act::PickerPrev) => p.step(-1),
            Lookup::Act(Act::PickerPageDown) => p.page(page),
            Lookup::Act(Act::PickerPageUp) => p.page(-page),
            Lookup::Act(Act::PickerCancel) => self.close_picker(),
            Lookup::Act(Act::Backspace) => p.pop_filter(),
            Lookup::Act(Act::DeleteToStart) => p.clear_filter(),
            Lookup::Act(Act::PickerAccept) => {
                if p.locked_until.is_some_and(|t| self.now < t) {
                    return Vec::new();
                }
                let Some(choice) = p.selected_choice() else {
                    return Vec::new();
                };
                if matches!(p.choices, commands::Choices::ThreadsWithQuestions | commands::Choices::RunningThreads) {
                    let choices = p.choices;
                    let id = choice.value.clone();
                    self.close_picker();
                    self.switch_thread_view(Some(id), false);
                    self.thread_picker_after_load = Some(choices);
                    return Vec::new();
                }
                let line = format!("{} {}", p.command, choice.value);
                self.close_picker();
                // Exactly what typing the command with this value would do (for an approval
                // too: choosing the row is the explicit, typed-style answer).
                return commands::dispatch(self, &line)
                    .map(|a| vec![Action::User(a)])
                    .unwrap_or_default();
            }
            _ => {
                if let KeyCode::Char(c) = ev.code
                    && !ev.modifiers.contains(KeyModifiers::CONTROL)
                    && !ev.modifiers.contains(KeyModifiers::ALT)
                {
                    p.push_filter(c);
                }
            }
        }
        Vec::new()
    }

    // ---- command menu

    /// The menu's entries for the active line (INSERT input starting with `/`, or the `:`
    /// line), from the command registry.
    pub fn menu_entries(&self) -> Vec<MenuEntry> {
        let line = match self.mode {
            Mode::Insert if self.secret.is_none() => {
                let t = self.input.text();
                if !t.starts_with('/') || t.contains('\n') || t.starts_with("//") {
                    return Vec::new();
                }
                t.to_string()
            }
            Mode::Command => format!("/{}", self.cmdline.text()),
            _ => return Vec::new(),
        };
        commands::menu(commands::COMMANDS, self, &line)
    }

    pub fn menu_open(&self) -> bool {
        self.secret.is_none()
            && self.picker.is_none()
            && !self.menu_dismissed
            && matches!(self.mode, Mode::Insert | Mode::Command)
            && self.overlay.is_none()
            && !self.menu_entries().is_empty()
    }

    fn menu_act(&mut self, act: Act) -> Vec<Action> {
        let entries = self.menu_entries();
        if entries.is_empty() {
            return Vec::new();
        }
        let n = entries.len();
        let sel = self.menu_selected.min(n - 1);
        match act {
            Act::MenuNext => self.menu_selected = (sel + 1) % n,
            Act::MenuPrev => self.menu_selected = (sel + n - 1) % n,
            Act::MenuClose => self.menu_dismissed = true,
            Act::MenuAccept => {
                let entry = entries[sel].clone();
                let typed = match self.mode {
                    Mode::Command => format!("/{}", self.cmdline.text()),
                    _ => self.input.text().to_string(),
                };
                // Exactly what was typed (a complete command): run it as typed.
                let exact = typed.trim() == entry.fill.trim() || typed.trim() == entry.name;
                let in_command = self.mode == Mode::Command;
                let set = |app: &mut App, text: &str| {
                    if in_command {
                        app.cmdline.set(text.strip_prefix('/').unwrap_or(text));
                    } else {
                        app.input.set(text);
                    }
                };
                if !exact {
                    set(self, &entry.fill);
                    self.menu_selected = 0;
                }
                if exact || entry.runs {
                    return if in_command {
                        self.command_submit()
                    } else {
                        self.submit(false)
                    };
                }
            }
            _ => {}
        }
        Vec::new()
    }

    // ---- NORMAL and VISUAL: see `vimwin`

    // ---- COMMAND and SEARCH lines

    fn line_key(&mut self, key: Key, ev: KeyEvent) -> Vec<Action> {
        if self.mode == Mode::Command && self.menu_open() {
            // Tab completes when only one entry is left, else moves down like the menu says.
            if key.code == KeyCode::Tab && key.mods.is_empty() && self.menu_entries().len() == 1 {
                return self.menu_act(Act::MenuAccept);
            }
            if let Lookup::Act(act) = keymap::lookup(Scope::Menu, &[key]) {
                if act == Act::MenuClose {
                    return self.cancel_line();
                }
                return self.menu_act(act);
            }
        }
        match keymap::lookup(Scope::Line, &[key]) {
            Lookup::Act(Act::Submit) => {
                if self.mode == Mode::Command {
                    self.command_submit()
                } else {
                    self.search_submit()
                }
            }
            Lookup::Act(Act::CancelLine) => self.cancel_line(),
            Lookup::Act(Act::Backspace) => {
                if self.cmdline.is_empty() {
                    return self.cancel_line();
                }
                self.cmdline.backspace();
                self.line_changed();
                Vec::new()
            }
            Lookup::Act(act) => {
                self.edit(act, true);
                if matches!(
                    act,
                    Act::DeleteForward
                        | Act::DeleteWordBack
                        | Act::DeleteToStart
                        | Act::DeleteToEnd
                ) {
                    self.line_changed();
                }
                Vec::new()
            }
            _ => {
                if let KeyCode::Char(c) = ev.code
                    && !ev.modifiers.contains(KeyModifiers::CONTROL)
                    && !ev.modifiers.contains(KeyModifiers::ALT)
                {
                    self.cmdline.insert_char(c);
                    self.line_changed();
                }
                Vec::new()
            }
        }
    }

    fn line_changed(&mut self) {
        self.menu_selected = 0;
        self.menu_dismissed = false;
        if self.mode == Mode::Search {
            self.search_changed();
        }
    }

    fn cancel_line(&mut self) -> Vec<Action> {
        if self.mode == Mode::Search {
            self.search = None;
            self.vim.search_cancel();
            self.restore_search_origin();
        }
        self.cmdline.clear();
        self.restore_mode();
        Vec::new()
    }

    fn command_submit(&mut self) -> Vec<Action> {
        use zeroize::Zeroize as _;
        let mut text = self.cmdline.take();
        self.restore_mode();
        let out = self.run_ex(text.trim());
        text.zeroize();
        out
    }

    /// One `:` line: editor commands first, then golem's own command table.
    fn run_ex(&mut self, line: &str) -> Vec<Action> {
        use vim::ex::{self, Ex};
        match ex::classify(line) {
            Ex::Empty => Vec::new(),
            Ex::Quit => vec![Action::User(UserAction::Quit)],
            Ex::Help => {
                self.open_help();
                Vec::new()
            }
            Ex::Registers => {
                self.overlay = Some(Overlay::Registers);
                self.overlay_scroll = 0;
                Vec::new()
            }
            Ex::Goto(n) => self.goto_line(n),
            Ex::Substitute(l) => self.ex_substitute(&l),
            Ex::NotOffered(m) => {
                self.flash_error(m);
                Vec::new()
            }
            Ex::Other(l) => {
                let name = l.split_whitespace().next().unwrap_or("");
                let known = commands::COMMANDS
                    .iter()
                    .any(|c| c.matches(&format!("/{name}")));
                if !known {
                    self.flash_error(format!("E492: not an editor command: {name}"));
                    return Vec::new();
                }
                let mut slash = format!("/{l}");
                let out = self.run_command_line(&slash);
                use zeroize::Zeroize as _;
                slash.zeroize();
                out
            }
        }
    }

    // ---- search

    fn search_changed(&mut self) {
        let query = self.cmdline.text().to_string();
        let matches = self.search_matches(&query);
        let cur = self.first_match_from_cursor(&matches);
        self.search = Some(SearchState {
            query,
            matches,
            cur,
        });
        self.goto_match();
    }

    fn search_submit(&mut self) -> Vec<Action> {
        self.search_origin = None;
        let fwd = self.search_fwd;
        let typed = self.cmdline.text().to_string();
        self.cmdline.clear();
        let awaiting = self.vim.awaiting_search();
        self.restore_mode();
        if awaiting {
            // `d/pat<CR>`: the pending operator takes the match as its motion.
            let ctx = self.prompt_ctx();
            self.sync_prompt_in();
            let ev = self
                .vim
                .search_submit(&mut self.pwin, &mut self.input, &typed, fwd, &ctx);
            self.sync_prompt_out();
            return self.finish_vim(ev, false);
        }
        if self.focus != Focus::Transcript {
            let ctx = self.prompt_ctx();
            self.sync_prompt_in();
            let ev = self
                .vim
                .search_submit(&mut self.pwin, &mut self.input, &typed, fwd, &ctx);
            self.sync_prompt_out();
            let q = self.vim.search.as_ref().map(|s| s.0.clone());
            self.search = q.map(|q| SearchState {
                matches: self.search_matches(&q),
                query: q,
                cur: None,
            });
            return self.finish_vim(ev, false);
        }
        match &self.search {
            Some(s) if s.matches.is_empty() && !s.query.is_empty() => {
                let q = s.query.clone();
                self.search = None;
                self.flash_error(format!("pattern not found: {q}"));
            }
            Some(s) if s.query.is_empty() => self.search = None,
            Some(s) => {
                let n = s.matches.len();
                let c = s.cur.map_or(0, |c| c + 1);
                let msg = format!("[{c}/{n}] {}", s.query);
                self.vim.search = Some((s.query.clone(), fwd));
                self.flash(msg);
            }
            None => {}
        }
        Vec::new()
    }

    fn search_step(&mut self, forward: bool) {
        let Some(s) = self.search.as_mut() else {
            self.flash("no search (press / to search)");
            return;
        };
        if s.matches.is_empty() {
            return;
        }
        let n = s.matches.len();
        let cur = s.cur.unwrap_or(0);
        let next = if forward {
            (cur + 1) % n
        } else {
            (cur + n - 1) % n
        };
        s.cur = Some(next);
        let msg = format!("[{}/{}] {}", next + 1, n, s.query);
        self.goto_match();
        self.flash(msg);
    }

    // ---- inspector

    pub fn inspector_lines(&self, filter: Option<&str>) -> Vec<String> {
        let mut entries = Vec::new();
        for a in &self.approvals {
            entries.push(format!(
                "approval [{}] {}: {} (why: {}){}",
                a.id,
                a.operation,
                a.subject,
                a.why,
                if a.guard {
                    " [this machine's guard]"
                } else {
                    ""
                }
            ));
        }
        for p in &self.pending {
            let kind = match p.kind {
                PendingKind::Start => "sent",
                PendingKind::Steer => "steer",
                PendingKind::FollowUp => "follow-up",
            };
            entries.push(format!("queued {kind}: {}", p.text));
        }
        if self.ambient.queued_follow_ups > 0 {
            entries.push(format!(
                "daemon has {} queued follow-up(s)",
                self.ambient.queued_follow_ups
            ));
        }
        let mut out: Vec<String> = entries
            .into_iter()
            .filter(|l| filter.is_none_or(|f| l.contains(f)))
            .collect();
        if out.is_empty() {
            out.push(match filter {
                Some(f) => format!("(no matching approvals or queues for '{f}')"),
                None => "(no approvals or queued messages)".to_string(),
            });
        }
        out
    }
}

/// `OSC 52` clipboard sequence for `text`.
pub fn osc52(text: &str) -> String {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(bytes.len() * 4 / 3 + 12);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    format!("\x1b]52;c;{out}\x07")
}
