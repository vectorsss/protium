"""A second reader of .protium files, written from docs/FORMAT.md alone.

It shares no code with the library. If the two read something different, then the library or
its description is wrong. The reader is simple and slow, and not a part of the package: use it
to check the format, or as an example for a reader in another language.

Floats come back as their bits, so that NaN and -0.0 can be compared. Bytes, UUIDs and
`binary` come back in hex, dates and times as their number of units.
"""

import datetime
import json
import struct
from dataclasses import dataclass

import blake3
import crc32c
import lz4.block
import numpy as np
import snappy
import zstandard
import pco_reader

NUMPY = {
    "i8": "<i1", "i16": "<i2", "i32": "<i4", "i64": "<i8",
    "u8": "<u1", "u16": "<u2", "u32": "<u4", "u64": "<u8",
    "f16": "<f2", "f32": "<f4", "f64": "<f8",
}  # fmt: skip
U64 = (1 << 64) - 1
TIMES = ("date", "datetime", "time", "duration")

LOCATIONS, GROUPS = 128, 129
STATISTICS, VALUE_SETS, BLOOM_FILTERS = 1, 2, 3


# --- Conventions ----------------------------------------------------------------------------


class Source:
    """Bytes that are read from the front."""

    def __init__(self, data):
        self.data, self.at = data, 0

    def left(self):
        return len(self.data) - self.at

    def take(self, n):
        assert 0 <= n <= self.left(), "the data ends too early"
        self.at += n
        return self.data[self.at - n : self.at]

    def rest(self):
        return self.take(self.left())

    def u8(self):
        return self.take(1)[0]

    def u32(self):
        return struct.unpack("<I", self.take(4))[0]

    def varint(self):
        value = shift = 0
        while True:
            byte = self.u8()
            value |= (byte & 0x7F) << shift
            shift += 7
            if byte < 0x80:
                return value

    def zigzag(self):
        return unzigzag(self.varint())

    def section(self):
        return self.take(self.varint())


def unzigzag(n):
    return n >> 1 ^ -(n & 1)


def check(data, checksum):
    assert crc32c.crc32c(bytes(data)) == checksum, "wrong checksum"


def unzstd(data, first_page=None):
    prefix = None
    if first_page:
        kind = zstandard.DICT_TYPE_RAWCONTENT
        prefix = zstandard.ZstdCompressionDict(first_page, dict_type=kind)
    return zstandard.ZstdDecompressor(dict_data=prefix).decompress(bytes(data))


# --- Types and their leaves -----------------------------------------------------------------


@dataclass
class Leaf:
    data_type: str
    value: dict = None  # the type of the values, if the leaf has statistics
    cut: bool = True  # False for the values of a dictionary, which are never cut into pages
    coders: list = None


def leaves(kind, cut=True):
    """The leaves of a type, in order."""
    name = kind["kind"]
    inner = lambda key: leaves(kind[key], cut)
    if name == "primitive":
        return [Leaf(kind["data_type"], kind, cut)]
    if name == "bool":
        return [Leaf("u8", kind, cut)]
    if name in ("utf8", "binary"):
        return [Leaf("u32", None, cut), Leaf("bytes", kind, cut)]
    if name == "date":
        return [Leaf("i32" if kind["unit"] == "days" else "i64", kind, cut)]
    if name in TIMES:
        return [Leaf("i64", kind, cut)]
    if name in ("decimal128", "decimal256"):
        more = 1 if name == "decimal128" else 3
        return [Leaf("i64", kind, cut)] + [Leaf("i64", None, cut) for _ in range(more)]
    if name == "uuid":
        return [Leaf("bytes", kind, cut)]
    if name == "nullable":
        return [Leaf("u8", None, cut)] + inner("inner")
    if name == "list":
        return [Leaf("u32", None, cut)] + inner("inner")
    if name == "map":
        return [Leaf("u32", None, cut)] + inner("key") + inner("value")
    if name == "struct":
        return [leaf for field in kind["fields"] for leaf in column_leaves(field, cut)]
    if name == "union":
        return [Leaf("u8", None, cut)] + [
            leaf for _, variant in kind["variants"] for leaf in leaves(variant, cut)
        ]
    if name == "dictionary":
        return leaves(kind["inner"], cut=False) + [Leaf("u32", None, cut)]
    raise ValueError(f"unknown type {name}")


