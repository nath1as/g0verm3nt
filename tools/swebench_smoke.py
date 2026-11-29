"""Controller-only SWE-bench qualification. Never mount these inputs in a worker.

Preparation is offline; execution requires already provisioned, pinned local images.
The official parser and grading rules remain unchanged. Only container creation
and empty-patch application are adapted, explicitly recorded in the manifest.
"""

import argparse
import hashlib
from importlib.metadata import distributions
import json
import multiprocessing
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

EVALUATOR_COMMIT = "726c5461e2ef52d83cf1ea2107870a8bb3328d57"
COHORT_HASH = "d15a54fbfe492fb6c51adbe35327e950a1652d8902c3a2d3d6291bfb8359d4bf"
PARQUET_HASH = "a45b1fe4e2f0c8390b2b2938ac83e92ed5979000856808f3679c07812e9e6dcd"
TIMEOUT = 1800


def digest(data):
    return hashlib.sha256(data).hexdigest()


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def save(path, value):
    # Refuse overwrite/replay, including a previous partial or failed run.
    with path.open("x") as out:
        out.write(canonical(value) + "\n")


def check_environment(vendor, rows):
    if sys.version_info[:2] != (3, 12) or sys.platform != "linux":
        raise ValueError("execution requires the pinned Linux Python 3.12 environment")
    installed = {re.sub(r"[-_.]+", "-", dist.metadata["Name"]).lower(): dist.version
                 for dist in distributions()}
    for line in Path(__file__).with_name("swebench-requirements.lock").read_text().splitlines():
        if not line or line.lstrip().startswith("#"):
            continue
        name, version = line.split("==")
        if installed.get(name.lower()) != version:
            raise ValueError(f"dependency lock mismatch: {name}")
    sys.path.insert(0, str(vendor))
    from swebench.harness import run_evaluation
    from swebench.harness.test_spec.test_spec import make_test_spec
    if not callable(run_evaluation.run_instance):
        raise ValueError("official evaluator entrypoint unavailable")
    for row in rows:
        spec = make_test_spec(row, namespace="swebench", arch="x86_64")
        if not spec.FAIL_TO_PASS or not spec.eval_script:
            raise ValueError("official smoke specification is incomplete")


def smoke_rows(cohort, rows):
    payload = {key: value for key, value in cohort.items() if key != "fingerprint"}
    if (cohort.get("fingerprint") != COHORT_HASH
            or digest(canonical(payload).encode()) != COHORT_HASH
            or cohort.get("parquetSha256") != PARQUET_HASH):
        raise ValueError("cohort provenance mismatch")
    selected = [task for task in cohort["selected"] if task["phase"] == "smoke"]
    if len(selected) != 2 or len({task["instanceId"] for task in selected}) != 2:
        raise ValueError("exactly two frozen smoke tasks required")
    result = []
    for task in selected:
        matches = [row for row in rows if row["instance_id"] == task["instanceId"]]
        if len(matches) != 1:
            raise ValueError("missing or duplicate smoke row")
        row = matches[0]
        if (row["base_commit"] != task["baseCommit"] or row["repo"] != task["repo"]
                or digest(canonical(row["problem_statement"]).encode()) != task["problemFingerprint"]):
            raise ValueError("smoke row identity mismatch")
        result.append(row)
    return result


def qualify(report, instance_id, control, statuses, fail_to_pass, pass_to_pass):
    """Missing tests or infrastructure failures cannot qualify as base failures."""
    if control not in ("base", "gold"):
        raise ValueError("unknown control")
    if set(report) != {instance_id}:
        raise ValueError("report identity mismatch")
    result = report[instance_id]
    if result.get("patch_successfully_applied") is not True:
        raise ValueError("patch or test execution failed")
    if not fail_to_pass or not all(
        statuses.get(test) in ("PASSED", "FAILED", "ERROR")
        for test in [*fail_to_pass, *pass_to_pass]
    ):
        raise ValueError("required tests were not observed")
    if not all(statuses[test] == "PASSED" for test in pass_to_pass):
        raise ValueError("base regression tests failed")
    expected = control == "gold"
    if result.get("resolved") is not expected:
        raise ValueError("unexpected official resolution")
    if expected and not all(statuses[test] == "PASSED" for test in fail_to_pass):
        raise ValueError("gold did not repair every target test")
    if not expected and not any(statuses[test] in ("FAILED", "ERROR") for test in fail_to_pass):
        raise ValueError("base control has no observed target failure")
    return {"qualified": True, "resolved": expected,
            "observedTargetTests": len(fail_to_pass), "observedRegressionTests": len(pass_to_pass)}


