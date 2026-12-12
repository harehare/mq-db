#!/usr/bin/env python3
"""Fail if a benchmark exceeds its ceiling in benches/thresholds.json.

Run after `cargo bench` (reads target/criterion and
target/bench-results/sql_latency.json). Usage: check_bench.py [target-dir]
"""
import json
import os
import sys

target = sys.argv[1] if len(sys.argv) > 1 else "target"
thresholds = json.load(open("benches/thresholds.json"))
rows, failed = [], False


def check(name, value, limit):
    global failed
    ok = value is not None and value <= limit
    failed |= not ok
    shown = "MISSING" if value is None else f"{value:.3f}"
    rows.append((name, shown, f"{limit:g}", "ok" if ok else "FAIL"))


for name, limit in thresholds["criterion_median_ms"].items():
    path = os.path.join(target, "criterion", name, "new", "estimates.json")
    value = None
    if os.path.exists(path):
        value = json.load(open(path))["median"]["point_estimate"] / 1e6  # ns -> ms
    check(f"criterion/{name} (median)", value, limit)

path = os.path.join(target, "bench-results", "sql_latency.json")
latency = json.load(open(path)) if os.path.exists(path) else {}
for name, limit in thresholds["sql_latency_p95_ms"].items():
    value = latency.get(name, {}).get("p95_ms")
    check(f"POST /sql {name} (p95)", value, limit)

width = max(len(r[0]) for r in rows)
lines = [f"{'benchmark':<{width}}  {'ms':>10}  {'limit':>8}  status"]
lines += [f"{n:<{width}}  {v:>10}  {l:>8}  {s}" for n, v, l, s in rows]
report = "\n".join(lines)
print(report)
if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
    with open(summary, "a") as f:
        f.write("### Benchmark thresholds\n```\n" + report + "\n```\n")
sys.exit(1 if failed else 0)
