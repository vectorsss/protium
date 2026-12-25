#!/usr/bin/env python3
"""Compare Protium with Vortex, Parquet and Avro on the DoNext 5G/4G data.

Vortex's `compact` profile uses the same building blocks as Protium (pcodec for
numbers, zstd for text), so it is the closest competitor on file size.

Seven parts, each run on its own:

  flat     every DoNext CSV, and ClickBench, as one flat table
  nested   serving-cell rows, each with the list of neighbour cells measured in
           the same scan: the shape of a Measurement Report
  small    the nested table cut into many small files, with the schema stored in
           each file and with the schema kept outside
  write    write times with the same number of threads for both formats
  read     times for reading whole tables and single rows
  parquet  sizes of Protium and Parquet files with the same compressor: zstd or lz4
           with the default encodings, and zstd with encodings chosen for each column
  parquet-speed
           times for reading and writing Protium and Parquet with the same compressor

zstd has level 3 everywhere. Protium's optimizer would take level 7 for some columns, so
it is told not to.

Every format gets the same Arrow table (`small` hands it to the protium CLI as
NDJSON, because only the CLI writes files with an external schema). Every
columnar file is read back and compared with its input; a difference stops the
script.

Usage:
  scripts/vortex_comparison.py flat   <DoNext-dir> [rows_per_file=100000]
  scripts/vortex_comparison.py nested <DoNext-dir> [rows=500000]
  scripts/vortex_comparison.py small  <DoNext-dir>
  scripts/vortex_comparison.py write  <DoNext-dir> [rows_per_file=1000000]
  scripts/vortex_comparison.py read   <DoNext-dir> [rows_per_file=1000000]
  scripts/vortex_comparison.py parquet       <DoNext-dir> [rows_per_file=100000]
  scripts/vortex_comparison.py parquet-speed <DoNext-dir> [rows_per_file=1000000]

`flat`, `parquet` and `parquet-speed` also use the ClickBench file that
PROTIUM_PARQUET_PATH names, if it is set.

Requires: pip install -r scripts/requirements.txt, plus pyprotium built
from python/ in this repository. `small`, `parquet` and `parquet-speed` also need the
protium CLI (cargo build --release --features cli, or PROTIUM_BIN).
"""
import concurrent.futures
import glob
import io
import json
import multiprocessing
import os
import subprocess
import sys
import tempfile
import time

import fastavro
import numpy as np
import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.csv as pacsv
import pyarrow.parquet as pq
import pyprotium
import vortex
import vortex.io
from vortex._lib.runtime import set_worker_threads

PROTIUM = os.environ.get(
    "PROTIUM_BIN",
    os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "target", "release", "protium"),
)
STRIPE_ROWS = 100_000  # Protium stripe and Parquet row group
ZSTD = pa.Codec("zstd", compression_level=3)
CLICKBENCH = "ClickBench hits"
SCAN_KEYS = ["device", "week_of_year", "day_of_week", "timestamp_day", "latitude", "longitude"]


# --- input ------------------------------------------------------------------

def read_csv(path, rows=None):
    """Read a DoNext CSV. Columns without any value become text columns."""
    if rows is None:
        source = path
    else:
        with open(path, "rb") as f:
            lines = [line for _, line in zip(range(rows + 1), f)]
        source = io.BytesIO(b"".join(lines))
    table = pacsv.read_csv(source, parse_options=pacsv.ParseOptions(delimiter=";"))
    columns = [c.cast(pa.string()) if pa.types.is_null(c.type) else c for c in table.columns]
    return pa.table(columns, names=table.column_names).combine_chunks()


