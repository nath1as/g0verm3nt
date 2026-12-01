//! NORMAL and VISUAL mode in the three windows: the transcript (a read-only grid of its rendered
//! rows, the cursor anchored to an item), the prompt (the editable input) and the approval box.
//!
//! The Vim engine lives in [`crate::vim`] and knows nothing of this; this module feeds it keys,
//! carries out the events it returns, and keeps the transcript cursor, the marks and the view's
//! scroll position consistent while output arrives, folds toggle and the terminal is resized.

use std::collections::HashMap;

use super::*;
use crate::items::plain_text;
use crate::rowmark;
use crate::transcript::Layout;
use crate::vim::{Ctx, Event, Motion, Row, RowGrid, SearchReq, TextGrid};

/// Where a search started, to put everything back when it is cancelled.
#[derive(Debug, Clone)]
pub(super) struct SearchOrigin {
    top: usize,
    follow: bool,
    anchor: Anchor,
    at_end: bool,
    pos: Pos,
}

/// The transcript window: Vim state whose positions are anchors (item, offset), so they stay
/// put while the layout changes underneath.
#[derive(Debug, Clone)]
pub struct TWin {
    pub win: Window,
    pub cur: Anchor,
    vis: Anchor,
    /// The cursor stays on the last line while new output arrives.
    pub at_end: bool,
    marks: HashMap<char, Anchor>,
    jumps: Vec<Anchor>,
    jump_idx: usize,
    last_vis: Option<(Anchor, Anchor, VKind)>,
}

impl Default for TWin {
    fn default() -> Self {
        Self::new()
    }
}

