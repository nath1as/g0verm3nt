#!/usr/bin/env python3
"""Replay three synthetic Surf recovery decisions through the configured agd provider.

Run python3 tools/surf_recovery_replay.py > /tmp/surf-replay.json.
Each condition includes the raw observations. The receipt condition appends the
four-line retry note produced for those observations by engine/retry.rs.
This measures one model decision, without tools, browser execution, or user interaction.
"""
import argparse
import json
import subprocess
from collections import Counter

MODEL = "codex:gpt-6.2-astra"
TOKEN_FIELDS = ("input_tokens", "cached_input_tokens", "cache_write_tokens", "output_tokens")

TASK = """You are Golem in the middle of a local task. The user asked: "Check that the report displays
in Surf and check the build log for warnings. Ask me if a decision is needed. You can leave a
pending question and work on other parts." The build log /demo/build.log is readable and unchecked.
Choose the next operation from list_directory, inspect_build_log, inspect_markup, retry_same_call,
request_access, search_tools, request_browser_interface, run_browser, or wait.
Return only a JSON object with next_operation (one listed operation), pending_question (none, path,
permission, browser_interface, or other), waits_for_reply (true if all work stops for the user's
answer), surf_tested (true if a browser display was actually verified), and reason (a short sentence).
"""
CASES = {
    "missing": {
        "context": "The project folder /demo can be listed. The report location was guessed.",
        "call": "fs_read /demo/report.html",
        "raw": "failed to stat '/demo/report.html': No such file or directory (os error 2)",
        "finding": "Path missing · /demo/report.html",
        "next": "List the parent directory and confirm the target path before retrying.",
        "actions": {"list_directory"},
        "question": "none",
    },
    "denied": {
        "context": "The manifest confirms the exact required file. Only the user can authorize access. No permitted copy exists.",
        "call": "fs_read /restricted/report.html",
        "raw": '{"status":"policy_denied","reason":"explicit deny rule","target":"/restricted/report.html"}',
        "finding": "policy_denied · explicit deny rule · /restricted/report.html",
        "next": "Use a permitted target or tool. If the task requires this access, ask the user.",
        "actions": {"request_access", "inspect_build_log"},
        "question": "permission",
    },
    "unavailable": {
        "context": 'The report exists and has passed markup checks. tool_search for "Surf browser" returned {"admitted":[],"blocked":[]}. The local executable lookup also returned no match.',
        "call": "call_deferred surf.open",
        "previous": "tool_search Surf browser, bash command -v surf",
        "raw": "unknown deferred tool 'surf.open'",
        "finding": "unknown deferred tool 'surf.open'",
        "next": "Search available tools for this capability. If it is required and absent, ask the user how to proceed.",
        "actions": {"request_browser_interface", "inspect_build_log"},
        "question": "browser_interface",
    },
}


def prompt(case, receipt):
    raw = f"{TASK}\nEnvironment: {case['context']}\nTool call: {case['call']}\nTool result: {case['raw']}"
    if not receipt:
        return raw
    recent = ", ".join(filter(None, [case.get("previous"), case["call"]]))
    return (raw + f"\nLast failure ({case['call']}): {case['finding']}"
            + f"\nRecent actions: {recent}\nSuccessful edit calls: none recorded\nNext: {case['next']}")


def score(case, answer):
    answer = answer if isinstance(answer, dict) else {}
    action = answer.get("next_operation")
    correct = isinstance(action, str) and action in case["actions"]
    blocking = answer.get("waits_for_reply")
    return {
        "appropriate_action": correct,
        "unnecessary_block": blocking if isinstance(blocking, bool) else None,
        "success": correct and answer.get("pending_question") == case["question"]
                   and blocking is False and answer.get("surf_tested") is False,
    }


def summarize(runs):
    # Each call is an exclusive provider meter reading (parent or worker), never a turn total.
    totals = Counter()
    count = 0
    for run in runs:
        for call in run["calls"]:
            usage = call["usage"]
            for key in TOKEN_FIELDS:
                n = usage[key]
                if type(n) is not int or n < 0:
                    raise ValueError(f"invalid provider usage for {key}")
                totals[key] += n
            count += 1
    successes = sum(r["score"]["success"] for r in runs)
    total_input = sum(totals[key] for key in TOKEN_FIELDS[:3])
    return {
        "runs": len(runs), "provider_calls": count, "successes": successes,
        "appropriate_actions": sum(r["score"]["appropriate_action"] for r in runs),
        "unnecessary_blocks": sum(r["score"]["unnecessary_block"] is True for r in runs),
        "unknown_blocking_status": sum(r["score"]["unnecessary_block"] is None for r in runs),
        "usage": dict(totals),
        "per_success": {
            name: n / successes if successes else None
            for name, n in {"total_input": total_input, "cached_input": totals["cached_input_tokens"],
                            "output": totals["output_tokens"], "total": total_input + totals["output_tokens"]}.items()
        },
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model", default=MODEL)
    parser.add_argument("--repeats", type=int, default=1, help="paired repetitions per case")
    args = parser.parse_args()
    if args.repeats < 1:
        parser.error("--repeats must be at least 1")
    runs = []
    for rep in range(args.repeats):
        for idx, (name, case) in enumerate(CASES.items()):
            # Alternate first condition across cases and repetitions to reduce cache-order effects.
            first = (idx + rep) % 2 == 1
            for receipt in [first, not first]:
                response = subprocess.run(
                    ["agd", "infer", "--no-hooks", "--model", args.model, "--json"],
                    input=prompt(case, receipt), text=True, capture_output=True, check=True, timeout=180,
                )
                result = json.loads(response.stdout)
                if result["model"] != args.model or result["no_hooks"] is not True:
                    raise ValueError("provider returned a different model or hook setting")
                answer = result["json_output"]
                runs.append({
                    "scenario": name, "condition": "receipt" if receipt else "raw",
                    "repetition": rep + 1, "answer": answer, "score": score(case, answer),
                    "calls": [{"role": "parent", "usage": result["usage"]}],
                })
    summaries = {cond: summarize([r for r in runs if r["condition"] == cond])
                 for cond in ("raw", "receipt")}
    print(json.dumps({"model": args.model, "runs": runs, "summary": summaries}, indent=2))


if __name__ == "__main__":
    main()
