# The `.protium` file format

This document describes every byte of a `.protium` file, so that a reader can be written
without looking at the code of this library. It covers format version 1.

1. [Compatibility](#compatibility)
2. [Conventions](#conventions)
3. [The parts of a file](#the-parts-of-a-file)
4. [Schema](#schema)
5. [Types and their leaves](#types-and-their-leaves)
6. [Stripes and pages](#stripes-and-pages)
7. [Footer](#footer)
8. [Metadata blocks](#metadata-blocks)
9. [Column groups](#column-groups)
10. [Coders](#coders)
11. [Buffers of `protium::compress`](#buffers-of-protiumcompress)
12. [How the format can grow](#how-the-format-can-grow)

## Compatibility

**Files of stable versions stay readable for the long term. For files of versions that are
not stable, there is no such promise.** All versions of this library before 1.0 are not
stable, and neither is anything in later versions that is marked as experimental.

Until then the format may change with a new minor version, such as from 0.1 to 0.2, but not
with a patch, such as from 0.1.0 to 0.1.1. If a change makes older files unreadable, then the
version in the header goes up. So these files are refused, and never read wrongly, and the
version of the library that wrote them can still convert them. The changelog says when this
happens. `tests/fixtures/archive/` has files with every type and every coder. They only change
together with the version in the header, and `tests/file_format/archive.rs` reads them. So does
`python/tests/format_reader.py`, a second reader that was written from this description alone.

Older versions read newer files as far as they can, which is not a promise either. A file says
itself how much of it a reader can use that does not know everything in it:

| What the reader does not know | What it does |
|---|---|
| the version, or one of the lower four bits of the flags in the header; the `version` in the schema; the kind of a metadata block, from 128 on | It refuses the file. |
| anything in the `logical_type` or the `encodings` of a column | It refuses to read this column. It must not leave it out silently. |
| one of the upper four bits of the flags; a key in the schema; the kind of a metadata block below 128 | It ignores it. |

The meaning of a name or number does not change without a new version in the header.
[How the format can grow](#how-the-format-can-grow) says which of these ways new things
take.

## Conventions

- Integers of a fixed size are little-endian, unless something else is said.
- A **varint** is an unsigned integer in 1 to 10 bytes. Each byte has seven bits, the lowest
  first, and its highest bit says that more bytes follow (LEB128).
- **Zigzag** turns a signed integer into an unsigned one: `(n << 1) ^ (n >> 63)`. So 0, -1,
  1, -2 become 0, 1, 2, 3.
- A **section** is `[length: varint] [bytes]`.
- **CRC32C** is the CRC with the Castagnoli polynomial, as in iSCSI.
- The **body** starts behind the schema. Offsets of data count from there.
- "Bytes" is the type of data that is a string of bytes instead of a list of numbers.

## The parts of a file

```text
header            magic "PROTIUM" (7 bytes), version: u8 = 1, flags: u8
schema            [length: u32] [zstd frame with the schema as JSON]
body              the pages of the columns, and Bloom filters
metadata blocks   where the data is, and what is known about it
footer            where the metadata blocks are
trailer           [length of the footer: u64] [CRC32C of the footer: u32] [copy of the header]
```

| Flag | Meaning |
|---|---|
| `0x01` | The schema is not in the file. In its place are 36 bytes: its hash, and the CRC32C of these 32 bytes as a `u32`. |

To open a file, read the header, the schema, the trailer (the last 21 bytes) and the footer.
The copy of the header is there to notice files that were not written to the end. Nothing
that is written depends on what follows, so a writer never has to go back.

The hash of a schema is the BLAKE3 hash of its JSON in a canonical form: without whitespace
between tokens, with the keys of all objects in Unicode normalization form C and sorted by
their UTF-8 bytes, and with integers in decimal. A catalog is a directory with one file per
schema, `<hash in lower-case hex>.json`, which has this canonical JSON.

## Schema

```json
{
  "version": 1,
  "columns": [
    {
      "name": "cell",
      "logical_type": { "kind": "nullable", "inner": { "kind": "utf8" } },
      "encodings": [
        [{ "id": "rle" }, { "id": "leb128" }, { "id": "zstd" }],
        [{ "id": "pcodec" }],
        [{ "id": "zstd", "params": { "level": 7 } }]
      ]
    }
  ],
  "column_groups": [["cell", "operator"]],
  "null_values": ["-"]
}
```

- `columns` have different names that are not empty.
- `logical_type` is one of the [types](#types-and-their-leaves).
- `encodings` has a list of [coders](#coders) for every leaf of the type, in the order of the
  leaves. The first coder gets the values of the leaf, each other one the output of the one
  before, and the last one returns bytes. A reader applies them in the opposite order. A
  leaf of the type bytes may have an empty list. The leaves of the fields of a `struct` are
  left out here, because every field has its own `encodings`.
- `column_groups` and `null_values` are optional. The first names columns that writers may
  store as [groups](#column-groups), but which ones are groups is said in a metadata block.
  The second has the texts that mean null in CSV files with this schema. Neither is needed
  to read a file.

## Types and their leaves

A column is stored as one or several **leaves**, which are lists of numbers or bytes.

| `kind` | Other keys | Leaves |
|---|---|---|
| `primitive` | `data_type`: `i8`, `i16`, `i32`, `i64`, `u8`, `u16`, `u32`, `u64`, `f16`, `f32` or `f64` | the values |
| `bool` | | `u8`: 0 or 1 |
| `utf8`, `binary` | | `u32`: length of every value in bytes; bytes: the values without anything in between |
| `date` | `unit`: `days` or `millis` | `i32` for days, `i64` for milliseconds since 1970-01-01 |
| `datetime` | `unit`: `seconds`, `millis`, `micros` or `nanos`; `timezone`: a name such as `"UTC"`, or null | `i64`: units since 1970-01-01T00:00:00, in UTC if there is a time zone, and otherwise on a local clock |
| `time` | `unit` as for `datetime` | `i64`: units since midnight |
| `duration` | `unit` as for `datetime` | `i64` |
| `decimal128` | `precision`: 1 to 38; `scale`: 0 to `precision` | two `i64`: the upper and the lower 64 bits of the value times 10^`scale`, in two's complement |
| `decimal256` | `precision`: 1 to 76; `scale`: 0 to `precision` | four `i64`, the highest first, in the same way |
| `uuid` | | bytes: 16 per value, in the order of the text form |
| `nullable` | `inner`: a type | `u8`: 1 for a value, 0 for null; the leaves of `inner` with the values that are not null |
| `list` | `inner`: a type | `u32`: number of elements of every row; the leaves of `inner` with the elements of all rows |
| `map` | `key`, `value`: types | `u32`: number of entries of every row; the leaves of `key`; the leaves of `value` |
| `struct` | `fields`: a list of objects with `name`, `logical_type` and `encodings`, like columns | the leaves of all fields |
| `union` | `variants`: a list of pairs `[name, type]`, at most 255 | `u8`: position of the variant that a row has; for each variant its leaves, with only the rows that have it |
| `dictionary` | `inner`: a type | the leaves of `inner` with the values of the dictionary; `u32`: for every row the position of its value in there |

How many values the leaves of an `inner`, `key`, `value` or variant have follows from the leaf
before them. How many a dictionary has follows from its own leaves.

Types can be nested up to 64 levels deep. The keys of a `map` are not nested, nullable or a
dictionary. A `struct` without fields has no leaves.

## Stripes and pages

The rows of a file are cut into **stripes**, which have nothing in common: each has its own
dictionaries, for example. A column in a stripe is cut into **pages** that can be read on
their own.

A column has one of these numbers of pages in a stripe:

| Pages | Meaning |
|---|---|
| 0 | All rows are equal, and only the first one is stored, as if the stripe had one row. Not for columns with a `struct`, `list`, `map` or `union`, and for at most 2^24 rows. |
| 1 | All rows are in one page. |
| `ceil(rows / rows per page)` | Every page has as many rows as the footer says, except the last one. |

The leaves are cut where the elements of these rows end. For example, a page of a `list` has
the numbers of elements of its rows in the first leaf, and exactly these elements in the
others. The leaves of the `inner` type of a `dictionary` are never cut.

A leaf that is not cut, or that has a single page, is encoded in one piece. The pages of
other leaves can **share** bytes, which are needed to decode any of them. Without shared
bytes, every page is encoded like a leaf of its own. How a coder shares bytes is said
[there](#coders). If several coders of a leaf are able to share something, their shared
bytes are joined in the order of the coders: as sections, but the last one without its
length. These are all coders that are marked with a B below. If none of them has something
to share, there are no shared bytes at all.

The parts of a column in a stripe are

1. for every leaf the only piece, or what its pages share;
2. for every page the pages of all leaves that are cut.

Writers put them into the file in this order, so that a page is in one piece. But a reader
must use the [locations](#kind-128-locations). Parts can also be in several places of the
file at the same time: equal leaves are stored once.

## Footer

Integers without a type are varints.

```text
CRC32C of the zstd frame with the schema: u32     0 if the schema is not in the file
section with the name of the writer               such as "protium 0.1.0", in UTF-8
rows per page                                     at least 1
number of stripes                                 at least 1
number of rows                                    for every stripe
number of metadata blocks
kind: u8, columns, length, uncompressed length, CRC32C: u32     for every metadata block
```

The name of the writer has the program that encoded the data, and its version. If a version
ever writes something wrong, readers can tell its files by this name.

The metadata blocks lie next to each other in this order, and the last one ends where the
footer starts. The CRC32C is that of the bytes in the file. A block is a zstd frame, or not
compressed if its two lengths are equal.

## Metadata blocks

A block has one kind of information about some columns, for all stripes. The kinds from 128
on are needed to read the data, and the ones below only say something about it. A file has
blocks with locations, and the other kinds may be missing.

For all kinds but the column groups, a block has the number of columns that the footer says.
The first one of its kind starts with the first column, and the others go on where the one
before stopped. Together they have all columns. The entries of the columns follow each other
without anything in between. The writer decides how many columns a block has. This library ends
a block after the column with which it reaches 32 KB, counted before compression, so that a reader
that needs one of many columns has little to read.

### Kind 128: locations

Where the parts of a column are. For every stripe:

```text
number of pages, and the locations of all parts in the order given above
```

and after the last stripe the CRC32C as a `u32` of each part, in the same order.

A **location** is

```text
length, and if it is not 0: distance (zigzag)
```

The distance is counted from the end of the previous location in the list, and from the
start of the body for the first one. After a negative distance, which leads back to bytes
that another leaf has too, the next one is counted from the same place again. Parts with
the length 0 are empty. They have no distance and no CRC32C, and count for nothing.

In other words:

```text
end = 0
for every location with a length above 0:
    offset = end + distance
    if distance >= 0: end = offset + length
```

There is one such list per column. It goes on from stripe to stripe.

### Kind 129: column groups

One block, whose number of columns is 0 in the footer. For every stripe:

```text
number of groups, and for every group:
    number of columns, and the position of each in the schema
    number of distinct rows
    number of pages of the row numbers
    locations: like those of a column with one leaf
    CRC32C: u32 of each part
    section with the coders of the row numbers as JSON, like a list in `encodings`
```

### Kind 1: statistics

First a byte for every leaf and stripe: all stripes of the first leaf, then all stripes of
the second one, and so on. Its bits are

| Bit | Meaning |
|---|---|
| `0x01` | The number of nulls is known. |
| `0x02` | It is not 0, and follows. |
| `0x04` | The minimum follows. |
| `0x08` | The maximum follows. |
| `0x10` | But it is equal to the minimum, and left out. |
| `0x20` | It is known whether there are NaN or infinite values. |
| `0x40` | There are some. |

After all these bytes, and in the same order, the number of nulls as a varint, the minimum
and the maximum, as far as they are there.

The leaf with the 0 and 1 of a `nullable` has the number of nulls. Minimum and maximum
belong to the leaf with the values: the second one of `utf8` and `binary`, the first one of
decimals (for the whole numbers), and the leaves of `inner` for a `dictionary`. They leave
out nulls, NaN and infinite values, and they cut long values off after at most 256 bytes. So
they are not a bound if there are NaN or infinite values, and neither is a maximum with at
least 253 bytes. Floats are ordered with -0.0 before 0.0, and everything else by its value or
its bytes.

A **value** is stored in this way:

| Type | Bytes |
|---|---|
| signed integers, `date`, `time`, `datetime`, `duration` | zigzag varint |
| unsigned integers | varint |
| `bool` | one byte, 0 or 1 |
| floats | little-endian, and `f16` as `f32` |
| `utf8`, `binary` | section |
| `decimal128`, `decimal256` | 16 or 32 bytes, big-endian |
| `uuid` | 16 bytes |

### Kind 2: value sets

All different values of a leaf, if there are few. For every leaf and stripe, in the order of
the statistics:

```text
number of values, and the values in ascending order
```

The number is 0 if there is no set. Integers, dates and times after the first one are stored
as a varint with the difference to the one before. NaN and infinite values are left out.

### Kind 3: Bloom filters

For every leaf and stripe, in the order of the statistics, a byte with the number of hash
functions, or 0 if there is no filter. Then for every filter the location of its bits, and
the CRC32C as a `u32` of each. The locations are one list per column.

A filter with `n` bytes has `m = 8 * n` bits. Bit `i` is bit `i % 8` of byte `i / 8`, counted
from the lowest one. A value is in the filter if the bits at `(h1 + i * h2) % m` are set for
all `i` from 0 to the number of hash functions - 1. Here `h1` is the hash of the value, `h2`
is the hash of the 8 bytes of `h1`, and the sum and the product wrap at 2^64. What is hashed:
numbers little-endian in the size of their type, but `f16` as `f32`; dates, times and
durations as the `i32` or `i64` of their leaf; the bytes of `utf8` and `binary`; UUIDs as
they are stored. NaN and infinite values are not in a filter.

```text
hash(bytes):                                  all arithmetic wraps at 2^64
    m = 0xc6a4a7935bd1e995
    h = 0xe17a1465 ^ (length * m)
    for every 8 bytes, as a u64:
        k = k * m;  k = k ^ (k >> 47);  k = k * m
        h = (h ^ k) * m
    if 1 to 7 bytes are left: h = (h ^ (these as an integer)) * m
    h = h ^ (h >> 47);  h = h * m;  h = h ^ (h >> 47)
```

## Column groups

Columns that repeat together, such as the name and the position of a radio cell, can be
stored as a table of their distinct rows. In a stripe where a column is in a group, its
leaves have the rows of this table instead of those of the stripe, and the numbers of pages
that are allowed follow from the number of distinct rows. The group has a **row number** for
every row of the stripe: a `u32` that says which row of the table it is, counted from 0. The
row numbers are encoded like a leaf, in one page or in `ceil(rows / rows per page)`.

Statistics, value sets and Bloom filters describe the rows of the stripe.

## Coders

`T` stands for the type of the values. A coder that is not marked with a B encodes every
page on its own.

| ID | Parameters | Input | Output | |
|---|---|---|---|---|
| `delta` | | integers | the same type | |
| `delta_of_delta` | | integers | the same type | |
| `deltamin` | | integers | the same type | B |
| `rle` | | integers | the same type | |
| `leb128` | | integers | bytes | |
| `bitpack_fixed` | `width`: 0 to the bits of `T` | integers that are not negative | bytes | |
| `bitpack_auto` | | integers that are not negative | bytes | B |
| `gorilla` | | `f32`, `f64` | bytes | |
| `elias_fano` | | `u32`, `u64`, each larger than the one before | bytes | B |
| `pcodec` | `level`: 0 to 12, for writers | integers, floats | bytes | B |
| `decimal_float` | | `f32`, `f64` | bytes | B |
| `datetime_text` | | bytes | bytes | B |
| `uuid` | | bytes, 16 per value | bytes | B |
| `zstd` | `level`: 1 to 22, for writers | bytes | bytes | B |
| `lz4` | | bytes | bytes | B |
| `snappy` | | bytes | bytes | B |

A B says that a coder can work on several pages together, and so counts in the list of shared
bytes. Only `pcodec`, `decimal_float`, `datetime_text`, `uuid` and `zstd` ever share
something. No coder without a B follows one with a B.

### `delta`

The difference of every value to the one before, and of the first one to 0. The arithmetic
wraps in `T`.

### `delta_of_delta`

`delta` twice.

### `deltamin`

The minimum, and then the difference of every value to it, wrapping in `T`: one value more
than there were. No values stay no values.

### `rle`

Pairs of a value and the number of times that it repeats, `[value] [count] [value] [count] …`,
both in `T`. A count is at least 1, and at most 2^24 or the largest value of `T`. A longer run
has several pairs.

### `leb128`

A varint per value. Signed ones are zigzag-encoded first.

### `bitpack_fixed`, `bitpack_auto`

```text
bitpack_fixed: [number of values: varint] [bits]
bitpack_auto:  [number of values: varint] [width: u8] [bits]
```

Every value has `width` bits, from 0 to 64. Bit `b` of value `i` is bit `i * width + b`,
counted from the lowest bit of the first byte. The last byte is filled up with zeros. With a
width of 0 there are at most 2^24 values, which are all 0.

### `gorilla`

```text
[number of values: varint] [bits]
```

The bits are read from the highest bit of a byte to the lowest, and integers from their
highest bit. First comes the first value with all of its bits, `S` = 32 or 64. Then for
every other value `x`, where `p` is the one before:

```text
0                     x = p
1 0 [bits]            x = p ^ (bits << trailing)
1 1 [leading] [size - 1] [bits]
                      x = p ^ (bits << trailing), trailing = S - leading - size
```

`leading` has 5 bits and `size - 1` has 5 bits for `f32`, and 6 bits each for `f64`. `[bits]`
has `size` bits. The second form uses `leading` and `size` of the last value that had the
third form. The last byte is filled up with zeros. Without values there are no bits.

### `elias_fano`

```text
[number of values: varint] [l: u8] [section: high bits] [low bits]
```

Every value is split into its lowest `l` bits, 0 to 63, and the rest, `high`. The high bits
have for every value as many zeros as `high` is larger than that of the value before (or
than 0), and then a one. The low bits are the lowest `l` bits of all values. Bits are read as
in `gorilla`.

### `pcodec`

The numbers compressed with [pco](https://github.com/pcodec/pcodec), in the wrapped form of
its format version 4.1, which [`pco/format.md`](pco/format.md) describes. pco's header with
the version is left out.

```text
one piece:     ([number of values: varint] [chunk metadata] [page with these values])*
shared bytes:  [chunk metadata]*
page:          ([chunk: varint] [number of values - 1: varint] [page])*
```

No values are no bytes. The number of the chunk is left out if the shared bytes have only
one. Neither chunk metadata nor pco's pages have a length: a decoder knows where they end. A
chunk has at most 2^24 values.

Below, `pco<T>` stands for numbers of the type `T` in one of these two forms.

### `decimal_float`

The first byte tells the layout.

```text
[0] [pco<T>]                                              the values
[1] [places: u8]          [exceptions] [m: pco<i64>]      m / 10^places
[2] [section: pco<u8> e]  [exceptions] [m: pco<i64>]      m / 10^(e - 22), one e per value
exceptions: [section: pco<u32>] [section: pco<u64>]
```

`places` and `e - 22` are at most 22. For a negative `e - 22` the value is
`m * 10^(22 - e)`. `m` and the power of ten are converted to `f64`, which is exact for these
powers, and divided or multiplied once. For `f32`, the result is rounded to that type.

The exceptions are the positions of values that are something else, and the bits of these
values, which for `f32` are the lower 32. `m` has some number in their place. If there are no
exceptions, the first section is empty and the second one is missing.

Pages have the same parts. The shared bytes have the first byte, `places`, and the shared
bytes of every list; a page has the pages of the lists:

```text
shared bytes:  [0] [values]
page:              [values]
shared bytes:  [1] [places: u8] [section: positions] [section: bits] [m]
page:                           [section: positions] [section: bits] [m]
shared bytes:  [2] [section: e] [section: positions] [section: bits] [m]
page:              [section: e] [section: positions] [section: bits] [m]
```

Here the section of the bits is there even if there are no exceptions. Positions count from
the start of the page.

### `datetime_text`

The first byte tells the layout.

```text
[0] [zstd]
[1] [separators: 5 bytes] [point: u8] [digits: u8] [omit zero: u8] [length of the suffix: u8]
    [suffix] [pco<i64>]
```

In layout 0 the bytes are compressed as with [`zstd`](#zstd). Layout 1 has times, which
become the texts

```text
YYYY-MM-DD HH:MM:SS.fraction
```

without anything in between. The five `separators` stand where this text has `-`, `-`, the
space, `:` and `:`. `point` stands before the fraction, which has as many `digits`, 0 to 9.
There is neither a point nor a fraction if `digits` is 0, or if `omit zero` is not 0 and
the fraction is 0. The `suffix` stands at the end of every text. The integers count units of
10^-`digits` seconds since 1970-01-01 00:00:00 in the Gregorian calendar, without leap
seconds, and whatever time zone the suffix says. Years are 0000 to 9999.

The shared bytes of pages have everything before the zstd frame or the times, followed by the
shared bytes of these, and the pages have the pages of these.

### `uuid`

A UUID is split into two `u64`, its first and its last 8 bytes, both big-endian. In the first
one, the 4 bits of the version, which are the bits 12 to 15 counted from the lowest one, are
moved to the top: the 48 bits above them move down by 4 bits, and the lowest 12 stay.

The first byte tells the layout.

```text
[0] [halves]
[1] [section: pco<u32> index of every value] [halves of the different values]
halves:        [section: pco<u64> first] [pco<u64> last]

shared bytes:  [0] [section: first] [last]
page:              [section: first] [last]
shared bytes:  [1] [section: halves of the different values] [index]
page:                                                        [index]
```

The halves in the shared bytes of layout 1 are in one piece.

### `zstd`

One [zstd](https://www.rfc-editor.org/rfc/rfc8878) frame that has the size of its content.

If pages share something, the shared bytes are the first page as such a frame, and the first
page itself is empty. All other pages are frames that need the content of the first page as a
prefix: raw content that comes directly before their own (`ZSTD_DCtx_refPrefix`).

### `lz4`

```text
[uncompressed size: varint] [LZ4 block]
```

The [block format](https://github.com/lz4/lz4/blob/dev/doc/lz4_Block_format.md), without a
frame.

### `snappy`

The [raw format](https://github.com/google/snappy/blob/main/format_description.txt), without
framing.

## Buffers of `protium::compress`

`protium::compress` returns a list of numbers, or bytes, on its own. It is not a `.protium`
file.

```text
magic "PTC0"
length of the header: u8        up to the number of values
type: u8                        1 i8, 2 i16, 3 i32, 4 i64, 5 u8, 6 u16, 7 u32, 8 u64,
                                9 f32, 10 f64, 11 bytes, 12 f16
number of coders: u8
for every coder:
    [length: u8] [ID]
    number of parameters: u8
    for every parameter: [length: u8] [name] [length: u8] [value as JSON]
number of values: varint
the output of the last coder
```

## How the format can grow

How to add something without a new version in the header, so that as much as possible stays
readable for programs that are older than a file. Until the format is stable, these are aims
and not promises.

| New | How |
|---|---|
| Something about the data, such as other statistics, an index, notes of the user, or a copy of the schema at the end | A kind of metadata block below 128. |
| Something that changes what the rows are, such as rows that are deleted | A kind of metadata block from 128 on. |
| Something that changes how the footer or the schema is read, such as encryption | One of the lower four bits of the flags. |
| A better way to encode values, also with other pages or with bytes that stripes share | A coder with a new ID. |
| A type that older programs may take for the one that it is stored as, such as an IP address in a `u32` | The known type, and a new key next to it in the schema. |
| A type for which that would be wrong | A new `kind`. |
| Another layout for most of this | A new version. |

- A column with a type or a coder that is new may need metadata that older programs cannot
  take apart. So each of its metadata blocks has no other columns.
- What a known type, coder or kind of metadata block looks like does not change, not even
  where a value or a bit is still free. In particular a parameter that a reader needs makes a
  new coder: readers ignore parameters that they do not know.
- The parts of a file do not have to fill the body, and may be in any order. So writers can
  align them, and a file can grow at its end: new parts, all metadata blocks with the old and
  the new stripes, a footer and a trailer after the old one, whose bytes are then unused.
- A new coder or type is only read at first. Default encodings and the optimizer use it from
  the next minor version on, so that readers can be updated before writers.
- The schema names all coders. So a newer version writes files for an older one if it gets a
  schema that the older one has made. Kinds of metadata from 128 on, apart from the locations,
  are only written if the schema or the caller asks for what needs them.
- A new coder is described in this repository completely, and a version that writes something
  new adds a file with it to `tests/fixtures/archive/`.
- A program that copies a file leaves out what it does not know. It must not copy it,
  because it cannot tell whether it is still true.
- Names with a dot, such as `com.example.shiny`, belong to others and never get a meaning
  here. Use them for coders, kinds of types and keys in the schema of your own.
