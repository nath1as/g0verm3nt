#!/usr/bin/env python3
"""Phase-2 native @L compact-edit LoRA trainer (public OSS dataset only).

Trains a small LoRA adapter on an open-weights coding model so it emits `@L<start>-L<end>`
compact `old_string` references natively without needing verbose quoting.
Includes a lightweight cosine-dispersion regularizer callback across LoRA B projections
to reduce adapter collapse on repetitive tool-call templates.

Supports `--dry-run` on CPU/laptops with zero GPU or heavy ML dependencies installed.
"""

from __future__ import annotations

import argparse
import json
import math
import sys
from pathlib import Path


def validate_dataset(dataset_path: Path) -> dict:
    if not dataset_path.is_file():
        raise FileNotFoundError(f"dataset not found: {dataset_path}")
    total = 0
    verified = 0
    verbose_chars = 0
    compact_chars = 0
    with dataset_path.open("r", encoding="utf-8") as fh:
        for line_no, line in enumerate(fh, start=1):
            line = line.strip()
            if not line:
                continue
            row = json.loads(line)
            msgs = row.get("messages") or []
            if len(msgs) < 3:
                raise ValueError(f"line {line_no}: expected >= 3 messages")
            tcs = msgs[-1].get("tool_calls") or []
            meta = row.get("meta") or {}
            if tcs:
                args = json.loads(tcs[0]["function"]["arguments"])
                old_s = args.get("old_string", "")
                if not old_s.startswith("@L"):
                    raise ValueError(f"line {line_no}: old_string does not use @L format: {old_s!r}")
                verbose_chars += int(meta.get("verbose_chars", len(old_s)))
                compact_chars += int(meta.get("compact_chars", len(old_s)))
            else:
                content = msgs[-1].get("content") or ""
                if "```plan" not in content:
                    raise ValueError(f"line {line_no}: assistant turn missing tool_calls and ```plan block")
                verbose_chars += int(meta.get("verbose_chars", len(content)))
                compact_chars += int(meta.get("compact_chars", len(content)))
            if meta.get("verified_rehydration"):
                verified += 1
            total += 1
    saved = verbose_chars - compact_chars
    pct = (saved / verbose_chars * 100.0) if verbose_chars else 0.0
    return {
        "examples": total,
        "verified_rehydration": verified,
        "verbose_chars": verbose_chars,
        "compact_chars": compact_chars,
        "savings_pct": round(pct, 2),
    }


def cosine_dispersion_penalty(rows: list[list[float]]) -> float:
    """Mean off-diagonal squared cosine similarity (lower => better adapter dispersion)."""
    n = len(rows)
    if n < 2:
        return 0.0
    norms = [math.sqrt(sum(x * x for x in r)) for r in rows]
    total = 0.0
    pairs = 0
    for i in range(n):
        for j in range(i + 1, n):
            denom = norms[i] * norms[j]
            if denom > 1e-8:
                dot = sum(a * b for a, b in zip(rows[i], rows[j]))
                c = dot / denom
                total += c * c
                pairs += 1
    return total / pairs if pairs else 0.0