def measurement_reports(root, rows=None):
    """Mobile/cell_data with the neighbours of the same scan as a list column.

    The neighbour table repeats device, time and position on every row; those
    are the join keys and are stored once, on the serving-cell row. When several
    serving-cell rows share a scan, the first one gets the neighbours.
    """
    cell = read_csv(os.path.join(root, "Mobile", "cell_data.csv"))
    near = read_csv(os.path.join(root, "Mobile", "neighboring_data.csv"))
    cell_rows = cell.select(SCAN_KEYS).append_column("cell_row", pa.array(np.arange(cell.num_rows)))
    first = cell_rows.group_by(SCAN_KEYS).aggregate([("cell_row", "min")])
    near_rows = near.select(SCAN_KEYS).append_column("near_row", pa.array(np.arange(near.num_rows)))
    pairs = near_rows.join(first, SCAN_KEYS, join_type="inner").select(["cell_row_min", "near_row"])
    pairs = pairs.sort_by([("cell_row_min", "ascending"), ("near_row", "ascending")])
    counts = np.bincount(pairs["cell_row_min"].to_numpy(), minlength=cell.num_rows)
    offsets = pa.array(np.concatenate([[0], np.cumsum(counts)]).astype(np.int32))

    names = [n for n in near.column_names if n.endswith("_neighboring")]
    values = near.select(names).take(pairs["near_row"]).combine_chunks()
    items = pa.StructArray.from_arrays(
        [values[n].combine_chunks() for n in names],
        [n.removesuffix("_neighboring") for n in names],
    )
    table = cell.append_column("neighbors", pa.ListArray.from_arrays(offsets, items))
    if rows is not None:
        table = table.slice(0, rows)
    # Rebuild the arrays so that no format sees the rows cut off above.
    return pa.concat_tables([table]).take(pa.array(np.arange(table.num_rows))).combine_chunks()


# --- checks -----------------------------------------------------------------

def one_array(column):
    column = column.combine_chunks() if isinstance(column, pa.ChunkedArray) else column
    if isinstance(column, pa.ChunkedArray):
        column = pa.concat_arrays(column.chunks)
    return column


def same(a, b):
    """Whether two Arrow arrays hold the same values, whatever their exact types."""
    if len(a) != len(b) or a.null_count != b.null_count:
        return False
    if pa.types.is_list(a.type) or pa.types.is_large_list(a.type):
        lengths = pc.list_value_length(a).cast(pa.int64()), pc.list_value_length(b).cast(pa.int64())
        return lengths[0].equals(lengths[1]) and same(a.flatten(), b.flatten())
    if pa.types.is_struct(a.type):
        return all(same(a.field(f.name), b.field(f.name)) for f in a.type)
    return a.equals(b if b.type == a.type else b.cast(a.type))


def check(label, table, back):
    bad = [n for n in table.column_names if not same(one_array(table[n]), one_array(back[n]))]
    if table.num_rows != back.num_rows or bad:
        sys.exit(f"{label}: read back different data in columns {bad}")


# --- formats ----------------------------------------------------------------

def avro_field_type(t):
    if pa.types.is_list(t):
        return {"type": "array", "items": avro_record("neighbor", t.value_type)}
    base = "double" if pa.types.is_floating(t) else "long" if pa.types.is_integer(t) else "string"
    return ["null", base]


def avro_record(name, fields):
    return {
        "type": "record",
        "name": name,
        "fields": [{"name": f.name, "type": avro_field_type(f.type)} for f in fields],
    }


def avro_schema(table):
    return fastavro.parse_schema(avro_record("row", table.schema))


def avro_file(table, schema):
    """An Avro container file, compressed as a whole with zstd level 3."""
    out = io.BytesIO()
    fastavro.writer(out, schema, table.to_pylist(), codec="null", sync_interval=1 << 20)
    return len(ZSTD.compress(out.getvalue(), asbytes=True))


def avro_records(table, schema):
    """Bare Avro records without a schema, as used with a schema registry, plus zstd."""
    out = io.BytesIO()
    for row in table.to_pylist():
        fastavro.schemaless_writer(out, schema, row)
    return len(ZSTD.compress(out.getvalue(), asbytes=True))


PARQUET_CODECS = {"zstd": {"compression": "zstd", "compression_level": 3},
                  "lz4": {"compression": "lz4"}}