def column_leaves(column, cut=True):
    """The leaves of a column or of a struct's field, with their coders."""
    result = leaves(column["logical_type"], cut)
    encodings = iter(column["encodings"])
    for leaf in result:
        if leaf.coders is None:  # the leaves inside a struct have theirs already
            leaf.coders = next(encodings)
    assert next(encodings, None) is None
    return result


def values(kind, data, n):
    """`n` values of a type, from an iterator over its decoded leaves."""
    name = kind["kind"]

    def leaf(count=n):
        result = next(data)
        assert len(result) == count
        return result

    if name == "primitive":
        numbers = leaf()
        if kind["data_type"][0] == "f":
            numbers = numbers.view(f"<u{numbers.itemsize}")
        return numbers.tolist()
    if name == "bool":
        return [{0: False, 1: True}[x] for x in leaf().tolist()]
    if name in ("utf8", "binary"):
        texts = split(leaf().tolist(), next(data))
        return [x.decode() if name == "utf8" else x.hex() for x in texts]
    if name in TIMES:
        return leaf().tolist()
    if name in ("decimal128", "decimal256"):
        parts = [leaf().tolist() for _ in range(2 if name == "decimal128" else 4)]
        result = []
        for first, *others in zip(*parts):
            for part in others:
                first = first << 64 | part & U64
            result.append(first)
        return result
    if name == "uuid":
        return [x.hex() for x in split([16] * n, next(data))]
    if name == "nullable":
        present = [{0: False, 1: True}[x] for x in leaf().tolist()]
        inner = iter(values(kind["inner"], data, sum(present)))
        return [next(inner) if x else None for x in present]
    if name == "list":
        lengths = leaf().tolist()
        return split(lengths, values(kind["inner"], data, sum(lengths)))
    if name == "map":
        lengths = leaf().tolist()
        keys = values(kind["key"], data, sum(lengths))
        entries = zip(keys, values(kind["value"], data, sum(lengths)))
        return split(lengths, [list(entry) for entry in entries])
    if name == "struct":
        fields = {f["name"]: values(f["logical_type"], data, n) for f in kind["fields"]}
        return [dict(zip(fields, row)) for row in zip(*fields.values())]
    if name == "union":
        tags = leaf().tolist()
        variants = [
            (label, iter(values(variant, data, tags.count(i))))
            for i, (label, variant) in enumerate(kind["variants"])
        ]
        return [{variants[tag][0]: next(variants[tag][1])} for tag in tags]
    if name == "dictionary":
        inner = [next(data) for _ in leaves(kind["inner"])]
        dictionary = values(kind["inner"], iter(inner), value_count(kind["inner"], inner))
        return [dictionary[i] for i in leaf().tolist()]
    raise ValueError(f"unknown type {name}")


def split(lengths, data):
    result, at = [], 0
    for length in lengths:
        result.append(data[at : at + length])
        at += length
    assert at == len(data)
    return result


def value_count(kind, decoded):
    """How many values the leaves of a type have."""
    if kind["kind"] == "struct":
        return value_count(kind["fields"][0]["logical_type"], decoded)
    if kind["kind"] == "dictionary":
        return len(decoded[len(leaves(kind)) - 1])
    return len(decoded[0]) // (16 if kind["kind"] == "uuid" else 1)


# --- Coders ---------------------------------------------------------------------------------


def pco_chunk(source, data_type):
    chunk = pco_reader.Chunk(source.data[source.at :], data_type)
    source.take(chunk.length)
    return chunk


def pco_page(chunk, source, n):
    result, length = chunk.read_page(source.data[source.at :], n)
    source.take(length)
    return result


def pco(data, data_type):
    """pco<T>, if nothing is shared between pages."""
    source, parts = Source(data), [np.zeros(0, NUMPY[data_type])]
    while source.left():
        n = source.varint()
        parts.append(pco_page(pco_chunk(source, data_type), source, n))
    return np.concatenate(parts)


