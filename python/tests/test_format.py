"""The library and a second reader, written from docs/FORMAT.md, read the same from a file."""

import math
import struct
from pathlib import Path

import numpy as np
import pytest

pa = pytest.importorskip("pyarrow")
for module in ("blake3", "crc32c", "lz4.block", "snappy", "zstandard"):
    pytest.importorskip(module)

import pyprotium
from format_reader import File

FILES = Path(__file__).parents[2] / "tests" / "fixtures" / "archive"
SAMPLES = sorted(path.stem for path in FILES.glob("*.protium"))
FLOATS = {pa.float16(): "<u2", pa.float32(): "<u4", pa.float64(): "<u8"}


def python_values(array):
    """The values of an Arrow array in the form in which `File.read` returns them."""
    if isinstance(array, pa.ChunkedArray):
        return [value for chunk in array.chunks for value in python_values(chunk)]
    if isinstance(array, pa.ExtensionArray):
        return python_values(array.storage)
    kind, n = array.type, len(array)
    if pa.types.is_union(kind):
        variants = [python_values(array.field(i)) for i in range(kind.num_fields)]
        places = zip(array.type_codes.to_pylist(), array.offsets.to_pylist())
        return [{kind.field(tag).name: variants[tag][at]} for tag, at in places]
    if pa.types.is_dictionary(kind):
        dictionary = python_values(array.dictionary)
        return [None if i is None else dictionary[i] for i in array.indices.to_pylist()]
    if array.null_count:
        present = iter(python_values(array.drop_null()))
        return [next(present) if valid else None for valid in array.is_valid().to_pylist()]
    if kind in FLOATS:
        return np.frombuffer(array.buffers()[1], FLOATS[kind])[array.offset :][:n].tolist()
    if pa.types.is_temporal(kind):
        numbers = np.frombuffer(array.buffers()[1], f"<i{kind.bit_width // 8}")
        return numbers[array.offset :][:n].tolist()
    if pa.types.is_decimal(kind):
        width, data = kind.bit_width // 8, array.buffers()[1].to_pybytes()
        starts = range(array.offset * width, (array.offset + n) * width, width)
        return [int.from_bytes(data[i : i + width], "little", signed=True) for i in starts]
    if any(
        test(kind)
        for test in (pa.types.is_binary, pa.types.is_large_binary, pa.types.is_fixed_size_binary)
    ):
        return [value.hex() for value in array.to_pylist()]
    if pa.types.is_map(kind) or pa.types.is_list(kind) or pa.types.is_large_list(kind):
        offsets = array.offsets.to_pylist()
        lengths = zip(offsets, offsets[1:])
        if pa.types.is_map(kind):
            entries = zip(python_values(array.keys), python_values(array.items))
            inner = [list(entry) for entry in entries]
        else:
            inner = python_values(array.values)
        return [inner[start:end] for start, end in lengths]
    if pa.types.is_struct(kind):
        names = [kind.field(i).name for i in range(kind.num_fields)]
        fields = [python_values(array.field(i)) for i in range(kind.num_fields)]
        return [dict(zip(names, row)) for row in zip(*fields)]
    return array.to_pylist()


def as_number(value, kind):
    """Floats as floats, and None if they are not finite. Everything else stays as it is."""
    code = {"f16": "<e", "f32": "<f", "f64": "<d"}.get(kind.get("data_type"))
    if code is None:
        return value
    [number] = struct.unpack(code, value.to_bytes(struct.calcsize(code), "little"))
    return number if math.isfinite(number) else None


def order(value):
    if isinstance(value, float):
        return value, math.copysign(1, value)
    return value.encode() if isinstance(value, str) else value


