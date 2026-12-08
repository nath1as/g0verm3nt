# Request log format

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
