//! Colours, modifiers and glyphs. The palette is the terminal's own 16 colours plus one
//! accent; `NO_COLOR` removes every colour (bold, dim and reverse video remain, so the screen
//! stays readable). A plain glyph set is used on terminals that cannot show Unicode.

use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;

/// Characters used for decoration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glyphs {
    pub bullet: &'static str,
    pub reason: &'static str,
    pub result: &'static str,
    pub steer: &'static str,
    pub queued: &'static str,
    pub rule: &'static str,
    pub bar: &'static str,
    pub gutter: &'static str,
    pub quote: &'static str,
    pub list: &'static str,
    pub secret: &'static str,
    pub sep: &'static str,
    pub up: &'static str,
    pub down: &'static str,
    pub dot_on: &'static str,
    pub dot_off: &'static str,
    pub warn: &'static str,
    pub rebase: &'static str,
    pub model: &'static str,
    pub ellipsis: &'static str,
    pub spinner: &'static [&'static str],
    pub border: border::Set<'static>,
}

const UNICODE: Glyphs = Glyphs {
    bullet: "●",
    reason: "✻",
    result: "⎿",
    steer: "↳",
    queued: "⧗",
    rule: "─",
    bar: "│",
    gutter: "▌",
    quote: "▎",
    list: "•",
    secret: "•",
    sep: "·",
    up: "↑",
    down: "↓",
    dot_on: "●",
    dot_off: "○",
    warn: "⚠",
    rebase: "↻",
    model: "⇄",
    ellipsis: "…",
    spinner: &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"],
    border: border::ROUNDED,
};

const ASCII: Glyphs = Glyphs {
    bullet: "*",
    reason: "*",
    result: "L",
    steer: ">",
    queued: "~",
    rule: "-",
    bar: "|",
    gutter: "|",
    quote: "|",
    list: "-",
    secret: "*",
    sep: "|",
    up: "^",
    down: "v",
    dot_on: "*",
    dot_off: "o",
    warn: "!",
    rebase: "~",
    model: "~",
    ellipsis: "...",
    spinner: &["|", "/", "-", "\\"],
    border: border::Set {
        top_left: "+",
        top_right: "+",
        bottom_left: "+",
        bottom_right: "+",
        vertical_left: "|",
        vertical_right: "|",
        horizontal_top: "-",
        horizontal_bottom: "-",
    },
};

/// The look of the interface.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub color: bool,
    pub glyphs: Glyphs,
}

impl Theme {
    pub fn new(color: bool, unicode: bool) -> Self {
        Self {
            color,
            glyphs: if unicode { UNICODE } else { ASCII },
        }
    }

    /// Chosen from the environment: `NO_COLOR` (any non-empty value), `GOLEM_ASCII`, `TERM`
    /// and the locale.
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// [`Self::from_env`] over any variable lookup (the seam its test uses).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let env = |k: &str| get(k).filter(|v| !v.is_empty());
        let color = env("NO_COLOR").is_none();
        let locale = env("LC_ALL")
            .or_else(|| env("LC_CTYPE"))
            .or_else(|| env("LANG"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let term = env("TERM").unwrap_or_default();
        let unicode = env("GOLEM_ASCII").is_none()
            && term != "linux"
            && term != "dumb"
            && (locale.is_empty() || locale.contains("utf"));
        Self::new(color, unicode)
    }

    fn fg(&self, c: Color) -> Style {
        if self.color {
            Style::new().fg(c)
        } else {
            Style::new()
        }
    }

    pub fn base(&self) -> Style {
        Style::new()
    }

    pub fn bold(&self) -> Style {
        Style::new().add_modifier(Modifier::BOLD)
    }

    pub fn dim(&self) -> Style {
        Style::new().add_modifier(Modifier::DIM)
    }

    pub fn connector(&self) -> Style {
        self.fg(Color::Gray).remove_modifier(Modifier::DIM)
    }

    pub fn italic(&self) -> Style {
        Style::new().add_modifier(Modifier::ITALIC)
    }

    /// The single accent colour (inline code, the selection bar, the welcome title).
    pub fn accent(&self) -> Style {
        self.fg(Color::Cyan)
    }

    pub fn running(&self) -> Style {
        self.fg(Color::Green)
    }

    pub fn ok(&self) -> Style {
        self.fg(Color::Green)
    }

    pub fn error(&self) -> Style {
        self.fg(Color::Red)
    }

    pub fn warn(&self) -> Style {
        self.fg(Color::Yellow)
    }

    pub fn underline(&self) -> Style {
        Style::new().add_modifier(Modifier::UNDERLINED)
    }

    /// Search hits: reverse video reads on every terminal, with or without colour.
    pub fn highlight(&self) -> Style {
        Style::new().add_modifier(Modifier::REVERSED)
    }

    /// The block at the left of the status line; one colour per mode.
    pub fn mode_block(&self, mode: crate::app::Mode) -> Style {
        use crate::app::Mode;
        let c = match mode {
            Mode::Insert => Color::Green,
            Mode::Normal => Color::Blue,
            Mode::Visual | Mode::VisualLine | Mode::VisualBlock => Color::Magenta,
            Mode::Replace => Color::Red,
            Mode::Command => Color::Yellow,
            Mode::Search => Color::Cyan,
            Mode::Secret => Color::Red,
            Mode::Confirm => Color::Red,
        };
        let base = Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED);
        if self.color { base.fg(c) } else { base }
    }
}