def write_parquet(table, path, codec="zstd", **options):
    # Data pages 1.0 make the smaller files. pyarrow 27 has 2.0 as its default, up to 4 % larger.
    pq.write_table(table, path, row_group_size=STRIPE_ROWS, data_page_version="1.0",
                   **PARQUET_CODECS[codec], **options)


def write_vortex(profile):
    options = getattr(vortex.io.VortexWriteOptions, profile)
    return lambda table, path: options().write(table, path)


def write_protium(optimize, **options):
    return lambda table, path: pyprotium.write_table(
        path, table, optimize=optimize, zstd_level=3, stripe_rows=STRIPE_ROWS, **options)


def read_vortex(path):
    return vortex.open(path).to_arrow().read_all()


FORMATS = {
    "parquet zstd-3": (write_parquet, pq.read_table),
    "vortex default": (write_vortex("default"), read_vortex),
    "vortex compact": (write_vortex("compact"), read_vortex),
    "protium default": (write_protium(False), pyprotium.read_table),
    "protium optimized": (write_protium(True), pyprotium.read_table),
}


def vortex_schema_bytes(path):
    """Size of the schema stored in a Vortex file.

    Vortex can leave the schema out (`exclude_dtype` in Rust), but its Python
    package has no switch for it, so the size is taken from the file's trailer:
    a FlatBuffers table whose first field locates the schema.
    """
    with open(path, "rb") as f:
        data = f.read()
    assert data[-4:] == b"VTXF"
    number = lambda buf, at, size: int.from_bytes(buf[at:at + size], "little")
    length = number(data, len(data) - 6, 2)
    post = data[len(data) - 8 - length:len(data) - 8]

    def field(table, index):
        vtable = table - int.from_bytes(post[table:table + 4], "little", signed=True)
        slot = 4 + 2 * index
        offset = number(post, vtable + slot, 2) if slot < number(post, vtable, 2) else 0
        return table + offset if offset else None

    entry = field(number(post, 0, 4), 0)
    segment = entry + number(post, entry, 4)
    return number(post, field(segment, 1), 4)


# --- parts ------------------------------------------------------------------

def flat_file(job):
    root, path, rows = job
    table = read_csv(path, rows) if path else clickbench(rows)
    name = os.path.relpath(path, root).removesuffix(".csv") if path else CLICKBENCH
    sizes = {}
    with tempfile.TemporaryDirectory(prefix="vortex_cmp_") as work:
        for form, (write, read) in FORMATS.items():
            out = os.path.join(work, "file")
            write(table, out)
            check(f"{name}: {form}", table, read(out))
            sizes[form] = os.path.getsize(out)
    return name, sizes


def percent_smaller(size, other):
    return (other - size) / other * 100


def flat(root, rows):
    paths = sorted(glob.glob(os.path.join(root, "*", "*_data.csv")))
    if os.environ.get("PROTIUM_PARQUET_PATH"):
        paths.append(None)
    print(f"### Flat tables: first {rows:,} rows of each file, sizes in MB\n")
    print("| file | " + " | ".join(FORMATS) + " | optimized vs compact |")
    print("|---|" + "---:|" * (len(FORMATS) + 1))
    gains = []
    with concurrent.futures.ProcessPoolExecutor(4) as pool:
        for name, sizes in pool.map(flat_file, [(root, p, rows) for p in paths]):
            gain = percent_smaller(sizes["protium optimized"], sizes["vortex compact"])
            if name != CLICKBENCH:
                gains.append(gain)
            cells = " | ".join(f"{s / 1e6:.3f}" for s in sizes.values())
            print(f"| {name} | {cells} | {gain:+.1f}% |", flush=True)
    print(f"\nProtium optimized against Vortex compact, DoNext files: median {np.median(gains):+.1f}%, "
          f"range {min(gains):+.1f}% to {max(gains):+.1f}% (positive = Protium is smaller)")


def timed(action):
    wall, cpu = time.perf_counter(), time.process_time()
    result = action()
    return result, time.perf_counter() - wall, time.process_time() - cpu


