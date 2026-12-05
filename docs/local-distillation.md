# Local Frontier-to-Local Distillation & Model Serving Guide

This guide documents how `agathodaemon` (`agd`) automatically logs frontier
tool-calling traces locally and how to distill them into a LoRA adapter (or swap
in a stronger base coding model) on this workstation.

## Workstation Profile Verified

- **GPU:** NVIDIA GeForce RTX 5060 Ti (16 GB VRAM)
- **CPU:** AMD Ryzen 9 9950X3D (16 cores / 32 threads)
- **System RAM:** 60 GiB DDR5
- **Local inference:** `llama.cpp` (Vulkan build at `~/.local/opt/llama.cpp/`,
  systemd user unit `~/.config/systemd/user/llama-server.service`)

---

## 1. Automatic Frontier Trace Collection

Whenever `agathodaemond` completes a turn, `JsonlExchangeMirror` writes structured
exchanges to:

```text
~/.local/share/agathodaemon/mirror/epoch-XXXXXX.jsonl
```

Each assistant step record carries:
- `message.content` (text, `thinking`, and structured `tool_use` calls)
- `"model": "<provider>:<model_id>"` (e.g., `"synthetic:syn:large:text"` vs
  `"local:default"`)
- Paired `user` `tool_result` records (with `is_error`), plus
  `[stop_hook_redirect]` markers when a turn was vetoed by a stop hook.

You can also inspect router/outcome telemetry at any time with:

```bash
agd apperception stats
agd apperception export --out data/apperception.jsonl
```

---

## 2. Export Clean ChatML SFT Traces

Use [`tools/export_lora_traces.py`](../tools/export_lora_traces.py) (Python
stdlib only) to filter mirror logs into clean OpenAI/ChatML tool-calling SFT
JSONL:

```bash
python3 tools/export_lora_traces.py \
  --model-filter synthetic \
  --max-tool-error-rate 0.25 \
  --min-steps 1 \
  --out data/frontier_sft.jsonl
```

What the exporter enforces automatically:
- Keeps only completed exchanges (`BlockedByStop`, `[budget_exhausted]`, and
  dangling tool calls are excluded unless `--include-failed` is passed).
- Drops noisy high-error trajectories (`tool_errors / tool_calls > 0.25`).
- Converts `tool_use` and `tool_result` pairs into standard ChatML `tool_calls`
  and `role: "tool"` messages.
- Redacts API key / bearer token patterns (`sk-...`, `syn_...`, `ghp_...`,
  `AIza...`, `AKIA...`) before writing.

Optional flags:
- `--apperception data/apperception.jsonl`: cross-reference turn outcomes.
- `--include-thinking`: include `<think>...</think>` blocks if fine-tuning a
  reasoning model.

---

## 3. Set Up an Isolated Python Environment & Run QLoRA

Create a dedicated virtual environment with `uv` (avoids touching system
Python):

```bash
uv venv .venv-lora
source .venv-lora/bin/activate
uv pip install torch transformers peft trl bitsandbytes datasets accelerate
```

Validate your exported dataset without touching the GPU first:

```bash
python3 tools/train_local_lora.py \
  --dataset data/frontier_sft.jsonl \
  --dry-run
```

Run 4-bit NF4 QLoRA fine-tuning (defaults are tuned for RTX 5060 Ti 16 GB VRAM:
`bf16=True`, `r=16`, `alpha=32`, all linear layers, gradient checkpointing,
batch `1 x 8`, `max_seq_len=8192`):

```bash
python3 tools/train_local_lora.py \
  --base-model Qwen/Qwen2.5-Coder-14B-Instruct \
  --dataset data/frontier_sft.jsonl \
  --output-dir artifacts/qwen25-coder-14b-agd-lora
```

> **Note:** Temporarily stop `llama-server.service` while training so the RTX
> 5060 Ti's full 16 GB VRAM is free:
> `systemctl --user stop llama-server.service`

---

## 4. Convert Adapter to GGUF & Serve in `llama-server.service`

Convert the trained HuggingFace PEFT adapter into a `llama.cpp` LoRA GGUF:

```bash
python3 /path/to/llama.cpp/convert_lora_to_gguf.py \
  --base Qwen/Qwen2.5-Coder-14B-Instruct \
  --outfile ~/.local/share/models/agd-coder-lora.gguf \
  artifacts/qwen25-coder-14b-agd-lora
```

Add `--lora ~/.local/share/models/agd-coder-lora.gguf` (and optional scale
`--lora-scaled ~/.local/share/models/agd-coder-lora.gguf:1.0`) to `ExecStart`
in `~/.config/systemd/user/llama-server.service`, then reload & restart:

```bash
systemctl --user daemon-reload
systemctl --user restart llama-server.service
```

---

## 5. Recommended Base Coding GGUFs for 16 GB VRAM + 60 GiB DDR5

Current `Qwen3-14B-Q4_K_M.gguf` (8.4 GB) fits easily in VRAM, but even after
simplifying tool schemas its solo coding solve rate on `agd eval` is ~25%, so
we currently pair it as the `$0` router/Scout alongside a frontier Builder.
When upgrading the local base model on this hardware, two strong options stand
out:

1. **`Qwen2.5-Coder-14B-Instruct-Q4_K_M` (~9.0 GB)** — Fits 100% inside the RTX
   5060 Ti's 16 GB VRAM with generous room for 16k–32k KV cache, emits strict
   JSON tool calls without `<think>` latency overhead, and is an ideal base for
   fine-tuning on `agd` tool-calling traces.
2. **`Qwen3-Coder-30B-A3B-Instruct`** (30B MoE, 3B active parameters per token) —
   Higher coding accuracy than dense 14B while keeping fast per-token speed.
   - `UD-Q3_K_XL` (~13.5 GB) or `Q4_K_M` (~18.6 GB) runs cleanly by keeping
     attention & shared layers in the 16 GB VRAM and offloading routed MoE
     experts to the 9950X3D's 60 GiB DDR5 via `-ot ".ffn_.*_exps.=CPU"`.
3. **Unlock extra VRAM for longer context / larger quants:**
   Add `--cache-type-k q8_0 --cache-type-v q8_0` to `llama-server.service` to
   halve KV-cache memory overhead with negligible accuracy impact.
