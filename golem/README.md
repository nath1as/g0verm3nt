# golem

golem is the terminal client for agathodaemon. This folder is self-contained
(its own Cargo workspace) and holds the wire protocol (`agd-proto`), the client
transport (`agd-client`), the local hands (`agd-effector`), the permission
engine (`agd-permissions`) and the TUI (`golem`).

Build and test (from this directory):

    cargo build --offline
    cargo test --offline --workspace
    bash tools/check_golem_deps.sh   # dependency/self-containment gate

## Using golem

Start `golem` in the directory you want to work in, or use `golem --workspace DIR`.
With the local daemon, each prompt carries that directory. File tools, shell commands
and workers use it for relative paths and apply its permission settings. When another
terminal submits from a different directory during a turn, its message runs as a
follow-up in its own directory.

In Normal mode, type `:refresh` and press Enter to load the installed Golem binary
and reconnect with the same launch arguments. The daemon keeps the conversation.
You can also enter `/refresh` at the prompt. Unsent drafts and view state are local
to the frontend and reset on refresh.

The footer shows the daemon’s cumulative input and output tokens across turns,
including subagents. Input includes cache reads and writes. The counts update
with daemon status reports. When space permits, the footer also shows the
metered dollar total for priced calls and the share of input served from cache.

During a turn, the activity line shows the current action and its target. Between calls it keeps the latest result visible, such as a tool search that found no match.

The opening view lists conversation threads. Enter opens a thread for reading. Space expands it in place. Press `i` or Insert to open the thread and append a reply. Its
inset reply box appends your input to that same task. Press `o` on a node to reply
and Enter to send. Golem returns to Normal mode and follows the answer. Reopening restores the unsent draft.
Press Esc to return to the thread list. Use `a` there to start a new conversation.
Drafts stay with their threads. The status line names the open thread.
Use the header tabs with Alt+1 for Threads, Alt+2 for Questions, and Alt+3 for Workers. F2 jumps to the pending question or opens a picker when there are several. Page Up pauses response scrolling. Page Down resumes it at the bottom.

Outside the focused view, active processes appear below the input box. Each subagent shows its role, ID, model step,
current activity and assignment. Press F3 to select a running or recently finished worker.
Use j/k or the arrow keys to select its row and Enter to inspect its task, latest result,
file edits reported by file tools, recent steps and input/output tokens. The details update while the worker runs.
Esc returns to the list, and a second Esc returns to your draft.

When a worker needs a decision, it sends its question to the parent. The parent uses
your earlier instructions when they settle the question. Otherwise it posts a pending question above the input and continues independent work.
Press F2 to answer. If several questions are open, choose one first. You can also use
`/answer`. Your draft stays in the input, and unanswered questions survive a restart.

The first prompt is the root of a thread. Replies and model responses appear in chronological order at the same indentation under the first prompt. Each has its own border. Pending questions and task details stay with the node that raised them.
The header keeps thread tokens, running commands, active agents and tasks in progress visible while the conversation scrolls. The opening prompt stays pinned below the header. A worker’s task and result also stay attached to the response that launched it. Older nodes fade to gray. The two previous conversation cards stay readable, and active work appears green.

In Normal mode, Space expands or collapses the selected branch. `j` and `k` visit
visible nodes in order, including expanded children. `3j` advances three nodes.
Use `gj` and `gk` or the arrow keys to move by rendered line. Enter inspects a node,
and `o` opens its thread’s reply box. Visual mode shows individual tool calls,
arguments and output previews. Browsing and folding use local daemon data.

### Local SynthSapience

Run `golem synth` to start one local conversation with the Aessence learner.
Press `i` and type a message, then Enter. Wait for the reply before
sending the next turn. For a single answer from the shell, use
`golem synth --prompt 'Can you read Wikipedia about Hegel?'`.

The learner can search public sources automatically using words from the
current message. Use `--offline` for private conversations. To grant local
reading, add `--files DIR` with a trusted folder. The workspace alone
does not grant reading. The model can learn explicit definitions from
your replies and its readings. Use `--no-learn` to disable acquisition.

Golem starts the learner as a private child. This mode has no hosted
connection, daemon tools, shell access or provider key requirement.
Normal Golem sessions are unchanged. Only the learner's scoped records
and trained adapters persist. The visible conversation ends on exit.
Use `--state DIR` and `--scope NAME` to select another journal or
vocabulary. Close standalone `talk` before using its journal here.

From this directory in a full xenosynthesis checkout, build both binaries
with one job each, then start the UI.

```sh
nice -n 19 ionice -c 3 cargo build --manifest-path ../agi-model/Cargo.toml --release --locked --offline -j1 --bin talk
nice -n 19 ionice -c 3 cargo build --locked --offline -j1 -p golem --bin golem
target/debug/golem synth
```

