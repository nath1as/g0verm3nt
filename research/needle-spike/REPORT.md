# Needle 3 spike: licence, Rust integration, evaluation plan

Read and measured on 2026-12-02 (all "date read" values below are this date). Machine: AMD Ryzen AI 7 350, 16 threads, Linux x86_64. Downloaded material is in `vendor/` (git-ignored); the proof is in `proof/`; raw output in `measurements.txt`.

## Summary and recommendation

**Recommendation: adopt as a candidate** (not as a dependency yet). Evaluate it on recorded decisions, behind the Jarvis interface, as ARCHITECTURE.md 11.6 already orders it.

- **Licence: clean for our case.** Weights, prebuilt engine binaries, Python package and the repo are all Apache-2.0, and the vendor states that explicitly for the "prebuilt runtime binaries". No source-available engine licence exists in the current release. One important caveat: the C++ engine source is **not published**. The GitHub repo has only Python. We would depend on a vendor-supplied binary that we can use and ship but cannot rebuild, audit or patch.
- **Integration: a real, small C ABI exists** (`cactus.h`, 14 functions, static `libcactus.a` for linux-x86_64 and 16 other targets). The proof ran from Rust with no Python. The CLI also has a local HTTP server (`--serve`). Weights are also published as safetensors, but no third-party runtime loads Needle 3 from them; the `.cact` format is undocumented and tied to the engine version.
- **Proof ran** (numbers below). Function selection 5/5 sensible, extraction correct, embeddings work but look poorly separated in raw cosine (see caveats).
- **Risks that would make us drop it:** engine is closed source and the C++ runtime is libc++ (not libstdc++), which complicates distributing a client; engine state is process-global and single-threaded; the vendor ships frequent releases with format changes (`.cact` generation 2 vs 3); the platform terms give the vendor a broad licence to our fine-tuning data.

## 1. Licence

| Item | Licence | Where the text lives (read 2026-12-02) | Version read |
|---|---|---|---|
| (a) Needle 3 weights | Apache-2.0 | HF repo `Cactus-Compute/needle3`: `LICENSE` (202 lines, Apache 2.0 text) https://huggingface.co/Cactus-Compute/needle3/raw/main/LICENSE ; model card front-matter `license: apache-2.0` (README.md); HF API tags `license:apache-2.0` | HF sha `c95d25b4efa1e9601e785d92438e4ade0dbddbf8`, modified 2026-11-05. Files: `needle3.cact` (35,335,380 bytes), `checkpoints/needle3.safetensors`, tokenizer |
| (b) Engine binaries | Apache-2.0, stated explicitly | https://github.com/cactus-compute/cactus README, "## License": "[Apache 2.0](LICENSE), including the prebuilt runtime binaries." Same `LICENSE` file ships in the binary release folder https://huggingface.co/Cactus-Compute/cactus/blob/main/releases/4.2.2/LICENSE (byte-identical to the GitHub one, checked with `cmp`). HF repo card: `license: apache-2.0` | Engine release 4.2.2 (newest folder), manifest `source_commit c5cd318b...` |
| (c) Engine source | **Not published.** | GitHub tree of `cactus-compute/cactus` @ `f16bf49d96925a636cfc296c6512a4cc7f08836f` (2026-11-29) holds 97 `.py`, 8 `.metal`, no C/C++ files. The manifest's `source_commit` is not in that repo. The HF card calls them "Prebuilt runtime binaries". | |
| (d) Python package | Apache-2.0 | PyPI `cactus-compute` 4.3.1 metadata `License: Apache-2.0` https://pypi.org/pypi/cactus-compute/json ; repo `LICENSE` (GitHub API reports Apache-2.0) | repo commit above |
| (e) Fine-tuned derivatives | Apache-2.0 base, so derivatives may be distributed under Apache terms (Apache s.4 requires keeping the licence text and stating changes). Platform terms add: you keep "all rights in the data you upload and in the model exports produced from it" | https://cactuscompute.com/terms (via fetch tool, which summarises; the quoted phrase is the tool's quotation, not read verbatim from the page) | |
| (f) Hosted platform | Terms of Service at https://cactuscompute.com/terms; Privacy Policy at /privacy (not read) | Per the page: the vendor gets a broad licence to keep your uploaded datasets, tool definitions and generated data "to train our models" and "improve our products", surviving account closure; allowances are monthly, plans billed via Stripe; prices are only on a billing page behind login. | |

