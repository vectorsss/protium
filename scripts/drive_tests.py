#!/usr/bin/env python3
"""Compare Protium with Parquet and Vortex on 4G/5G drive tests from four other sources.

Prints the tables of docs/PERFORMANCE.md §1.7. All rows of a table are measured, with
100,000 rows per stripe and row group, and zstd at level 3. Every file is read back and
compared with its input; a difference stops the script. Times are CPU time with one thread,
the best of seven.

Usage:
  scripts/drive_tests.py                    the two tables in data/, no download
  scripts/drive_tests.py <dir>              all tables; get them before with
                                            scripts/fetch-fixtures.sh --drive-tests <dir>
  scripts/drive_tests.py --rebuild <dir>    write the files in data/ again, from
                                            <dir>/ucc/<movement>/*.csv and <dir>/dtu.csv

Requires the same as vortex_comparison.py: the packages of scripts/requirements.txt,
pyprotium built from python/, and the protium CLI.
"""
import glob
import multiprocessing
import os
import statistics
import sys
import tempfile

import pyarrow as pa
import pyarrow.csv as pacsv
import pyarrow.parquet as pq
import pyprotium

import vortex_comparison as formats

DATA = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "data")


# --- input ------------------------------------------------------------------

def read_csv(path, nulls=("",)):
    """Read a CSV. Columns without any value become text columns."""
    table = pacsv.read_csv(
        path,
        read_options=pacsv.ReadOptions(block_size=1 << 28),  # Types come from all rows.
        convert_options=pacsv.ConvertOptions(null_values=list(nulls), strings_can_be_null=True))
    columns = [c.cast(pa.string()) if pa.types.is_null(c.type) else c for c in table.columns]
    # The first column of two tables, the number of the row, has no name.
    return pa.table(columns, names=[name or "row" for name in table.column_names])


def read_traces(root, pattern, nulls):
    """Join files. A new first column says which file a row is from. Columns that a file does
    not have are null."""
    paths = sorted(glob.glob(os.path.join(root, pattern)))
    if not paths:
        sys.exit(f"no files {os.path.join(root, pattern)}")
    tables = []
    for path in paths:
        table = read_csv(path, nulls)
        trace = os.path.relpath(path, root).replace(os.sep, "/")
        tables.append(table.add_column(0, "trace", pa.array([trace] * table.num_rows)))
    names = list(dict.fromkeys(name for table in tables for name in table.column_names))
    columns = []
    for name in names:
        parts = [table[name] if name in table.column_names
                 else pa.chunked_array([pa.nulls(table.num_rows, pa.string())])
                 for table in tables]
        types = {part.type for part in parts if part.null_count < len(part)}
        if not types or pa.string() in types:
            joined = pa.string()
        elif len(types) == 1:
            joined = types.pop()
        else:
            joined = pa.float64()
        columns.append(pa.chunked_array([c for part in parts for c in part.cast(joined).chunks]))
    return pa.table(columns, names=names)


def one_csv(pattern):
    def load(root):
        paths = glob.glob(os.path.join(root, pattern))
        if len(paths) != 1:
            sys.exit(f"{len(paths)} files {os.path.join(root, pattern)} instead of one")
        return read_csv(paths[0])
    return load


def in_repository(name):
    return lambda _: pq.read_table(os.path.join(DATA, name))


INCLUDED = {
    "UCC 4G": in_repository("ucc-4g.parquet"),
    "DTU 4G": in_repository("dtu-4g.parquet"),
}
TABLES = {
    "Vienna, phone, 4G": one_csv("*/phone/phone_data_lte.csv"),
    "Vienna, phone, 5G": one_csv("*/phone/phone_data_5g.csv"),
    "Vienna, scanner, 4G": one_csv("*/scanner/scanner_data_lte.csv"),
    "Vienna, scanner, 5G": one_csv("*/scanner/scanner_data_5g.csv"),
    "Salzburg 4G": one_csv("SRFG-v1.csv"),
    **INCLUDED,
    "UCC, simulated 4G": lambda root: read_traces(
        os.path.join(root, "ucc-ns3"), "sampling_interval/250ms/*.csv", ["", "nan"]),
}


def rebuild(root):
    tables = {
        "ucc-4g.parquet": read_traces(os.path.join(root, "ucc"), "*/*.csv", ["", "-"]),
        "dtu-4g.parquet": read_csv(os.path.join(root, "dtu.csv")),
    }
    for name, table in tables.items():
        path = os.path.join(DATA, name)
        pq.write_table(table, path, compression="zstd", compression_level=19)
        formats.check(name, table, pq.read_table(path))
        print(f"{name}: {table.num_rows:,} rows, {table.num_columns} columns, "
              f"{os.path.getsize(path):,} bytes")