With this layout Golem finds the sibling `agi-model/target/release/talk`
and `agi-model/state/chat` relative to the installed Golem executable.
For a separate installation set `GOLEM_SYNTH_BIN` to the absolute path
of the learner and pass `--state DIR`. See the [learner guide](../agi-model/README.md)
for model setup, reading limits and the standalone memory controls.

#### Distillation experiments

Use `golem synth --distill-question "Should I take my camera on a day hike?" --state ./camera-run`
to train a local student on a yes/no question. Use a new directory.
The learner asks a separate local teacher for labels and compares
adaptive and fixed question selection. To replay a case without
the teacher, run `golem synth --apply-distilled 13 --state ./camera-run`.
This mode keeps the weights and records separate from ordinary chat.
See the [model requirements, lesson format and measured limitations](../agi-model/studies/distill/README.md).

### Local

Run `golem` while `agathodaemond` is running. It uses the default Unix socket
(`$XDG_RUNTIME_DIR/agathodaemon/daemon.sock`) if that exists; pass
`--socket PATH` for another one. `--once` renders one frame and exits. A build
without the default `hosted` feature (`cargo build -p golem --no-default-features`)
only supports this mode.

### Hosted

    golem login              # prints a code and URL, opens the browser, waits for approval
    golem whoami             # server and device id (never the token)
    golem --hosted           # connect to your hosted mind (also works with --once)
    golem logout             # delete local credentials

`golem login` takes `--server URL` (else `$GOLEM_SERVER`, else the default),
`--name NAME`, `--no-browser` and `--force` (replace existing credentials).
Credentials live in `$XDG_CONFIG_HOME/golem/credentials.json` (mode 0600).
`golem logout` only deletes them locally; revoke the device on the dashboard.

Without `--socket` or `--hosted`, golem uses the local socket if it exists,
otherwise hosted if you are logged in.

**Hosted minds are not live yet.** After logging in, `golem --hosted`
currently reports that hosting is not live (or that your account has no hosted
mind yet). Once the service goes live the same command will connect.

## What golem lets the mind do on your machine

The mind (the server) asks golem to read files, write files and run commands.
golem decides each request locally, with its own permission engine
(`agd-permissions`); the server cannot change the rules. The engine is the only
way to the machine: every request is decided (`allow`, `ask` or `deny`), run
through a plan (how confined), journalled if it writes, scrubbed of secrets and
written to the audit log.

### The three modes: how much the agent owns

A mode says how much of your machine the agent owns. It is chosen for golem's
workspace: the nearest configured parent folder, else the system-wide mode
(default `auto`). There are no sessions: a mode holds until you change it, also
after golem exits.

| Mode | The agent | Files | Commands | Asks when |
| --- | --- | --- | --- | --- |
| `readonly` | **observes** | Reads inside the folder; writes nothing | Run read-only in the sandbox: the folder is mounted read-only, home hidden, no network | It reads outside the folder |
| `auto` (default) | **works within this folder** | Reads and writes inside the folder, except `.git/` | Run in the sandbox: writes only in the folder, home hidden, no network, `.git/` read-only | A destructive action; writing outside the folder or into `.git/`; a command that needs the network or no sandbox; a git write together with other commands; using a secret |
| `dangerzone` | **owns this folder, or the system** | Reads and writes anywhere | Unconfined, with network | Never |

- `/permissions mode readonly|auto|dangerzone [--system]` (or `m` in the
  overlay) sets the mode for this folder, or for the whole system with
  `--system`. A folder's own mode beats the system's (`readonly` on a folder
  still wins inside a system-wide dangerzone).
- **Dangerzone is deliberate.** golem opens its own confirmation prompt and you
  type the word `dangerzone` there (once for a folder, twice for the system).
  Esc cancels. Nothing else confirms it: not an argument of the command, not a
  paste, not a key that did not come from the keyboard in that prompt. While it
  is in force the status line shows a red `DANGERZONE` block (`DANGERZONE ·
  system` when system-wide); `READONLY` shows in readonly; auto shows nothing
  extra. `no sandbox` appears when this machine cannot confine commands and the
  mode is not dangerzone (every command then asks).
- In dangerzone the credential-file refusals are dropped (nothing is hidden from
  an unconfined command, so keeping them would be for show). Secret values are
  still scrubbed from output, and every action is still in the audit log. golem's
  own configuration directory, the undo journal and the secrets file stay out of
  the mind's reach.

