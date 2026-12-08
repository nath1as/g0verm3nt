"""Reads the region logs (see FORMAT.md) and prints a latency summary per file."""
import math
import os
import sys
import zlib


def parse_line(line):
    f = line.split()
    lat = f[5]
    if lat.endswith("ms"):
        value = float(lat[:-2])
    else:
        value = round(float(lat[:-1]) * 1000, 3)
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
    rank = max(1, math.ceil(p / 100 * len(ordered)))
    return ordered[min(rank, len(ordered)) - 1]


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