def pco_pages(shared, pages, data_type):
    """pco<T>, with the chunk metadata in the shared part."""
    source, chunks = Source(shared), []
    while source.left():
        chunks.append(pco_chunk(source, data_type))
    result = []
    for page in pages:
        source, parts = Source(page), [np.zeros(0, NUMPY[data_type])]
        while source.left():
            chunk = chunks[source.varint() if len(chunks) > 1 else 0]
            n = source.varint() + 1
            parts.append(pco_page(chunk, source, n))
        result.append(np.concatenate(parts))
    return result


class Bits:
    """Bits that are read from the highest one of each byte."""

    def __init__(self, data):
        self.value, self.left = int.from_bytes(bytes(data), "big"), 8 * len(data)

    def take(self, n):
        self.left -= n
        assert self.left >= 0, "the data ends too early"
        return self.value >> self.left & ((1 << n) - 1)


def leb128(data, data_type):
    source, result = Source(data), []
    while source.left():
        n = source.varint()
        result.append(unzigzag(n) if data_type[0] == "i" else n)
    return np.array(result, NUMPY[data_type])


def bitpack(source, n, width, data_type):
    if width == 0:
        return np.zeros(n, NUMPY[data_type])
    bits = np.unpackbits(np.frombuffer(bytes(source.rest()), "u1"), bitorder="little")
    bits = bits[: n * width].reshape(n, width).astype("u8")
    return (bits << np.arange(width, dtype="u8")).sum(axis=1, dtype="u8").astype(NUMPY[data_type])


def gorilla(data, data_type):
    source = Source(data)
    n = source.varint()
    size, field = (32, 5) if data_type == "f32" else (64, 6)
    bits = Bits(source.rest())
    result, length, trailing = [], 0, 0
    for i in range(n):
        if i == 0:
            value = bits.take(size)
        elif bits.take(1):
            if bits.take(1):
                leading = bits.take(field)
                length = bits.take(field) + 1
                trailing = size - leading - length
            value ^= bits.take(length) << trailing
        result.append(value)
    return np.array(result, f"<u{size // 8}").view(NUMPY[data_type])


def elias_fano(data, data_type):
    source = Source(data)
    n, low_bits = source.varint(), source.u8()
    high, low = Bits(source.section()), Bits(source.rest())
    result, above = [], 0
    for _ in range(n):
        while not high.take(1):
            above += 1
        result.append(above << low_bits | low.take(low_bits))
    return np.array(result, NUMPY[data_type])


def from_decimals(places, positions, bits, digits, data_type):
    numbers = [
        int(m) / 10.0**p if p >= 0 else float(int(m)) * 10.0**-p for m, p in zip(digits, places)
    ]
    result = np.array(numbers, "<f8").astype(NUMPY[data_type])
    raw = result.view(f"<u{result.itemsize}")
    raw[positions] = bits.astype(raw.dtype)
    return result


def decimal_float(shared, pages, data_type):
    """All pages; `shared` is None if every page is complete."""
    if shared is None:
        return [decimal_float_page(page, data_type) for page in pages]
    shared, pages = Source(shared), [Source(page) for page in pages]

    def section(kind):
        return pco_pages(shared.section(), [page.section() for page in pages], kind)

    def rest(kind):
        return pco_pages(shared.rest(), [page.rest() for page in pages], kind)

    layout = shared.u8()
    if layout == 0:
        return rest(data_type)
    same = shared.u8() if layout == 1 else None
    exponents = section("u8") if layout == 2 else None
    positions, bits, digits = section("u32"), section("u64"), rest("i64")
    result = []
    for i, m in enumerate(digits):
        places = [same] * len(m) if layout == 1 else exponents[i].astype(int) - 22
        result.append(from_decimals(places, positions[i], bits[i], m, data_type))
    return result


def decimal_float_page(page, data_type):
    source = Source(page)
    layout = source.u8()
    if layout == 0:
        return pco(source.rest(), data_type)
    same = source.u8() if layout == 1 else None
    exponents = pco(source.section(), "u8").astype(int) - 22 if layout == 2 else None
    positions = pco(source.section(), "u32")
    bits = pco(source.section(), "u64") if len(positions) else np.zeros(0, "u8")
    digits = pco(source.rest(), "i64")
    places = [same] * len(digits) if layout == 1 else exponents
    return from_decimals(places, positions, bits, digits, data_type)


