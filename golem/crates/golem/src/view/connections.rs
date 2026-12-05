//! Draw connections in the gutter after the content, so they never enter a yank or search.
use crate::theme::Theme;
use crate::transcript::{ChildNode, Layout, Transcript};
use ratatui::{Frame, layout::Rect};
use std::collections::HashMap;

const UP: u8 = 1;
const RIGHT: u8 = 2;
const DOWN: u8 = 4;
const LEFT: u8 = 8;

fn stroke(f: &mut Frame, x: u16, y: u16, directions: u8, theme: &Theme) {
    let Some(cell) = f.buffer_mut().cell_mut((x, y)) else {
        return;
    };
    let old = match cell.symbol() {
        " " => 0,
        "│" | "|" => UP | DOWN,
        "─" | "-" => LEFT | RIGHT,
        "╭" | "┌" => DOWN | RIGHT,
        "╮" | "┐" => DOWN | LEFT,
        "╰" | "└" => UP | RIGHT,
        "╯" | "┘" => UP | LEFT,
        "├" => UP | DOWN | RIGHT,
        "┤" => UP | DOWN | LEFT,
        "┬" => DOWN | LEFT | RIGHT,
        "┴" => UP | LEFT | RIGHT,
        "┼" | "+" => 15,
        _ => return,
    };
    cell.set_style(theme.connector());
    let joined = old | directions;
    if joined == old {
        return;
    }
    let glyph = if theme.glyphs.rule == "-" {
        match joined {
            1 | 4 | 5 => "|",
            2 | 8 | 10 => "-",
            _ => "+",
        }
    } else {
        match joined {
            1 | 4 | 5 => "│",
            2 | 8 | 10 => "─",
            3 => "╰",
            6 => "╭",
            9 => "╯",
            12 => "╮",
            7 => "├",
            11 => "┴",
            13 => "┤",
            14 => "┬",
            _ => "┼",
        }
    };
    cell.set_symbol(glyph);
}

type Node = (usize, Option<ChildNode>);

/// Gives each visible node a point in the gutter, including task rows inside a split card.
pub(super) fn transcript(
    f: &mut Frame,
    area: Rect,
    top: usize,
    layout: &Layout,
    transcript: &Transcript,
    reply: Option<(usize, Option<ChildNode>)>,
    theme: &Theme,
) -> Option<(u16, u16)> {
    let mut nodes: Vec<_> = layout
        .runs
        .iter()
        .filter(|r| r.offset == 0)
        .map(|r| (r.start, (r.slot, None)))
        .collect();
    nodes.extend(layout.children.iter().filter_map(|c| {
        let run = layout.run_at(c.start)?;
        Some((c.start, (run.slot, Some(&c.node))))
    }));
    nodes.sort_by_key(|(row, (_, child))| (*row, child.is_some()));
    let mut tails: HashMap<Node, (usize, usize)> = HashMap::new();
    let mut reply_point = None;
    for (row, (slot, child)) in nodes {
        let part = &layout.parts[slot];
        let (col, parent) = if let Some(child) = child {
            let path = transcript.entries[slot].child_path(child);
            let visible_depth = if let Some((focused, Some(root))) = layout.focus.as_ref()
                && *focused == slot
            {
                path.iter()
                    .position(|node| node == root)
                    .unwrap_or(path.len() - 1)
            } else {
                path.len() - 1
            };
            let col = part.indent + 2 + visible_depth * 2;
            (
                col.min(area.width.saturating_sub(1) as usize),
                Some((slot, path.get(1).cloned())),
            )
        } else {
            (part.indent, part.parent.map(|p| (p, None)))
        };
        let parent = parent.map(|key| {
            if tails.contains_key(&key) {
                key
            } else {
                (key.0, None)
            }
        });
        if let Some(tail) = parent.and_then(|key| tails.get_mut(&key))
            && tail.1 < col
            && !layout.show_details
        {
            let (from, x) = *tail;
            *tail = (row, x);
            let end = (top + usize::from(area.height)).min(row + 1);
            for r in from.max(top)..end {
                let y = area.y + (r - top) as u16;
                let branch = area.x + x as u16;
                if r == row {
                    stroke(f, branch, y, UP | RIGHT, theme);
                    for i in x + 1..col {
                        stroke(f, area.x + i as u16, y, LEFT | RIGHT, theme);
                    }
                    stroke(f, area.x + col as u16, y, LEFT, theme);
                } else {
                    stroke(
                        f,
                        branch,
                        y,
                        if r == from { DOWN } else { UP | DOWN },
                        theme,
                    );
                }
            }
        }
        tails.insert((slot, child.cloned()), (row, col));
        if reply
            .as_ref()
            .is_some_and(|(s, c)| *s == slot && c.as_ref() == child)
        {
            reply_point = Some(if row < top {
                (area.x.saturating_sub(2), area.y)
            } else if row >= top + usize::from(area.height) {
                (area.x.saturating_sub(2), area.bottom())
            } else {
                (area.x + col as u16, area.y + (row - top) as u16)
            });
        }
    }
    reply_point
}

/// The ledger and process tray sit between the pinned card and its first visible branch.
pub(super) fn bridge_header(f: &mut Frame, header: Rect, body: Rect, theme: &Theme) {
    if body.is_empty() || header.height != 3 {
        return;
    }
    let x = header.x;
    let Some(cell) = f.buffer_mut().cell((x, body.y)) else {
        return;
    };
    if !matches!(cell.symbol(), "│" | "╰" | "├" | "|" | "+") {
        return;
    }
    for y in header.bottom() - 1..body.y {
        stroke(f, x, y, UP | DOWN, theme);
    }
}

pub(super) fn pinned_question(f: &mut Frame, header: Rect, question: Rect, theme: &Theme) {
    if header.is_empty() || question.is_empty() || question.x <= header.x {
        return;
    }
    for y in header.bottom().saturating_sub(1)..question.y {
        stroke(f, header.x, y, UP | DOWN, theme);
    }
    stroke(f, header.x, question.y, UP | RIGHT, theme);
    for x in header.x + 1..question.x {
        stroke(f, x, question.y, LEFT | RIGHT, theme);
    }
    stroke(f, question.x, question.y, LEFT, theme);
}

pub(super) fn reply(f: &mut Frame, gutter: u16, source: (u16, u16), input: Rect, theme: &Theme) {
    let (x, y) = source;
    if input.is_empty() || input.x < gutter || y > input.y {
        return;
    }
    if x > gutter {
        stroke(f, gutter, y, DOWN | RIGHT, theme);
        for col in gutter + 1..x {
            stroke(f, col, y, LEFT | RIGHT, theme);
        }
        stroke(f, x, y, LEFT, theme);
    }
    let start = y.saturating_add(u16::from(x > gutter));
    for row in start..input.y {
        stroke(f, gutter, row, UP | DOWN, theme);
    }
    stroke(f, gutter, input.y, UP | RIGHT, theme);
    if input.x == gutter {
        return;
    }
    for col in gutter + 1..input.x {
        stroke(f, col, input.y, LEFT | RIGHT, theme);
    }
    stroke(f, input.x, input.y, LEFT, theme);
}
