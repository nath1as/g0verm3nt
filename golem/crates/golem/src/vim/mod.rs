//! A small Vim, independent of the terminal: the key parser and command executor, motions,
//! text objects, operators, registers, marks, undo and dot-repeat, all written once against
//! the [`TextGrid`] / [`TextBuf`] traits. The prompt buffer is an editable grid; the
//! transcript's rendered rows are a read-only one.

pub mod edit;
pub mod engine;
pub mod ex;
pub mod grid;
pub mod motion;
pub mod object;
pub mod regs;
pub mod rows;

pub use edit::{RKind, Region};
pub use engine::{Ctx, Event, SearchReq, VKey, VKind, VMode, Vim, Window};
pub use grid::{GridExt, Join, Lines, Pos, TextBuf, TextGrid};
pub use motion::{Motion, Want};
pub use rows::{Row, RowGrid};