@dataclass
class TimeFormat:
    separators: str
    point: str
    digits: int
    omit_zeros: int
    suffix: bytes

    @staticmethod
    def read(source):
        separators = bytes(source.take(5)).decode()
        point, digits, omit = chr(source.u8()), source.u8(), source.u8()
        return TimeFormat(separators, point, digits, omit, bytes(source.take(source.u8())))

    def texts(self, times):
        return b"".join(self.text(int(time)) for time in times)

    def text(self, time):
        seconds, fraction = divmod(time, 10**self.digits)
        days, seconds = divmod(seconds, 86400)
        year, month, day = civil(days)
        a, b, c, d, e = self.separators
        hour, minute, second = seconds // 3600, seconds // 60 % 60, seconds % 60
        text = f"{year:04}{a}{month:02}{b}{day:02}{c}{hour:02}{d}{minute:02}{e}{second:02}"
        if self.digits and not (self.omit_zeros and fraction == 0):
            text += f"{self.point}{fraction:0{self.digits}}"
        return text.encode() + self.suffix


def civil(days):
    """The date that is `days` after 1970-01-01. Python has no year 0, so go 400 years on."""
    day = days + datetime.date(1970, 1, 1).toordinal()
    years = 400 if day < 1 else 0
    date = datetime.date.fromordinal(day + (146097 if years else 0))
    return date.year - years, date.month, date.day


def datetime_text(shared, pages):
    head = Source(pages[0] if shared is None else shared)
    if head.u8() == 0:
        if shared is None:
            return [unzstd(page[1:]) for page in pages]
        return zstd(head.rest(), pages)
    if shared is None:
        result = []
        for page in map(Source, pages):
            assert page.u8() == 1
            time_format = TimeFormat.read(page)
            result.append(time_format.texts(pco(page.rest(), "i64")))
        return result
    time_format = TimeFormat.read(head)
    return [time_format.texts(times) for times in pco_pages(head.rest(), pages, "i64")]


def zstd(shared, pages):
    if not shared:
        return [unzstd(page) for page in pages]
    first = unzstd(shared)
    return [unzstd(page, first) if len(page) else first for page in pages]


def join_uuids(first, last):
    result = []
    for a, b in zip(first.tolist(), last.tolist()):
        version, above = a >> 60, a >> 12 & (1 << 48) - 1
        result.append(struct.pack(">QQ", above << 16 | version << 12 | a & 0xFFF, b))
    return result


def uuid_halves(source):
    return join_uuids(pco(source.section(), "u64"), pco(source.rest(), "u64"))


def uuid(shared, pages):
    if shared is None:
        return [uuid_page(Source(page)) for page in pages]
    shared = Source(shared)
    if shared.u8() == 0:
        pages = [Source(page) for page in pages]
        first = pco_pages(shared.section(), [page.section() for page in pages], "u64")
        last = pco_pages(shared.rest(), [page.rest() for page in pages], "u64")
        return [b"".join(join_uuids(a, b)) for a, b in zip(first, last)]
    different = uuid_halves(Source(shared.section()))
    indices = pco_pages(shared.rest(), pages, "u32")
    return [b"".join(different[i] for i in index) for index in indices]


def uuid_page(source):
    if source.u8() == 0:
        return b"".join(uuid_halves(source))
    index = pco(source.section(), "u32")
    different = uuid_halves(source)
    return b"".join(different[i] for i in index)


def running_sum(numbers):
    return np.cumsum(numbers, dtype=numbers.dtype)


def lz4_page(data):
    source = Source(data)
    size = source.varint()
    return lz4.block.decompress(bytes(source.rest()), uncompressed_size=size)


def decode_page(coder, data, data_type):
    """Undoes a coder that shares nothing between pages."""
    name = coder["id"]
    if name == "delta":
        return running_sum(data)
    if name == "delta_of_delta":
        return running_sum(running_sum(data))
    if name == "deltamin":
        return data[1:] + data[:1] if len(data) else data
    if name == "rle":
        return np.repeat(data[0::2], data[1::2].astype("i8"))
    if name == "leb128":
        return leb128(data, data_type)
    if name in ("bitpack_fixed", "bitpack_auto"):
        source = Source(data)
        n = source.varint()
        width = coder["params"]["width"] if name == "bitpack_fixed" else source.u8()
        return bitpack(source, n, width, data_type)
    if name == "gorilla":
        return gorilla(data, data_type)
    if name == "elias_fano":
        return elias_fano(data, data_type)
    if name == "lz4":
        return lz4_page(data)
    if name == "snappy":
        return snappy.uncompress(bytes(data))
    raise ValueError(f"unknown coder {name}")


