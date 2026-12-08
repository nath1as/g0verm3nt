"""Runs the suites in order and prints what every stage does. Do not edit: the checks use their own copy."""
import importlib
import random
import sys

import cases

rng = random.Random(20260101)
HOSTS = ["build-07", "build-12", "cache-03", "store-01", "store-02", "queue-05"]
SUBS = ["pool", "gc", "fixture", "sandbox", "clock", "net", "disk", "locale"]
VERBS = ["acquire", "release", "probe", "flush", "refresh", "verify", "warm", "recycle"]


def noise(tag, n, out):
    for _ in range(n):
        lvl = rng.choice(["DEBUG", "DEBUG", "DEBUG", "TRACE", "INFO", "WARN"])
        sub = rng.choice(SUBS)
        what = rng.choice(VERBS)
        host = rng.choice(HOSTS)
        out.append(f"{lvl:5} [{tag}] {sub}/{host}: {what} handle=0x{rng.getrandbits(32):08x} "
                   f"ok={rng.random() < 0.97} took={rng.randint(1, 900)}us rss={rng.randint(20000, 90000)}k")


def main():
    out = []
    out.append("== textkit check runner ==")
    noise("preflight", 190, out)
    failed_suite = None
    summary = []
    for name, entries in cases.SUITES:
        if failed_suite:
            out.append(f"SKIP suite {name}: suite {failed_suite} failed")
            summary.append((name, "skipped"))
            continue
        mod = importlib.import_module(name)
        out.append(f"-- suite {name} ({len(entries)} cases)")
        bad = 0
        for idx, (func, args, expected) in enumerate(entries, 1):
            noise(f"{name}#{idx}", 2, out)
            try:
                got = getattr(mod, func)(*args)
            except Exception as exc:  # noqa: BLE001
                got = f"raised {type(exc).__name__}: {exc}"
            if got == expected:
                out.append(f"ok   {name}.{func}#{idx}")
            else:
                bad += 1
                out.append(f"FAIL {name}.{func}#{idx} args={args!r} expected={expected!r} got={got!r}")
            noise(f"{name}#{idx}", 3, out)
        out.append(f"-- suite {name}: {len(entries) - bad}/{len(entries)} passed")
        summary.append((name, f"{bad} failed" if bad else "ok"))
        if bad:
            failed_suite = name
    noise("teardown", 60, out)
    out.append("SUMMARY " + ", ".join(f"{n}={s}" for n, s in summary))
    print("\n".join(out))
    return 1 if failed_suite else 0


if __name__ == "__main__":
    sys.exit(main())
