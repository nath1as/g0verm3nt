# Threads: one system mind, a thread per piece of work

*Design, 2026-12-01, revised the same day after the owner's answer (section 8): a thread is a piece of work the mind decides to treat as its own, not a folder. Not yet scheduled for building. It addresses the owner's problem: golem is a mind for the whole system, yet much of the work is a conversation about one folder or project, and the progress of that work has to be visible at a glance.*

## 1. The idea

- There is **one mind**. It has a **system thread**: the conversation with the mind about everything.
- A **thread** is one overall piece of work: a project, a task, an investigation. It is a child of the mind with its own conversation and its own durable memory. In the owner's words, the golem spawns a child golem that holds that thread.
- **The mind decides what is a thread.** When the user points it at a folder, or says "let's do this project", or the conversation turns into a distinct body of work, the mind opens a thread for it, or continues the existing thread for that work if there is one. The user can also open one explicitly. Folders are the easy case, not the definition: a thread may have one folder, several, or none (research, planning, writing).
- A thread is **not a session**. It persists, rests at no cost when idle, wakes when addressed, and is finished when its work is done (it then leaves the tab line but stays in history and can be picked up again).

This is what the architecture already calls a child `Present` (a "hand"): an isolated, budgeted context cut from the Continuum. Today those exist only as short-lived subagents the model spawns. A thread is the same thing made long-lived, addressable by the user, and tied to a folder.

## 2. What flows between the mind and a thread

| Direction | What |
|---|---|
| Down, at wake | The mind's core (who the user is, preferences, standing instructions), the thread's own memory, and the project memory of any folder it works in. Not the system thread's conversation, except the part that led to opening the thread, which the mind hands over as the brief. |
| Up, at milestones and when a turn ends | A short summary and the thread's state, written to the system thread's "next" list and to the project memory. Not the thread's transcript. |
| Sideways | Nothing. Threads do not read each other; they share only through project memory and the mind. |

The mind can open, message and ask the state of threads through tools (`thread_open`, `thread_send`, `thread_status`, `thread_list`). So "go and fix the tests in ~/Code/proj" said in the system thread makes the mind open (or continue) the thread for that work and hand it the brief, and the user can watch from above or step in.

**Finding the right thread.** Before opening a new one the mind looks for an existing thread that this work belongs to, by folder, by name and by similarity of the brief to each thread's memory (aeXistence's nearest-match index). It says which it chose in one line (`continuing thread xenosynthesis` / `new thread: parser rewrite`), and the user can correct it (`:thread move`, `:thread new`).

## 3. How the user gets to a thread

- `golem` started inside a folder opens with the most recent active thread that works in that folder in front, or the system thread if there is none (the mind opens a thread when the work starts, not merely because a folder was entered). Started in the home directory, or with `--system`, it opens the system thread.
- Inside golem, threads are **tabs**, in the Vim manner: `gt` / `gT` next and previous, `{n}gt` by number, `:thread <name or folder>` goes to one (a picker lists threads when no argument is given; `:thread new <name>` opens one by hand), `:tabclose` hides a tab without stopping the thread.
- Several golem windows can be open at once (different terminals, tmux panes), each showing any thread. They are views of the same mind.
- Everything else behaves per thread: transcript, prompt, Vim cursor and marks, Ctrl-L, `/context`, `/agatho` (with a per-thread column), `/model` (a thread may use a different model from the system thread).

## 4. Progress at a glance

Three places, from closest to furthest:

**The tab line** (top row of golem):
```text
 ● system   ⠴ parser rewrite 3/7   ✓ site launch   ⚠ api keys   ◌ reading list
```
One cell per thread: a state glyph, the thread's short name (given by the mind, renameable), and step progress when the thread has a plan. States: `●` idle, spinner working, `⚠` needs you (an approval or a question), `✓` finished since you last looked, `✗` failed, `◌` resting. The cell of a thread with unread output is bold.

**The threads overview** (`:threads`, or `g<Space>`): one row per thread with name, folders, state, the current activity line (`Running cargo test…`), plan step (`3/7 make the parser tests pass`), time working, tokens and cost today, and pending approvals. Enter jumps to the thread; `y`/`n` on a row with an approval answers it after the usual focus rule. This is the "process list" of the mind.

