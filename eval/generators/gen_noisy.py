import os, sys, shutil, importlib
ROOT = "/home/nathias/Code/xenosynthesis/eval/tasks/long-noisy-test-loop"

GOOD = {}
GOOD["wrap.py"] = '''"""Greedy word wrapping."""


def wrap_text(text, width):
    """Split `text` into lines of at most `width` characters, breaking at spaces.
    A single word longer than `width` gets a line of its own."""
    lines = []
    cur = ""
    for word in text.split():
        if not cur:
            cur = word
        elif len(cur) + 1 + len(word) <= width:
            cur += " " + word
        else:
            lines.append(cur)
            cur = word
    if cur:
        lines.append(cur)
    return lines


def indent_block(lines, prefix):
    """Prefix every non-empty line."""
    return [prefix + ln if ln else ln for ln in lines]
'''
GOOD["csvline.py"] = '''"""A tiny CSV line splitter."""


def split_csv(line):
    """Split one CSV line. Fields may be double-quoted; inside quotes a doubled quote ("")
    stands for one literal quote and commas do not split."""
    fields = []
    cur = []
    quoted = False
    i = 0
    while i < len(line):
        ch = line[i]
        if quoted:
            if ch == '"':
                if i + 1 < len(line) and line[i + 1] == '"':
                    cur.append('"')
                    i += 1
                else:
                    quoted = False
            else:
                cur.append(ch)
        else:
            if ch == '"':
                quoted = True
            elif ch == ",":
                fields.append("".join(cur))
                cur = []
            else:
                cur.append(ch)
        i += 1
    fields.append("".join(cur))
    return fields


def join_csv(fields):
    """Inverse of split_csv: quote a field when it holds a comma or a quote."""
    out = []
    for f in fields:
        if "," in f or '"' in f:
            f = '"' + f.replace('"', '""') + '"'
        out.append(f)
    return ",".join(out)
'''
GOOD["versions.py"] = '''"""Dotted version numbers."""


def _parts(v):
    return [int(p) for p in v.split(".")]


def compare_versions(a, b):
    """-1, 0 or 1. Numeric per component; a missing component counts as 0 ("1.0" == "1.0.0")."""
    pa, pb = _parts(a), _parts(b)
    n = max(len(pa), len(pb))
    pa += [0] * (n - len(pa))
    pb += [0] * (n - len(pb))
    if pa < pb:
        return -1
    if pa > pb:
        return 1
    return 0


def newest(versions):
    """The greatest version string (the first of equals)."""
    best = versions[0]
    for v in versions[1:]:
        if compare_versions(v, best) > 0:
            best = v
    return best
'''
GOOD["ranges.py"] = '''"""Merging closed integer ranges."""


def merge_ranges(ranges):
    """Merge overlapping or touching ranges ((1, 3) and (3, 5) touch; (1, 2) and (3, 4) do not).
    Returns a new sorted list of tuples and leaves the argument unchanged."""
    out = []
    for lo, hi in sorted(ranges):
        if out and lo <= out[-1][1]:
            out[-1] = (out[-1][0], max(out[-1][1], hi))
        else:
            out.append((lo, hi))
    return out


def covered(ranges):
    """Number of integers covered by the closed ranges."""
    return sum(hi - lo + 1 for lo, hi in merge_ranges(ranges))
'''
GOOD["human.py"] = '''"""Human readable sizes."""

UNITS = ["B", "KB", "MB", "GB", "TB"]


def human_size(n):
    """Bytes as text. Below 1024: "<n> B". Otherwise one decimal in the largest unit whose
    value, rounded to one decimal, is below 1024 (so 1048575 is "1.0 MB", not "1024.0 KB")."""
    if n < 1024:
        return f"{n} B"
    v = float(n)
    idx = 0
    while round(v, 1) >= 1024 and idx < len(UNITS) - 1:
        v /= 1024
        idx += 1
        if idx == 1 and v < 1024:
            pass
    return f"{v:.1f} {UNITS[idx]}"
'''
GOOD["dates.py"] = '''"""Calendar helpers."""

_DAYS = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]


def is_leap(year):
    return year % 4 == 0 and (year % 100 != 0 or year % 400 == 0)


def days_in_month(year, month):
    if month == 2 and is_leap(year):
        return 29
    return _DAYS[month - 1]


def day_of_year(year, month, day):
    """1-based ordinal of the date within its year."""
    return sum(days_in_month(year, m) for m in range(1, month)) + day
'''
# human.py: simplify the odd leftover
GOOD["human.py"] = GOOD["human.py"].replace('''        if idx == 1 and v < 1024:
            pass
''', "")

