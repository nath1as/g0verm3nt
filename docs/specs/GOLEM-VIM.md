# Golem NORMAL mode: real Vim motions and editing

*Spec for implementation; extends `GOLEM-UX.md` section 3. The owner's brief: NORMAL mode should behave like Vim — `w W b e`, counts, `f`/`t`, marks, visual mode, registers, editing commands — "most of" their Vim cheat sheet, wherever it makes sense in this application. `qq` quits.*

## 1. Model: two windows, one Vim

Golem has two text buffers, treated as two Vim windows:

| Window | Content | Modifiable |
|---|---|---|
| **Transcript** (top) | The rendered transcript as plain text, one buffer line per displayed row | No |
| **Prompt** (bottom, the input box) | What the user is writing | Yes |

**Golem starts in NORMAL mode**, focused on the transcript with the cursor on its last line. NORMAL mode has a real cursor in the focused window. The status line shows the mode, and for a pending command the keys typed so far (`2d`, `"ay`), as Vim's `showcmd` does.

- **Esc from INSERT** goes to NORMAL in the prompt window when the prompt has text, and to the transcript window when the prompt is empty (there is nothing to edit; the user wants to read). If an approval is pending, Esc goes to the approval box instead (section 6).
- `Ctrl-w j` / `Ctrl-w k` / `Ctrl-w w` move between the windows. `i a I A o O` in the transcript window go to the prompt in INSERT mode.
- The transcript cursor starts on the last line. Moving it scrolls the view to keep it visible (`scrolloff` 3). Wrapped rows of one logical line are separate buffer lines for movement, but **yanked text joins soft-wrapped rows back together** without inserting line breaks, and leaves out the gutter glyphs (`●`, `⎿`, the left rule).

## 2. Motions (both windows)

All take a count where Vim's do.

| Group | Keys |
|---|---|
| Characters and lines | `h j k l`, arrows, `0`, `^`, `$`, `g_`, `gg`, `G`, `{n}G`, `{n}gg`, `{n}%`, `+`, `-` |
| Words | `w W b B e E ge gE` |
| Find on the line | `f{c} t{c} F{c} T{c}`, `;`, `,` |
| Search | `/` forward, `?` backward, `n`, `N`, `*`, `#` |
| Paragraphs and brackets | `{`, `}`, `%` |
| Screen | `H M L`, `Ctrl-d Ctrl-u` (half a screen), `Ctrl-f Ctrl-b`, `Ctrl-e Ctrl-y`, `zz zt zb` |
| Jumps and marks | `m{a-z}`, `` `{a-z} ``, `'{a-z}`, `''`, ` `` `, `Ctrl-o`, `Ctrl-i` |
| Position | `Ctrl-g` shows `line 120 of 480 (25%)` on the message line |

In the transcript, a paragraph (`{ }`) is a transcript item, since items are separated by blank lines. `?` is now backward search in NORMAL mode; help moves to `g?`, F1 and `:help` (it stays on `?` in INSERT with an empty prompt). Marks and the jump list are per window and are dropped for positions that no longer exist.

## 3. Visual mode and yanking (both windows)

- `v`, `V`, `Ctrl-v`; all motions and text objects extend the selection; `o` swaps ends; Esc leaves.
- `y` yanks the selection; `yy` / `Y` a line; `y{motion}`; `y` with text objects.
- Text objects: `iw aw iW aW`, `ip ap`, `is as`, `i" a"`, `i' a'`, `` i` a` ``, `i( a( ib ab`, `i[ a[`, `i{ a{ iB aB`, `i< a<`.
- Registers: unnamed, `"0`, `"a`–`"z` (capital appends), `"+` and `"*` (system clipboard through OSC 52, write only), `"_`. `:registers` lists them in an overlay. A yank with no register named also goes to the system clipboard, because copying out of the transcript is the common use.
- `p` / `P` in the **transcript** window paste into the prompt at its cursor (the transcript cannot be changed; quoting from it is the point).

## 4. Editing (prompt window only)

In the transcript these give `E21: transcript is read-only` on the message line.

| Group | Keys |
|---|---|
| Enter INSERT | `i I a A o O`, `s S`, `C`, `c{motion}`, `cc`, with text objects (`ciw`, `ci"`) |
| Delete | `x X`, `d{motion}`, `dd`, `D`, with text objects |
| Change in place | `r{c}`, `R` (replace mode), `~`, `J`, `Ctrl-a`, `Ctrl-x`, `xp` (follows from `x` and `p`) |
| Paste | `p P`, with registers and counts |
| Undo and repeat | `u`, `U`, `Ctrl-r`, `.` |
| Counts | Before the operator and before the motion (`2d3w`); count before an insert repeats the inserted text (`20i-<Esc>`) |
| Visual operators | `d c y x s ~ J`, `>` and `<` are not offered |
| Ex | `:s/old/new/[g][i]`, `:%s/…`, `:{a},{b}s/…` on the prompt (literal text, no regular expressions in this chunk) |