def nested(root, rows):
    table = measurement_reports(root, rows)
    with_near = pc.sum(pc.greater(pc.list_value_length(table["neighbors"]), 0)).as_py()
    neighbours = pc.sum(pc.list_value_length(table["neighbors"])).as_py()
    print(f"### Measurement reports: {table.num_rows:,} rows, {with_near:,} with neighbours, "
          f"{neighbours:,} neighbours\n")
    print("| format | MB | vs vortex compact |")
    print("|---|---:|---:|")
    results = []
    with tempfile.TemporaryDirectory(prefix="vortex_cmp_") as work:
        for name, (write, read) in FORMATS.items():
            out = os.path.join(work, "file")
            write(table, out)
            check(name, table, read(out))
            results.append((name, os.path.getsize(out)))
    results.insert(0, ("avro + zstd-3", avro_file(table, avro_schema(table))))
    compact = dict(results)["vortex compact"]
    for name, size in results:
        print(f"| {name} | {size / 1e6:.2f} | {(size - compact) / compact * 100:+.1f}% |")


def cli(*args):
    result = subprocess.run([PROTIUM, *args], capture_output=True, text=True)
    if result.returncode != 0:
        sys.exit(f"protium {' '.join(args)}: {result.stderr}")


def write_ndjson(rows, path):
    with open(path, "w") as f:
        for row in rows:
            f.write(json.dumps(row) + "\n")


def empty_report(table):
    """A row without any value. It makes every field of the inferred schema
    optional, as in the Avro schema, so that the schema fits later files too."""
    row = dict.fromkeys(table.column_names)
    row["neighbors"] = [dict.fromkeys(f.name for f in table.schema.field("neighbors").type.value_type)]
    return row


def small(root):
    """Average file size at several file sizes. The schema and its encodings come
    from the first 100k rows; the files are cut from the rows after those."""
    sample_rows = 100_000
    plan = [(100, 20), (1_000, 20), (10_000, 10), (100_000, 2)]
    table = measurement_reports(root, sample_rows + max(rows * count for rows, count in plan))
    schema = avro_schema(table)
    print("### Many small files: average bytes per file\n")
    names = ["avro + zstd-3", "parquet zstd-3", "vortex compact", "protium",
             "avro records + zstd-3", "vortex compact, no schema", "protium, shared schema"]
    print("| rows per file | " + " | ".join(names) + " |")
    print("|---:|" + "---:|" * len(names))
    with tempfile.TemporaryDirectory(prefix="vortex_cmp_") as work:
        at = lambda name: os.path.join(work, name)
        write_ndjson(table.slice(0, sample_rows).to_pylist() + [empty_report(table)], at("sample.json"))
        cli("optimize-schema", at("sample.json"), "--zstd-level", "3", "--out", at("schema.json"))
        for rows, count in plan:
            total = dict.fromkeys(names, 0)
            for i in range(count):
                part = table.slice(sample_rows + i * rows, rows)
                part = part.take(pa.array(np.arange(rows))).combine_chunks()
                write_parquet(part, at("x.parquet"))
                check("parquet", part, pq.read_table(at("x.parquet")))
                write_vortex("compact")(part, at("x.vortex"))
                check("vortex compact", part, read_vortex(at("x.vortex")))
                write_ndjson(part.to_pylist(), at("x.json"))
                cli("convert", at("x.json"), "-o", at("own.protium"), "--schema", at("schema.json"))
                check("protium", part, pyprotium.read_table(at("own.protium")))
                cli("convert", at("x.json"), "-o", at("shared.protium"), "--schema", at("schema.json"),
                    "--catalog", at("catalog"))
                cli("verify", at("shared.protium"), "--catalog", at("catalog"))
                vortex_size = os.path.getsize(at("x.vortex"))
                for name, size in zip(names, [
                    avro_file(part, schema),
                    os.path.getsize(at("x.parquet")),
                    vortex_size,
                    os.path.getsize(at("own.protium")),
                    avro_records(part, schema),
                    vortex_size - vortex_schema_bytes(at("x.vortex")),
                    os.path.getsize(at("shared.protium")),
                ]):
                    total[name] += size
            print(f"| {rows:,} | " + " | ".join(f"{total[n] / count:,.0f}" for n in names) + " |",
                  flush=True)