impl TWin {
    pub fn new() -> Self {
        Self {
            win: Window::new(),
            cur: Anchor::default(),
            vis: Anchor::default(),
            at_end: true,
            marks: HashMap::new(),
            jumps: Vec::new(),
            jump_idx: 0,
            last_vis: None,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Item and row offset of the cursor anchor (tests and diagnostics).
    pub fn anchor(&self) -> Anchor {
        self.cur
    }
}

macro_rules! win_call {
    ($self:ident, |$vim:ident, $win:ident, $buf:ident, $ctx:ident| $body:expr) => {{
        if $self.focus == Focus::Transcript {
            let (mut grid, layout) = $self.transcript_grid();
            let n = grid.rows.len();
            $self.tw_load(&layout, n);
            let $ctx = $self.transcript_ctx();
            let ev = {
                let $vim = &mut $self.vim;
                let $win = &mut $self.twin.win;
                let $buf = &mut grid;
                $body
            };
            $self.tw_store(&layout, n);
            let actions = $self.finish_vim(ev, true);
            $self.tw_after(&layout, n);
            actions
        } else {
            $self.sync_prompt_in();
            let $ctx = $self.prompt_ctx();
            let ev = {
                let $vim = &mut $self.vim;
                let $win = &mut $self.pwin;
                let $buf = &mut $self.input;
                $body
            };
            $self.sync_prompt_out();
            $self.finish_vim(ev, false)
        }
    }};
}

/// The text of a paste, as the prompt takes it: line breaks normalised, control characters
/// dropped.
pub(super) fn clean_paste(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect()
}

fn to_vkey(k: Key) -> Option<VKey> {
    if k.mods.contains(KeyModifiers::ALT) {
        return None;
    }
    let ctrl = k.mods.contains(KeyModifiers::CONTROL);
    Some(match k.code {
        KeyCode::Char(c) if ctrl => VKey::Ctrl(c),
        KeyCode::Char(c) => VKey::Char(c),
        KeyCode::Esc => VKey::Esc,
        KeyCode::Enter => VKey::Enter,
        KeyCode::Backspace => VKey::Backspace,
        KeyCode::Tab => VKey::Tab,
        KeyCode::Delete => VKey::Delete,
        KeyCode::Up => VKey::Up,
        KeyCode::Down => VKey::Down,
        KeyCode::Left => VKey::Left,
        KeyCode::Right => VKey::Right,
        KeyCode::Home => VKey::Home,
        KeyCode::End => VKey::End,
        KeyCode::PageUp => VKey::PageUp,
        KeyCode::PageDown => VKey::PageDown,
        _ => return None,
    })
}

impl App {
    // ---------------------------------------------------------------- the prompt window

    pub(super) fn sync_prompt_in(&mut self) {
        self.pwin.cur = self.input.pos();
    }

    pub(super) fn sync_prompt_out(&mut self) {
        self.input.set_pos(self.pwin.cur);
    }

    pub(super) fn prompt_ctx(&self) -> Ctx {
        Ctx {
            view_top: 0,
            view_height: self.input.line_count().max(1),
            scrolloff: 0,
            host_search: false,
        }
    }

    /// A character typed in INSERT or REPLACE mode.
    pub(super) fn type_ch(&mut self, c: char) {
        self.sync_prompt_in();
        self.vim.type_char(&mut self.pwin, &mut self.input, c);
        self.sync_prompt_out();
        self.input_changed();
    }

    pub(super) fn type_text(&mut self, text: &str) {
        self.sync_prompt_in();
        self.vim.type_str(&mut self.pwin, &mut self.input, text);
        self.sync_prompt_out();
        self.input_changed();
    }

    /// The key after `Ctrl-r` in INSERT: a register name.
    pub(super) fn insert_register(&mut self, key: Key) -> Vec<Action> {
        if let KeyCode::Char(c) = key.code
            && key.mods.is_empty()
            && vim::regs::valid_name(c)
        {
            let text = self.vim.regs.get(Some(c)).map(|r| r.text.clone());
            match text {
                Some(t) => self.type_text(&t),
                None => self.flash_error(format!("E353: nothing in register {c}")),
            }
        }
        Vec::new()
    }

    /// Esc in INSERT or REPLACE: to NORMAL in the prompt window (or the transcript window when
    /// there is nothing to edit; or the approval box when one is waiting).
    pub(super) fn leave_insert(&mut self) -> Vec<Action> {
        self.sync_prompt_in();
        let ctx = self.prompt_ctx();
        let ev = self
            .vim
            .key(&mut self.pwin, &mut self.input, VKey::Esc, &ctx);
        self.sync_prompt_out();
        self.mode = Mode::Normal;
        self.reg_pending = false;
        if !self.approvals.is_empty() {
            self.focus_approval();
        } else if self.input.is_empty() {
            self.focus = Focus::Transcript;
        } else {
            self.focus = Focus::Prompt;
        }
        self.finish_vim(ev, false)
    }

    // ---------------------------------------------------------------- the transcript window

    /// The rendered rows of the transcript as a text grid (what is drawn, one line per row),
    /// and the layout they came from.
    pub fn transcript_grid(&mut self) -> (RowGrid, Layout) {
        let width = self.geom.width.max(1);
        let theme = self.theme;
        let row_of = |line: &ratatui::text::Line<'static>, item: Option<usize>| Row {
            text: plain_text(line),
            gutter: rowmark::gutter_width(line),
            join: rowmark::join_of(line),
            skip: rowmark::mark_of(line) == rowmark::Mark::Skip,
            item,
        };
        if self.transcript.is_empty() && self.pending.iter().all(|p| p.kind != PendingKind::Start) {
            let lines = crate::view::welcome_lines(self, &theme);
            let rows: Vec<Row> = lines.iter().map(|l| row_of(l, None)).collect();
            let layout = Layout {
                starts: Vec::new(),
                total: rows.len(),
                live_start: 0,
            };
            return (RowGrid::new(rows), layout);
        }
        let layout = self.transcript.layout(width, &theme);
        let visible = self
            .transcript
            .visible(&layout, 0, layout.total, width, &theme);
        let mut rows: Vec<Row> = visible.iter().map(|(l, i)| row_of(l, *i)).collect();
        for l in crate::view::pending_start_lines(self, width, &theme, layout.total > 0) {
            rows.push(row_of(&l, None));
        }
        (RowGrid::new(rows), layout)
    }

    fn transcript_ctx(&self) -> Ctx {
        Ctx {
            view_top: self.current_top(),
            view_height: self.geom.view_h.max(1),
            scrolloff: 3,
            host_search: true,
        }
    }

    /// The cursor's row in `layout` (the last row while it follows the end).
    pub fn cursor_row(&self, layout: &Layout, total: usize) -> usize {
        let last = total.saturating_sub(1);
        if self.twin.at_end {
            return last;
        }
        layout.row_of(
            self.twin.cur,
            self.transcript.entries.len(),
            self.transcript.dropped,
            total,
        )
    }

    /// The VISUAL selection in the transcript, as a region of `grid`'s rows.
    pub fn twin_selection(&self, grid: &RowGrid, layout: &Layout) -> Option<vim::Region> {
        let VMode::Visual(_) = self.twin.win.mode else {
            return None;
        };
        let total = grid.rows.len();
        let items = self.transcript.entries.len();
        let dropped = self.transcript.dropped;
        let mut w = self.twin.win.clone();
        w.cur = Pos::new(self.cursor_row(layout, total), self.twin.cur.col);
        w.anchor = Pos::new(
            layout.row_of(self.twin.vis, items, dropped, total),
            self.twin.vis.col,
        );
        self.vim.selection(&w, grid)
    }

    /// Put the window's positions into `win` as rows of the current layout.
    fn tw_load(&mut self, layout: &Layout, total: usize) {
        let items = self.transcript.entries.len();
        let dropped = self.transcript.dropped;
        let row = |a: Anchor| layout.row_of(a, items, dropped, total);
        let t = &mut self.twin;
        let cur_row = if t.at_end {
            total.saturating_sub(1)
        } else {
            row(t.cur)
        };
        t.win.cur = Pos::new(cur_row, t.cur.col);
        t.win.anchor = Pos::new(row(t.vis), t.vis.col);
        t.win.marks = t
            .marks
            .iter()
            .map(|(c, a)| (*c, Pos::new(row(*a), a.col)))
            .collect();
        t.win.jumps = t.jumps.iter().map(|a| Pos::new(row(*a), a.col)).collect();
        t.win.jump_idx = t.jump_idx.min(t.win.jumps.len());
        t.win.last_visual = t
            .last_vis
            .map(|(a, b, k)| (Pos::new(row(a), a.col), Pos::new(row(b), b.col), k));
    }

    /// Turn the window's row positions back into anchors.
    fn tw_store(&mut self, layout: &Layout, total: usize) {
        let items = self.transcript.entries.len();
        let dropped = self.transcript.dropped;
        let anchor = |p: Pos| layout.anchor_of(p.row, p.col, items, dropped);
        let t = &mut self.twin;
        t.cur = anchor(t.win.cur);
        t.vis = anchor(t.win.anchor);
        t.at_end = t.win.cur.row + 1 >= total;
        t.marks = t.win.marks.iter().map(|(c, p)| (*c, anchor(*p))).collect();
        t.jumps = t.win.jumps.iter().map(|p| anchor(*p)).collect();
        t.jump_idx = t.win.jump_idx;
        t.last_vis = t.win.last_visual.map(|(a, b, k)| (anchor(a), anchor(b), k));
    }

    /// After the transcript cursor may have moved: the selected item, following, and the
    /// scroll position.
    fn tw_after(&mut self, layout: &Layout, total: usize) {
        let items = self.transcript.entries.len();
        let row = self.cursor_row(layout, total);
        let slot = layout
            .anchor_of(row, 0, items, self.transcript.dropped)
            .slot;
        self.transcript.selected = (slot < items).then_some(slot);
        let last = total.saturating_sub(1);
        let top_now = self.current_top();
        if row >= last {
            self.follow = true;
            self.top = self.max_top();
            return;
        }
        if self.follow {
            self.top = top_now;
        }
        self.follow = false;
        self.reveal_cursor(row, total);
    }

    /// Scroll just enough to keep `row` visible with `scrolloff` lines of context.
    fn reveal_cursor(&mut self, row: usize, total: usize) {
        let h = self.geom.view_h.max(1);
        let so = 3.min(h.saturating_sub(1) / 2);
        let last = total.saturating_sub(1);
        let max_top = total.saturating_sub(h).max(self.geom.floor.min(total));
        let mut top = self.top.min(max_top);
        let want_top = row.saturating_sub(so);
        if want_top < top {
            top = want_top;
        } else if (row + so).min(last) > top + h - 1 {
            top = ((row + so).min(last) + 1).saturating_sub(h);
        }
        self.top = top.min(max_top);
        if row < self.top {
            self.top = row;
        }
    }

    // ---------------------------------------------------------------- keys

    pub(super) fn normal_key(&mut self, key: Key, armed: bool) -> Vec<Action> {
        if self.focus == Focus::Approval {
            return self.approval_window_key(key, armed);
        }
        let visual = self.mode != Mode::Normal;
        let pending = self.vim.has_pending();
        let plain = key.mods.is_empty();
        match key.code {
            KeyCode::Char('c') if key.mods == KeyModifiers::CONTROL => {
                if pending || visual {
                    self.vim.cancel_pending();
                    self.q_until = None;
                    if visual {
                        return self.vim_key(VKey::Esc);
                    }
                    return Vec::new();
                }
                return self.ctrl_c_quit(armed);
            }
            KeyCode::Char('l') if key.mods == KeyModifiers::CONTROL => {
                self.clear_view();
                return Vec::new();
            }
            KeyCode::F(1) => {
                self.open_help();
                return Vec::new();
            }
            KeyCode::Esc if !pending && !visual => {
                self.search = None;
                return Vec::new();
            }
            KeyCode::Tab if plain && self.focus == Focus::Transcript && !pending && !visual => {
                // Ctrl-i is the same byte as Tab: it goes forward in the jump list when it can
                // and folds the item otherwise.
                if self.twin.jump_idx + 1 < self.twin.jumps.len() {
                    return self.vim_key(VKey::Tab);
                }
                self.toggle_fold_here();
                return Vec::new();
            }
            KeyCode::Char('i' | 'a' | 'I' | 'A' | 'o' | 'O')
                if plain && self.focus == Focus::Transcript && !pending && !visual =>
            {
                // The transcript cannot be typed into: the key acts in the prompt window.
                self.focus = Focus::Prompt;
            }
            _ => {}
        }
        match to_vkey(key) {
            Some(vk) => self.vim_key(vk),
            None => Vec::new(),
        }
    }

    fn vim_key(&mut self, vk: VKey) -> Vec<Action> {
        let out = win_call!(self, |vim, win, buf, ctx| vim.key(win, buf, vk, &ctx));
        self.q_until = if self.vim.quit_pending() {
            Some(self.now + Q_WINDOW)
        } else {
            None
        };
        out
    }

    /// Carry out what the engine asked for. Returns the actions for the loop.
    pub(super) fn finish_vim(&mut self, events: Vec<Event>, in_transcript: bool) -> Vec<Action> {
        let mut actions = Vec::new();
        for e in events {
            match e {
                Event::Message(m) => self.flash(m),
                Event::Error(m) => self.flash_error(m),
                Event::ReadOnly => self.flash_error("E21: transcript is read-only"),
                Event::Copy(t) => {
                    self.flash(format!("copied {} characters", t.chars().count()));
                    actions.push(Action::Copy(t));
                }
                Event::Quit => actions.push(Action::User(UserAction::Quit)),
                Event::CmdLine { prefix, text } => match prefix {
                    ':' => {
                        self.mode = Mode::Command;
                        self.cmdline.set(&text);
                        self.menu_selected = 0;
                        self.menu_dismissed = false;
                    }
                    p => self.begin_search(p == '/'),
                },
                Event::Help => self.open_help(),
                Event::GoApproval => self.go_approval(),
                Event::Window(c) => self.window_move(c),
                Event::Fold(c) => {
                    if in_transcript {
                        self.fold_cmd(c);
                    } else {
                        self.flash_error("E490: no fold found");
                    }
                }
                Event::SetTop(t) => {
                    if in_transcript {
                        let max_top = self.max_top();
                        self.top = t.min(max_top);
                        self.follow = self.top >= max_top;
                    }
                }
                Event::Paste { reg, count, before } => self.paste_into_prompt(reg, count, before),
                Event::Search(SearchReq::Next { rev }) => {
                    self.ensure_search_state();
                    let forward = self.search_fwd != rev;
                    self.search_step(forward);
                }
                Event::Search(SearchReq::Word { query, fwd }) => {
                    self.search_fwd = fwd;
                    let matches = self.search_matches(&query);
                    let cur = self.pick_match(&matches, fwd);
                    self.search = Some(SearchState {
                        query,
                        matches,
                        cur,
                    });
                    self.goto_match();
                    if let Some(s) = &self.search {
                        let m = if s.matches.is_empty() {
                            format!("pattern not found: {}", s.query)
                        } else {
                            format!(
                                "[{}/{}] {}",
                                s.cur.map_or(0, |c| c + 1),
                                s.matches.len(),
                                s.query
                            )
                        };
                        self.flash(m);
                    }
                }
                Event::SearchSet { query, fwd } => {
                    self.search_fwd = fwd;
                    if !in_transcript {
                        self.search = Some(SearchState {
                            matches: self.search_matches(&query),
                            query,
                            cur: None,
                        });
                    }
                }
            }
        }
        if !matches!(self.mode, Mode::Command | Mode::Search) {
            self.sync_mode();
        }
        actions
    }

    /// The mode the focused window is in.
    fn sync_mode(&mut self) {
        self.mode = match self.focus {
            Focus::Transcript => Mode::of(self.twin.win.mode),
            Focus::Prompt => Mode::of(self.pwin.mode),
            Focus::Approval => Mode::Normal,
        };
    }

    /// After a `:` or `/` line: back to the mode of the window.
    pub(super) fn restore_mode(&mut self) {
        self.sync_mode();
    }

    // ---------------------------------------------------------------- windows

    fn leave_visual_everywhere(&mut self) {
        for w in [&mut self.twin.win, &mut self.pwin] {
            if let VMode::Visual(_) = w.mode {
                w.mode = VMode::Normal;
            }
        }
    }

    fn window_move(&mut self, c: char) {
        let mut order = vec![Focus::Transcript];
        if !self.approvals.is_empty() {
            order.push(Focus::Approval);
        }
        order.push(Focus::Prompt);
        let idx = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        let new = match c {
            'j' => order[(idx + 1).min(order.len() - 1)],
            'k' => order[idx.saturating_sub(1)],
            _ => order[(idx + 1) % order.len()],
        };
        self.leave_visual_everywhere();
        if new == Focus::Approval {
            self.focus_approval();
        } else {
            self.focus = new;
        }
        self.sync_mode();
    }

    fn go_approval(&mut self) {
        if self.approvals.is_empty() {
            self.flash("no approval pending");
            return;
        }
        self.leave_visual_everywhere();
        self.focus_approval();
        self.sync_mode();
    }

    /// Keys in the approval window: the answers, `]` and `[`, `o`, and the ways out. Nothing
    /// else, so nothing typed anywhere else can answer an approval.
    fn approval_window_key(&mut self, key: Key, armed: bool) -> Vec<Action> {
        // An armed answer survives only until the next key: the same key applies it.
        self.armed_before = self.armed.take();
        if !self.prefix.is_empty() {
            self.prefix.clear();
            if let KeyCode::Char(c @ ('j' | 'k' | 'w')) = key.code
                && key.mods.is_empty()
            {
                self.window_move(c);
            } else if key.code == KeyCode::Char('w') && key.mods == KeyModifiers::CONTROL {
                self.window_move('w');
            }
            return Vec::new();
        }
        match (key.code, key.mods) {
            (KeyCode::Char('w'), KeyModifiers::CONTROL) => {
                self.prefix.push(key);
                Vec::new()
            }
            (KeyCode::Esc, _) => {
                self.focus = if self.input.is_empty() {
                    Focus::Transcript
                } else {
                    Focus::Prompt
                };
                self.sync_mode();
                Vec::new()
            }
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => self.ctrl_c_quit(armed),
            (KeyCode::Char('l'), KeyModifiers::CONTROL) => {
                self.clear_view();
                Vec::new()
            }
            (KeyCode::F(1), _) => {
                self.open_help();
                Vec::new()
            }
            (KeyCode::Char(':'), m) if m.is_empty() => {
                self.mode = Mode::Command;
                self.cmdline.clear();
                self.menu_selected = 0;
                self.menu_dismissed = false;
                Vec::new()
            }
            _ => match keymap::lookup(Scope::Approval, &[key]) {
                Lookup::Act(act) => self.approval_act(act, self.now).unwrap_or_default(),
                _ => Vec::new(),
            },
        }
    }

    // ---------------------------------------------------------------- folds, paste, lines

    fn toggle_fold_here(&mut self) {
        match self.transcript.selected {
            Some(i) => {
                if !self.transcript.toggle_fold(i) {
                    self.flash("nothing to fold here");
                }
            }
            None => self.flash("no item under the cursor"),
        }
    }

    fn fold_cmd(&mut self, c: char) {
        match c {
            'R' => self.transcript.set_all_expanded(true),
            'M' => self.transcript.set_all_expanded(false),
            'a' => self.toggle_fold_here(),
            _ => match self.transcript.selected {
                Some(i) => {
                    let want = c == 'o';
                    let foldable = self.transcript.entries.get(i).is_some_and(|e| e.foldable());
                    if foldable {
                        if let Some(e) = self.transcript.entries.get_mut(i) {
                            e.expanded = want;
                        }
                    } else {
                        self.flash("nothing to fold here");
                    }
                }
                None => self.flash("no item under the cursor"),
            },
        }
    }

    fn paste_into_prompt(&mut self, reg: Option<char>, count: usize, before: bool) {
        self.sync_prompt_in();
        let before_text = self.input.text().to_string();
        let ev = self
            .vim
            .host_paste(&mut self.pwin, &mut self.input, reg, count, before);
        self.sync_prompt_out();
        let changed = self.input.text() != before_text;
        let mut errored = false;
        for e in ev {
            if let Event::Error(m) = e {
                errored = true;
                self.flash_error(m);
            }
        }
        if changed && !errored {
            self.flash("pasted into the prompt");
        }
    }

    pub(super) fn goto_line(&mut self, n: usize) -> Vec<Action> {
        win_call!(self, |vim, win, buf, ctx| vim.run_motion(
            win,
            buf,
            Motion::Top,
            Some(n),
            &ctx
        ))
    }

    pub(super) fn ex_substitute(&mut self, line: &str) -> Vec<Action> {
        if self.focus != Focus::Prompt {
            self.flash_error("E21: transcript is read-only");
            return Vec::new();
        }
        self.sync_prompt_in();
        let ev = self
            .vim
            .ex_substitute(&mut self.pwin, &mut self.input, line);
        self.sync_prompt_out();
        self.finish_vim(ev, false)
    }

    // ---------------------------------------------------------------- search

    pub(super) fn begin_search(&mut self, fwd: bool) {
        self.search_origin = Some(SearchOrigin {
            top: self.top,
            follow: self.follow,
            anchor: self.twin.cur,
            at_end: self.twin.at_end,
            pos: self.input.pos(),
        });
        self.mode = Mode::Search;
        self.cmdline.clear();
        self.search = Some(SearchState::default());
        self.search_fwd = fwd;
    }

    pub(super) fn restore_search_origin(&mut self) {
        if let Some(o) = self.search_origin.take() {
            self.top = o.top;
            self.follow = o.follow;
            self.twin.cur = o.anchor;
            self.twin.at_end = o.at_end;
            self.input.set_pos(o.pos);
        }
    }

    /// Occurrences of `query` in the focused window: `(item, nth in the item)` in the
    /// transcript, `(row, nth in the row)` in the prompt.
    pub(super) fn search_matches(&mut self, query: &str) -> Vec<(usize, usize)> {
        if self.focus == Focus::Transcript {
            return self.transcript.search(query);
        }
        let mut out = Vec::new();
        for row in 0..self.input.line_count() {
            for n in 0..vim::motion::find_in_line(&self.input.line(row), query).len() {
                out.push((row, n));
            }
        }
        out
    }

    fn cursor_unit(&self) -> usize {
        if self.focus == Focus::Transcript {
            self.twin.cur.slot
        } else {
            self.input.pos().row
        }
    }

    /// Which match a new search starts on: the first at or after the cursor's item (row), or
    /// for a backward search the last before it; wrapping around.
    pub(super) fn first_match_from_cursor(&self, matches: &[(usize, usize)]) -> Option<usize> {
        if matches.is_empty() {
            return None;
        }
        let at = self.cursor_unit();
        Some(if self.search_fwd {
            matches.iter().position(|(e, _)| *e >= at).unwrap_or(0)
        } else {
            matches
                .iter()
                .rposition(|(e, _)| *e <= at)
                .unwrap_or(matches.len() - 1)
        })
    }

    /// For `*` and `#`: the neighbour of the cursor's item in the search direction.
    fn pick_match(&self, matches: &[(usize, usize)], fwd: bool) -> Option<usize> {
        if matches.is_empty() {
            return None;
        }
        let at = self.cursor_unit();
        Some(if fwd {
            matches.iter().position(|(e, _)| *e > at).unwrap_or(0)
        } else {
            matches
                .iter()
                .rposition(|(e, _)| *e < at)
                .unwrap_or(matches.len() - 1)
        })
    }

    /// `n` after the highlight was cleared: the pattern is still known.
    fn ensure_search_state(&mut self) {
        if self.search.is_some() {
            return;
        }
        if let Some((q, f)) = self.vim.search.clone() {
            self.search_fwd = f;
            let matches = self.search_matches(&q);
            // One step before the neighbour, so that the step lands on it.
            let cur = if matches.is_empty() {
                None
            } else if f {
                self.pick_match(&matches, false)
                    .map(|i| (i + matches.len() - 1) % matches.len())
            } else {
                self.pick_match(&matches, true)
                    .map(|i| (i + 1) % matches.len())
            };
            self.search = Some(SearchState {
                query: q,
                matches,
                cur,
            });
        }
    }

    /// Move the cursor to the current match, unfolding an item that hides it.
    pub(super) fn goto_match(&mut self) {
        let Some(s) = &self.search else {
            return;
        };
        let Some(cur) = s.cur else {
            return;
        };
        let (unit, nth) = s.matches[cur];
        let query = s.query.clone();
        if self.focus == Focus::Transcript {
            // A match inside a folded item opens the fold (as Neovim does).
            if let Some(e) = self.transcript.entries.get_mut(unit)
                && e.foldable()
                && !e.expanded
            {
                e.expanded = true;
            }
            self.transcript.selected = Some(unit);
            let (off, col) =
                self.transcript
                    .match_pos(unit, nth, &query, self.geom.width.max(1), &self.theme);
            self.twin.cur = Anchor {
                slot: unit,
                off,
                col,
                epoch: self.transcript.dropped,
            };
            let (grid, layout) = self.transcript_grid();
            let n = grid.rows.len();
            let row = layout.row_of(
                self.twin.cur,
                self.transcript.entries.len(),
                self.transcript.dropped,
                n,
            );
            self.twin.at_end = row + 1 >= n;
            self.tw_after(&layout, n);
        } else {
            let cols = vim::motion::find_in_line(&self.input.line(unit), &query);
            let col = cols.get(nth).copied().unwrap_or(0);
            self.input.set_pos(Pos::new(unit, col));
            self.pwin.cur = self.input.pos();
        }
    }
}