def grade_agent_report(report, instance_id, statuses, fail_to_pass, pass_to_pass):
    """Grade an agd agent run without asserting resolution."""
    if set(report) != {instance_id}:
        raise ValueError("report identity mismatch")
    result = report[instance_id]
    if not isinstance(result, dict):
        raise ValueError("invalid report entry")
    patch_applied = result.get("patch_successfully_applied") is True
    resolved = patch_applied and (result.get("resolved") is True)
    target_passed = sum(1 for test in fail_to_pass if statuses.get(test) == "PASSED")
    regression_passed = sum(1 for test in pass_to_pass if statuses.get(test) == "PASSED")
    return {
        "completed": True,
        "patchApplied": patch_applied,
        "resolved": resolved,
        "targetPassed": target_passed,
        "targetTotal": len(fail_to_pass),
        "regressionPassed": regression_passed,
        "regressionTotal": len(pass_to_pass),
    }


def default_binary_path(name):
    """Resolve `<repo_root>/target/release/<name>`, falling back to PATH."""
    release_bin = Path(__file__).resolve().parent.parent / "target" / "release" / name
    if release_bin.exists():
        return release_bin
    found = shutil.which(name)
    return Path(found) if found else release_bin


def build_agent_prompt(row):
    """Construct an uncontaminated repository repair prompt from a task row."""
    repo = row.get("repo")
    instance_id = row.get("instance_id")
    problem_statement = row.get("problem_statement")
    if not isinstance(repo, str) or not repo.strip():
        raise ValueError("task row missing repo")
    if not isinstance(instance_id, str) or not instance_id.strip():
        raise ValueError("task row missing instance_id")
    if not isinstance(problem_statement, str) or not problem_statement.strip():
        raise ValueError("task row missing problem_statement")

    prompt = (
        f"You are working in a clean git checkout of `{repo.strip()}` "
        f"(task `{instance_id.strip()}`).\n\n"
        "Investigate and fix the issue described below by modifying the repository files "
        "directly in the current workspace. Run relevant tests to verify your fix, and do not "
        "commit or leave temporary untracked artifacts behind.\n\n"
        "## Problem Statement\n\n"
        f"{problem_statement.strip()}\n"
    )

    for forbidden_key in ("patch", "test_patch"):
        forbidden_val = row.get(forbidden_key)
        if isinstance(forbidden_val, str) and forbidden_val.strip():
            if forbidden_val.strip() in prompt:
                raise AssertionError(f"anti-contamination check failed: {forbidden_key} present in prompt")
    fail_to_pass = row.get("FAIL_TO_PASS")
    if isinstance(fail_to_pass, str) and fail_to_pass.strip():
        if fail_to_pass.strip() in prompt and fail_to_pass.strip() not in problem_statement:
            raise AssertionError("anti-contamination check failed: FAIL_TO_PASS present in prompt")
    elif isinstance(fail_to_pass, (list, tuple)):
        for test_name in fail_to_pass:
            if (
                isinstance(test_name, str)
                and test_name.strip()
                and test_name.strip() in prompt
                and test_name.strip() not in problem_statement
            ):
                raise AssertionError("anti-contamination check failed: FAIL_TO_PASS test present in prompt")
    return prompt