def run_training(args: argparse.Namespace, stats: dict) -> int:
    try:
        import torch
        from peft import LoraConfig, get_peft_model
        from transformers import AutoModelForCausalLM, AutoTokenizer
    except ImportError as exc:
        print(
            f"error: training dependencies missing ({exc}). "
            "Install torch, transformers, peft, or pass --dry-run to validate config/data.",
            file=sys.stderr,
        )
        return 1

    print(
        f"starting LoRA run: model={args.base_model} r={args.lora_r} alpha={args.lora_alpha} "
        f"epochs={args.epochs} examples={stats['examples']} out={args.output_dir}"
    )
    tokenizer = AutoTokenizer.from_pretrained(args.base_model)
    model = AutoModelForCausalLM.from_pretrained(
        args.base_model,
        torch_dtype=torch.bfloat16 if torch.cuda.is_available() else torch.float32,
        device_map="auto" if torch.cuda.is_available() else None,
    )
    peft_cfg = LoraConfig(
        r=args.lora_r,
        lora_alpha=args.lora_alpha,
        lora_dropout=args.lora_dropout,
        target_modules=["q_proj", "k_proj", "v_proj", "o_proj"],
        task_type="CAUSAL_LM",
    )
    model = get_peft_model(model, peft_cfg)
    model.train()

    rows = []
    with args.dataset.open("r", encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if line:
                rows.append(json.loads(line))

    optimizer = torch.optim.AdamW(model.parameters(), lr=args.lr)
    args.output_dir.mkdir(parents=True, exist_ok=True)
    for epoch in range(args.epochs):
        total_loss = 0.0
        for row in rows:
            text = tokenizer.apply_chat_template(
                row["messages"], tools=row.get("tools"), tokenize=False
            )
            enc = tokenizer(
                text, return_tensors="pt", truncation=True, max_length=args.max_seq_len
            )
            enc = {k: v.to(model.device) for k, v in enc.items()}
            out = model(**enc, labels=enc["input_ids"])
            loss = out.loss
            # Periodic lightweight dispersion check across trainable LoRA-B slices.
            if args.dispersion_weight > 0.0:
                b_vecs = []
                for name, param in model.named_parameters():
                    if param.requires_grad and "lora_B" in name and param.ndim == 2:
                        b_vecs.append(param.mean(dim=0))
                if len(b_vecs) >= 2:
                    mat = torch.stack(b_vecs)
                    normed = torch.nn.functional.normalize(mat, dim=-1)
                    gram = normed @ normed.T
                    off_diag = gram - torch.eye(gram.size(0), device=gram.device)
                    loss = loss + args.dispersion_weight * (off_diag.pow(2).mean())
            optimizer.zero_grad()
            loss.backward()
            optimizer.step()
            total_loss += float(loss.detach().cpu())
        avg = total_loss / max(len(rows), 1)
        print(f"epoch {epoch + 1}/{args.epochs} avg_loss={avg:.4f}")

    model.save_pretrained(args.output_dir)
    tokenizer.save_pretrained(args.output_dir)
    print(f"saved LoRA adapter to {args.output_dir}")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="Train native @L compact-edit LoRA adapter.")
    ap.add_argument("--dataset", type=Path, required=True, help="JSONL from build_dataset.py.")
    ap.add_argument("--base-model", type=str, default="Qwen/Qwen2.5-Coder-7B-Instruct")
    ap.add_argument("--output-dir", type=Path, default=Path("./eval/compact_edit_lora_out"))
    ap.add_argument("--lora-r", type=int, default=16)
    ap.add_argument("--lora-alpha", type=int, default=32)
    ap.add_argument("--lora-dropout", type=float, default=0.05)
    ap.add_argument("--lr", type=float, default=2e-4)
    ap.add_argument("--epochs", type=int, default=3)
    ap.add_argument("--max-seq-len", type=int, default=4096)
    ap.add_argument("--dispersion-weight", type=float, default=0.01)
    ap.add_argument("--dry-run", action="store_true", help="Validate dataset and print run plan only.")
    args = ap.parse_args()

    stats = validate_dataset(args.dataset)
    if args.dry_run:
        sample_disp = cosine_dispersion_penalty([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]])
        plan = {
            "mode": "dry_run",
            "base_model": args.base_model,
            "lora": {
                "r": args.lora_r,
                "alpha": args.lora_alpha,
                "dropout": args.lora_dropout,
                "lr": args.lr,
                "epochs": args.epochs,
                "dispersion_weight": args.dispersion_weight,
            },
            "dataset_stats": stats,
            "dispersion_sanity_ortho": round(sample_disp, 6),
        }
        print(json.dumps(plan, indent=2))
        return 0

    return run_training(args, stats)


if __name__ == "__main__":
    raise SystemExit(main())