def decode_pages(coder, shared, pages, data_type):
    """Undoes a coder; `shared` is None if every page is complete."""
    name = coder["id"]
    if name == "pcodec":
        if shared is None:
            return [pco(page, data_type) for page in pages]
        return pco_pages(shared, pages, data_type)
    if name == "decimal_float":
        return decimal_float(shared, pages, data_type)
    if name == "datetime_text":
        return datetime_text(shared, pages)
    if name == "uuid":
        return uuid(shared, pages)
    if name == "zstd":
        return zstd(shared, pages)
    assert shared is None, f"{name} shares nothing"
    return [decode_page(coder, page, data_type) for page in pages]


KEEP_THE_TYPE = {"delta", "delta_of_delta", "deltamin", "rle"}
NEED_ALL_VALUES = {
    "deltamin", "bitpack_auto", "elias_fano", "pcodec", "decimal_float", "datetime_text",
    "uuid", "zstd", "lz4", "snappy",
}  # fmt: skip


def decode(leaf, shared, pages):
    """The numbers or bytes of a leaf."""
    stages, data_type = [], leaf.data_type
    for coder in leaf.coders:
        stages.append((coder, data_type))
        data_type = data_type if coder["id"] in KEEP_THE_TYPE else "bytes"
    assert data_type == "bytes"

    count = sum(coder["id"] in NEED_ALL_VALUES for coder in leaf.coders)
    parts = [None] * count
    if len(shared):
        source = Source(shared)
        parts = [source.section() for _ in range(count - 1)] + [source.rest()]
        parts = [part if len(part) else None for part in parts]

    for coder, data_type in reversed(stages):
        part = parts.pop() if coder["id"] in NEED_ALL_VALUES else None
        with np.errstate(over="ignore"):  # sums wrap around
            pages = decode_pages(coder, part, pages, data_type)
    if leaf.data_type == "bytes":
        return b"".join(bytes(page) for page in pages)
    return np.concatenate(pages)


# --- Metadata -------------------------------------------------------------------------------


@dataclass
class Location:
    offset: int
    length: int
    checksum: int = None


class Locations:
    """A list of locations. Each says how far it is from the end of those before it."""

    def __init__(self, source):
        self.source, self.end, self.all = source, 0, []

    def read(self):
        length, offset = self.source.varint(), 0
        if length:
            distance = self.source.zigzag()
            offset = self.end + distance
            if distance >= 0:
                self.end = offset + length
        self.all.append(Location(offset, length))
        return self.all[-1]

    def read_leaves(self, page_count, cut):
        """For every leaf the location of its shared part, and those of its pages."""
        cut = [c and page_count > 1 for c in cut]
        nothing = Location(0, 0)
        first = [self.read() for _ in cut]
        result = [(one, []) if c else (nothing, [one]) for one, c in zip(first, cut)]
        if any(cut):
            for _ in range(page_count):
                for (_, pages), c in zip(result, cut):
                    if c:
                        pages.append(self.read())
        return result

    def read_checksums(self):
        for location in self.all:
            if location.length:
                location.checksum = self.source.u32()


@dataclass
class Statistics:
    nulls: int
    lower: object
    upper: object
    not_finite: bool


@dataclass
class Group:
    columns: list
    distinct: int
    row_numbers: tuple
    encoding: list


def is_integer(kind):
    return kind["kind"] in TIMES or kind.get("data_type", "f")[0] in "iu"