def extract_testbed_from_image(image_id, base_commit, dest_worktree):
    """Copy `/testbed/.` from a stopped local container into an isolated 0700 host directory."""
    import docker

    dest_worktree = Path(dest_worktree)
    dest_worktree.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(dest_worktree, 0o700)
    if any(dest_worktree.iterdir()):
        raise ValueError("destination worktree must be empty")

    client = docker.from_env(timeout=60)
    container = client.containers.create(
        image=image_id,
        command=["/bin/true"],
        network_disabled=True,
        cap_drop=["ALL"],
        security_opt=["no-new-privileges:true"],
        platform="linux/amd64",
    )
    try:
        subprocess.run(
            ["docker", "cp", f"{container.id}:/testbed/.", str(dest_worktree)],
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
    finally:
        container.remove(force=True)

    os.chmod(dest_worktree, 0o700)
    head = subprocess.check_output(
        ["git", "-C", str(dest_worktree), "rev-parse", "HEAD"], text=True
    ).strip()
    status = subprocess.check_output(
        ["git", "-C", str(dest_worktree), "status", "--porcelain"], text=True
    ).strip()
    if head != base_commit or status:
        raise ValueError("extracted testbed must be clean at the frozen base commit")


def _status_is_idle(status):
    if "continuum_idle" in status:
        return bool(status["continuum_idle"])
    return bool(status.get("idle", False))


def _query_agd_status(agd_bin, sock):
    proc = subprocess.run(
        [str(agd_bin), "status", "--json", "--socket", str(sock)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    if proc.returncode != 0:
        return None
    return json.loads(proc.stdout)


def drive_agd_on_worktree(
    row,
    worktree_dir,
    runtime_dir,
    agd_bin,
    daemon_bin,
    model=None,
    timeout_sec=900,
    poll_interval=0.5,
):
    """Boot an isolated agathodaemond against `worktree_dir`, send task prompt, and collect diff."""
    worktree_dir = Path(worktree_dir)
    runtime_dir = Path(runtime_dir)
    runtime_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(runtime_dir, 0o700)

    sock = runtime_dir / "daemon.sock"
    store_dir = runtime_dir / "store"
    store_dir.mkdir(mode=0o700, parents=True, exist_ok=True)

    env = os.environ.copy()
    if model:
        env["AGD_MODEL"] = model

    prompt = build_agent_prompt(row)
    daemon_log_path = runtime_dir / "daemon.log"
    daemon_cmd = [
        str(daemon_bin),
        "--socket",
        str(sock),
        "--store",
        str(store_dir),
        "--workspace",
        str(worktree_dir),
    ]
    with daemon_log_path.open("w") as log_file:
        daemon_proc = subprocess.Popen(
            daemon_cmd,
            env=env,
            stdout=log_file,
            stderr=subprocess.STDOUT,
            text=True,
        )

    try:
        ready_deadline = time.monotonic() + 10.0
        while True:
            if daemon_proc.poll() is not None:
                raise RuntimeError(
                    f"agathodaemond exited before becoming ready (code {daemon_proc.returncode})"
                )
            try:
                status = _query_agd_status(agd_bin, sock)
            except (subprocess.SubprocessError, json.JSONDecodeError, OSError):
                status = None
            if isinstance(status, dict):
                break
            if time.monotonic() >= ready_deadline:
                raise TimeoutError("agathodaemond did not respond to `agd status --json` within 10s")
            time.sleep(min(poll_interval, 0.2))

        started = time.monotonic()
        send_timeout = max(5.0, min(30.0, float(timeout_sec)))
        subprocess.run(
            [str(agd_bin), "send", "--source", "swebench", "--socket", str(sock), prompt],
            check=True,
            capture_output=True,
            text=True,
            timeout=send_timeout,
        )

        deadline = started + timeout_sec
        final_status = None
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"agd did not finish within {timeout_sec}s")
            time.sleep(min(poll_interval, remaining))
            if daemon_proc.poll() is not None:
                raise RuntimeError(
                    f"agathodaemond exited unexpectedly during run (code {daemon_proc.returncode})"
                )
            try:
                current = _query_agd_status(agd_bin, sock)
            except (subprocess.SubprocessError, json.JSONDecodeError, OSError):
                current = None
            if not isinstance(current, dict):
                continue
            final_status = current
            if (
                _status_is_idle(current)
                and current.get("queued_follow_ups", 0) == 0
                and current.get("queued_steers", 0) == 0
                and current.get("active_workers", 0) == 0
            ):
                break

        elapsed = time.monotonic() - started
        subprocess.run(
            ["git", "-C", str(worktree_dir), "add", "-N", "."],
            check=True,
            capture_output=True,
            text=True,
        )
        patch_str = subprocess.check_output(
            ["git", "-C", str(worktree_dir), "diff", "--binary", "HEAD"],
            text=True,
        )
        return {
            "patch": patch_str,
            "wallTimeSeconds": elapsed,
            "status": final_status,
        }
    finally:
        if daemon_proc.poll() is None:
            try:
                subprocess.run(
                    [str(agd_bin), "shutdown", "--socket", str(sock)],
                    capture_output=True,
                    text=True,
                    timeout=2,
                )
            except (subprocess.SubprocessError, OSError):
                pass
            try:
                daemon_proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                daemon_proc.terminate()
                try:
                    daemon_proc.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    daemon_proc.kill()
                    daemon_proc.wait()


def _aggregate_bench_architecture(scenarios, arch_key):
    metrics = []
    for scenario in scenarios:
        for entry in scenario.get("metrics", []):
            if entry.get("architecture") == arch_key:
                metrics.append(entry)
    if not metrics:
        return None
    total_billed = sum(float(m.get("total_billed_usd", 0.0)) for m in metrics)
    raw_tokens = sum(int(m.get("raw_input_tokens", 0)) for m in metrics)
    cached_tokens = sum(int(m.get("cached_input_tokens", 0)) for m in metrics)
    write_tokens = sum(int(m.get("cache_write_tokens", 0)) for m in metrics)
    output_tokens = sum(int(m.get("output_tokens", 0)) for m in metrics)
    prompt_tokens = raw_tokens + cached_tokens + write_tokens
    if prompt_tokens > 0:
        overall_hit_pct = (cached_tokens / prompt_tokens) * 100.0
    else:
        overall_hit_pct = (
            sum(float(m.get("overall_cache_hit_ratio", 0.0)) * 100.0 for m in metrics) / len(metrics)
        )
    solved_count = sum(1 for m in metrics if m.get("task_solved") is True)
    return {
        "architecture": arch_key,
        "scenarioCount": len(metrics),
        "totalBilledUsd": total_billed,
        "meanBilledUsd": total_billed / len(metrics),
        "overallCacheHitPct": overall_hit_pct,
        "rawInputTokens": raw_tokens,
        "cachedInputTokens": cached_tokens,
        "cacheWriteTokens": write_tokens,
        "outputTokens": output_tokens,
        "totalRebasesOrCompactions": sum(int(m.get("rebase_or_compaction_count", 0)) for m in metrics),
        "totalOverflows": sum(int(m.get("context_overflow_count", 0)) for m in metrics),
        "solveRate": solved_count / len(metrics),
    }


def compare_with_agd_bench(agent_runs, agd_bin):
    """Compare live `agd` agent telemetry against `agd bench --json` simulator predictions."""
    run_count = len(agent_runs)
    billed_values = []
    kv_values = []
    wall_values = []
    resolved_count = 0

    for run in agent_runs:
        status = run.get("status") if isinstance(run.get("status"), dict) else {}
        billed = status.get("total_billed_usd", run.get("total_billed_usd", 0.0))
        kv_pct = status.get("kv_cache_hit_pct", run.get("kv_cache_hit_pct", 0.0))
        wall = run.get("wallTimeSeconds", 0.0)
        billed_values.append(float(billed))
        kv_values.append(float(kv_pct))
        wall_values.append(float(wall))
        if run.get("resolved") is True:
            resolved_count += 1

    live_summary = {
        "runCount": run_count,
        "resolvedCount": resolved_count,
        "solveRate": (resolved_count / run_count) if run_count else 0.0,
        "meanBilledUsd": (sum(billed_values) / run_count) if run_count else 0.0,
        "totalBilledUsd": sum(billed_values),
        "meanKvCacheHitPct": (sum(kv_values) / run_count) if run_count else 0.0,
        "meanWallTimeSeconds": (sum(wall_values) / run_count) if run_count else 0.0,
    }

    agd_path = Path(agd_bin) if agd_bin is not None else None
    resolved_bin = None
    if agd_path is not None:
        if agd_path.exists():
            resolved_bin = agd_path
        else:
            on_path = shutil.which(str(agd_path))
            if on_path:
                resolved_bin = Path(on_path)

    bench_available = False
    bench_error = None
    simulator = None
    comparison = None

    if resolved_bin is not None:
        try:
            proc = subprocess.run(
                [str(resolved_bin), "bench", "--json"],
                capture_output=True,
                text=True,
                timeout=60,
            )
            if proc.returncode != 0:
                bench_error = proc.stderr.strip() or f"agd bench exited with code {proc.returncode}"
            else:
                report = json.loads(proc.stdout)
                scenarios = report.get("scenarios", [])
                cache_aware = _aggregate_bench_architecture(scenarios, "cache_aware_present")
                linear = _aggregate_bench_architecture(scenarios, "linear_transcript")
                naive = _aggregate_bench_architecture(scenarios, "naive_present")
                simulator = {
                    "scenarioCount": len(scenarios),
                    "cacheAwarePresent": cache_aware,
                    "linearTranscript": linear,
                    "naivePresent": naive,
                }
                bench_available = True
                if cache_aware and linear:
                    linear_total = linear["totalBilledUsd"]
                    savings_pct = (
                        ((linear_total - cache_aware["totalBilledUsd"]) / linear_total) * 100.0
                        if linear_total > 0
                        else 0.0
                    )
                    comparison = {
                        "simulatedCostSavingsPct": savings_pct,
                        "simulatedCacheHitDeltaPct": (
                            cache_aware["overallCacheHitPct"] - linear["overallCacheHitPct"]
                        ),
                        "liveVsCacheAwareCacheHitDeltaPct": (
                            live_summary["meanKvCacheHitPct"] - cache_aware["overallCacheHitPct"]
                        ),
                        "liveVsLinearCacheHitDeltaPct": (
                            live_summary["meanKvCacheHitPct"] - linear["overallCacheHitPct"]
                        ),
                        "liveVsCacheAwareMeanUsdDelta": (
                            live_summary["meanBilledUsd"] - cache_aware["meanBilledUsd"]
                        ),
                        "liveVsLinearMeanUsdDelta": (
                            live_summary["meanBilledUsd"] - linear["meanBilledUsd"]
                        ),
                    }
        except (subprocess.SubprocessError, json.JSONDecodeError, OSError) as err:
            bench_error = str(err)
    else:
        bench_error = f"agd binary not found: {agd_bin}"

    return {
        "live": live_summary,
        "benchAvailable": bench_available,
        "benchError": bench_error,
        "simulator": simulator,
        "comparison": comparison,
    }


def _make_container_builder(row, label, image_id):
    def create_container(test_spec, client, run_id, logger, *args):
        # Immutable local ID: no implicit pull, host mounts, credentials or socket.
        container = client.containers.create(
            image=image_id, name=test_spec.get_instance_container_name(run_id),
            command=["/bin/sh", "-c", "tail -f /dev/null"], detach=True,
            network_disabled=True, cap_drop=["ALL"],
            security_opt=["no-new-privileges:true"], pids_limit=512,
            mem_limit="8g", nano_cpus=2_000_000_000, platform="linux/amd64",
        )
        try:
            container.start()
            container.reload()
            host = container.attrs["HostConfig"]
            if (container.attrs.get("Mounts") or not container.attrs["Config"].get("NetworkDisabled")
                    or host.get("Privileged") or host.get("CapAdd")
                    or "ALL" not in host.get("CapDrop", [])
                    or "no-new-privileges:true" not in host.get("SecurityOpt", [])
                    or host.get("Memory") != 8 * 1024**3
                    or host.get("NanoCpus") != 2_000_000_000
                    or host.get("PidsLimit") != 512):
                raise ValueError("live container isolation policy mismatch")
            save(Path(f"{row['instance_id']}-{label}.container.json"), {
                "containerId": container.id, "imageId": container.attrs["Image"],
                "mounts": container.attrs["Mounts"], "hostConfig": host,
                "networkDisabled": container.attrs["Config"]["NetworkDisabled"],
            })
            head = container.exec_run(["git", "rev-parse", "HEAD"], workdir="/testbed")
            status = container.exec_run(["git", "status", "--porcelain"], workdir="/testbed")
            if (head.exit_code or head.output.decode().strip() != row["base_commit"]
                    or status.exit_code or status.output.strip()):
                raise ValueError("image repository must be clean at the frozen base commit")
            container.stop(timeout=5)
            return container
        except BaseException:
            container.remove(force=True)
            raise

    return create_container


def evaluate(row, control, image_id, run_id, output):
    # Executed in a separate process. Parent bounds the whole job, not just tests.
    started = time.monotonic()
    import docker
    from swebench.harness import run_evaluation as official
    from swebench.harness.grading import get_logs_eval
    from swebench.harness.test_spec.test_spec import make_test_spec

    os.chdir(output)
    client = docker.from_env(timeout=60)
    spec = make_test_spec(row, namespace="swebench", arch="x86_64")
    official.build_container = _make_container_builder(row, control, image_id)
    patch = row["patch"] if control == "gold" else ""
    if control == "base":
        # Direct run_instance bypasses the CLI's empty-prediction filtering.
        # Accept the zero-byte patch as a no-op without requiring a newer git
        # --allow-empty flag inside historical benchmark images. Tests still run.
        official.GIT_APPLY_CMDS = ["/bin/true"]
    prediction = {"instance_id": row["instance_id"], "model_name_or_path": control,
                  "model_patch": patch}
    result = official.run_instance(spec, prediction, False, False, client, run_id, TIMEOUT)
    if result.get("completed") is not True:
        raise RuntimeError("official evaluation did not complete; inspect private logs")
    log_dir = Path("logs/run_evaluation") / run_id / control / row["instance_id"]
    statuses, found = get_logs_eval(spec, log_dir / "test_output.txt")
    if not found:
        raise RuntimeError("official parser did not recognize test execution")
    report_path = log_dir / "report.json"
    summary = qualify(json.loads(report_path.read_text()), row["instance_id"], control,
                      statuses, spec.FAIL_TO_PASS, spec.PASS_TO_PASS)
    save(Path(f"{row['instance_id']}-{control}.json"), {
        **summary, "instanceId": row["instance_id"], "control": control,
        "imageId": image_id, "patchSha256": digest(patch.encode()),
        "reportSha256": digest(report_path.read_bytes()), "runId": run_id,
        "wallTimeSeconds": time.monotonic() - started, "completedAt": time.time(),
    })


def evaluate_agent(row, patch, image_id, run_id, output, agent_result):
    # Executed in a separate process. Evaluates an agd-generated patch inside an isolated container.
    started = time.monotonic()
    import docker
    from swebench.harness import run_evaluation as official
    from swebench.harness.grading import get_logs_eval
    from swebench.harness.test_spec.test_spec import make_test_spec

    os.chdir(output)
    client = docker.from_env(timeout=60)
    spec = make_test_spec(row, namespace="swebench", arch="x86_64")
    official.build_container = _make_container_builder(row, "agd", image_id)
    prediction = {
        "instance_id": row["instance_id"],
        "model_name_or_path": "agd",
        "model_patch": patch,
    }
    official.run_instance(spec, prediction, False, False, client, run_id, TIMEOUT)
    log_dir = Path("logs/run_evaluation") / run_id / "agd" / row["instance_id"]
    report_path = log_dir / "report.json"
    test_output_path = log_dir / "test_output.txt"
    if report_path.exists():
        report = json.loads(report_path.read_text())
        statuses, _found = (
            get_logs_eval(spec, test_output_path) if test_output_path.exists() else ({}, False)
        )
        report_sha = digest(report_path.read_bytes())
    else:
        report = {row["instance_id"]: {"patch_successfully_applied": False, "resolved": False}}
        statuses = {}
        report_sha = None
    summary = grade_agent_report(
        report, row["instance_id"], statuses, spec.FAIL_TO_PASS, spec.PASS_TO_PASS
    )
    save(Path(f"{row['instance_id']}-agd.json"), {
        **summary,
        "instanceId": row["instance_id"],
        "control": "agd",
        "imageId": image_id,
        "patchSha256": digest(patch.encode()),
        "patchBytes": len(patch.encode()),
        "reportSha256": report_sha,
        "runId": run_id,
        "agentWallTimeSeconds": agent_result["wallTimeSeconds"],
        "agentStatus": agent_result["status"],
        "wallTimeSeconds": time.monotonic() - started,
        "completedAt": time.time(),
    })


def _run_eval_subprocess(client, instance_id, run_id, target, args, failure_message):
    import docker

    process = multiprocessing.get_context("fork").Process(target=target, args=args)
    process.start()
    try:
        process.join(TIMEOUT)
        if process.is_alive() or process.exitcode != 0:
            raise RuntimeError(failure_message)
    finally:
        if process.is_alive():
            process.kill()
        process.join()
        # Exact name only; never prune unrelated user containers/images.
        name = f"sweb.eval.{instance_id.lower()}.{run_id}"
        try:
            client.containers.get(name).remove(force=True)
        except docker.errors.NotFound:
            pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cohort", type=Path, required=True)
    parser.add_argument("--parquet", type=Path, required=True)
    parser.add_argument("--vendor", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--images", type=Path, help="JSON map of smoke IDs to local sha256 image IDs")
    parser.add_argument("--execute", action="store_true")
    parser.add_argument("--check-evaluator", action="store_true", help="check locked imports/specifications without Docker")
    parser.add_argument("--mode", choices=("controls", "agd", "both"), default="controls")
    parser.add_argument("--agd-bin", type=Path, default=default_binary_path("agd"))
    parser.add_argument("--daemon-bin", type=Path, default=default_binary_path("agathodaemond"))
    parser.add_argument("--model", type=str, default=None, help="optional model alias passed via AGD_MODEL")
    parser.add_argument("--agent-timeout", type=int, default=900, help="max seconds per instance for agd to settle")
    args = parser.parse_args()
    vendor = args.vendor.resolve()
    revision = subprocess.check_output(["git", "-C", str(vendor), "rev-parse", "HEAD"], text=True).strip()
    dirty = subprocess.check_output(["git", "-C", str(vendor), "status", "--porcelain"], text=True)
    if revision != EVALUATOR_COMMIT or dirty.strip():
        raise ValueError("official evaluator checkout must match the clean pinned revision")
    if digest(args.parquet.read_bytes()) != PARQUET_HASH:
        raise ValueError("parquet provenance mismatch")
    import pyarrow.parquet as pq
    rows = smoke_rows(json.loads(args.cohort.read_text()), pq.read_table(args.parquet).to_pylist())
    if args.execute or args.check_evaluator:
        check_environment(vendor, rows)
    output = args.output.resolve()
    output.mkdir(mode=0o700, parents=True, exist_ok=False)
    image_map = json.loads(args.images.read_text()) if args.images else {}
    manifest = {
        "cohortFingerprint": COHORT_HASH, "parquetSha256": PARQUET_HASH,
        "evaluatorCommit": revision, "bridgeSha256": digest(Path(__file__).read_bytes()),
        "dependencyLockSha256": digest(Path(__file__).with_name("swebench-requirements.lock").read_bytes()),
        "platform": "linux/amd64", "maxJobs": 4, "jobTimeoutSeconds": TIMEOUT,
        "mode": args.mode, "agentTimeoutSeconds": args.agent_timeout, "model": args.model,
        "providerAttempts": 0, "launchReady": False, "images": image_map,
        "evaluatorImportChecked": args.execute or args.check_evaluator,
        "baseControl": "direct run_instance; empty patch accepted by /bin/true; unchanged official grading",
        "containerPolicy": "local image IDs only; no network or mounts; 8GiB RAM; 2 CPUs; 512 PIDs",
        "tasks": [{"instanceId": row["instance_id"], "baseCommit": row["base_commit"],
                   "upstreamImage": "swebench/sweb.eval.x86_64."
                   + row["instance_id"].lower().replace("__", "_1776_") + ":latest"}
                  for row in rows],
    }
    save(output / "manifest.json", manifest)
    if not args.execute:
        if args.mode == "controls":
            print("Prepared two smoke tasks, four control jobs; no containers or model calls.")
        else:
            print(f"Prepared two smoke tasks for mode={args.mode}; no containers or model calls.")
        return
    if set(image_map) != {row["instance_id"] for row in rows} or not all(
            isinstance(value, str) and re.fullmatch(r"sha256:[0-9a-f]{64}", value)
            for value in image_map.values()):
        raise ValueError("execution requires exact local image IDs for both smoke tasks")
    import docker
    client = docker.from_env(timeout=60)
    client.ping()
    images = [client.images.get(value) for value in image_map.values()]
    if any(image.attrs["Architecture"] != "amd64" or image.attrs["Os"] != "linux" for image in images):
        raise ValueError("image platform mismatch")
    if sum(image.attrs["Size"] for image in images) > 50 * 1024**3:
        raise ValueError("smoke images exceed 50GiB size gate")
    save(output / "environment.json", {"python": sys.version, "docker": client.version(),
         "packages": sorted(f"{dist.metadata['Name']}=={dist.version}" for dist in distributions()),
         "images": [{"id": image.id, "repoDigests": image.attrs.get("RepoDigests", []),
                     "size": image.attrs["Size"]} for image in images]})
    try:
        if args.mode in ("controls", "both"):
            for row in rows:
                for control in ("base", "gold"):
                    run_id = "agd-" + digest(f"{output}/{row['instance_id']}/{control}".encode())[:20]
                    save(output / f"{row['instance_id']}-{control}.started.json",
                         {"runId": run_id, "startedAt": time.time()})
                    _run_eval_subprocess(
                        client,
                        row["instance_id"],
                        run_id,
                        evaluate,
                        (row, control, image_map[row["instance_id"]], run_id, output),
                        "smoke control failed or timed out; stop without replacing tasks",
                    )
            save(output / "qualification.json", {"qualified": True, "completedJobs": 4,
                 "providerAttempts": 0, "launchReady": False,
                 "remainingGate": "repository executor isolation and trajectory accounting"})

        if args.mode in ("agd", "both"):
            agent_runs = []
            for row in rows:
                run_id = "agd-" + digest(f"{output}/{row['instance_id']}/agd".encode())[:20]
                save(output / f"{row['instance_id']}-agd.started.json",
                     {"runId": run_id, "startedAt": time.time()})
                with tempfile.TemporaryDirectory(prefix="agd-swebench-") as tmp_root:
                    tmp_path = Path(tmp_root)
                    worktree_dir = tmp_path / "worktree"
                    runtime_dir = tmp_path / "runtime"
                    extract_testbed_from_image(
                        image_map[row["instance_id"]],
                        row["base_commit"],
                        worktree_dir,
                    )
                    agent_result = drive_agd_on_worktree(
                        row,
                        worktree_dir,
                        runtime_dir,
                        args.agd_bin,
                        args.daemon_bin,
                        model=args.model,
                        timeout_sec=args.agent_timeout,
                    )
                _run_eval_subprocess(
                    client,
                    row["instance_id"],
                    run_id,
                    evaluate_agent,
                    (
                        row,
                        agent_result["patch"],
                        image_map[row["instance_id"]],
                        run_id,
                        output,
                        agent_result,
                    ),
                    "agd evaluation subprocess failed or timed out",
                )
                saved_eval = json.loads((output / f"{row['instance_id']}-agd.json").read_text())
                agent_runs.append({
                    "instanceId": row["instance_id"],
                    "resolved": saved_eval["resolved"],
                    "patchApplied": saved_eval["patchApplied"],
                    "targetPassed": saved_eval["targetPassed"],
                    "targetTotal": saved_eval["targetTotal"],
                    "regressionPassed": saved_eval["regressionPassed"],
                    "regressionTotal": saved_eval["regressionTotal"],
                    "wallTimeSeconds": agent_result["wallTimeSeconds"],
                    "status": agent_result["status"],
                })
            comparison = compare_with_agd_bench(agent_runs, args.agd_bin)
            save(output / "agd-evaluation.json", {
                "mode": args.mode,
                "model": args.model,
                "runs": agent_runs,
                "comparison": comparison,
                "completedAt": time.time(),
            })
    except BaseException as error:
        save(output / "failure.json", {"qualified": False, "errorType": type(error).__name__,
             "launchReady": False})
        raise


if __name__ == "__main__":
    main()