def for_each_table(measure, root, rows, more=()):
    """Run `measure` in a new process for each table: memory left over from others changes
    the times."""
    context = multiprocessing.get_context("spawn")
    for name in ["H-Bahn/cell", "Mobile/cell", "Mobile/iperf", "Mobile/latency", REPORTS, *more]:
        process = context.Process(target=measure, args=(root, rows, name))
        process.start()
        process.join()
        if process.exitcode != 0:
            sys.exit(f"{name}: failed")


def load_table(root, rows, name):
    if name == REPORTS:
        return measurement_reports(root, rows // 2).combine_chunks()
    return read_csv(os.path.join(root, f"{name}_data.csv"), rows).combine_chunks()


def write_speed(root, rows):
    """Wall and CPU time of writing, best of three. Both formats may use one thread, or
    eight. `protium, schema given` uses encodings chosen beforehand."""
    print("### Writing: seconds of wall time / CPU time\n")
    names = ["vortex default", "vortex compact", "protium default", "protium, schema given",
             "protium optimized"]
    print("| table | MB in memory | threads | " + " | ".join(names) + " |")
    print("|---|---:|---:|" + "---:|" * len(names), flush=True)
    for_each_table(write_speed_of, root, rows)


REPORTS = "measurement reports"


def write_speed_of(root, rows, name):
    table = load_table(root, rows, name)
    schema = pyprotium.optimize_schema(table, zstd_level=3)
    with tempfile.TemporaryDirectory(prefix="vortex_cmp_") as work:
        out = os.path.join(work, "file")
        for threads in [1, 8]:
            # Vortex's workers come on top of the calling thread.
            set_worker_threads(threads - 1)
            writers = [
                write_vortex("default"),
                write_vortex("compact"),
                write_protium(False, threads=threads),
                write_protium(False, threads=threads, schema=schema),
                write_protium(True, threads=threads),
            ]
            cells = []
            for write in writers:
                times = [timed(lambda: write(table, out))[1:] for _ in range(3)]
                cells.append("{:.2f} / {:.2f}".format(*map(min, zip(*times))))
            print(f"| {name} | {table.nbytes / 1e6:.0f} | {threads} | " + " | ".join(cells) + " |",
                  flush=True)


def read_speed(root, rows):
    """Wall and CPU time of reading a table into Arrow, best of five, and the wall time for
    a single row with all its columns, on average for 20 random ones."""
    print("### Reading: milliseconds of wall time / CPU time\n")
    print("| table | format | MB | 1 thread | 8 threads | one row |")
    print("|---|---|---:|---:|---:|---:|", flush=True)
    for_each_table(read_speed_of, root, rows)


def read_speed_of(root, rows, name):
    table = load_table(root, rows, name)

    def parquet_row(path, row):
        # pyarrow reads whole row groups.
        return pq.ParquetFile(path).read_row_group(row // STRIPE_ROWS).slice(row % STRIPE_ROWS, 1)

    def vortex_row(path, row):
        return vortex.open(path).scan(indices=vortex.array(pa.array([row], pa.uint64()))).read_all()

    formats = {
        "parquet zstd-3": (lambda path, n: pq.read_table(path, use_threads=n > 1), parquet_row),
        "vortex compact": (lambda path, _: read_vortex(path), vortex_row),
    }
    for protium in ["protium default", "protium optimized"]:
        formats[protium] = (lambda path, n: pyprotium.read_table(path, threads=n),
                            lambda path, row: pyprotium.read_table(path, row_range=(row, row + 1)))
    picks = np.random.default_rng(1).integers(0, table.num_rows, 20).tolist()
    with tempfile.TemporaryDirectory(prefix="vortex_cmp_") as work:
        out = os.path.join(work, "file")
        for label, (read, read_row) in formats.items():
            FORMATS[label][0](table, out)
            cells = [f"{os.path.getsize(out) / 1e6:.2f}"]
            for threads in [1, 8]:
                pa.set_cpu_count(threads)
                # Vortex's workers come on top of the calling thread.
                set_worker_threads(threads - 1)
                times = [timed(lambda: read(out, threads))[1:] for _ in range(5)]
                cells.append("{:.0f} / {:.0f}".format(*(min(t) * 1e3 for t in zip(*times))))
            _, wall, _ = timed(lambda: [read_row(out, row) for row in picks])
            cells.append(f"{wall / len(picks) * 1e3:.1f}")
            print(f"| {name} | {label} | " + " | ".join(cells) + " |", flush=True)


def default_schema(table, codec):
    """Protium's default encodings, with `codec` wherever zstd would be."""
    with tempfile.TemporaryDirectory(prefix="vortex_cmp_") as work:
        parquet, schema = os.path.join(work, "head.parquet"), os.path.join(work, "schema.json")
        pq.write_table(table.slice(0, 1), parquet)
        cli("infer-schema", parquet, "--out", schema)
        with open(schema) as f:
            return f.read().replace('"zstd"', f'"{codec}"')


def parquet_encodings(table):
    """The encoding that makes each column smallest, as Protium's optimizer measures it."""
    dictionaries, others = [], {}
    for field in table.schema:
        choices = [None, "PLAIN"]  # None is a dictionary, the default.
        if pa.types.is_integer(field.type):
            choices.append("DELTA_BINARY_PACKED")
        if pa.types.is_floating(field.type) or pa.types.is_integer(field.type) and field.type.bit_width > 16:
            choices.append("BYTE_STREAM_SPLIT")
        if pa.types.is_string(field.type) or pa.types.is_binary(field.type):
            choices += ["DELTA_LENGTH_BYTE_ARRAY", "DELTA_BYTE_ARRAY"]
        sizes = {}
        for choice in choices:
            out = pa.BufferOutputStream()
            write_parquet(table.select([field.name]), out, use_dictionary=choice is None,
                          column_encoding=choice and {field.name: choice})
            sizes[choice] = out.getvalue().size
        best = min(sizes, key=sizes.get)
        if best is None:
            dictionaries.append(field.name)
        else:
            others[field.name] = best
    return {"use_dictionary": dictionaries, "column_encoding": others or None}


def clickbench(rows):
    path = os.environ.get("PROTIUM_PARQUET_PATH")
    return pq.read_table(path).slice(0, rows).combine_chunks() if path else None


def parquet_file(job):
    root, path, rows = job
    table = read_csv(path, rows) if path else clickbench(rows)
    name = os.path.relpath(path, root).removesuffix(".csv") if path else CLICKBENCH
    tuned = parquet_encodings(table)
    pairs = {
        "zstd": (write_parquet, write_protium(False)),
        "lz4": (lambda t, out: write_parquet(t, out, "lz4"),
                write_protium(False, schema=default_schema(table, "lz4"))),
        "chosen": (lambda t, out: write_parquet(t, out, **tuned), write_protium(True)),
    }
    sizes = {}
    with tempfile.TemporaryDirectory(prefix="vortex_cmp_") as work:
        out = os.path.join(work, "file")
        for pair, writers in pairs.items():
            sizes[pair] = []
            for write, read in zip(writers, [pq.read_table, pyprotium.read_table]):
                write(table, out)
                check(f"{name}: {pair}", table, read(out))
                sizes[pair].append(os.path.getsize(out))
    return name, sizes


def parquet_sizes(root, rows):
    paths = sorted(glob.glob(os.path.join(root, "*", "*_data.csv")))
    if os.environ.get("PROTIUM_PARQUET_PATH"):
        paths.append(None)
    pairs = {"zstd": "zstd-3, default encodings", "lz4": "lz4, default encodings",
             "chosen": "zstd-3, encodings chosen by size"}
    print(f"### Protium and Parquet: first {rows:,} rows of each file, sizes in MB\n")
    print("| file | " + " | ".join(f"parquet, {p} | protium | smaller by" for p in pairs.values()) + " |")
    print("|---|" + "---:|" * (3 * len(pairs)))
    gains = {pair: [] for pair in pairs}
    with concurrent.futures.ProcessPoolExecutor(4) as pool:
        for name, sizes in pool.map(parquet_file, [(root, p, rows) for p in paths]):
            cells = []
            for pair, (parquet, protium) in sizes.items():
                gain = percent_smaller(protium, parquet)
                if name != CLICKBENCH:
                    gains[pair].append(gain)
                cells.append(f"{parquet / 1e6:.2f} | {protium / 1e6:.2f} | {gain:.0f} %")
            print(f"| {name} | " + " | ".join(cells) + " |", flush=True)
    print("\nProtium is smaller by, on the DoNext files:")
    for pair, label in pairs.items():
        print(f"- {label}: median {np.median(gains[pair]):.0f} %, "
              f"range {min(gains[pair]):.0f} to {max(gains[pair]):.0f} %")


def parquet_speed(root, rows):
    """CPU time of reading (best of five) and writing (best of two) with one thread and
    the default encodings."""
    print("### Protium and Parquet: CPU time with one thread, default encodings\n")
    print("| table | compressor | parquet MB | protium MB | parquet read ms | protium read ms | "
          "parquet write s | protium write s |")
    print("|---|---|" + "---:|" * 6, flush=True)
    names = [CLICKBENCH] if os.environ.get("PROTIUM_PARQUET_PATH") else []
    for_each_table(parquet_speed_of, root, rows, names)


def parquet_speed_of(root, rows, name):
    table = clickbench(rows // 2) if name == CLICKBENCH else load_table(root, rows, name)
    pa.set_cpu_count(1)
    formats = {}
    for codec in PARQUET_CODECS:
        formats["parquet", codec] = (
            lambda out, codec=codec: write_parquet(table, out, codec),
            lambda path: pq.read_table(path, use_threads=False))
        formats["protium", codec] = (
            lambda out, write=write_protium(False, schema=default_schema(table, codec), threads=1):
                write(table, out),
            lambda path: pyprotium.read_table(path, threads=1))
    results = {}
    with tempfile.TemporaryDirectory(prefix="vortex_cmp_") as work:
        path = lambda key: os.path.join(work, "-".join(key))
        for key, (write, _) in formats.items():
            seconds = min(timed(lambda: write(path(key)))[2] for _ in range(2))
            results[key] = [os.path.getsize(path(key)) / 1e6, float("inf"), seconds]
        # In turns, so that a slow moment does not hit one format only.
        for _ in range(5):
            for key, (_, read) in formats.items():
                results[key][1] = min(results[key][1], timed(lambda: read(path(key)))[2] * 1e3)
    for codec in PARQUET_CODECS:
        (size, read, write), (size2, read2, write2) = results["parquet", codec], results["protium", codec]
        print(f"| {name} | {codec} | {size:.2f} | {size2:.2f} | {read:.0f} | {read2:.0f} | "
              f"{write:.2f} | {write2:.2f} |", flush=True)


def main():
    parts = {"flat": (flat, 100_000), "nested": (nested, 500_000), "small": (small, None),
             "write": (write_speed, 1_000_000), "read": (read_speed, 1_000_000),
             "parquet": (parquet_sizes, 100_000), "parquet-speed": (parquet_speed, 1_000_000)}
    if len(sys.argv) < 3 or sys.argv[1] not in parts:
        sys.exit(__doc__)
    part, rows = parts[sys.argv[1]]
    if rows is None:
        part(sys.argv[2])
    else:
        part(sys.argv[2], int(sys.argv[3]) if len(sys.argv) > 3 else rows)


if __name__ == "__main__":
    main()
