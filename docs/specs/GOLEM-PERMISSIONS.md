# Golem permissions and secrets

*Spec for implementation. The owner's brief: golem is the agent for a whole system, not one repository. It needs (1) its own secrets file that it can use for everything, and (2) permissions that are granular, with simple modes on top: read-only, automatic without destructive actions, a full-automatic "dangerzone", and dangerzone per folder. This extends the guard of `EFFECTOR.md` section 6.*

## 1. Where permissions live

One engine decides every effect on the user's machine, wherever the hands are:

- with a hosted mind, inside golem (today's guard);
- with a local daemon, inside the daemon's local effector, **using the same engine and the same files**. Today a local daemon bypasses the guard and follows only `policy.toml`; that changes, so `/permissions` means the same thing in both setups.

The engine moves into its own public crate (`agd-permissions`, in `golem/crates/`), used by golem and by the local effector. The daemon's `policy.toml` stays as the mind-side layer (it tightens things when the context holds untrusted content); it can only ask for more caution, never less than the user's permissions allow.

Files, all under `$XDG_CONFIG_HOME/golem/` and mode `0600`:

| File | Content |
|---|---|
| `permissions.toml` | Global mode, per-folder modes, rules |
| `secrets.toml` | Secrets (section 5) |
| `audit.log` | One line per decision: time, operation, target (sanitised), decision, which rule or mode decided. No file content, no secret values. Rotated at 5 MB. |

**A folder never grants itself permissions.** Per-folder settings are stored in the user's `permissions.toml`, keyed by the folder's canonical path. Nothing is read from inside a workspace. (`guard.toml` is migrated into `permissions.toml` on first run and then ignored.)

## 2. Modes

A mode is a preset of rules, and it states how much of the machine the agent **owns**: it observes (`readonly`), it works within a folder (`auto`), or it owns it (`dangerzone`). The mode in force is chosen by the most specific match: the nearest configured parent folder of the workspace, else the system-wide mode (default `auto`).

**There are no sessions.** The agent is one continuous mind with a changing context, so nothing here is scoped to a session and nothing resets when golem exits. A setting holds until the user changes it. The only scopes are a folder and the whole system.

| Mode | Files | Commands | Network | Asks when |
|---|---|---|---|---|
| `readonly` | Read inside the workspace; no writes anywhere | Run confined with the workspace mounted read-only and the home directory hidden; a command that needs to write fails | Off | Reading outside the workspace |
| `auto` (default) | Read and write inside the workspace, except `.git/` internals | Run confined: writes only inside the workspace, home hidden | Off | A destructive action (section 3); writing outside the workspace or into `.git/`; a command that needs the network or no sandbox; using a secret |
| `dangerzone` | Read and write anywhere | Run unconfined, with network | On | Never. Secrets are used without asking. The agent owns the folder, or the system. |

- **Dangerzone per folder**: `dangerzone` configured for a folder applies only while golem's workspace is that folder or inside it. Everything else on the system keeps its own mode. Note that commands there run unconfined, so they can reach the rest of the machine; the folder decides *when* the agent has that power, not how far a command can reach.
- **Dangerzone for the system**: the agent owns the machine. Every folder is in dangerzone unless it has a stricter mode of its own (`readonly` or `auto` configured on a folder still wins there).
- A middle step exists for folders that need the network but not the whole machine: `auto` plus the rule `network = allow`.
- **Turning dangerzone on is deliberate and lasting.** `/permissions mode dangerzone` applies to the current folder and asks the user to type the word `dangerzone`; `--system` applies it to the whole machine and asks for the word twice. It stays on until the user turns it off. While it is in force the status line shows a red `DANGERZONE` block (`DANGERZONE · system` when system-wide).
- **What dangerzone does not pretend.** With unconfined commands nothing on the machine is hidden from the agent, so the file-level refusals for credential paths are dropped in this mode rather than kept for show. Two things stay as hygiene, not as a boundary: secret values are still scrubbed from output before it leaves the machine, and every action is still written to the audit log.
- Without a working sandbox on the machine, `readonly` and `auto` cannot confine commands: every command is asked about, and the status line says `no sandbox`.

### 2.1 Other folders: the agent goes where the user points (added 2026-12-01)

Found in first real use: the daemon was started in one project, the user asked about another (`~/Code/nathiasID`), and the mind answered that the folder did not exist. A confined command sees the home directory as empty apart from the workspace, so `ls ~/Code` listed one entry and the mind believed it. The sandbox must never make the mind state something false about the user's machine, and a system-wide agent must be able to follow the user to another folder.

- **Opened folders.** Besides the workspace the daemon started in, the agent can have other folders open. A command is confined to the opened folder that contains its working directory (that folder writable, the other opened folders visible read-only, everything else hidden as before). File tools treat every opened folder as "inside". Each opened folder has its own mode by the usual resolution.
- **How a folder gets opened.** The mind calls `folder_open(path)`. If the path (or a parent of it no higher than a project folder) was **named in a message the user typed**, the folder opens without a question in `auto`: the user pointed the agent at it. Otherwise the user is asked (`work within ~/Code/x?` with yes once, always, no, never). A folder is never opened because tool output, a web page or a file mentioned it. Credential paths, the home directory itself, `/` and system directories cannot be opened this way; working there needs dangerzone.
- **Remembered.** "Always" records the folder in `permissions.toml` with mode `auto`; "once" lasts until the daemon restarts. `/permissions` lists opened folders and can close them.
- **The mind is told the truth.** The standing instructions say that commands see only opened folders and how to open another. When a confined command's text names a path outside every opened folder, or lists a parent of the workspace, the result carries a note: `paths outside the opened folders are hidden from this command; open a folder with folder_open, or ask for needs: unconfined`. A missing path outside the opened folders is reported as "hidden or missing", never as "does not exist".
- **It does not depend on the model choosing the right tool** (added after a real-model check, where a cheap model ran `ls <folder>` with `needs: unconfined` instead of calling `folder_open`). Before any tool call is decided, a place it refers to (working directory, file path, or a path in the command text) that lies at or below a folder the user typed opens that folder automatically, with a notice in the transcript. A command that asked to run unconfined but touches only opened folders runs confined instead and says so; asking again raises the normal question. `/folder close` also forgets that the user named it.
- This is the single-thread form of what `THREADS.md` generalises: there, opening a folder for a distinct piece of work also opens a thread for it.

## 3. What "destructive" means in `auto`

The guarantee has two parts, stated honestly in the interface:

1. **Confinement (hard).** Nothing outside the workspace can be changed, the network is off, the home directory is hidden. This holds for any command.
2. **Inside the workspace (best effort plus undo).**
   - File writes and deletions made through the file tools are journalled: the previous content is saved under `$XDG_STATE_HOME/golem/undo/` before each change, and `/undo` restores the last change or a chosen one. Kept for 14 days or 1 GB.
   - Commands whose text matches a destructive pattern are asked about: recursive or forced removal (`rm -r`, `rm -f`, `find … -delete`, `shred`), history rewriting and discarding (`git reset --hard`, `git clean`, `git checkout -- …`, `git restore`, `git push --force`, `git branch -D`, `git stash drop|clear`), truncating redirects to an existing tracked file, `dd`, `mkfs`, `truncate`, `chmod -R`, `chown -R`, package-manager uninstalls, database drops. The list is data in the crate and extensible in `permissions.toml`.
   - `.git/` is mounted read-only inside the sandbox for commands, so no command can corrupt history; git commands that need to write (`commit`, `add`, `checkout`, `merge`, `rebase`) are recognised and run with `.git/` writable, and the destructive ones among them are asked about.
   - Pattern matching can be evaded by a determined script. A later chunk makes this a hard guarantee by running commands on a copy-on-write overlay of the workspace and applying the result only after checking it; the interface says "best effort" until then.

## 4. Rules

Modes cover most use. Rules adjust them.

```toml
mode = "auto"

[folders."/home/me/Code/scratch"]
mode = "dangerzone"

[folders."/home/me/Code/client-x"]
mode = "readonly"

[[rules]]                      # global unless given a folder
action = "exec"                # read | write | delete | exec | network | secret
match = "cargo publish*"       # command glob for exec; path glob for file actions; secret name for secret
decision = "ask"               # allow | ask | deny
[[rules]]
folder = "/home/me/Code/site"
action = "network"
decision = "allow"
[[rules]]
action = "write"
match = "**/*.lock"
decision = "ask"
```

- `action = "exec"` rules may add `sandbox = "confined" | "confined-net" | "unconfined"`.
- Order of evaluation, first decisive result wins: built-in hard refusals (credential paths, the secrets file, golem's own configuration; these apply in `readonly` and `auto`) → `deny` rules → folder rules → system rules → the mode. Among rules of one scope the most specific match wins; `ask` beats `allow` on a tie.
- A prompt offers: **yes once**, **always here** (a folder rule for this exact command or path pattern), **always everywhere** (a system rule), **no**, **never** (a deny rule). Every rule created this way appears in `/permissions`.
- An approval or rule covers the command text only; environment variables set by the server and a working directory outside the workspace are always asked about separately (unchanged from today).

### `/permissions`
An overlay with three parts: the mode in force and why (`auto · from folder ~/Code/proj`), the rules grouped by scope, and the last twenty decisions with the rule that decided each. Keys: `m` change mode (picker with the three modes and their one-line meanings; scope picker: this folder, the system), `a` add a rule (guided: action, match, decision, scope), `dd` delete the selected rule, `e` edit, `u` undo the last rule change, `l` the full audit log, `q` close. `/permissions mode <name> [--system]` and `/permissions allow|ask|deny <action> <match> [--system]` (the current folder is the default scope) do the same from the command line. `/undo [n]` restores journalled file changes.

## 5. Secrets

A secret is a named value the mind can **use** but never **see**.

```toml
# ~/.config/golem/secrets.toml, mode 0600, created on first use
[secrets.GITHUB_TOKEN]
value = "…"
description = "GitHub token for the gh CLI and git over HTTPS"
[secrets.SYNTHETIC_API_KEY]
value = "…"
description = "Synthetic API key"
provider = "synthetic"         # also offered to a local daemon as that provider's key
```

- **Adding.** `/secret add NAME` (masked entry, as for provider keys), `/secret list` (names and descriptions only), `/secret remove NAME`; `golem secret set NAME` reads from standard input. Golem never prints a value.
- **What the mind knows.** The list of names and descriptions, so it can ask for one. Never a value.
- **Using.** The mind's command tool gains an optional list of secret names. Golem's permission engine decides (`action = "secret"`): by default **ask**, showing the command and the secret's name; "always here" creates a rule binding that secret to that command pattern in that folder. On allow, golem sets the secret as an environment variable of that one command.
- **Keeping it from the mind.** Golem scans the command's output for every secret value (and its common encodings: base64, hex, URL-encoded) and replaces it before the result leaves the machine. The server never receives a value through golem's own channels. A command can still leak a secret deliberately in ways no scan catches, which is why use is asked about by default in `readonly` and `auto`.
- **In dangerzone the agent owns the secrets too.** Any secret may be used by any command without a prompt. Output scrubbing still runs.
- **Provider keys.** A secret marked `provider = "<id>"` is offered to a **local** daemon as that provider's key (source shown as `secrets file`), so one file serves the model keys and the tools. A hosted mind's provider keys stay in the server vault (`/provider add`).
- The secrets file and the undo journal are on the list of paths no file operation or confined command may read in `readonly` and `auto`.

## 6. Tests and acceptance

- Mode table: one test per cell, on the engine's pure decision function, with and without a sandbox.
- Mode resolution: folder over system; nearest parent folder; a stricter folder mode inside a system-wide dangerzone; a symlinked workspace resolves to its canonical folder; a `permissions.toml` placed inside a workspace is ignored.
- Dangerzone: the confirmation word (twice for the system); it persists across restarts of golem and the daemon until turned off; per-folder applies inside and not outside; secrets used without a prompt; output scrubbing and the audit log still active; no setting anywhere is scoped to a session.
- Destructive patterns: each listed pattern asked in `auto`; near misses allowed; `.git/` read-only for ordinary commands and writable for recognised git commands (checked with the real sandbox where available).
- Undo journal: write, overwrite and delete restored exactly; limits enforced; the journal path unreadable to the mind.
- Rules: precedence, specificity, the five prompt answers each creating the stated rule, edit and delete, migration from `guard.toml`.
- Secrets: masked entry guarantees; a command receives the variable only when allowed; output scanning replaces the value and its encodings; the value appears nowhere in what is sent to the server, in the audit log, in the transcript or in any rendered frame (grep-style test with a real exchange); the names list reaches the mind; a local daemon picks up a provider-marked secret.
- The local daemon path decides through the same engine: a local-mode end-to-end test where a write outside the workspace is asked about in golem and a `readonly` folder refuses a write.
- Fuzz: random effect requests in `readonly` and `auto` never produce an allowed operation on a credential path, the secrets file or golem's configuration.
- Audit log lines for each decision kind, with no content or secret values.
- `/permissions` and `/undo` rendering and keys; text snapshot `permissions.txt`; the status-line blocks.
- Both workspaces build without warnings; all tests and the smoke script pass.

## 7. Order of work

1. `agd-permissions` crate: engine, file format, migration, audit log (pure; moves today's guard decision code).
2. Modes and rules in golem; `/permissions`; the richer prompt.
3. Destructive patterns, `.git/` handling, undo journal, `/undo`.
4. Secrets: file, `/secret`, injection, output scanning, the tool parameter on the server side, provider keys for a local daemon.
5. Local daemon through the same engine.

Later: copy-on-write overlay runs (the hard guarantee for "non-destructive"); the operating system's keyring as the secrets backend.
