# Threads: one system mind, a thread per folder

*Design proposal, 2026-12-01. Not yet approved for building; the open questions in section 8 come first. It addresses the owner's problem: golem is a mind for the whole system, yet much of the work is a conversation about one folder or project, and the progress of that work has to be visible at a glance.*

## 1. The idea

- There is **one mind**. It has a **system thread**: the conversation with the mind about everything.
- Each folder the mind works in gets **its own thread**: a child of the mind with that folder as its workspace, its own conversation, and the project's durable memory. In the owner's words, the golem spawns a child golem that holds that thread.
- A thread is **not a session**. There is one per folder, it persists, it rests at no cost when idle and wakes when addressed. Folder, thread, project memory and permission mode all line up: the agent *works within* or *owns* a folder, and the thread is where that work is discussed.

This is what the architecture already calls a child `Present` (a "hand"): an isolated, budgeted context cut from the Continuum. Today those exist only as short-lived subagents the model spawns. A thread is the same thing made long-lived, addressable by the user, and tied to a folder.

## 2. What flows between the mind and a thread

| Direction | What |
|---|---|
| Down, at wake | The mind's core (who the user is, preferences, standing instructions) and the folder's project memory. Not the system thread's conversation. |
| Up, at milestones and when a turn ends | A short summary and the thread's state, written to the system thread's "next" list and to the project memory. Not the thread's transcript. |
| Sideways | Nothing. Threads do not read each other; they share only through project memory and the mind. |

The mind can open, message and ask the state of threads through tools (`thread_open`, `thread_send`, `thread_status`, `thread_list`). So "go and fix the tests in ~/Code/proj" said in the system thread opens that folder's thread and hands it the task, and the user can watch from above or step in.

## 3. How the user gets to a thread

- `golem` started inside a folder opens with that folder's thread in front. Started in the home directory, or with `--system`, it opens the system thread.
- Inside golem, threads are **tabs**, in the Vim manner: `gt` / `gT` next and previous, `{n}gt` by number, `:thread <folder>` opens or creates one (a picker lists known threads when no folder is given), `:tabclose` hides a tab without stopping the thread.
- Several golem windows can be open at once (different terminals, tmux panes), each showing any thread. They are views of the same mind.
- Everything else behaves per thread: transcript, prompt, Vim cursor and marks, Ctrl-L, `/context`, `/agatho` (with a per-thread column), `/model` (a thread may use a different model from the system thread).

## 4. Progress at a glance

Three places, from closest to furthest:

**The tab line** (top row of golem):
```text
 ● system   ⠴ g0verm3nt 3/7   ✓ site   ⚠ api   ◌ notes
```
One cell per thread: a state glyph, the folder name, and step progress when the thread has a plan. States: `●` idle, spinner working, `⚠` needs you (an approval or a question), `✓` finished since you last looked, `✗` failed, `◌` resting. The cell of a thread with unread output is bold.

**The threads overview** (`:threads`, or `g<Space>`): one row per thread with folder, state, the current activity line (`Running cargo test…`), plan step (`3/7 make the parser tests pass`), time working, tokens and cost today, and pending approvals. Enter jumps to the thread; `y`/`n` on a row with an approval answers it after the usual focus rule. This is the "process list" of the mind.

**Outside golem:** `golem status` prints the same overview once; `golem status --short` prints a few characters for a shell prompt or a tmux or desktop status bar (`⠴2 ⚠1`). A thread that finishes or needs the user while no golem window shows it raises a terminal notification, and optionally a desktop one.

Step progress (`3/7`) comes from a plan the thread keeps: a small tool lets the model publish a titled list of steps and mark them. The activity line and the state glyph need no cooperation from the model; they come from events.

## 5. Hands for several folders

A thread acts on its own folder. One golem serves effects for **every** thread on this machine, not only the one in front: each effect request names its thread, and the permission engine resolves the mode from that thread's folder (`GOLEM-PERMISSIONS.md`). With several golem windows on one machine, one of them holds the hands and another takes over if it exits.

For work to continue with no window open, a hosted mind needs a small background hands process on the user's machine (a later item; a local daemon already has its own hands). Approvals raised with no window open wait, with a notification.

## 6. What changes in the daemon

- A **thread** becomes a first-class object: a child Present, its conversation stream, its queue, its own turn loop, its workspace folder, its model, its plan and its statistics. The system thread is thread 0. Threads run concurrently; each is one writer on its own Histories.
- The protocol gains a thread id on prompts, events, snapshots, subscriptions and effect requests, plus `ThreadList`, `ThreadOpen`, `ThreadStatus` and a `ThreadChanged` event. A client subscribes to the overview (cheap, all threads) and to full events for the threads it shows.
- Short-lived subagents remain what they are; a thread may spawn them.
- Budgets: each thread has its own context budget; the mind's daily spending limit is shared.

This is the largest daemon change since the effector. It builds on the existing child-Present and subagent code.

## 7. Order of work, if approved

1. Daemon: threads as first-class objects with concurrent turn loops; thread ids in the protocol; the overview stream.
2. Golem: tab line, `gt`/`gT`, `:thread`, per-thread state, the overview.
3. Hands for several folders; permission mode per thread folder.
4. The mind's thread tools and the upward summaries.
5. The plan tool and step progress; `golem status`; notifications.

## 8. Open questions for the owner

1. **One persistent thread per folder**, as proposed, or also threads that are not tied to a folder (a research topic, a one-off task)?
2. **Which folder counts?** The proposal: the nearest enclosing git repository root, else the folder golem was started in. A thread in a sub-folder of a repository is the repository's thread.
3. **May the mind open and steer threads on its own** from the first version, or only the user at first?
4. **Should a thread see the system thread's recent conversation** when it wakes, or only the mind's core and the project memory (the proposal)?
5. **The name.** "Thread" is used here because the owner used it. The code calls the same thing a hand or a child Present.
