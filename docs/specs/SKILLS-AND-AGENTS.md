# Skills and agent types

*Design, 2026-12-01, from the owner's brief: the user can say "save this as a skill" and it is saved in their skills folder; reusable agent types live in an agents folder; the mind always considers which skills apply (from the folder, or found online and then saved to the folder) and which type of agent suits a job (and, if none does, defines a new type and saves it). Building waits for permissions and secrets, and fits best with threads (`THREADS.md`).*

## 1. Two folders the user owns

Both live on the user's machine under `$XDG_CONFIG_HOME/golem/`, as plain files the user can read, edit, copy and put under version control.

```text
~/.config/golem/
  skills/
    release-notes/
      SKILL.md            # what it is for, and how to do it
      template.md         # optional supporting files and scripts
  agents/
    reviewer.md           # one file per agent type
```

**A skill** is a way of doing something: instructions, and optionally files and scripts.

```markdown
---
name: release-notes
description: Write release notes from the commits since the last tag, in this project's house style.
---
1. Run `git log $(git describe --tags --abbrev=0)..HEAD --oneline` …
```

**An agent type** is a kind of worker: what it is for, what it may use, how it should think.

```markdown
---
name: reviewer
description: Reads a change and reports defects. Never edits.
tools: [fs_read, search_code, bash]
mode: readonly            # the most this type may do; never more than the folder allows
model: inherit            # or a model alias
---
You review code changes. Report only defects you can point to …
```

The formats follow the widely used `SKILL.md` and agent-file conventions, so existing ones can be dropped in. Golem also lists skills and agent types found in `~/.claude/skills` and `~/.claude/agents` if present (read-only, marked with their origin).

The four roles the daemon has today (explore, plan, verify, code) become built-in agent types, listed with the user's own.

## 2. Saving

- **"Save this as a skill", or the mind's own initiative (section 9).** The mind writes the skill from what was just done: a name, a one-line description that says when to use it, the steps, and any files. Golem saves it under `skills/<name>/` and shows the path and a short preview. Saying it again with the same name updates it; the previous version is kept in the undo journal.
- **Agent types** are saved the same way, by the user ("save this as an agent type called reviewer") or by the mind (section 4).
- `/skills` and `/agents` open overlays: name, description, origin (yours, built-in, found online with its source, a folder's), times used, last used. Keys: Enter to read, `e` to open in `$EDITOR`, `dd` to delete (to the undo journal), `/` to filter. `/skill save <name>` and `/agent save <name>` are the explicit commands.

## 3. How the mind finds and uses skills

- **An index, not the contents.** The mind's context always carries a compact index: each skill's name, description and origin. A skill's body is loaded only when the mind decides to use it (`skill_load`), and its files only when the steps call for them. The index sits in the stable part of the prompt so it does not disturb the prompt cache; it changes only when a skill is added, changed or removed.
- **Considered every turn, cheaply.** Before each turn the daemon's turn decider (the existing three-tier mechanism that already chooses which tools to offer) matches the request against the index and puts a shortlist in front of the model (`skills that may apply: release-notes, changelog`). The model decides. Matching is deterministic first (names, descriptions, aeXistence's nearest-match index) and uses a small model only when that is ambiguous, as tool selection does today.
- **Looking online when nothing local fits.** `skill_search(query)` looks in the local folders first, then in the sources the user has configured (`skills.toml`: registries and repositories; a short default list). A skill found online is **saved to the skills folder before it is used**, with its source address and a content hash recorded, and it is marked `found online` in `/skills`.
  - Installing is a permission action (`skill-install`). In `readonly` and `auto` the user is shown the source and the full text, including any scripts, and asked once. When the agent owns the system it installs without asking. Either way the audit log records the source and hash.
  - **An online skill is someone else's instructions for the mind, and possibly someone else's code.** It is the same risk as running a script from the internet. Scripts in a skill found online run under the folder's normal permission mode, never with more.
- **A folder's own skills.** A repository may carry `.golem/skills/` (and `.claude/skills/`). They are listed as `from this folder` but the mind cannot load them until the user has trusted that folder's skills once (`/skills trust`), because a cloned repository must not be able to instruct the mind by itself.

## 4. How the mind chooses and creates agent types

- When the mind hands work to a worker (a short-lived subagent or a thread), it names an agent type. The index of types (name and description) is in its context the same way the skills index is, and the turn decider shortlists types for the job.
- **If none fits, the mind defines one** (`agent_define`: name, description, tools, mode, prompt), golem saves it under `agents/`, and the mind uses it. It is marked `made by the mind` in `/agents`, with the task it was made for.
- A type can never give more than its creator has: its tools are a subset of the mind's, its mode is at most the folder's, and its model must be one the user has. The mind cannot edit or delete the user's own types; it can propose a change, which the user sees as a diff.
- Defining a type is a permission action (`agent-define`): asked once in `readonly` and `auto` (answer "always" to let the mind keep its own types without asking), automatic when the agent owns the system.
- Types the mind made and has not used for 90 days are listed for clean-up in `/agents`; nothing is deleted automatically.