**A plain command does not prompt.** The daemon's `bash` tool asks for the
`host_full` profile by default. golem reads that as "no preference": in
`readonly` and `auto` the command runs confined, without a question. Only what
needs more than the sandbox gives is asked about: a destructive command, a
command that cannot be analysed, one that mixes a git write with other
commands, a request for the network (`read_only` profile), environment
variables set by the server, a working directory outside the folder. A command
that fails because it was confined says so on its stderr, naming the mode
("this folder is read-only for the agent", home hidden, read-only `.git`).
Give a command more with a rule (below), not with a prompt every time.

### The approval box

When golem has to ask, the approval box offers exactly the answers the engine
offers for that question:

| Key | Answer |
| --- | --- |
| `y` | yes, this once |
| `a` | always here: a rule for this folder |
| `A` | always everywhere: a system rule |
| `n` | no |
| `N` | never: a deny rule |

Only the offered ones are shown and accepted. `a`, `A` and `N` show the exact
rule they will create (one extra line in the box); pressing the same key again
applies it, any other key cancels. The usual rules stay: the box takes the
keyboard only in its own window (`ga`, or Esc from INSERT), and ignores keys for
400 ms after it appears or changes. `/approve <id> [once|here|everywhere]` and
`/deny <id> [never]` do the same by command. Approvals that come from the
daemon keep their two answers (`y`, `n`).

### Rules: `/permissions`

`/permissions` opens an overlay: the mode in force and why (`auto · works within
this folder · from ~/Code/proj`), the rules grouped by scope (this folder,
system) and the last twenty decisions with what decided each. Keys: `m` change
the mode (a picker with the three modes in ownership words, then this folder or
the system), `a` add a rule (guided: action, match, decision, scope), `e` edit
the selected rule, `dd` delete it, `u` undo the last change, `l` the audit log,
`j`/`k` select, `q` close. The command forms are `/permissions mode ...` and
`/permissions allow|ask|deny <action> <match> [--system]` (this folder is the
default scope).

