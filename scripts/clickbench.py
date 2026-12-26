#!/usr/bin/env python3
"""Measure the protium command on the ClickBench table: memory, sizes and SQL queries.

Prints the tables "SQL queries" and "Memory and size by rows per stripe" of
docs/PERFORMANCE.md. Times are those of whole commands, with starting the program;
queries are run 10 times and the median counts.

Usage:
  python3 scripts/clickbench.py <hits_1.parquet>

Requires: cargo build --release --features cli,datafusion (or PROTIUM_BIN).
Needs no Python packages, 400 MB of disk space for a while, and runs on Linux and macOS.
"""
import os
import re
import statistics
import subprocess
import sys
import tempfile
import time

PROTIUM = os.environ.get(
    "PROTIUM_BIN",
    os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "target", "release", "protium"),
)
RUNS = 10
# Name of the file, options of `convert`.
FILES = [
    ("131072 (default)", []),
    ("10000", ["--stripe-rows", "10000"]),
    ("0 (one stripe)", ["--stripe-rows", "0"]),
    ("131072 --optimize", ["--optimize"]),
]
QUERIES = [
    "SELECT count(*) FROM hits",
    "SELECT max(EventTime), min(EventTime) FROM hits",
    "SELECT WatchID, EventTime FROM hits LIMIT 5",
    "SELECT * FROM hits LIMIT 5",
    "SELECT count(*) FROM hits WHERE EventTime > 9999999999",
    "SELECT count(*) FROM hits WHERE RegionID = 9999999",
    "SELECT count(*) FROM hits WHERE EventTime > 1373893800",
    "SELECT count(*) FROM hits WHERE RegionID = 229",
    "SELECT count(*) FROM hits WHERE URL LIKE '%google%'",
    "SELECT URL, Title FROM hits WHERE WatchID = {one}",
    "SELECT * FROM hits WHERE WatchID = {one}",
    "SELECT RegionID, count(*) AS c FROM hits GROUP BY RegionID ORDER BY c DESC LIMIT 10",
]


def run(*arguments):
    """Seconds, peak memory in bytes and output of one command."""
    with tempfile.TemporaryFile() as output, tempfile.TemporaryFile() as messages:
        start = time.perf_counter()
        process = subprocess.Popen([PROTIUM, *arguments], stdout=output, stderr=messages)
        _, status, usage = os.wait4(process.pid, 0)
        seconds = time.perf_counter() - start
        process.returncode = os.waitstatus_to_exitcode(status)
        if process.returncode:
            messages.seek(0)
            sys.exit(f"failed: protium {' '.join(arguments)}\n{messages.read().decode()}")
        output.seek(0)
        text = output.read().decode()
    # Linux counts in KB, macOS in bytes.
    return seconds, usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024), text


def sql(query, path):
    return run("sql", query, f"hits={path}")


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    source = sys.argv[1]
    with tempfile.TemporaryDirectory(prefix="protium_clickbench_") as work:
        print("| `--stripe-rows` | Peak RSS | Wall-clock | File |")
        print("|---|---:|---:|---:|")
        paths = []
        run("convert", source, "-o", os.path.join(work, "warm-up.protium"))
        for number, (name, options) in enumerate(FILES):
            path = os.path.join(work, f"{number}.protium")
            seconds, memory, _ = run("convert", source, "-o", path, *options)
            size = os.path.getsize(path)
            print(f"| {name} | {memory / 1e9:.2f} GB | {seconds:.1f} s | {size / 1e6:.1f} MB |",
                  flush=True)
            paths.append(path)

        # Some row in the middle of the table.
        text = sql("SELECT WatchID FROM hits LIMIT 1 OFFSET 500000", paths[0])[2]
        one = re.search(r"\| *(-?\d+) *\|", text).group(1)

        print("\nMilliseconds, median of", RUNS, "runs:\n")
        print("| Query | " + " | ".join(name for name, _ in FILES[:3]) + " |")
        print("|---|---:|---:|---:|")
        for query in QUERIES:
            query = query.format(one=one)
            cells = []
            for path in paths[:3]:
                sql(query, path)
                cells.append(statistics.median(sql(query, path)[0] for _ in range(RUNS)))
            print(f"| `{query}` | " + " | ".join(f"{s * 1000:.0f}" for s in cells) + " |",
                  flush=True)


if __name__ == "__main__":
    main()
