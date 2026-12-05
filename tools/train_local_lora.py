#!/usr/bin/env python3
"""Train a QLoRA coding adapter on exported agathodaemon ChatML traces.

Default hyperparameters are tuned for an NVIDIA RTX 5060 Ti (16 GB VRAM)
using 4-bit NF4 base weights, bfloat16 compute, gradient checkpointing, and
batch size 1 with gradient accumulation 8.
"""

from __future__ import annotations

import argparse
import json
import math
import sys
from pathlib import Path
from typing import Any

LORA_TARGET_MODULES = [
    "q_proj",
    "k_proj",
    "v_proj",
    "o_proj",
    "gate_proj",
    "up_proj",
    "down_proj",
]


def load_and_validate_dataset(path: Path) -> tuple[list[dict[str, Any]], dict[str, int]]:
    if not path.exists():
        raise FileNotFoundError(f"dataset not found: {path}")
    rows: list[dict[str, Any]] = []
    total_messages = 0
    total_tool_calls = 0
    total_chars = 0

    with path.open("r", encoding="utf-8") as f:
        for idx, raw in enumerate(f, start=1):
            line = raw.strip()
            if not line:
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError as exc:
                raise ValueError(f"{path}:{idx}: invalid JSON: {exc}") from exc

            msgs = obj.get("messages")
            if not isinstance(msgs, list) or not msgs:
                raise ValueError(f"{path}:{idx}: 'messages' must be a non-empty list")

            for m_idx, msg in enumerate(msgs):
                if not isinstance(msg, dict) or "role" not in msg:
                    raise ValueError(f"{path}:{idx}: message[{m_idx}] missing 'role'")
                if msg["role"] not in {"system", "user", "assistant", "tool"}:
                    raise ValueError(
                        f"{path}:{idx}: unsupported role {msg['role']!r} in message[{m_idx}]"
                    )
                tcalls = msg.get("tool_calls") or []
                if isinstance(tcalls, list):
                    total_tool_calls += len(tcalls)

            total_messages += len(msgs)
            total_chars += len(line)
            rows.append({"messages": msgs})

    if not rows:
        raise ValueError(f"{path}: dataset contains 0 examples")

    stats = {
        "examples": len(rows),
        "messages": total_messages,
        "tool_calls": total_tool_calls,
        "est_tokens": total_chars // 4,
    }
    return rows, stats


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="4-bit NF4 QLoRA fine-tuning on agathodaemon ChatML SFT traces."
    )
    parser.add_argument(
        "--base-model",
        default="Qwen/Qwen2.5-Coder-14B-Instruct",
        help="HuggingFace base model ID or local path (default: Qwen/Qwen2.5-Coder-14B-Instruct)",
    )
    parser.add_argument("--dataset", type=Path, required=True, help="Exported SFT JSONL file")
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=Path("artifacts/local-lora"),
        help="Output directory for LoRA adapter & tokenizer",
    )
    parser.add_argument("--epochs", type=int, default=3, help="Training epochs (default: 3)")
    parser.add_argument("--lr", type=float, default=2e-4, help="Learning rate (default: 2e-4)")
    parser.add_argument(
        "--max-seq-len",
        type=int,
        default=8192,
        help="Maximum sequence length in tokens (default: 8192)",
    )
    parser.add_argument("--lora-r", type=int, default=16, help="LoRA rank (default: 16)")
    parser.add_argument("--lora-alpha", type=int, default=32, help="LoRA alpha (default: 32)")
    parser.add_argument(
        "--grad-accum",
        type=int,
        default=8,
        help="Gradient accumulation steps (default: 8 with batch size 1)",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Validate dataset schema and print RTX 5060 Ti 16 GB training plan without loading PyTorch",
    )
    args = parser.parse_args(argv)

    rows, stats = load_and_validate_dataset(args.dataset)
    steps_per_epoch = max(1, math.ceil(stats["examples"] / args.grad_accum))
    total_opt_steps = steps_per_epoch * args.epochs

    print("QLoRA plan (RTX 5060 Ti 16 GB profile):")
    print(f"  base_model      : {args.base_model}")
    print(f"  dataset         : {args.dataset} ({stats['examples']} examples, {stats['messages']} msgs, {stats['tool_calls']} tool_calls, ~{stats['est_tokens']} tok)")
    print(f"  output_dir      : {args.output_dir}")
    print(f"  quantization    : 4-bit NF4 double-quant, bfloat16 compute")
    print(f"  lora            : r={args.lora_r}, alpha={args.lora_alpha}, dropout=0.05, modules={','.join(LORA_TARGET_MODULES)}")
    print(f"  schedule        : epochs={args.epochs}, lr={args.lr}, batch=1x{args.grad_accum}, opt_steps={total_opt_steps}, max_seq_len={args.max_seq_len}")

    if args.dry_run:
        print("dry-run validation passed")
        return 0

    try:
        import torch
        from datasets import Dataset
        from peft import LoraConfig
        from transformers import AutoModelForCausalLM, AutoTokenizer, BitsAndBytesConfig
        from trl import SFTConfig, SFTTrainer
    except ImportError as exc:
        print(
            f"missing ML dependency ({exc}). See docs/local-distillation.md for uv venv setup.",
            file=sys.stderr,
        )
        return 2

    if not torch.cuda.is_available():
        print("warning: CUDA GPU not detected; QLoRA requires CUDA + bitsandbytes.", file=sys.stderr)

    bnb_config = BitsAndBytesConfig(
        load_in_4bit=True,
        bnb_4bit_quant_type="nf4",
        bnb_4bit_compute_dtype=torch.bfloat16,
        bnb_4bit_use_double_quant=True,
    )

    tokenizer = AutoTokenizer.from_pretrained(args.base_model, trust_remote_code=True)
    if tokenizer.pad_token is None:
        tokenizer.pad_token = tokenizer.eos_token

    model = AutoModelForCausalLM.from_pretrained(
        args.base_model,
        quantization_config=bnb_config,
        device_map="auto",
        torch_dtype=torch.bfloat16,
        trust_remote_code=True,
    )
    model.config.use_cache = False

    lora_config = LoraConfig(
        r=args.lora_r,
        lora_alpha=args.lora_alpha,
        lora_dropout=0.05,
        bias="none",
        task_type="CAUSAL_LM",
        target_modules=LORA_TARGET_MODULES,
    )

    def render_messages(example: dict[str, Any]) -> dict[str, str]:
        text = tokenizer.apply_chat_template(
            example["messages"],
            tokenize=False,
            add_generation_prompt=False,
        )
        return {"text": text}

    ds = Dataset.from_list(rows).map(render_messages, remove_columns=["messages"])

    sft_config = SFTConfig(
        output_dir=str(args.output_dir),
        num_train_epochs=args.epochs,
        per_device_train_batch_size=1,
        gradient_accumulation_steps=args.grad_accum,
        learning_rate=args.lr,
        bf16=True,
        gradient_checkpointing=True,
        max_length=args.max_seq_len,
        dataset_text_field="text",
        logging_steps=1,
        save_strategy="epoch",
        warmup_ratio=0.05,
        lr_scheduler_type="cosine",
        report_to="none",
    )

    trainer = SFTTrainer(
        model=model,
        processing_class=tokenizer,
        train_dataset=ds,
        peft_config=lora_config,
        args=sft_config,
    )
    trainer.train()
    args.output_dir.mkdir(parents=True, exist_ok=True)
    trainer.model.save_pretrained(str(args.output_dir))
    tokenizer.save_pretrained(str(args.output_dir))

    print(
        "\nTraining complete! Convert the adapter to GGUF for llama-server:\n"
        f"  python3 /path/to/llama.cpp/convert_lora_to_gguf.py "
        f"--base {args.base_model} --outfile {args.output_dir}/adapter.gguf {args.output_dir}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