INSERT mode keeps the keys of `GOLEM-UX.md` (Enter sends, Alt-Enter queues, Ctrl-J new line) and adds `Ctrl-w` (delete word), `Ctrl-u`, `Ctrl-r {register}` (paste a register), `Ctrl-o {command}` (one NORMAL command).

## 5. Leaving, and things that do not apply

- Quit: `qq`, `ZZ`, `ZQ`, `:q`, `:q!`, `:wq`, `:x`. A lone `q` closes an overlay; in the main view it waits for the second `q` (a one-second timeout cancels it, and the message line shows `q-`).
- `Ctrl-z` suspends golem like any terminal program (restore the terminal, stop; on `fg`, re-enter and redraw). The connection is re-established if it dropped meanwhile.
- **Not offered, with a message line saying so:** macros (`q{a-z}` is taken by quit; `@`), `:sp`/`:vs`/tabs/buffers, `:!` and `:r!`, `:map`, tags, `zf` (creating folds; `za zo zc zR zM` on transcript items stay), undo branches (`g+ g-`, `:earlier`, `:later`), shifting (`> <`), surround. These can come later; an unknown command shows `E492: not an editor command`.

## 6. Approvals with a Vim cursor

`y`, `n` and `A` now mean yank, next match and append. So the approval box becomes a **third window**:

- It takes focus when the user enters NORMAL mode while an approval is pending, and never while the user is mid-command in another window. When one arrives while the user is already in NORMAL mode elsewhere, the message line says `approval needed · ga` and `ga` (or `Ctrl-w` movement) goes to it.
- Inside it, and only there: `y` yes, `n` no, `A` always, `o` open in full, `]` / `[` next and previous, Esc or `Ctrl-w k` leave it unanswered.
- The 400 ms guard after it gains focus stays. Nothing typed in INSERT, in the prompt window or in the transcript window can answer an approval. `/approve`, `/deny` and their picker keep working.

## 7. Implementation notes

- A pure `vim` module, independent of the terminal: a key-sequence parser (count, register, operator, motion or text object; operator-pending and visual states), motions and text objects as functions over a text grid and a cursor, operators over an editable buffer with an undo tree kept linear, registers, marks, jump list, dot-repeat. The transcript adapts its rendered rows to the same text-grid trait (read-only), so every motion is written once.
- The keymap table and the generated help cover the new keys, grouped as in this document.
- Existing guarantees stay: the pure `App` update function, masked secret entry (no Vim commands, no registers, no yank can ever read it), prompt history skipping secret lines (yanks from the prompt never capture a masked entry), no redraw when idle, pickers, Ctrl-L, the message-line hints.

## 8. Tests and acceptance

- Table-driven tests for every motion with and without counts on multi-line fixtures (including empty lines, punctuation, wide characters and end-of-buffer clamping), run against **both** an editable buffer and the read-only transcript adapter.
- Every text object; every operator with motions, text objects, counts and registers; undo, redo and dot-repeat sequences; replace mode; `Ctrl-a`/`Ctrl-x`; `:s`.
- Visual modes: selection extents, `o`, yanks; block mode yank.
- Transcript yanks: soft-wrapped rows joined, gutter glyphs left out, a fenced code block yanked with `yip` gives the code exactly.
- Read-only errors in the transcript; `p` from the transcript pastes into the prompt.
- Windows: Esc targets (empty prompt, non-empty prompt, pending approval), `Ctrl-w` movement, entering INSERT from the transcript.
- Approval safety: with the approval window not focused, no key sequence in any other window answers it (fuzz a few thousand random key sequences in INSERT, prompt-NORMAL and transcript-NORMAL and assert no approval action is produced); the guard interval; `ga`.
- Quit keys; the `q` timeout; `Ctrl-z` produces a suspend action and resume redraws.
- Masked entry: fuzz key sequences while it is active and assert its content never reaches a register, the clipboard sequence, the history or a rendered frame.
- Rendering: cursor position and visual selection drawn in both windows at 100×30; the pending-command display; text snapshots `vim_transcript_visual.txt` and `vim_prompt_normal.txt`; `help.txt` regenerated.
- The smoke drivers keep passing (update key sequences where the meaning of a key changed, such as `?`).
- Both workspaces build without warnings; all tests pass; `golem/tools/check_golem_deps.sh` passes.