Other notes:
- `github.com/cactus-compute/needle` is now a stub ("Cactus Needle has moved" to `cactus`); it has no LICENSE (404). This explains the old disagreement: older Needle 1/2 posts said MIT or "engine source-available"; the current tree says Apache-2.0 throughout. We did not read the legacy branch or Needle 1/2 licences and do not need to.
- **What Apache-2.0 permits for us** (standard terms, operative text from the LICENSE file read: s.2 "perpetual, worldwide, non-exclusive, no-charge, royalty-free ... license to reproduce, prepare Derivative Works of, publicly display, publicly perform, sublicense, and distribute the Work"; s.4 redistribution "in any medium, with or without modifications, and in Source or Object form" provided you give recipients the licence, keep notices, and mark modified files): embedding in a closed-source commercial product, shipping weights and engine binaries in our server and client binaries, fine-tuning and distributing the result. Obligations: include the Apache text and any NOTICE (none found in the repo listing) with what we ship; no trademark right (s.6); no warranty (s.7). Apache s.3 grants a patent licence that ends if we sue over patents in the Work.
- **Telemetry:** exists only in the Python package (`cactus/_telemetry.py`: posts function name, package/engine version, OS, arch, Python version and a random install id to a hosted endpoint; off with `CACTUS_TELEMETRY=0`, `DO_NOT_TRACK`, or `CI`). The C engine (`libcactus.a` and CLI): `strings` finds no URL or telemetry endpoint; `libcactus.a` has no undefined socket/connect symbols; `cactus-cli` contains a local server on 127.0.0.1 only when `--serve`. This is a static inspection, not a packet capture. No usage-reporting obligation appears in any licence.
- **Could not verify:** the platform's privacy policy and prices; whether the engine contains hidden network behaviour (no traffic capture done); the training-data provenance (vendor says "360B tokens of a proprietary structured dataset, which is not released", https://cactuscompute.com/needle), so there is no way to audit upstream data rights; whether the closed binary has third-party licence notices that Apache's "Object form" redistribution would require us to pass on (no NOTICE file seen). Legal review of these is ours to do; this is not legal advice.

## 2. Integration from Rust

Evidence: `vendor/engine/cactus.h`, the vendor's own ctypes binding (https://github.com/cactus-compute/cactus/blob/main/cactus/agent/runtime.py, `text.py`), HF release manifest, `cactus-cli` help strings.

