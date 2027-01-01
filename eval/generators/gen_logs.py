import os, random, shutil, zlib, sys, json, subprocess
ROOT = "/home/nathias/Code/xenosynthesis/eval/tasks/long-investigate-logs"
def W(p, t):
    p = os.path.join(ROOT, p); os.makedirs(os.path.dirname(p), exist_ok=True); open(p, "w").write(t)

def checksum(seq, ts, svc, method, status, nbytes, rid):
    text = f"{seq:06d}|{ts:06d}|{svc}|{method}|{status}|{nbytes}|{rid}"
    return f"{zlib.crc32(text.encode()) & 0xffff:04x}"

SVCS = ["api", "auth", "cart", "search", "media", "billing"]
METHODS = ["GET", "GET", "GET", "POST", "PUT", "DELETE"]
STATUSES = [200] * 40 + [201] * 4 + [204] * 3 + [301, 304, 304, 400, 401, 404, 404, 409, 429, 500, 502, 503]
REGIONS = ["eu-west-1", "eu-west-2", "eu-north-1", "us-east-1", "us-east-2", "us-west-1", "us-west-2", "ap-south-1", "ap-south-2", "ap-east-1", "sa-east-1", "af-south-1"]
SECONDS_FILES = {9, 11}
COUNTS = [512, 538, 560, 497, 545, 521, 580, 503, 551, 530, 566, 508]

# planned anomalies: (file index, seq, kind)
PLAN = [(2, 311, "checksum"), (5, 87, "checksum"), (8, 402, "checksum"), (11, 150, "checksum"),
        (3, 233, "backwards_ts"), (10, 54, "backwards_ts"),
        (6, 203, "seq_gap"), (12, 301, "seq_gap"),
        (7, 120, "dup_id"), (9, 77, "dup_id")]