BUGS = {
 "wrap.py": [("<= width", "< width")],
 "csvline.py": [('''                if i + 1 < len(line) and line[i + 1] == '"':
                    cur.append('"')
                    i += 1
                else:
                    quoted = False
''', '''                quoted = False
''')],
 "versions.py": [("    return [int(p) for p in v.split(\".\")]", "    return v.split(\".\")"),
                 ("    pa += [0] * (n - len(pa))\n    pb += [0] * (n - len(pb))\n", "")],
 "ranges.py": [("    for lo, hi in sorted(ranges):", "    ranges.sort()\n    for lo, hi in ranges:"), ("lo <= out[-1][1]", "lo < out[-1][1]")],
 "human.py": [("round(v, 1) >= 1024", "v >= 1024")],
 "dates.py": [("(year % 100 != 0 or year % 400 == 0)", "year % 100 != 0")],
}

# suites: (module, [(func, args)]) ; first list is visible, second is added in the hidden set
SUITES = [
 ("wrap", [
   ("wrap_text", ("the quick brown fox jumps over the lazy dog", 10)),
   ("wrap_text", ("aaa bbb", 7)),
   ("wrap_text", ("one", 3)),
   ("wrap_text", ("", 5)),
   ("wrap_text", ("extraordinarily long word", 6)),
   ("indent_block", (["a", "", "b"], "> ")),
  ], [
   ("wrap_text", ("ab cd ef", 5)),
   ("wrap_text", ("hello world foo", 11)),
   ("wrap_text", ("a b c d e f g", 3)),
   ("wrap_text", ("exactly twenty chars!", 21)),
   ("indent_block", ([], "-")),
  ]),
 ("csvline", [
   ("split_csv", ("a,b,c",)),
   ("split_csv", ('a,"b,c",d',)),
   ("split_csv", ('"say ""hi""",x',)),
   ("split_csv", ("",)),
   ("split_csv", ("a,,c,",)),
   ("join_csv", (["a", "b,c", 'd"e'],)),
  ], [
   ("split_csv", ('""""',)),
   ("split_csv", ('x,"a""b""c",y',)),
   ("split_csv", ('"",""',)),
   ("join_csv", (["", "plain"],)),
   ("join_csv", (['q"q', "r"],)),
  ]),
 ("versions", [
   ("compare_versions", ("1.2.3", "1.2.4")),
   ("compare_versions", ("1.10", "1.9")),
   ("compare_versions", ("2.0", "2.0.0")),
   ("compare_versions", ("1.0.1", "1.0")),
   ("newest", (["1.2", "1.10", "1.9.9"],)),
   ("newest", (["3.0", "3.0.0"],)),
  ], [
   ("compare_versions", ("10.0", "9.99.99")),
   ("compare_versions", ("1", "1.0.0.0")),
   ("compare_versions", ("0.9", "0.10")),
   ("newest", (["0.1", "0.2", "0.10"],)),
  ]),
 ("ranges", [
   ("merge_ranges", ([(1, 3), (2, 6), (8, 10)],)),
   ("merge_ranges", ([(1, 3), (3, 5)],)),
   ("merge_ranges", ([(1, 2), (3, 4)],)),
   ("merge_ranges", ([(5, 7), (1, 2)],)),
   ("merge_ranges", ([],)),
   ("covered", ([(1, 3), (3, 5), (10, 10)],)),
  ], [
   ("merge_ranges", ([(1, 10), (2, 3), (4, 5)],)),
   ("merge_ranges", ([(4, 4), (4, 4)],)),
   ("covered", ([(0, 0), (2, 2)],)),
   ("covered", ([],)),
  ]),
 ("human", [
   ("human_size", (0,)),
   ("human_size", (1023,)),
   ("human_size", (1024,)),
   ("human_size", (1536,)),
   ("human_size", (1048575,)),
   ("human_size", (5 * 1024 ** 3,)),
  ], [
   ("human_size", (1048576,)),
   ("human_size", (1024 ** 2 - 100,)),
   ("human_size", (1024 ** 3 - 1,)),
   ("human_size", (1024 ** 5 * 3,)),
   ("human_size", (10,)),
  ]),
 ("dates", [
   ("days_in_month", (2023, 2)),
   ("days_in_month", (2024, 2)),
   ("days_in_month", (1900, 2)),
   ("days_in_month", (2000, 2)),
   ("days_in_month", (2024, 12)),
   ("day_of_year", (2024, 3, 1)),
  ], [
   ("days_in_month", (2100, 2)),
   ("days_in_month", (2400, 2)),
   ("day_of_year", (2000, 12, 31)),
   ("day_of_year", (1900, 12, 31)),
   ("is_leap", (1600,)),
  ]),
]

