# `agd eval`: does it really cost less for the same quality?

`agd bench` simulates workloads and a prompt cache; `/agatho` estimates what an ordinary harness would have paid for the same steps. Neither proves that "X% cheaper with no drop in quality" is true. This does: the **same model, tools and tasks, real provider calls, a real bill**, two harnesses, and a check command that decides every task. The shape is fixed by `docs/specs/AGATHO-METRICS.md` sections 5, 6 and 6.1.

It spends real money. The owner decides when to run it.

## Running it

```bash
agd eval self-test                      # offline: no provider is called
agd eval --dry-run                      # the plan and an estimate of calls, tokens and cost
agd eval --dry-run --budgets 100,50,25 --repeats 3 --model synthetic:syn:small:text
agd eval --repeats 3 --max-usd 1.00     # a real run: prints the estimate, asks [y/N]
agd eval --yes --json                   # no question; the result file as JSON on stdout
```

| flag | meaning |
|---|---|
| `--tasks DIR` | task directories (default `eval/tasks`); `--task NAME` (repeatable) runs only those |
| `--arms a,b,memory,damaged` | default `a,b`; `memory` adds carried against reset memory, `damaged` adds damaged memory (both need the sequence tasks) |
| `--budgets 100,50,25,12` | arm A's context budgets, percent of the model's window (arm B is always at 100%); default `100` |
| `--repeats N` | runs per task per arm (default 1; three or more for usable intervals) |
| `--model M` | `provider:model`; default is the daemon's default (`AGD_MODEL`, else the built-in `synthetic:syn:small:text`). `config.toml` is **not** read |
| `--max-usd X` | spending cap, default 1.00. Checked before every run and after every call; the invocation stops cleanly and the report says what completed |
| `--margin-pts P` | how many points arm A may be below arm B in solve rate (default 3) |
| `--dry-run` | print the plan and estimate, call nothing, spend nothing, need no key |
| `--yes` | do not ask for confirmation |
| `--json` | JSON instead of text (the plan with `--dry-run`, the result file otherwise) |
| `--seed`, `--resamples`, `--damage-share`, `--window`, `--swebench`, `--results-dir`, `--store` | see `agd eval --help` |

**The key.** A real run needs the provider's key in the environment (`SYNTHETIC_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`). Without it the command stops before it reads a task or creates a directory, with a message that names the variable. It never reads your agd vault, `config.toml` or golem's secrets file, and never prints a key.

**The estimate** (see `plan.rs` for every assumption) is an order of magnitude from the catalogue prices: calls per task from each task's hint, context growing by a stated amount per call, caching as a provider does it, arm A priced like arm B. The hard limit is `--max-usd`.

## The two arms

Both arms get: the same model string and provider dialect; the same task prompt; the same system text (arm A as its tier-0 instruction, arm B as its system block); the same tool implementations and definitions; the same permission engine and unattended settings; the same limits (LLM calls per task, wall-clock seconds, 120 s per HTTP call, three context-overflow retries, no retry on other errors); prices from the same built-in table; and a check that the harness runs itself after the model stops.

**Arm A: agathodaemon as it runs.** A real `DaemonHost` in a temporary store, driven through its own IPC: one prompt submitted, the turn's events followed to the end. Its engine, materialiser, elision, residual reads, delta outputs, rebase logic, decider and memory tools are all in play. Its context budget is `window x budget%`.

**Arm B: a plain append-only loop** (`crates/agd-runtime/src/eval/armb.rs`), the "ordinary harness", with one definition shared with the shadow baseline of `/agatho` and `agd bench`:

- the full tool list and the system text on every call;
- every message and every **raw** tool output kept, append-only; a tool output is cut at 30,000 characters (the constant of the shadow baseline) and says so;
- provider prompt caching the conventional way: a breakpoint after the system text when it is long enough, a rolling breakpoint on the message before the last (the layout of `bench.rs`' architecture A, `build_linear_plan`);
- compaction at 80% of the window (`LINEAR_COMPACTION_*` constants of `bench.rs`): one real summarisation call over the transcript, after which the task prompt, the summary and the last two steps remain;
- no elision beyond the cap, no residual reads, no delta outputs (the tool suite runs with `with_plain_outputs()`, which turns off the long-file fold and the "unchanged" stub, and the loop sends `RawToolOutput::content`, never `model_text`), no tiers, no rebase, no memory, no decider.

**Where the arms necessarily differ** (read this before believing a number):

- Arm A's decider chooses which built-in tools to offer directly; in practice `apply_patch` and `folder_open` were not in its list in the offline runs, and it also has `shard_recall`, `shard_write`, `subagent_spawn`, `tool_search`, `call_deferred`. Arm B offers all seven built-in tools and nothing else. The tools both offer have identical definitions (tested).
- Arm A carries a "folders" note in its context; arm B does not need one.
- Arm A makes extra model calls of its own (decider, subagents) and they are counted in its cost.
- The tool descriptions still mention auto-fold and `full` (delta) options; in arm B they do nothing.
- Arm B's compaction summary is made by the same model, with the prompt in `armb.rs`.

## Unattended permissions

Nobody can answer a question during a run, so the permission engine is configured, per run, in its own folder-scoped setting (`iso.rs` writes the file into the run's temporary permission directory):

```toml
mode = "readonly"                       # everywhere else on the machine: observe only
[folders."<task workspace>"]
mode = "auto"                           # inside the task folder: work, confined
[[rules]]
action = "exec"
match = "*"
decision = "allow"
folder = "<task workspace>"
sandbox = "confined"                    # every command allowed, but only inside the sandbox
```

Files inside the task folder are read and written freely (`.git/` internals stay refused). Every command is allowed, so the destructive-pattern questions do not arise, but only **confined**: writes only inside the folder, home hidden, no network. A command that wants the network, no sandbox, a write outside the folder or a secret is not covered by the rule; the engine would ask, nobody answers, the request is **denied after one second**. The folder is a throwaway copy in a temporary directory. No run touches your configuration, secrets, store or permission files (the store, the permission directories, the socket and a scratch `HOME` for the checks are all under the run's own temporary directory; the user's permission files are asserted unchanged in the tests). Without a working bubblewrap the engine refuses every command, and a real run stops at the start saying so.

## The tasks

A task is a directory:

```
eval/tasks/<name>/
  task.toml    prompt, check command, limits, optional [sequence], optional [estimate] hints
  start/       the starting files, copied into a fresh git repository (one commit)
  overlay/     optional: files copied over the workspace just before the check (hidden tests)
  reference/   a reference solution, copied over start/ by the self-test only; never in a workspace
```

A task is **solved** when its check command exits 0 in the workspace after the model finished. A run that hit the step limit, the wall-clock limit, a provider error or the spending cap is **not solved** (the check is still run and recorded). The check runs with a cleared environment (PATH, a scratch HOME, the toolchain location) and its own time limit.

`agd eval self-test` applies every reference solution and checks that each task is unsolved at the start and solved after, then runs the whole pipeline (both arms, the memory arms, the statistics, the result file, the daemon summary) against a scripted model that solves each task like its reference.

| task | language | what it needs |
|---|---|---|
| `py-fix-failing-test` | Python | a failing unit test: `slugify` does not collapse runs of punctuation |
| `py-implement-function` | Python | implement `to_roman` / `from_roman` to pass given tests (hidden cases too) |
| `py-refactor-two-files` | Python | move `parse_duration` out of `cli.py` into `durations.py`, fix both importers; checked by tests and structure |
| `py-log-find-fix` | Python | find the cause in a 1,400-line log (a `KeyError` traceback) and fix the code |
| `py-read-several-files` | Python | implement `shipping_cost` from rules in a markdown file, a JSON rate table and a zones module |
| `py-noisy-output` | Python | a check run that prints 83 KB (over the 30,000-character cap) with the one failure near its end |
| `rs-fix-failing-test` | Rust | `percent_of` rounds down instead of to nearest |
| `rs-implement-function` | Rust | implement `rle_encode` / `rle_decode` (`todo!()`), hidden cases too |
| `rs-refactor-two-files` | Rust | move `mean` / `median` into `src/stats.rs`, re-export, update `report.rs`; checked by tests and structure |
| `seq-inventory-1` | Python | sequence "inventory", step 1: implement the `Inventory` class following `CONVENTIONS.md` |
| `seq-inventory-2` | Python | step 2: add `low_stock` and JSON persistence following the conventions |
| `seq-inventory-3` | Python | step 3: a `report FILE [--low N]` command line on the same API |

Each sequence step starts from the project as it is after the previous step's reference solution, at the same workspace path, so for the mind it is the same project.

### Adding a task

1. `mkdir eval/tasks/<name>` with `start/` (what the model sees), `task.toml` (`prompt`, `check`, `[limits]`; use a TOML literal string `'...'` for the check), and a `reference/` that makes the check pass.
2. Put tests the model must not be able to edit in `overlay/` (they overwrite the workspace's files before the check).
3. Make the check fail at the start and need no network and no container.
4. `agd eval self-test` must pass. For a sequence add `[sequence] group = "<g>" step = <n>`; each step's `start/` holds the whole project at that point.
5. Optional `[estimate] calls = 8, tool_tokens_per_call = 700` makes `--dry-run` closer.

### SWE-bench (optional)

`--swebench DIR` (or `$AGD_EVAL_SWEBENCH`) offers the smoke cohort **only if everything is already local**: `rows.json` (from `tools/import-swebench-public.py`), `images.json` (instance id to local image id), `grade.sh` (a controller-side grading command run with `$EVAL_WORKSPACE`, `$EVAL_INSTANCE`; exit 0 = resolved), `docker` and `git` on the PATH, and every image present. Otherwise the command prints what is missing and runs the local suite. Nothing is fetched. The testbed is extracted exactly as `tools/swebench_smoke.py` does. The official container grader has no entry point that grades a worktree, so `grade.sh` is the owner's wiring; this path is untested end to end here.

## The arms of section 6.1

- **Retention curve:** arm A at each `--budgets` value, against arm B at 100%. The report gives, per budget, the solve rate **relative to B** and the cost relative to B, each with an interval.
- **Memory carried against reset** (`--arms memory`): the sequence tasks run as a sequence on arm A. In *carried* every step gets a fresh daemon on the **same store**, so the mind wakes with its conversation, its observed-file facts and its mounts; in *reset* every step starts from an empty store with the same prompt. Compared on steps 2 and later. Both run at the largest budget given.
- **Damaged memory** (`--arms damaged`): carried, plus damage before every step after the first. Exactly: of the N file observations the mind remembers (`observed/<path>` facts in the project shard), `ceil(share x N)` (default share 0.5, `--damage-share`, seeded shuffle) are made stale by changing the file behind its back: one harmless comment line is appended to the file in the new workspace (only `.rs .py .sh .toml` and `.md` files can take one; others are counted as skipped). And **one remembered decision is reversed**: the first note the mind itself wrote (`shard_write` into a project or topic shard) is rewritten to `REVERSED, no longer true: the opposite now holds. You had written: <original>`; if it wrote none, the conclusion it closed the previous step with (the last assistant text of the last stored exchange) is rewritten the same way; if neither exists nothing is reversed and the record says so. A text cannot be negated by rule, so the reversal is marked, not interpreted. The append-only History keeps the originals; only what the daemon reads is changed. What the experiment measures is the solve rate and cost against the undamaged carried run, and what the mind does when the file it remembers has changed (the daemon's drift check) or its earlier conclusion is contradicted. It does not measure *why*; the per-run records hold the damage actually applied.

## Reading the report

```
ARMS (per run, 95% intervals over tasks)       solved, cost, tokens, calls, wall time per arm label
ARM A (budget N%) AGAINST ARM B                cost saving, token saving, solve difference, each with an interval
RETENTION CURVE                                per budget: solve rate kept and cost, relative to B
MEMORY                                         carried vs reset, damaged vs carried (steps 2 and later)
```

**Statistics** (`stats.rs`): percentile bootstrap, 10,000 resamples, seeded (SplitMix64, `--seed`, default 20261202), 95% intervals. The resampling unit is the **task**: all repeats of a task move together, because repeats of one task are not independent; with a dozen tasks the intervals are honestly wide. Differences are **paired by (task, repeat)**; a run without a partner (cut by the cap) is left out of paired figures and kept in per-arm ones. Cost saving is `1 - cost A / cost B` over the pooled pairs; solve difference is in percentage points.

**The claim rule** (section 6): "X% cheaper with no quality drop" is

- **supported** when the cost-saving interval is strictly above zero **and** the lower end of the solve-rate-difference interval is not below `-margin` (default 3 points);
- **not supported** when the data rule it out: the cost-saving interval reaches no higher than zero, or the whole solve-rate interval is below `-margin`;
- **inconclusive** otherwise: the intervals are too wide to say. More tasks or repeats are the cure, not a different rule.

The headline is arm A at the largest budget against arm B. The retention curve states the claim at each budget: "at budget X we keep Y% of the solve rate for Z% of the cost".

## Files

- `eval/results/<timestamp>.json`: everything: every run (outcome, calls, tokens by kind, cost, per-call usage, wall time, tool counts, the check's exit code and tail, the arm's settings, the damage applied), the model, price source and date, the window and where it came from, the seed, the plan, what was not finished and why, and the definitions of the words above.
- `<store_dir>/eval/latest.json` (the daemon's store, `--store`): the summary the daemon reads into `/agatho`'s `report.verified` (`VerifiedResult`, with the retention curve, the memory comparisons and the verdict in its optional `detail`). Only written when both arms ran.

## What could still mislead

See the list at the end of the implementation report; the short version: a small suite (the claim holds for these tasks), a single provider and model, list prices rather than the bill, arm A's decider and tool subset, tasks that fit in a short context (where compaction and elision barely matter), scripted-versus-real differences in how a real model behaves with a stub or a delta, and the retention curve being only as good as the number of tasks behind each point.