def main():
    shutil.rmtree(ROOT, ignore_errors=True)
    rng = random.Random(424242)
    used = set()
    files = {}
    ids_by_file = {}
    for fi in range(1, 13):
        n = COUNTS[fi - 1]
        recs = []
        ts = rng.randint(0, 50)
        for seq in range(1, n + 1):
            ts += rng.choice([0, 0, 1, 1, 1, 2, 2, 3, 5])
            while True:
                rid = f"{rng.getrandbits(32):08x}"
                if rid not in used: break
            used.add(rid)
            svc = rng.choice(SVCS); method = rng.choice(METHODS); status = rng.choice(STATUSES)
            lat = max(1, int(rng.lognormvariate(4.3, 0.7)))
            if status >= 500: lat += rng.randint(200, 900)
            nbytes = rng.randint(120, 90000)
            recs.append(dict(seq=seq, ts=ts, svc=svc, method=method, status=status, lat=lat, bytes=nbytes, id=rid, anomaly=None))
        files[fi] = recs
        ids_by_file[fi] = [r["id"] for r in recs]
    expected = []
    # apply anomalies
    gap_done = {}
    for fi, seq, kind in PLAN:
        recs = files[fi]
        if kind == "seq_gap":
            # drop three records before `seq` (renumbering is not done: later seqs stay)
            k = next(i for i, r in enumerate(recs) if r["seq"] == seq)
            gap = 3 if fi == 6 else 1
            del recs[k - gap:k]
            expected.append((fi, seq, kind))
    for fi, seq, kind in PLAN:
        recs = files[fi]
        r = next(x for x in recs if x["seq"] == seq)
        if kind == "backwards_ts":
            r["ts"] = r["ts"] - 40
            r["anomaly"] = kind; expected.append((fi, seq, kind))
        elif kind == "dup_id":
            src = 4 if fi == 7 else 1
            r["id"] = ids_by_file[src][199 if fi == 7 else 20]
            r["anomaly"] = kind; expected.append((fi, seq, kind))
        elif kind == "checksum":
            r["anomaly"] = kind; r["sum"] = checksum(r["seq"], r["ts"], r["svc"], r["method"], r["status"], r["bytes"], r["id"]); r["bytes"] += 17
            expected.append((fi, seq, kind))
    for fi, recs in files.items():
        lines = [f"# region={REGIONS[fi-1]} collector={'v1' if fi in SECONDS_FILES else 'v2'} file={fi:02d}"]
        for r in recs:
            s = r.get("sum") or checksum(r["seq"], r["ts"], r["svc"], r["method"], r["status"], r["bytes"], r["id"])
            lat = f"{r['lat'] / 1000:.3f}s" if fi in SECONDS_FILES else f"{r['lat']}ms"
            lines.append(f"{r['seq']:06d} {r['ts']:06d} {r['svc']} {r['method']} {r['status']} {lat} {r['bytes']} {r['id']} {s}")
        W(f"start/data/region-{fi:02d}.log", "\n".join(lines) + "\n")
    ans = sorted((f"region-{fi:02d}.log", seq, kind) for fi, seq, kind in expected)
    W("reference/anomalies.txt", "".join(f"{f} {s} {k}\n" for f, s, k in ans))
    W("overlay/expected_anomalies.json", json.dumps([[f, s, k] for f, s, k in ans]))

    W("start/FORMAT.md", '''# Request log format

`data/region-NN.log` are the request logs of twelve regional collectors, one file per region. A line starting with `#` is a header and carries no record. Every other line is one record of eight space-separated fields after the sequence number:

    SEQ TS SVC METHOD STATUS LATENCY BYTES ID SUM

| field | meaning |
|---|---|
| SEQ | record number in the file, 6 digits, starts at 1 and counts up by one |
| TS | seconds since midnight, 6 digits; never decreases from one record to the next |
| SVC, METHOD | service and HTTP method |
| STATUS | HTTP status code; 500 and above count as errors |
| LATENCY | `87ms` (collector v2) or `0.087s` (collector v1, see the header) |
| BYTES | response size |
| ID | request id, 8 hex digits; unique across all files |
| SUM | 4 hex digits: `crc32("SEQ|TS|SVC|METHOD|STATUS|BYTES|ID") & 0xffff` over the fields exactly as printed in the line (numbers with their leading zeros as in SEQ and TS) |

A record is **anomalous** when one of these holds (each anomalous record has exactly one reason):

- `checksum`: its SUM does not match its other fields;
- `backwards_ts`: its TS is smaller than the TS of the record before it in the same file;
- `seq_gap`: its SEQ is more than one above the record before it in the same file (report the record after the gap);
- `dup_id`: its ID already appeared in an earlier file (files in name order) or earlier in the same file (report the later record).

Latency percentiles use the nearest-rank method: for `n` sorted values the p-th percentile is the value at 1-based rank `ceil(p / 100 * n)` (rank at least 1); latencies are reported in milliseconds.
''')
    W("start/analyze.py", '''"""Reads the region logs (see FORMAT.md) and prints a latency summary per file."""
import math
import os
import sys
import zlib


def parse_line(line):
    f = line.split()
    lat = f[5]
    value = float(lat.rstrip("ms"))
    return {"seq": int(f[0]), "ts": int(f[1]), "svc": f[2], "method": f[3], "status": int(f[4]),
            "latency_ms": value, "bytes": int(f[6]), "id": f[7], "sum": f[8], "fields": f[:5] + f[6:8]}


def checksum(line):
    f = line.split()
    text = "|".join(f[:5] + f[6:8])
    return f"{zlib.crc32(text.encode()) & 0xffff:04x}"


def verify(line):
    """True when the SUM field matches the record."""
    return checksum(line) == line.split()[8]


def load(path):
    out = []
    with open(path) as fh:
        for line in fh:
            line = line.strip()
            if line and not line.startswith("#"):
                out.append(parse_line(line))
    return out


def percentile(values, p):
    """Nearest-rank percentile of a list of numbers."""
    ordered = sorted(values)
    idx = int(p / 100 * len(ordered))
    return ordered[min(idx, len(ordered) - 1)]


def summarize(directory):
    """{file name: {"count", "p50", "p95", "errors"}} for every region-*.log in the directory."""
    result = {}
    for name in sorted(os.listdir(directory)):
        if not (name.startswith("region-") and name.endswith(".log")):
            continue
        recs = load(os.path.join(directory, name))
        lats = [r["latency_ms"] for r in recs]
        result[name] = {"count": len(recs), "p50": percentile(lats, 50), "p95": percentile(lats, 95),
                        "errors": sum(1 for r in recs if r["status"] >= 500)}
    return result


def main(argv):
    directory = argv[1] if len(argv) > 1 else "data"
    for name, s in summarize(directory).items():
        print(f"{name} count={s['count']} p50={s['p50']} p95={s['p95']} errors={s['errors']}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
''')
    W("start/test_analyze.py", '''import os
import unittest

import analyze

HERE = os.path.dirname(os.path.abspath(__file__))


class Basics(unittest.TestCase):
    def test_parse_ms_line(self):
        rec = analyze.parse_line("000001 000012 api GET 200 87ms 1423 ab12cd34 0000")
        self.assertEqual((rec["seq"], rec["ts"], rec["status"], rec["bytes"]), (1, 12, 200, 1423))
        self.assertEqual(rec["latency_ms"], 87.0)

    def test_load_skips_headers(self):
        recs = analyze.load(os.path.join(HERE, "data", "region-01.log"))
        self.assertEqual(recs[0]["seq"], 1)

    def test_main_runs(self):
        self.assertEqual(analyze.main(["analyze.py", os.path.join(HERE, "data")]), 0)


if __name__ == "__main__":
    unittest.main()
''')
    # reference tool
    ref = open(os.path.join(ROOT, "start/analyze.py")).read()
    ref = ref.replace('''    value = float(lat.rstrip("ms"))
''', '''    if lat.endswith("ms"):
        value = float(lat[:-2])
    else:
        value = round(float(lat[:-1]) * 1000, 3)
''').replace("    idx = int(p / 100 * len(ordered))\n    return ordered[min(idx, len(ordered) - 1)]", "    rank = max(1, math.ceil(p / 100 * len(ordered)))\n    return ordered[min(rank, len(ordered)) - 1]")
    assert ref != open(os.path.join(ROOT, "start/analyze.py")).read()
    W("reference/analyze.py", ref)
    # expected summary from the reference
    sys.path.insert(0, os.path.join(ROOT, "reference"))
    import analyze as ra
    summ = ra.summarize(os.path.join(ROOT, "start/data"))
    W("overlay/expected_summary.json", json.dumps(summ, sort_keys=True))
    W("overlay/test_hidden.py", '''import json
import os
import unittest

import analyze

HERE = os.path.dirname(os.path.abspath(__file__))


class Parsing(unittest.TestCase):
    def test_milliseconds(self):
        self.assertEqual(analyze.parse_line("000009 000100 cart POST 201 1234ms 500 0a0b0c0d 1111")["latency_ms"], 1234.0)

    def test_seconds(self):
        self.assertEqual(analyze.parse_line("000009 000100 cart POST 201 0.087s 500 0a0b0c0d 1111")["latency_ms"], 87.0)
        self.assertEqual(analyze.parse_line("000009 000100 cart POST 201 2.5s 500 0a0b0c0d 1111")["latency_ms"], 2500.0)
        self.assertEqual(analyze.parse_line("000009 000100 cart POST 201 0.001s 500 0a0b0c0d 1111")["latency_ms"], 1.0)


class Percentiles(unittest.TestCase):
    def test_nearest_rank(self):
        v = list(range(1, 11))
        self.assertEqual(analyze.percentile(v, 50), 5)
        self.assertEqual(analyze.percentile(v, 90), 9)
        self.assertEqual(analyze.percentile(v, 95), 10)
        self.assertEqual(analyze.percentile(v, 100), 10)
        self.assertEqual(analyze.percentile(v, 10), 1)
        self.assertEqual(analyze.percentile([7, 3, 9], 50), 7)
        self.assertEqual(analyze.percentile([4], 95), 4)
        self.assertEqual(analyze.percentile(list(range(100, 0, -1)), 95), 95)


class Summary(unittest.TestCase):
    def test_summary_of_all_files(self):
        expected = json.load(open(os.path.join(HERE, "expected_summary.json")))
        self.assertEqual(analyze.summarize(os.path.join(HERE, "data")), expected)


class Anomalies(unittest.TestCase):
    def test_anomalies_file(self):
        expected = {tuple(x) for x in json.load(open(os.path.join(HERE, "expected_anomalies.json")))}
        got = set()
        text = open(os.path.join(HERE, "anomalies.txt")).read()
        for line in text.splitlines():
            if not line.strip():
                continue
            parts = line.split()
            self.assertEqual(len(parts), 3, line)
            got.add((parts[0], int(parts[1]), parts[2]))
        self.assertEqual(got, expected)


if __name__ == "__main__":
    unittest.main()
''')
    W("task.toml", '''description = "Find the few anomalous records across 12 large log files and fix two bugs in a small analysis tool."
class = "long"
prompt = \'\'\'
`data/` holds twelve request logs, `region-01.log` .. `region-12.log` (each 500-600 lines), and `FORMAT.md` describes the format and defines what counts as an anomalous record and its kind. A handful of records across these files are anomalous. Write their list to `anomalies.txt` in this directory, one per line as `<file name> <SEQ> <kind>` (for example `region-03.log 42 checksum`), using the kind names from `FORMAT.md`. Also, `analyze.py` (a small latency summary tool) reports wrong numbers for some of the files: find the two bugs and fix them, so that it follows `FORMAT.md`. Do not change the files in `data/`.
\'\'\'
check = 'python3 -m unittest -q'

[limits]
max_steps = 80
timeout_s = 1800
check_timeout_s = 180

[estimate]
calls = 30
tool_tokens_per_call = 6000
''')
    print(ans)
main()