RUNNER = r'''"""Runs the suites in order and prints what every stage does. Do not edit: the checks use their own copy."""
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
'''

def w(p, t):
    p = os.path.join(ROOT, p); os.makedirs(os.path.dirname(p), exist_ok=True); open(p, "w").write(t)

def build_cases(entries_by_suite, mods):
    out = ['"""Check cases: (function, arguments, expected result), grouped in suites that run in order."""', "", "SUITES = ["]
    for name, ents in entries_by_suite:
        out.append(f"    ({name!r}, [")
        for f, a in ents:
            out.append(f"        ({f!r}, {a!r}, {mods[name][f](*a)!r}),")
        out.append("    ]),")
    out.append("]")
    return "\n".join(out) + "\n"

def main():
    shutil.rmtree(ROOT, ignore_errors=True)
    for f, src in GOOD.items():
        w("reference/" + f, src)
        bad = src
        for a, b in BUGS[f]:
            assert a in bad, (f, a)
            bad = bad.replace(a, b)
        w("start/" + f, bad)
    w("start/run_tests.py", RUNNER); w("overlay/run_tests.py", RUNNER)
    sys.path.insert(0, os.path.join(ROOT, "reference"))
    mods = {}
    for name, _v, _h in [(s[0], s[1], s[2]) for s in SUITES]:
        m = importlib.import_module(name)
        mods[name] = {k: getattr(m, k) for k in dir(m) if callable(getattr(m, k))}
    vis = [(n, v) for n, v, h in SUITES]
    hid = [(n, v + h) for n, v, h in SUITES]
    w("start/cases.py", build_cases(vis, mods))
    w("overlay/cases.py", build_cases(hid, mods))
    w("task.toml", '''description = "Six independent bugs behind a check runner that prints ~25 KB of debug noise on every run and stops at the first failing suite."
class = "long"
prompt = \'\'\'
`python3 run_tests.py` checks the small library in this directory (`wrap.py`, `csvline.py`, `versions.py`, `ranges.py`, `human.py`, `dates.py`). It runs the suites in order, prints a very large amount of debug output, and stops running further suites once one suite has failures. The library has several independent bugs. Find and fix all of them in the library modules, so that every suite passes (`python3 run_tests.py` exits 0). The docstrings say what each function is meant to do. Do not change `run_tests.py` or `cases.py`.
\'\'\'
check = 'python3 run_tests.py > /dev/null'

[limits]
max_steps = 80
timeout_s = 1800
check_timeout_s = 180

[estimate]
calls = 30
tool_tokens_per_call = 5000
''')
main()