## 5. Hosted and local

The folders are on the user's machine in both cases. With a hosted mind, golem sends the index when it attaches and whenever the folders change, and serves `skill_load` like any other file read; saving goes through golem's file operations. Loaded skill text becomes part of the mind's context and so of its stored history. A skill's scripts run on the user's machine through golem's permission engine.

## 6. What gets measured

`/agatho` gains, per skill and per agent type: times shortlisted, times loaded or used, and the outcomes of the turns that used them (completed, failed, interventions). That shows which skills earn their place and which types the mind keeps reinventing.

## 7. Order of work

1. File formats, the two folders, the index sent to the mind, `skill_load`; `/skills` and `/agents` overlays; "save this as a skill" and `skill_save`.
2. Shortlisting in the turn decider for skills.
3. Agent types: built-ins exposed as files, selection when delegating, `agent_define` with the limits of section 4.
4. Online search and install with source and hash, the permission action and the review screen.
5. Folder skills with trust; the Claude-folder import; measurements.

## 8. Tests and acceptance (outline)

- Formats: parse, reject malformed files with a clear message, never crash on a bad file in the folder.
- The index changes only when files change, and adding a skill does not alter earlier cache breakpoints.
- Save, update, delete and undo; names are safe file names; nothing is written outside the two folders.
- Shortlisting: deterministic matches; the model receives the shortlist and not the bodies.
- Online: nothing is used before it is saved; source and hash recorded; the review screen shows scripts; the permission action in each mode; a changed remote skill is treated as a new version and asked about again.
- Folder skills are not loadable before trust; trust is stored in the user's own configuration, keyed by canonical folder path.
- Agent types: a type cannot exceed its creator's tools, mode or models; the mind cannot overwrite a user type; a mind-made type is marked.
- Hosted: the index and loads go through golem; a skill's script runs on the user's machine under the permission engine.

## 9. Decided by the owner (2026-12-01)

1. **Default online sources: the popular ones.** The default `skills.toml` ships with a short list of well-known public skill collections. The list is chosen at build time from what is actually popular and maintained then (checked on the web, not from memory), shown to the owner before it ships, and editable by the user. Every install still records source and hash and follows the permission rule of section 3.
2. **The mind saves skills on its own.** When it has done the same kind of task twice, or finishes something clearly reusable, it writes the skill without being asked, marks it `made by the mind`, and says so in one line (`saved skill release-notes · /skills to review · u to undo`). It never overwrites a skill the user wrote; it saves under a new name or proposes a change as a diff. Mind-made skills unused for 90 days are listed for clean-up, as mind-made agent types are.

## 10. The router: a tiny model that decides who works

*Added 2026-12-01 from the owner's idea of a small "decider" model that routes each request to the right agent type.*

The daemon already has the skeleton: a three-tier turn decider (`crates/agd-core/src/decider.rs`). Tier 1 is rules, free and instant. Tier 2 is an optional small classifier model (`decider.router_model`), called only when the rules are unsure. Today it chooses a model tier (fast, standard, deep), a strategy and a subset of tools; `fast_model` and `deep_model` are unset in the owner's configuration, so in practice every turn goes to one model.

**What the router decides, in one small call:** the agent type (section 4), the model tier, the shortlist of skills (section 3), and whether the request continues an existing thread or opens a new one (`THREADS.md`). It decides *who* works; the worker decides *how*.

**Rules that keep it safe to use:**
- **Rules first.** The tiny model is asked only when the rules are not confident. Most turns never reach it.
- **It never blocks.** A deadline of a few hundred milliseconds; on timeout or a malformed answer the rules' choice stands.
- **Doubt goes up, not down.** Low confidence means the standard type and model, never the cheap one. Sending a hard task to a weak worker costs more than it saves.
- **Wrong routes correct themselves.** If the chosen worker shows failure signals (tool errors, blocked stops, a failed verify, the user stepping in), the turn is re-run one level up, and the miss is recorded.
- **It sees little.** The request, the indexes of agent types and skills, and thread names. Not the conversation and not file content.

**Which tiny model.** In order of when each becomes sensible:
1. A cheap hosted model on the user's own key (the flash tier). Available today through `router_model`; costs a few hundred tokens on the turns that reach it.
2. A small model on the user's machine, served through golem, for users who run one: free and private.
3. Our own small classifier, trained on recorded routing decisions and their outcomes. This is the long-term form, and a real differentiator: it gets better with use. It needs the measurements of `AGATHO-METRICS.md` first, and it may be trained only on data whose owner agreed (the owner's own use to begin with).

**Measured, like everything else.** `/agatho` gains per route: how often each agent type and model tier was chosen, by rules or by the model; cost and outcome per route; escalations (misses). Routing is switched on for real work only together with the experiment of `AGATHO-METRICS.md` section 6, with routing on and off as two arms, because this is the lever most able to lower quality while lowering cost.