# --- measurement ------------------------------------------------------------

def measure(name, root, results):
    table = TABLES[name](root).combine_chunks()
    pa.set_cpu_count(1)
    formats.set_worker_threads(0)
    tuned = formats.parquet_encodings(table)
    lz4 = formats.default_schema(table, "lz4")

    def read_parquet(path):
        return pq.read_table(path, use_threads=False)

    def read_protium(path):
        return pyprotium.read_table(path, threads=1)

    files = {
        "parquet zstd": (formats.write_parquet, read_parquet),
        "protium zstd": (formats.write_protium(False), read_protium),
        "parquet lz4": (lambda t, path: formats.write_parquet(t, path, "lz4"), read_parquet),
        "protium lz4": (formats.write_protium(False, schema=lz4), read_protium),
        "parquet chosen": (lambda t, path: formats.write_parquet(t, path, **tuned), read_parquet),
        "protium chosen": (formats.write_protium(True), read_protium),
        "vortex compact": (formats.write_vortex("compact"), formats.read_vortex),
    }
    sizes, times = {}, dict.fromkeys(files, float("inf"))
    with tempfile.TemporaryDirectory(prefix="drive_tests_") as work:
        for label, (write, read) in files.items():
            path = os.path.join(work, label)
            write(table, path)
            formats.check(f"{name}: {label}", table, read(path))
            sizes[label] = os.path.getsize(path) / 1e6
        # In turns, so that a slow moment does not hit one format only.
        for _ in range(7):
            for label, (_, read) in files.items():
                path = os.path.join(work, label)
                times[label] = min(times[label], formats.timed(lambda: read(path))[2] * 1e3)
    results.put((table.num_rows, table.num_columns, sizes, times))


def print_table(head, rows):
    print("| " + " | ".join(head) + " |")
    print("|---|" + "---:|" * (len(head) - 1))
    for row in rows:
        print("| " + " | ".join(row) + " |")
    print()


def compare(names, root):
    context = multiprocessing.get_context("spawn")
    results = {}
    for name in names:
        # Memory left over from another table changes the times.
        queue = context.Queue()
        process = context.Process(target=measure, args=(name, root, queue))
        process.start()
        process.join()
        if process.exitcode != 0:
            sys.exit(f"{name}: failed")
        results[name] = queue.get()

    pairs = [("parquet zstd", "protium zstd"), ("parquet lz4", "protium lz4"),
             ("parquet chosen", "protium chosen")]
    rows, gains = [], {pair: [] for pair in pairs}
    for name, (count, columns, sizes, _) in results.items():
        row = [name, f"{count:,} × {columns}"]
        for pair in pairs:
            parquet, protium = (sizes[label] for label in pair)
            gains[pair].append(formats.percent_smaller(protium, parquet))
            row += [f"{parquet:.2f}", f"{protium:.2f}", f"{gains[pair][-1]:.0f} %"]
        rows.append(row)
    print("### Protium and Parquet, sizes in MB\n")
    print_table(["table", "rows × columns",
                 "zstd-3: Parquet", "Protium", "smaller by",
                 "lz4: Parquet", "Protium", "smaller by",
                 "zstd-3, encodings chosen by size: Parquet", "Protium", "smaller by"], rows)
    for pair, percent in gains.items():
        print(f"{pair[0]}: Protium is smaller by {statistics.median(percent):.0f} % (median), "
              f"{min(percent):.0f} to {max(percent):.0f} %")

    print("\n### Protium and Vortex, sizes in MB\n")
    labels = ["vortex compact", "protium zstd", "protium chosen"]
    print_table(["table", "Vortex compact", "Protium default", "Protium optimized",
                 "optimized smaller by"],
                [[name, *(f"{sizes[label]:.2f}" for label in labels),
                  f"{formats.percent_smaller(sizes[labels[2]], sizes[labels[0]]):.0f} %"]
                 for name, (_, _, sizes, _) in results.items()])

    print("### Reading, CPU time in ms\n")
    print_table(["table", *next(iter(results.values()))[3]],
                [[name, *(f"{ms:.1f}" for ms in times.values())]
                 for name, (_, _, _, times) in results.items()])


def main():
    arguments = sys.argv[1:]
    if not arguments:
        compare(INCLUDED, None)
    elif len(arguments) == 1 and not arguments[0].startswith("-"):
        compare(TABLES, arguments[0])
    elif len(arguments) == 2 and arguments[0] == "--rebuild":
        rebuild(arguments[1])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