def hashed_bytes(value, kind):
    """The bytes of a value that a Bloom filter has."""
    codes = {
        "i8": "<b", "i16": "<h", "i32": "<i", "i64": "<q",
        "u8": "<B", "u16": "<H", "u32": "<I", "u64": "<Q",
        "f16": "<f", "f32": "<f", "f64": "<d",
    }  # fmt: skip
    if kind["kind"] == "utf8":
        return value.encode()
    if kind["kind"] in ("binary", "uuid"):
        return bytes.fromhex(value)
    days = kind["kind"] == "date" and kind["unit"] == "days"
    return struct.pack("<i" if days else codes[kind.get("data_type", "i64")], value)


def check_metadata(file, column, stripe, found):
    """The metadata of a column that is not nested must fit the values `found` in a stripe."""
    kind, leaf = file.columns[column]["logical_type"], 0
    if kind["kind"] == "nullable":
        assert file.statistics[column][0][stripe].nulls == found.count(None)
        kind, leaf = kind["inner"], 1
    if kind["kind"] == "dictionary":
        kind = kind["inner"]
    if kind["kind"] in ("list", "map", "struct", "union", "nullable", "dictionary"):
        return
    leaf += kind["kind"] in ("utf8", "binary")

    numbers = [as_number(value, kind) for value in found if value is not None]
    finite = [number for number in numbers if number is not None]
    statistics = file.statistics[column][leaf][stripe]
    if kind.get("data_type", "")[:1] == "f":
        assert statistics.not_finite == (len(finite) < len(numbers))
    if finite:
        for bound, value in (
            (statistics.lower, min(finite, key=order)),
            (statistics.upper, max(finite, key=order)),
        ):
            if isinstance(value, str) and len(value) > 100:  # may be cut off
                assert value.startswith(bound)
            else:
                assert repr(bound) == repr(value)
    else:
        assert statistics.lower is None and statistics.upper is None

    value_set = file.value_sets and file.value_sets[column][leaf][stripe]
    if value_set:
        different = {repr(number): number for number in finite}
        assert list(map(repr, value_set)) == [
            repr(number) for number in sorted(different.values(), key=order)
        ]
    bloom_filter = file.bloom_filters and file.bloom_filters[column][leaf][stripe]
    if bloom_filter:
        assert all(bloom_filter.might_contain(hashed_bytes(v, kind)) for v in finite)


def check_file(path):
    file = File(path)
    table = pyprotium.read_table(str(path))
    assert table.column_names == [column["name"] for column in file.columns]
    assert table.num_rows == sum(file.row_counts)
    for i, name in enumerate(table.column_names):
        expected, start = python_values(table.column(name)), 0
        for stripe, rows in enumerate(file.row_counts):
            found = file.read(i, stripe)
            assert found == expected[start : start + rows], f"{name}, stripe {stripe}"
            check_metadata(file, i, stripe, found)
            start += rows
    return file


@pytest.mark.parametrize("name", [name for name in SAMPLES if name != "catalog"])
def test_sample_files(name):
    check_file(FILES / f"{name}.protium")


def test_schema_from_a_catalog():
    file = File(FILES / "catalog.protium", FILES)
    for i in range(len(file.columns)):
        assert [len(file.read(i, s)) for s in range(len(file.row_counts))] == file.row_counts


def test_new_file(tmp_path):
    """What this version writes by default, with several pages."""
    n = 50_000
    rng = np.random.default_rng(1)
    table = pa.table(
        {
            "id": pa.array(np.arange(n)),
            "noise": pa.array(rng.normal(size=n)),
            "price": pa.array(np.round(rng.uniform(0, 100, n), 2)),
            "small": pa.array(rng.integers(0, 5, n), pa.uint8()),
            "city": pa.array([None if x == 3 else f"city {x}" for x in rng.integers(0, 9, n)]),
            "time": pa.array([f"2026-01-02 03:{i // 60 % 60:02}:{i % 60:02}" for i in range(n)]),
            "same": pa.array(["x"] * n),
            "list": pa.array([list(range(i % 4)) for i in range(n)]),
        }
    )
    path = tmp_path / "new.protium"
    pyprotium.write_table(str(path), table)
    file = check_file(path)
    assert any(pages > 1 for column in file.locations for pages, _ in column)