- **C ABI:** `cactus_load(bytes,n)`, `cactus_init(system, tools_json, tool_index_path)`, `cactus_complete(input,pcm,samples,max_new,out,cap)` returning a JSON envelope, `cactus_embed`, `cactus_reset`, `cactus_set_threads`, `cactus_last_error`, plus speech/vision functions. No stability promise is documented, but it is small and the vendor's own Python wraps exactly it. Engine requires the `cactus_*` ABI ("Cactus 4"); older Needle 2 archives need an older engine (`.cact` tag 0x05E12A83 vs 0x05E12A84).
- **Prebuilt engines** (manifest 4.2.2): macos-arm64, linux-x86_64/arm64/armv7/riscv64/mipsel, windows-x86_64/arm64, android (3), ios, ios-sim, watchos, tvos, wasm, wasm-component. Note **no macOS x86_64 static lib** (only Python wheel `macosx_11_0_x86_64`, shared library). Linux glibc and musl wheels exist.
- **CLI:** `cactus-cli --model needle3.cact --tools tools.json --prompt "..."` and `--serve [--port N]` (local HTTP: `POST /complete {"input":"..."}`, `POST /reset`). I ran it: it returns the JSON envelope (`function_calls`, `suppressed_calls`, `confidence`, `validation`, `peak_ram_mb`). The server bound 127.0.0.1. It holds one tool set for the process (set by `--tools`).
- **WASM:** yes (`wasm`, `wasm-component` with a `.wit`).
- **Formats:** `.cact` is not documented; the format is "tied to the engine version" (https://cactuscompute.com/blog/needle-python-docs). Safetensors checkpoint published (`checkpoints/needle3.safetensors`, for training/fine-tune). No GGUF/ONNX. Needle 3's architecture is custom (`NeedleForToolCalling`), so a generic runtime cannot load it.
- **Rust bindings (third party, found by one web search, not audited):** `hxphsts/cactus-rs` + `cactus-sys` (FFI to the same static lib); `noema-needle` (Needle 2 only); `bynds/needle-rs` and `ddrscott/needle-rs` (independent pure-Rust/WASM reimplementations claiming Needle 3 compatibility and bit-identical output). No official Rust crate. Sources: https://github.com/hxphsts/cactus-rs , https://docs.rs/noema-needle/latest/noema_needle/ , https://github.com/bynds/needle-rs , https://github.com/ddrscott/needle-rs (search result summaries, 2026-12-02).
- **Link gotcha found:** `libcactus.a` is built against **libc++** (`std::__1`), with libc++ hardening ABI tags. Linking with libstdc++ fails with undefined symbols. I linked `libc++` dynamically (needs `libc++.so.1`, `libc++abi.so.1` installed). For a distributed client we must either link libc++ statically (`libc++.a`, `libc++abi.a` exist on this machine) or ship it; both are untested here.

### Recommendation
- **(i) Linux server daemon:** FFI to `libcactus.a` through a thin crate of our own (14 declarations; the proof is ~120 lines), statically linking libc++ if possible; run the engine in a **dedicated worker thread/process** because engine state (`cactus_init`, `cactus_reset`) is global and one tool set is active at a time, so switching tool sets means re-init (not measured). A **sidecar `cactus-cli --serve`** is the fallback: process isolation, a crash cannot take down the daemon, but one tool set per process. Using a third-party crate is acceptable only if vendored and pinned.
- **(ii) Distributed terminal client:** same static FFI if libc++ linking is solved; otherwise ship the vendor CLI as a sidecar binary (1.7 MB) next to the weights (35 MB) and talk to it over loopback. Do not use the Python package. The WASM component is a possible later route for platforms with no native engine.
- **Reimplementing inference:** possible (two third-party projects claim it) but means owning numerical parity with a model that changes every few months. Not worth it unless the closed engine becomes a blocker.
- **Trade-off to accept:** whichever path, the engine is a closed binary; our fallback if the vendor stops is the pure-Rust ports or the safetensors weights.

### Proof (ran)
`proof/` is its own Cargo project (`[workspace]` stanza, outside every workspace). Build: `cd proof && cargo build --release`; run: `./target/release/needle-proof ../vendor/weights/needle3.cact`. Engine 4.2.2 `linux-x86_64/libcactus.a`, weights `needle3.cact` sha256 `c9d915ec...8c38`. Full output in `measurements.txt`.

| What | Result |
|---|---|
| Cold load (`cactus_load`, file read excluded) | 17.4 ms, RSS 80 MB after load (file read into memory first took more time; not timed separately) |
| (a) four functions, five sentences | `book_table{restaurant:"Luigi's",party_size:4,time:"20:00"}` conf 0.78; `set_thermostat{celsius:21,room:"bedroom"}` 0.69; `send_message{to:"Anna",body:"I'll be ten minutes late"}` conf **0.15**; `play_music{query:"Miles Davis"}` 0.72; off-topic "capital of Peru" returned **no call** (conf 0.95). 5/5 as intended. |
| (a) latency, median of 20 | 78.7 ms per selection |
| (b) extraction (name, email, phone from a messy sentence) | email and phone exact; name "Dr. Okafor" (dropped "-Smythe": partial), conf 0.16 |
| (b) latency, median of 20 | 193.1 ms (longer input and output) |
| (c) embeddings, 6 strings | dimension 3072; median 7.7 ms each. |
| Peak RSS | 99 MB (VmHWM) |

Embedding matrix (raw cosine): all off-diagonal values are 0.92 to 0.96, and paraphrase pairs (0.96, 0.95, 0.96) are barely above unrelated pairs (0.92 to 0.95). So the raw vectors are poorly separated; ranking still works marginally, but thresholds on raw cosine would not. I did not test mean-centering or the vendor's intended use of the embeddings (the docs say they come "from the embedding head or the confidence probe pool"). Treat embeddings as unproven for thread matching until measured.

Caveats: confidence is not monotonic with correctness (a correct call at 0.15 and a correct extraction at 0.16, with the vendor's cutoff of 0.1 for suppression). This is five examples, so it says nothing about accuracy. Confidence is `None` for tuned weights unless the fine-tune keeps its calibration head ("platform fine-tunes keep the head", engine warning in `text.py`); local fine-tunes may not. That matters, since 11.2 wants a confidence.

## 3. What it takes to evaluate it for us

Stated limits (https://cactuscompute.com/needle, 2026-12-02): the model "trade[s] general chat capacity"; "each extra tool in the per-turn toolset raises the chance of misrouting"; a required argument with no evidence is withheld; a call under confidence 0.1 goes to `suppressed_calls`; benchmarks are the vendor's own, baselines not on the shipped binary; training data unreleased. Guides say tool selection improves with "a few hundred clean examples" and argument grounding needs "on the order of thousands" (https://cactuscompute.com/blog/finetuning-needle).

### Mapping of 11.3 decision kinds

| Kind | Capability | Closed answer set |
|---|---|---|
| Chores (titles, activity text, summaries) | **Not a fit.** Needle emits tool calls/JSON, no free text. Extraction can fill a short title field but it is not a writer. Keep on a hosted model or rules. | n/a |
| Routing: agent type, tier, skills shortlist, tool subset | Function selection (one function per option); skills shortlist via embeddings only if embeddings prove usable | option names |
| Routing: which thread | Function selection (small N) or embeddings | thread ids + `new_thread` |
| Context: recall relevance, what to keep | Embeddings (similarity) then a threshold; or selection with few options | ranked ids, keep/drop |
| Safety second opinion | Selection among `allow / ask / untrusted`, only to add caution | 3 values |
| Supervision (finished? looping?) | Selection among `done / not_done / rerun_higher` on a short summary | 3 values |
| Housekeeping ("this plain sentence is a command", "save as skill") | Selection or extraction | yes/no + args |

Fit is clearest for closed-set routing and classification; weakest for anything generative.

### Example 1: five agent types
Tools (one function per agent type, description = the one-line description, one optional argument): `agent_coder(task)`: "Edits code and runs tests in a repo." `agent_researcher(question)`: "Searches the web and summarises." `agent_browser(goal)`: "Operates a web page for the user." `agent_writer(topic)`: "Drafts and edits prose." `agent_ops(command)`: "Runs and inspects system commands." Input: the request text only. Answer: the name of the called function; `function_calls` empty or confidence under a threshold means "doubt goes up" (use the higher tier / the rule default). The proof's off-topic case shows "no fit" returns an empty call, which maps to the fallback.

### Example 2: eight threads or a new one
Tools: `continue_thread_1` ... `continue_thread_8`, each with the thread title plus one line of state as description, and `start_new_thread(title)`. Input: the request. Risks: nine tools is past the "small set"; thread descriptions change per question, which re-inits the engine each call (cost not measured, `--tool-index` caches tool embeddings, `cactus_init` has a `tool_index_path`). Alternative: shortlist with embeddings, then select among 3 to 4. Both need measuring.

### Data to record (per decision kind), for measurement and fine-tuning
Input (the exact question text and the option list with descriptions, in the order shown), the answer from rules, the answer from each model arm, confidence, latency, whether the fallback fired, the final chosen answer, and the outcome signal: user override or correction, re-run one level up, task success or failure, turn cost. For routing: the user's later switch of agent or thread. For safety: the user's decision on the ask. Store fine-tuning data as chat-format train/validation/test files (the vendor's platform takes "three chat-format files"). We need a few hundred labelled examples per kind for selection and thousands for argument-heavy tasks. Privacy: the platform terms let the vendor train on uploads, so fine-tune locally (see below) for any data whose owner has not agreed to that.

### Fine-tuning cost, vendor numbers only
- From https://cactuscompute.com/blog/finetuning-needle (2026-12-02): "On an M5 Max a step takes 0.71 seconds against 2.90 on CPU at the same shape, with a one-time compile of about 23 seconds"; a 200-example set at batch 16 is 13 steps per epoch; for a few hundred examples "run 10 to 30 epochs"; platform generation is 100 to 10,000 examples per run; training is float32, LoRA rank 16, alpha 32 defaults; local training runs on CPU, NVIDIA or Apple Silicon.
- Derived arithmetic (mine, from those numbers; the step time depends on shape and was not given for our shape): 200 examples, 10 epochs = 130 steps, about 92 s on an M5 Max or about 377 s on CPU, plus about 23 s compile. 30 epochs = 390 steps, about 5 min (M5 Max) or about 19 min (CPU).
- **Not published:** platform prices, run allowances, GPU hours. Cost in money is unknown; I found no price on a public page (`/pricing` returns 404, `/dashboard` is a login page). The vendor's own claim: a 4-layer subnetwork tuned for "one epoch" can match a hosted model on its tasks, and fine-tuning on DroidCall "lifts every subnetwork by 18 to 36 points" (its own benchmark, not ours).

### Cheapest next step
Record the 11.2 interface data first. Then run a replay: for routing (agent types) and thread choice, take the recorded questions, run base Needle 3 through the proof's ABI at various option counts, and compare to the rules and a hosted flash model, including how often confidence is under the cutoff. Fine-tune only after that, locally on CPU (minutes, per the vendor numbers).

## Files
- `REPORT.md` this file; `measurements.txt` raw proof output; `proof/` Rust proof (`Cargo.toml`, `build.rs`, `src/main.rs`); `.gitignore` (`vendor/`, `target/`, `.venv/`); `vendor/` downloads (engine 4.2.2 linux-x86_64 files, `needle3.cact`, LICENSE copies, Python sources read; untrusted, never executed except `cactus-cli`, run once with a local port for the `--serve` check).
- Deviation to note: I ran the downloaded vendor `cactus-cli` binary (to verify `--serve`), and linked the downloaded `libcactus.a` into the proof. The licence permitted it; I did not use pip.
