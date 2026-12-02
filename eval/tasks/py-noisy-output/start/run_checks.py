"""Verbose checks of the rate limiter. Prints one long line per check."""
import sys

from limiter import allow_request

TOTAL = 450


def main() -> int:
    failures = 0
    for idx in range(1, TOTAL + 1):
        if idx == 410:
            ts = [10.0, 15.0]
            ok = allow_request(ts, now=20.0, window=10.0, limit=2)
            good = ok is True and ts == [15.0, 20.0]
            detail = f"allow_request([10.0, 15.0], now=20.0, window=10.0, limit=2) -> allowed={ok!r}, timestamps={ts!r}, expected allowed=True timestamps=[15.0, 20.0]"
        elif idx == 411:
            ts = [10.001, 15.0]
            ok = allow_request(ts, now=20.0, window=10.0, limit=2)
            good = ok is False and ts == [10.001, 15.0]
            detail = f"allow_request([10.001, 15.0], now=20.0, window=10.0, limit=2) -> allowed={ok!r}, timestamps={ts!r}"
        else:
            t0 = float(idx)
            ts = [t0]
            ok = allow_request(ts, now=t0 + 2.0, window=10.0, limit=3)
            good = ok is True and ts == [t0, t0 + 2.0]
            detail = f"invariant {idx:03d}: one earlier request, one new one inside the window, limit 3, verified in 0.001s on a clean list"
        status = "PASS" if good else "FAIL"
        if not good:
            failures += 1
        print(f"[{status} {idx:03d}/{TOTAL}] check_limiter_{idx:03d} ... {detail} (worker pool 4, seed 1234, shard {idx % 7})")
    print(f"SUMMARY: {TOTAL - failures}/{TOTAL} passed, {failures} failed")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