**Outside golem:** `golem status` prints the same overview once; `golem status --short` prints a few characters for a shell prompt or a tmux or desktop status bar (`⠴2 ⚠1`). A thread that finishes or needs the user while no golem window shows it raises a terminal notification, and optionally a desktop one.

Step progress (`3/7`) comes from a plan the thread keeps: a small tool lets the model publish a titled list of steps and mark them. The activity line and the state glyph need no cooperation from the model; they come from events.

## 5. Hands for several folders

A thread acts wherever its work is. One golem serves effects for **every** thread on this machine, not only the one in front. Permissions do not depend on the thread: the permission engine resolves the mode from the **path each effect touches** (`GOLEM-PERMISSIONS.md`), so a thread working across two folders gets each folder's mode, and a thread with no folder gets the system's. With several golem windows on one machine, one of them holds the hands and another takes over if it exits.

For work to continue with no window open, a hosted mind needs a small background hands process on the user's machine (a later item; a local daemon already has its own hands). Approvals raised with no window open wait, with a notification.

## 6. What changes in the daemon

- A **thread** becomes a first-class object: a child Present, its conversation stream, its queue, its own turn loop, its name and brief, the folders it works in (possibly none), its model, its plan and its statistics. The system thread is thread 0. Threads run concurrently; each is one writer on its own Histories.
- The protocol gains a thread id on prompts, events, snapshots, subscriptions and effect requests, plus `ThreadList`, `ThreadOpen`, `ThreadStatus` and a `ThreadChanged` event. A client subscribes to the overview (cheap, all threads) and to full events for the threads it shows.
- Short-lived subagents remain what they are; a thread may spawn them.
- Budgets: each thread has its own context budget; the mind's daily spending limit is shared.
- **How many threads work at once: adaptive, no fixed number** (decided 2026-12-03). A thread that has work runs unless one of four conditions holds; then it waits, visibly (`⧗ waiting: <reason>` in the tab line and the overview), and resumes by itself when the condition clears:
  1. **The provider is pushing back.** After a rate-limit answer the mind lowers the number of threads allowed to call that provider at once (halve, minimum one) and raises it again slowly while calls succeed. Per provider, not global.
  2. **Another thread is writing the same folder.** One writer per folder at a time; any number of readers. A thread that only reads is never held for this. Folder here is the opened folder a write lands in.
  3. **The daily spending limit is near.** Above a set share of the limit (default 80%) only threads the user is looking at, or has spoken to since, keep running; the rest wait until the user raises the limit or the day turns.
  4. **The machine is saturated.** When commands already running on the hands' machine occupy all its processors, new commands queue rather than start; thinking continues.
  The user can always pause or resume a thread by hand, and can set a hard ceiling if they want one (`max_threads`, unset by default).

This is the largest daemon change since the effector. It builds on the existing child-Present and subagent code.

## 7. Order of work, if approved

1. Daemon: threads as first-class objects with concurrent turn loops; thread ids in the protocol; the overview stream.
2. Golem: tab line, `gt`/`gT`, `:thread`, per-thread state, the overview.
3. Hands for several folders; permission mode per thread folder.
4. The mind's thread tools, choosing between continuing and opening a thread, and the upward summaries.
5. The plan tool and step progress; `golem status`; notifications.

## 8. Decided and still open

**Decided by the owner (2026-12-01):**
- A thread is a piece of work, not a folder; threads without a folder exist.
- The mind itself decides when work becomes a thread, and opens and steers threads from the first version. A folder given by the user is simply the easy signal.

**Assumed unless the owner says otherwise:**
- When a thread is given a folder inside a git repository, its working folder is the repository root.
- A thread wakes with the mind's core, its own memory and the brief, not with the whole system conversation.
- Forking (from the history tree, `FEATURE-REQUESTS.md` item 8) simply opens a new thread that starts from a past point of another; there is no rule of one thread per folder for it to break.

**Still open:**
- The name: "thread" is used because the owner used it; the code calls the same thing a hand or a child Present.