def read_value(source, kind):
    """A value in the metadata. Floats are floats here, not their bits."""
    name, data_type = kind["kind"], kind.get("data_type", "")
    if data_type[:1] == "u":
        return source.varint()
    if is_integer(kind):
        return source.zigzag()
    if name == "bool":
        return bool(source.u8())
    if data_type in ("f16", "f32"):
        return struct.unpack("<f", source.take(4))[0]
    if data_type == "f64":
        return struct.unpack("<d", source.take(8))[0]
    if name == "utf8":
        return bytes(source.section()).decode()
    if name == "binary":
        return source.section().hex()
    if name == "uuid":
        return source.take(16).hex()
    return int.from_bytes(source.take(16 if name == "decimal128" else 32), "big", signed=True)


def hash64(data):
    m = 0xC6A4A7935BD1E995
    h = 0xE17A1465 ^ (len(data) * m & U64)
    whole = len(data) // 8 * 8
    for i in range(0, whole, 8):
        k = int.from_bytes(data[i : i + 8], "little") * m & U64
        h = (h ^ ((k ^ k >> 47) * m & U64)) * m & U64
    if len(data) > whole:
        h = (h ^ int.from_bytes(data[whole:], "little")) * m & U64
    h = (h ^ h >> 47) * m & U64
    return h ^ h >> 47