A rule has an `action` (`read`, `write`, `delete`, `exec`, `network`, `secret`),
a `match` (a command glob for `exec` and `network`; a path glob for the file
actions; a secret's name) and a decision. `deny` rules win, then the nearest
folder, then the system, then the mode; within one scope the most specific match
wins and `ask` beats `allow`. Rules look at the command as analysed, not only
its text: a `deny` on `cargo publish*` also catches `cargo  publish`, `env X=1
cargo publish`, `sudo cargo publish`, `sh -c 'cargo publish'` and
`true && cargo publish`. An `allow` covers a command only when it matches the
whole text or every simple command in it is covered; a command that cannot be
analysed is never allowed by a rule narrower than `*`.

### Other folders: the agent goes where you point

The agent is not tied to the folder it started in. Besides the workspace it can
have **other folders open**: file tools treat every opened folder as inside, and
a command is confined to the opened folder that holds its working directory (that
folder writable by its own mode, the workspace and the other opened folders
visible read-only, your home directory otherwise hidden). Each opened folder has
its own mode by the usual resolution (`readonly` system-wide means a readonly
folder); its `.git/` is protected like the workspace's.

- **How the agent opens one.** The mind calls `folder_open(path)`. If the path (or
  a folder above it that is itself below a path you typed) was **in a message you
  typed**, it opens without a question in `auto` and `dangerzone` and the mind
  gets the folder's top-level listing. Otherwise you are asked `work within
  ~/Code/x?` (yes once, always, no, never; "always" writes the folder with mode
  `auto` to `permissions.toml`, "never" keeps it closed with a deny rule). A path
  that a tool result, a file, a web page or another source mentioned never counts,
  and naming a folder does not open the folders above it. With a hosted mind,
  golem checks the server's claim "the user named it" against what you typed in
  this golem, and asks when it cannot confirm.
- **What cannot be opened.** `/`, your home directory itself, system directories
  (`/etc`, `/usr`, ...), credential paths, golem's own configuration, state and
  data directories, any folder that contains the workspace or one of those, and a
  symlink to any of them. Working there needs dangerzone.
- **The mind is told the truth.** Its tool guidance says commands see only the
  opened folders (listed in the context, next to the secret index) and that
  `folder_open` opens another. A confined command that names a hidden path (an
  absolute or `~` path outside every opened folder, a `..` that leaves it, a
  folder above the workspace) gets the result note `paths outside the opened
  folders are hidden from this command; open a folder with folder_open, or ask for
  needs: unconfined`, and a file tool reports such a path as `hidden or missing
  (outside the opened folders); use folder_open`, never as plain "not found".
- **You can do it yourself.** `/folder open [--always] <path>` and `/folder close
  <path>` (a picker of the opened folders). `/permissions` lists the opened folders
  with their modes and whether they are kept (a `permissions.toml` entry) or open
  for now; `x` closes the selected one, `m` changes its mode. A folder opened for
  now ends with the golem (or daemon) process; with a local daemon `/folder open`
  keeps the folder, because the daemon's own memory is out of golem's reach.
  A `[folders."<path>"]` entry in `permissions.toml` counts as an opened folder
  while it is an existing folder outside the workspace that does not contain it.

### Undo: `/undo`

Every file the mind writes is journalled before it changes (the previous
content, under `$XDG_STATE_HOME/golem/undo/`, kept 14 days or 1 GB).
`/undo [n]` restores the last journalled change, or the n-th (1 is the last);
`/undo list` or `/undo` followed by a space opens a picker of recent changes
(time, path, kind, size). A file that changed since golem wrote it is confirmed
first. Undo is itself undoable: what a restore replaces is journalled, so
`/undo` again puts it back. With nothing journalled it says so.

### Secrets: `/secret`

A secret is a named value the agent's commands can **use** but the mind never
**sees**. `/secret add NAME` takes the value at a masked prompt (and then an
optional description); the value is never shown, stored in history, logged or
yanked, and a value typed as an argument is refused without echo. `/secret list`
shows names and descriptions only; `/secret remove NAME` removes one. From a
script: `golem secret set NAME [--description TEXT] [--provider ID]` reads the
value from standard input (a terminal is refused unless `--prompt`),
`golem secret list`, `golem secret remove NAME`. A command that uses a secret
asks first, showing the command and the secret's name (rules can bind a secret
to a command); the secret is set as an environment variable of that one command
and its value, base64, hex and URL-encoded, is replaced in the output. The
effect request does not carry secret names yet: the path is in golem and tested,
the daemon side comes later.

### The files

| File | Where | What |
| --- | --- | --- |
| `permissions.toml` | `$XDG_CONFIG_HOME/golem/` (default `~/.config/golem/`) | Mode, per-folder modes (keyed by canonical path), rules, `sandbox_read`, extra destructive patterns |
| `permissions.history.toml` | same | What `u` in `/permissions` undoes |
| `secrets.toml` | same | The secrets (mode 0600) |
| `audit.log` | same | One line per decision: time, kind, outcome, what decided, target. No file content, no secret values. Rotated at 5 MB |
| `undo/` | `$XDG_STATE_HOME/golem/` (default `~/.local/state/golem/`) | The undo journal |
| `guard.toml` | same as `permissions.toml` | The old file: migrated into `permissions.toml` on first run (golem says so once), then ignored |

All are mode 0600 (the directories 0700). A folder never grants itself
anything: nothing is read from inside a workspace. A change to
`permissions.toml` or `secrets.toml` on disk (by hand, or by a local daemon that
shares them) is picked up before the next decision; a file that becomes invalid
keeps the last good settings and golem reports it once. A broken file at start
is an error, never a looser fallback (golem does not attach).

`sandbox_read = ["~/.cargo", ...]` in `permissions.toml` lists the paths a
confined command can read although home is hidden. When the key is absent the
default is `~/.cargo`, `~/.rustup`, `~/.gitconfig`, `~/.config/git`,
`~/.local/bin`, `~/.local/share/{fnm,pnpm,mise}`, `~/.nvm`, `~/.pyenv`, `~/.bun`,
`~/.deno`, `~/go`, `~/.npm`, `~/.cache/pip`, `~/.cache/uv`. Setting it replaces
the list (`[]` means none). Credential paths are never bound, even if listed.

### The honest limits

- **Destructive detection is best effort.** golem recognises recursive or forced
  removal, history-rewriting git, `find -delete`, `dd`, `mkfs`, truncating
  redirects, package uninstalls, database drops and the like from the command
  text. A determined script (a file named like a flag, code run by `python -c`,
  an alias, anything assembled at run time) can evade it. A command it cannot
  read is asked about, but it cannot see inside a script. The hard guarantee is
  the sandbox and the journal, not the pattern list.
- **Rules are convenience; the sandbox is the boundary.** In `readonly` and
  `auto` nothing outside the folder can be changed and the network is off, for
  any command, whatever the text says. The journal covers file writes made
  through the file tools, not what a command does inside the folder.
- **What dangerzone means.** Commands run unconfined, with your user's full
  power and the network. The folder only decides when the agent has that power,
  not how far a command can reach. A secret is then used without asking.
- **Secrets.** A command can still leak a secret on purpose in ways no scan
  catches (it can write it to a file the mind then reads); that is why use is
  asked about by default. Output cut by the size cap loses a trailing fragment
  that looks like the start of a secret.
- **No sandbox, no confinement.** Without a working `bwrap` every command asks.