@dataclass
class BloomFilter:
    hashes: int
    bits: bytes

    def might_contain(self, key):
        first = hash64(key)
        second = hash64(struct.pack("<Q", first))
        for i in range(self.hashes):
            bit = (first + i * second & U64) % (8 * len(self.bits))
            if not self.bits[bit // 8] >> bit % 8 & 1:
                return False
        return True


# --- Files ----------------------------------------------------------------------------------


class File:
    """A .protium file. `catalog` is the directory with the schemas that are not in files."""

    def __init__(self, path, catalog=None):
        with open(path, "rb") as file:
            self.data = memoryview(file.read())
        source = Source(self.data)
        header = bytes(source.take(9))
        assert header[:7] == b"PROTIUM" and header[7] == 1
        assert header[8] & 0x0F & ~0x01 == 0, "a flag that must be known"
        footer_length, footer_checksum = struct.unpack("<QI", self.data[-21:-9])
        assert bytes(self.data[-9:]) == header

        if header[8] & 0x01:
            name = bytes(source.take(32))
            check(name, source.u32())
            with open(f"{catalog}/{name.hex()}.json", "rb") as file:
                schema = file.read()
            assert blake3.blake3(schema).digest() == name
            schema_checksum = 0
        else:
            compressed = source.take(source.u32())
            schema = unzstd(compressed)
            schema_checksum = crc32c.crc32c(bytes(compressed))
        self.body = source.at
        self.schema = json.loads(schema)
        assert self.schema["version"] == 1
        self.columns = self.schema["columns"]
        self.leaves = [column_leaves(column) for column in self.columns]

        footer_start = len(self.data) - 21 - footer_length
        self.read_footer(self.data[footer_start:-21], footer_checksum, schema_checksum)
        self.read_blocks(footer_start)

    def read_footer(self, footer, checksum, schema_checksum):
        check(footer, checksum)
        source = Source(footer)
        assert source.u32() == schema_checksum
        self.writer = bytes(source.section()).decode()
        self.rows_per_page = source.varint()
        self.row_counts = [source.varint() for _ in range(source.varint())]
        assert self.rows_per_page > 0 and self.row_counts
        self.blocks = [
            (source.u8(), source.varint(), source.varint(), source.varint(), source.u32())
            for _ in range(source.varint())
        ]
        assert source.left() == 0

    def read_blocks(self, end):
        at = end - sum(length for _, _, length, _, _ in self.blocks)
        kinds = {}
        for kind, column_count, length, full_length, checksum in self.blocks:
            block = self.data[at : at + length]
            at += length
            check(block, checksum)
            block = block if length == full_length else unzstd(block)
            assert len(block) == full_length
            kinds.setdefault(kind, []).append((column_count, Source(block)))
        needed = {kind for kind in kinds if kind >= 128}
        assert needed <= {LOCATIONS, GROUPS}, "a block that must be known"

        def every_column(kind, read):
            """What the blocks of a kind have for each column, or None without such blocks."""
            if kind not in kinds:
                return None
            result, columns = [], iter(self.leaves)
            for column_count, source in kinds[kind]:
                result += [read(source, next(columns)) for _ in range(column_count)]
                assert source.left() == 0
            assert next(columns, None) is None
            return result

        self.locations = every_column(LOCATIONS, self.read_locations)
        self.statistics = every_column(STATISTICS, self.read_statistics)
        self.value_sets = every_column(VALUE_SETS, self.read_value_sets)
        self.bloom_filters = every_column(BLOOM_FILTERS, self.read_bloom_filters)
        self.groups = [[] for _ in self.row_counts]
        if GROUPS in kinds:
            [(column_count, source)] = kinds[GROUPS]
            assert column_count == 0
            self.groups = [self.read_groups(source) for _ in self.row_counts]
            assert source.left() == 0

    def read_locations(self, source, column):
        """For every stripe the number of pages, and the locations of all leaves."""
        locations, result = Locations(source), []
        for _ in self.row_counts:
            page_count = source.varint()
            parts = locations.read_leaves(page_count, [leaf.cut for leaf in column])
            result.append((page_count, parts))
        locations.read_checksums()
        return result

    def read_statistics(self, source, column):
        """For every leaf a list with the statistics of all stripes."""
        flags = [[source.u8() for _ in self.row_counts] for _ in column]
        result = []
        for leaf, stripes in zip(column, flags):
            result.append([])
            for flag in stripes:
                nulls = source.varint() if flag & 0x02 else 0 if flag & 0x01 else None
                lower = read_value(source, leaf.value) if flag & 0x04 else None
                upper = lower if flag & 0x10 else None
                if flag & 0x08 and not flag & 0x10:
                    upper = read_value(source, leaf.value)
                not_finite = bool(flag & 0x40) if flag & 0x20 else None
                result[-1].append(Statistics(nulls, lower, upper, not_finite))
        return result

    def read_value_sets(self, source, column):
        """For every leaf a list with the values in each stripe, or None if there is no set."""
        result = []
        for leaf in column:
            result.append([])
            for _ in self.row_counts:
                found = []
                for _ in range(source.varint()):
                    if found and is_integer(leaf.value):
                        found.append(found[-1] + source.varint())
                    else:
                        found.append(read_value(source, leaf.value))
                result[-1].append(found or None)
        return result

    def read_bloom_filters(self, source, column):
        """For every leaf a list with the filter of each stripe, or None if there is none."""
        hashes = [[source.u8() for _ in self.row_counts] for _ in column]
        locations = Locations(source)
        found = [[(k, locations.read()) if k else None for k in stripes] for stripes in hashes]
        locations.read_checksums()
        return [
            [one and BloomFilter(one[0], self.part(one[1])) for one in stripes] for stripes in found
        ]

    def read_groups(self, source):
        result = []
        for _ in range(source.varint()):
            columns = [source.varint() for _ in range(source.varint())]
            distinct, page_count = source.varint(), source.varint()
            locations = Locations(source)
            [row_numbers] = locations.read_leaves(page_count, [True])
            locations.read_checksums()
            encoding = json.loads(bytes(source.section()))
            result.append(Group(columns, distinct, row_numbers, encoding))
        return result

    def part(self, location):
        if location.length == 0:
            return b""
        start = self.body + location.offset
        data = self.data[start : start + location.length]
        check(data, location.checksum)
        return data

    def leaf(self, leaf, location):
        shared, pages = location
        return decode(leaf, self.part(shared), [self.part(page) for page in pages])

    def page_count(self, rows):
        return -(-rows // self.rows_per_page)

    def read(self, column, stripe):
        """The values of a column in a stripe."""
        rows = self.row_counts[stripe]
        page_count, locations = self.locations[column][stripe]
        group = next((g for g in self.groups[stripe] if column in g.columns), None)
        stored = group.distinct if group else rows
        assert page_count in (0, 1, self.page_count(stored))

        decoded = (self.leaf(*both) for both in zip(self.leaves[column], locations))
        kind = self.columns[column]["logical_type"]
        if page_count == 0:  # one value for all rows
            result = values(kind, decoded, 1) * stored
        else:
            result = values(kind, decoded, stored)
        if group:
            leaf = Leaf("u32", coders=group.encoding)
            assert len(group.row_numbers[1]) in (1, self.page_count(rows))
            numbers = self.leaf(leaf, group.row_numbers).tolist()
            assert len(numbers) == rows
            result = [result[i] for i in numbers]
        return result
