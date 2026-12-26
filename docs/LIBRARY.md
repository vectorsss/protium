# Library guide

The crate `protium` writes and reads `.protium` files, and compresses single arrays. This guide
shows how, with complete programs: the tests of the project compile and run all of them.
[docs.rs](https://docs.rs/protium) has every type and function.

- [Add it to a project](#add-it-to-a-project)
- [Write a file and read it back](#write-a-file-and-read-it-back)
- [Types](#types): [nulls](#nulls), [lists, structs, dictionaries and
  dates](#lists-structs-dictionaries-and-dates), [get the values out of a
  column](#get-the-values-out-of-a-column)
- [Many rows](#many-rows)
- [Smaller files](#smaller-files): [let the optimizer choose](#let-the-optimizer-choose),
  [choose by hand](#choose-by-hand)
- [Threads](#threads)
- [Skip data that cannot match](#skip-data-that-cannot-match)
- [Arrow](#arrow), [SQL](#sql), [Parquet, Avro, CSV, JSON and
  ASN.1](#parquet-avro-csv-json-and-asn1)
- [Copy some columns](#copy-some-columns)
- [One schema for many small files](#one-schema-for-many-small-files)
- [Single arrays](#single-arrays)
- [Coders](#coders): [the list](#the-list), [your own](#your-own-coder)
- [Errors](#errors)

## Add it to a project

```toml
[dependencies]
protium = "0.1"
```

The crate needs Rust 1.88 or later. What you do not use can be left out with cargo features:

| Feature | What it adds | Crates to compile |
|---|---|---:|
| none | Files, threads, the optimizer, catalogs, single arrays, your own coders | 46 |
| `schema-avro` (on by default) | `protium::schema::avro`: Avro files and schemas | 81 |
| `schema-parquet` | `protium::schema::parquet`: Parquet files | 69 |
| `schema-csv` | `protium::schema::csv`: finds the types of a CSV file, writes CSV | 49 |
| `schema-json` | `protium::schema::json`: finds the types of a JSON file, writes JSON | 46 |
| `schema-asn1` | `protium::schema::asn1`: ASN.1 modules, and records in BER and DER | 46 |
| `arrow` | `protium::arrow`: Arrow arrays and record batches, reading with several threads | 88 |
| `datafusion` | `protium::sql`: SQL queries. Turns on `arrow` | 229 |
| `cli` | The program `protium`. A library does not need it | 112 |

Protium uses `arrow` 55 and `datafusion` 47. A program that uses these crates too needs the same
main versions in its own `Cargo.toml`.

### Faster builds for x86-64

By default, Rust compiles for every x86-64 CPU. If all your CPUs have AVX2, like most since 2015,
turn it on with these options. Reading then takes about 20 % less time, more or less depending on
the data, and the files stay the same. On a CPU without AVX2 such a program stops with "illegal
instruction". ARM CPUs need no options.

```toml
# .cargo/config.toml
[target.'cfg(target_arch = "x86_64")']
rustflags = ["-C", "target-feature=+avx2,+bmi1,+bmi2,+lzcnt"]
```

## Write a file and read it back

A file has a **schema**: the columns, each with a name, a type and encodings. An encoding says how
the values are stored. `default_encodings` has a good one for every type.

```rust
use protium::schema::encodings::default_encodings;
use protium::{
    CoderRegistry, ColumnData, ColumnSpec, DataType, LogicalColumn, LogicalType, ProtiumReader,
    ProtiumWriter, Schema,
};
use std::fs::File;

fn column(name: &str, logical_type: LogicalType) -> ColumnSpec {
    let encodings = default_encodings(&logical_type);
    ColumnSpec::new(name, logical_type, encodings)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let number = LogicalType::Primitive { data_type: DataType::I64 };
    let schema = Schema::new(vec![column("time", number), column("city", LogicalType::Utf8)]);
    let registry = CoderRegistry::default();
    let path = std::env::temp_dir().join("cities.protium");

    let mut writer = ProtiumWriter::new(File::create(&path)?, schema, &registry)?;
    writer.write_column("time", LogicalColumn::Primitive(ColumnData::I64(vec![10, 20, 30])))?;
    writer.write_column("city", LogicalColumn::utf8(["Oslo", "Rome", "Oslo"])?)?;
    writer.finish()?;

    let mut reader = ProtiumReader::new(File::open(&path)?, &registry)?;
    let LogicalColumn::Primitive(ColumnData::I64(times)) = reader.read_column("time")? else {
        return Err("time is not a column of i64".into());
    };
    let LogicalColumn::Utf8(cities) = reader.read_column("city")? else {
        return Err("city is not a column of text".into());
    };
    for (time, city) in times.iter().zip(&cities) {
        println!("{time} {city}");
    }
    Ok(())
}
```

- A column is written and read as a whole, as a `LogicalColumn`. The columns can come in any order,
  but every column of the schema must be written once, and all of them with the same number of rows.
- `finish` ends the file. Without it, the file cannot be opened. If there are no rows, write every
  column without values first. A finished file cannot be changed or extended.
- The writer needs only `Write`, so the output can also be a `Vec<u8>` or a pipe. The reader needs
  `Read` and `Seek`.
- `CoderRegistry::default()` has the coders of Protium, which turn values into bytes and back. It
  only changes for [a coder of your own](#your-own-coder).
- What is in a file: `reader.schema().columns` has the name and the type of every column,
  `reader.column_byte_sizes()?` their sizes, and `reader.read_all()?` returns all columns by name.
- Opening a file reads its header and its last 64 KB, and reading a column only the bytes of that
  column.
- A schema can be stored as JSON: `schema.to_json()?` and `Schema::from_json(&json)?`. This is also
  what `protium convert --schema` reads.

## Types

| `LogicalType` | Its data | Lists of encodings |
|---|---|---|
| `Primitive { data_type }`: `I8` to `I64`, `U8` to `U64`, `F16`, `F32`, `F64` | `Primitive(ColumnData::I64(vec))` and so on | 1 |
| `Bool` | `Bool(Vec<bool>)` | 1 |
| `Utf8` | `LogicalColumn::utf8(texts)?` | 2: lengths, texts |
| `Binary` | `LogicalColumn::binary(values)?` | 2: lengths, bytes |
| `Uuid` | `Uuid(Vec<u128>)`, see `parse_uuid` and `format_uuid` | 1 |
| `Date { unit }` | `Date32 { values: Vec<i32> }` for days, `Date64 { values: Vec<i64> }` for milliseconds, since 1970-01-01 | 1 |
| `Datetime { unit, timezone }` | `Datetime { values: Vec<i64> }`, since 1970-01-01: in UTC with a time zone, otherwise in local time | 1 |
| `Time { unit }` | `Time { values: Vec<i64> }`, since midnight | 1 |
| `Duration { unit }` | `Duration { values: Vec<i64> }` | 1 |
| `Decimal128 { precision, scale }` | `Decimal128 { values: Vec<i128> }`: 12.34 with scale 2 is 1234 | 2 |
| `Decimal256 { precision, scale }` | `Decimal256 { values: Vec<I256> }` | 4 |
| `Nullable { inner }` | `Nullable { present: Vec<bool>, value }` | 1, then those of `inner` |
| `List { inner }` | `List { offsets: Vec<u32>, values }` | 1, then those of `inner` |
| `Map { key, value }` | `Map { offsets, keys, values }` | 1, then those of the keys, then those of the values |
| `Struct { fields }` | `Struct { fields: Vec<(String, LogicalColumn)> }` | none: every field has its own |
| `Union { variants }` | `Union { tags: Vec<u8>, variants }`: each variant has only its own rows | 1, then those of all variants |
| `Dictionary { inner }` | `LogicalColumn::dict_encode_utf8(texts)?` or `dict_encode_primitive(numbers)?` | those of `inner`, then 1 for the indices |

Types can be inside each other in any way: a list of structs, a nullable list, a map from texts to
lists. The limits are 64 levels, 255 variants of a union, and 4 GiB of text in one `LogicalColumn`.
Keys of a map cannot be nested, nullable or a dictionary.

A column is stored as one or more **leaves**, which are plain lists of numbers or bytes. A text
column has two, the lengths and the texts. The schema has a list of coders for each leaf, in the
order of the table. [FORMAT.md](FORMAT.md#types-and-their-leaves) says what each of them holds, and
`LogicalType::physical_fields()` returns their names, which errors use.

### Nulls

A column with nulls has a flag per row, and only the values that are there:

```rust
use protium::schema::encodings::default_encodings;
use protium::{
    CoderRegistry, ColumnData, ColumnSpec, DataType, LogicalColumn, LogicalType, ProtiumReader,
    ProtiumWriter, Schema,
};
use std::io::Cursor;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let number = LogicalType::Primitive { data_type: DataType::F64 };
    let logical_type = LogicalType::Nullable { inner: Box::new(number) };
    let encodings = default_encodings(&logical_type);
    let schema = Schema::new(vec![ColumnSpec::new("weight", logical_type, encodings)]);
    let registry = CoderRegistry::default();

    let weights = vec![Some(1.5), None, Some(2.5)];
    let values = weights.iter().flatten().copied().collect();
    let column = LogicalColumn::Nullable {
        present: weights.iter().map(Option::is_some).collect(),
        value: Box::new(LogicalColumn::Primitive(ColumnData::F64(values))),
    };
    let mut writer = ProtiumWriter::new(Vec::new(), schema, &registry)?;
    writer.write_column("weight", column)?;
    let file = writer.finish()?;

    let mut reader = ProtiumReader::new(Cursor::new(file), &registry)?;
    let LogicalColumn::Nullable { present, value } = reader.read_column("weight")? else {
        return Err("weight is not a column with nulls".into());
    };
    let LogicalColumn::Primitive(ColumnData::F64(values)) = *value else {
        return Err("weight is not a column of f64".into());
    };
    let mut values = values.into_iter();
    let back: Vec<Option<f64>> =
        present.iter().map(|&there| if there { values.next() } else { None }).collect();
    assert_eq!(back, weights);
    Ok(())
}
```

### Lists, structs, dictionaries and dates

```rust
use protium::schema::encodings::default_encodings;
use protium::{
    CoderRegistry, ColumnData, ColumnSpec, DataType, FieldSpec, LogicalColumn, LogicalType,
    ProtiumReader, ProtiumWriter, Schema, TimeUnit,
};
use std::io::Cursor;

fn main() -> protium::Result<()> {
    let integer = LogicalType::Primitive { data_type: DataType::I32 };
    let float = LogicalType::Primitive { data_type: DataType::F64 };
    let column = |name, logical_type: LogicalType| {
        let encodings = default_encodings(&logical_type);
        ColumnSpec::new(name, logical_type, encodings)
    };
    let field = |name| FieldSpec::new(name, float.clone(), default_encodings(&float));
    let schema = Schema::new(vec![
        column("bands", LogicalType::List { inner: Box::new(integer) }),
        column("state", LogicalType::Dictionary { inner: Box::new(LogicalType::Utf8) }),
        column("start", LogicalType::Datetime { unit: TimeUnit::Seconds, timezone: None }),
        // A struct has no encodings of its own. Its fields have them.
        ColumnSpec::struct_col("position", vec![field("lat"), field("lon")]),
    ]);

    let floats = |values| LogicalColumn::Primitive(ColumnData::F64(values));
    let fields = vec![
        ("lat".into(), floats(vec![51.5, 51.6, 51.7])),
        ("lon".into(), floats(vec![7.4, 7.5, 7.6])),
    ];
    let bands = LogicalColumn::Primitive(ColumnData::I32(vec![1, 3, 7]));
    let columns = [
        // [1, 3], [], [7]: row i has the values offsets[i]..offsets[i + 1].
        ("bands", LogicalColumn::List { offsets: vec![0, 2, 2, 3], values: Box::new(bands) }),
        // Every different text is stored once.
        ("state", LogicalColumn::dict_encode_utf8(["ok", "failed", "ok"])?),
        // Seconds since 1970-01-01.
        (
            "start",
            LogicalColumn::Datetime {
                values: vec![1_767_225_600, 1_767_225_660, 1_767_225_720],
            },
        ),
        ("position", LogicalColumn::Struct { fields }),
    ];

    let registry = CoderRegistry::default();
    let mut writer = ProtiumWriter::new(Vec::new(), schema, &registry)?;
    for (name, data) in &columns {
        writer.write_column(name, data.clone())?;
    }
    let file = writer.finish()?;

    let mut reader = ProtiumReader::new(Cursor::new(file), &registry)?;
    for (name, data) in columns {
        assert_eq!(reader.read_column(name)?, data);
    }
    Ok(())
}
```

### Get the values out of a column

| Column | Values |
|---|---|
| `Primitive(ColumnData::I64(values))` | `values` is a `Vec<i64>` |
| `Utf8(texts)`, `Binary(values)` | `texts.get(i)`, `texts.iter()`, `for text in &texts`. Without copying: `offsets()` and `data()` |
| `Nullable { present, value }` | Go through `present`, and take the next value for every `true` |
| `Dictionary { .. }` with texts | `column.materialize_dict_utf8()?` gives the texts. In a `Nullable` column, call it for `value` |
| `Dictionary { dictionary, indices }` with other values | Row `i` is the value `indices[i]` of `dictionary` |
| `List { offsets, values }` | Row `i` has the values from `offsets[i]` up to, but not including, `offsets[i + 1]` |
| `Struct { fields }` | Every field is a name and a column |
| any | `row_count()`, `slice(start, count)?`. With the feature `arrow`: `to_arrow_array(column, &logical_type)?` |

## Many rows

Write large data in **stripes**: only the rows of one stripe must be in memory. The command line
program uses 131,072 rows, which is `protium::DEFAULT_STRIPE_ROWS`. A stripe needs some thousand
rows to save space: for two 5G tables, files with 10,000 rows per stripe were about as large as with
the default, but 14 and 22 % larger with 1,000 rows, and about three times as large with 100. So
collect small batches before you end a stripe.

```rust
use protium::{
    CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DataType, LogicalColumn, ProtiumReader,
    ProtiumWriter, Schema,
};
use std::io::Cursor;

fn main() -> protium::Result<()> {
    let encoding = vec![CoderSpec::new("pcodec")]; // the default for integers
    let schema = Schema::new(vec![ColumnSpec::primitive("id", DataType::I64, encoding)]);
    let ids = |values| LogicalColumn::Primitive(ColumnData::I64(values));
    let registry = CoderRegistry::default();

    let mut writer = ProtiumWriter::new(Vec::new(), schema, &registry)?;
    for start in [0, 100_000, 200_000] {
        writer.write_column("id", ids((start..start + 100_000).collect()))?;
        writer.finish_stripe()?;
    }
    let file = writer.finish()?;

    let mut reader = ProtiumReader::new(Cursor::new(file), &registry)?;
    assert_eq!((reader.row_count(), reader.stripe_count()), (300_000, 3));
    // One stripe after the other.
    for stripe in 0..reader.stripe_count() {
        assert_eq!(reader.read_column_at_stripe("id", stripe)?.row_count(), 100_000);
    }
    // Some rows, counted from the start of the file. They may be in several stripes.
    assert_eq!(reader.read_rows("id", 199_999..200_001)?, ids(vec![199_999, 200_000]));
    // The whole column.
    assert_eq!(reader.read_column("id")?.row_count(), 300_000);
    Ok(())
}
```

Inside a stripe, a column is cut into **pages** of 16,384 rows, and `read_rows` decodes only the
pages that it needs. `ProtiumWriter::with_page_rows(4096)` makes single rows faster to read, and the
file larger: pages of 16,384 rows made files 0.4 to 2 % larger than no pages at all, pages of 4,096
rows 1 to 7 %. A column that hardly changes in a stripe has only one page.

Every stripe has its own dictionary for a `Dictionary` column. `read_column` makes one of them, and
`read_column_at_stripe` returns the one of the stripe.

## Smaller files

The numbers here are for 131,072 rows of generated data. Yours will differ.

1. **Give every column its real type.** This matters most. Times as `Datetime` need as little space
   as the same times as text, and are read 15 times as fast. UUIDs as `Uuid` need 19 to 44 % less
   space than as text, if they do not come in a fixed order.
2. **Start with the default encodings.** For most columns nothing else is clearly smaller.
3. **Use a dictionary for texts with few different values.** The defaults do not do this by
   themselves. A column with five status texts needed 22,953 instead of 106,800 bytes, and one with
   20,000 different URLs 394,056 instead of 964,839.
4. **If size matters, measure.** Do not choose encodings by the name of a column: which one is the
   smallest depends on the values. The optimizer finds it on a sample.

The defaults are:

| Values | Coder |
|---|---|
| integers, dates, times, decimals, booleans, `F16`, lengths, indices of a dictionary | `pcodec` |
| `F32`, `F64` | `decimal_float` |
| texts | `datetime_text`: like `zstd`, but smaller if all of them are dates with times |
| bytes | `zstd` |
| UUIDs | `uuid` |
| `U8`, and which variant of a union a row has | `leb128`, then `zstd` |
| which rows are null | `bitpack_auto`, then `zstd` |

### Let the optimizer choose

`Optimizer` tries several encodings and a dictionary for every column, and takes the smallest. It
also finds columns that repeat together. On the 20 real tables of the [performance
report](PERFORMANCE.md) this saved 1 to 39 %. Choose once for data of one kind, keep the schema as
JSON, and use it for all files.

```rust
use protium::optimizer::{Optimizer, reshape_to_schema_type};
use protium::{
    CoderRegistry, ColumnData, DataType, LogicalColumn, LogicalType, ProtiumReader,
    ProtiumWriter,
};
use std::io::Cursor;

fn main() -> protium::Result<()> {
    // Rows like those to come: a few thousand or more.
    let times = ColumnData::I64((0..10_000).map(|i| 1_767_225_600 + i * 15).collect());
    let states = (0..10_000).map(|i| ["running", "waiting", "failed"][i * i % 1_009 % 3]);
    let number = LogicalType::Primitive { data_type: DataType::I64 };
    let sample = vec![
        ("time".to_string(), number, LogicalColumn::Primitive(times)),
        ("state".to_string(), LogicalType::Utf8, LogicalColumn::utf8(states)?),
    ];
    let schema = Optimizer::new().optimize(sample.clone())?;

    // The type can be a dictionary now, so bring the data into this form.
    let registry = CoderRegistry::default();
    let mut writer = ProtiumWriter::new(Vec::new(), schema.clone(), &registry)?;
    for (column, (name, _, data)) in schema.columns.iter().zip(sample) {
        writer.write_column(&name, reshape_to_schema_type(data, &column.logical_type)?)?;
    }
    let file = writer.finish()?;

    let mut reader = ProtiumReader::new(Cursor::new(file), &registry)?;
    // In a column with nulls, this is the `value` of `LogicalColumn::Nullable`.
    let states = match reader.read_column("state")? {
        LogicalColumn::Utf8(texts) => texts,
        dictionary => dictionary.materialize_dict_utf8()?,
    };
    assert_eq!((states.len(), states.get(1)), (10_000, Some("waiting")));
    Ok(())
}
```

`optimize_files` finds one schema for several files. `Optimizer::with_terminal("lz4")` uses `lz4` or
`snappy` instead of `zstd`, and `with_zstd_level(15)` sets the level for all columns. On the command
line this is [`protium optimize-schema`](CLI.md#optimize-schema).

`Schema::with_column_groups` names **columns that repeat together** by hand, such as the name, the
address and the position of a site. Their different rows are stored once per stripe, with a number
for every row, if that saves space. Readers see the same columns as before.

### Choose by hand

In these cases, another encoding than the default was smaller or faster, again for generated data:

| Data | Encoding | Size |
|---|---|---|
| texts with few different values | type `Dictionary` with its default encodings | 22,953 instead of 106,800 bytes for five texts |
| numbers with many digits that come back in no order, such as averages or large IDs | type `Dictionary` with its default encodings | 130,342 instead of 194,401 bytes; nothing is saved if most values differ |
| long texts, such as log messages | `zstd` with `level` 7 | 1,181,498 instead of 1,361,772 bytes, 3 times as long to write, faster to read |
| UUIDs that always come in the same order | `zstd` | 3,607 instead of 8,885 bytes |
| texts that must be written fast | `lz4` | half the time, but 78 % larger |

```rust
use protium::{CoderRegistry, CoderSpec, ColumnSpec, ProtiumWriter, Schema};

fn main() -> protium::Result<()> {
    let lengths = vec![CoderSpec::new("pcodec")];
    let texts = vec![CoderSpec::new("zstd").with_param("level", 7)];
    let schema = Schema::new(vec![
        ColumnSpec::utf8("message", lengths, texts),
        ColumnSpec::uuid("device", vec![CoderSpec::new("zstd")]),
    ]);
    // A coder that does not exist or does not fit the type is an error here.
    ProtiumWriter::new(Vec::new(), schema, &CoderRegistry::default())?;
    Ok(())
}
```

[Coders](#coders) has all of them.

## Threads

`write_columns` encodes several columns at the same time. It takes a function for every column,
which runs on the same thread, so loading the data is done in parallel too. The file is the same as
with `write_column`. `with_threads` sets the number, by default one per CPU.

```rust
use protium::{
    CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DataType, LogicalColumn, ProtiumReader,
    ProtiumWriter, Schema,
};
use std::fs::File;
use std::thread;

/// The data of a column. A real program reads or computes it here.
fn load(name: &str) -> protium::Result<LogicalColumn> {
    let factor = name.len() as i64;
    Ok(LogicalColumn::Primitive(ColumnData::I64((0..100_000).map(|i| i * factor).collect())))
}

fn main() -> protium::Result<()> {
    let names = ["a", "bb", "ccc"];
    let column =
        |name| ColumnSpec::primitive(name, DataType::I64, vec![CoderSpec::new("pcodec")]);
    let schema = Schema::new(names.map(column).to_vec());
    let registry = CoderRegistry::default();
    let path = std::env::temp_dir().join("threads.protium");

    let mut writer =
        ProtiumWriter::new(File::create(&path)?, schema, &registry)?.with_threads(3);
    writer.write_columns(names.map(|name| (name, move || load(name))).into())?;
    writer.finish()?;

    // A reader for every thread, with a file that it opens itself: files from `try_clone` share
    // one position. The readers share what the first one read when it opened the file.
    let metadata = ProtiumReader::new(File::open(&path)?, &registry)?.metadata();
    let read = |name| {
        let mut reader = ProtiumReader::from_metadata(File::open(&path)?, metadata.clone())?;
        reader.read_column(name)
    };
    let columns: protium::Result<Vec<LogicalColumn>> = thread::scope(|scope| {
        let threads = names.map(|name| scope.spawn(move || read(name)));
        threads.into_iter().map(|t| t.join().expect("a thread panicked")).collect()
    });
    for (name, column) in names.iter().zip(columns?) {
        assert_eq!(column, load(name)?);
    }
    Ok(())
}
```

With Arrow, [`read_batches`](#arrow) starts the threads itself.

## Skip data that cannot match

Every stripe has the smallest and the largest value of its columns. If a column has at most 256
different values in a stripe (and at most 8 KB of text), all of them are stored too, except for
booleans and decimals. `with_bloom_filters` adds a filter for columns with more values that are
looked up one by one, such as user IDs. It costs about 1.2 bytes per different value and stripe.

```rust
use protium::{
    CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DataType, LogicalColumn, MinMaxValue,
    ProtiumReader, ProtiumWriter, Schema, filter_might_contain_mmv,
};
use std::io::Cursor;

fn main() -> protium::Result<()> {
    let column =
        |name| ColumnSpec::primitive(name, DataType::I64, vec![CoderSpec::new("pcodec")]);
    let schema = Schema::new(vec![column("time"), column("user")]);
    let registry = CoderRegistry::default();
    let mut writer =
        ProtiumWriter::new(Vec::new(), schema, &registry)?.with_bloom_filters(&["user"])?;
    for stripe in 0..3 {
        let times = (0..50_000).map(|i| stripe * 50_000 + i).collect();
        let users = (0..50_000).map(|i| i * 7_919 % 50_000 * 3 + stripe).collect();
        writer.write_column("time", LogicalColumn::Primitive(ColumnData::I64(times)))?;
        writer.write_column("user", LogicalColumn::Primitive(ColumnData::I64(users)))?;
        writer.finish_stripe()?;
    }
    let file = writer.finish()?;

    // Which stripes can have rows with time >= 60000 and user = 4?
    let mut reader = ProtiumReader::new(Cursor::new(file), &registry)?;
    let mut stripes = Vec::new();
    for stripe in 0..reader.stripe_count() {
        // One entry per leaf. A column of numbers has one.
        let times = &reader.stripe_column_stats(stripe, "time")?[0];
        let too_early =
            matches!(times.upper_bound(), Some(MinMaxValue::I64(max)) if *max < 60_000);
        let users = &reader.stripe_column_filter(stripe, "user")?[0];
        let user = MinMaxValue::I64(4);
        let may_have_user = users.as_ref().is_none_or(|f| filter_might_contain_mmv(f, &user));
        if !too_early && may_have_user {
            stripes.push(stripe);
        }
    }
    assert_eq!(stripes, [1]);
    Ok(())
}
```

- To skip data, use `lower_bound()` and `upper_bound()`: no value is outside of them, and `None`
  means that nothing is known. The fields `min` and `max` leave out NaN and infinity, and long texts
  are cut in them.
- To answer a query such as `min(time)`, use `exact_min()` and `exact_max()`, but not for a
  `Dictionary`: it can have values that no row uses.
- Both functions return an entry for every leaf. The one with the values is `[0]` for numbers, `[1]`
  for texts and for numbers with nulls, and `[2]` for texts with nulls. Entry `[0]` of a column with
  nulls has the `null_count`.
- Ask a filter only for a value of the type of the column, such as `MinMaxValue::I32` for `I32`, and
  never for NaN or infinity. For anything else it can say that no row has the value although some
  do.
- Booleans and decimals have no filters, and nested data has no Bloom filters.

[SQL](#sql) does all of this by itself.

## Arrow

This needs the feature `arrow`, and the crate `arrow` 55 in your own `Cargo.toml`.

```rust
use arrow::array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use protium::arrow::{from_arrow_array, read_batches, schema_from_arrow, schema_to_arrow};
use protium::{CoderRegistry, ProtiumReader, ProtiumWriter};
use std::fs::File;
use std::sync::Arc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ids: ArrayRef = Arc::new(Int64Array::from(vec![1, 2, 3]));
    let names: ArrayRef = Arc::new(StringArray::from(vec![Some("a"), None, Some("c")]));
    let batch = RecordBatch::try_from_iter([("id", ids), ("name", names)])?;

    // Write. The schema has the default encodings.
    let schema = schema_from_arrow(&batch.schema())?;
    let registry = CoderRegistry::default();
    let path = std::env::temp_dir().join("arrow.protium");
    let mut writer = ProtiumWriter::new(File::create(&path)?, schema.clone(), &registry)?;
    for (column, array) in schema.columns.iter().zip(batch.columns()) {
        writer.write_column(&column.name, from_arrow_array(array, &column.logical_type)?)?;
    }
    writer.finish()?;

    // Read a stripe as a record batch.
    let mut reader = ProtiumReader::new(File::open(&path)?, &registry)?;
    assert_eq!(reader.read_record_batch(0)?, batch);

    // Read some columns and rows, with at most 8 threads and a batch for every range of rows.
    let metadata = reader.metadata();
    let columns = [1]; // `name`, by its place in the schema
    let schema = Arc::new(schema_to_arrow(metadata.schema()).project(&columns)?);
    let open = || File::open(&path);
    let batches = read_batches(&metadata, open, &columns, &[0..2, 2..3], &schema, 8)?;
    assert_eq!(batches[1].num_rows(), 1);
    Ok(())
}
```

- `schema_from_arrow` does not accept `LargeUtf8`, `Utf8View`, `LargeBinary`, `BinaryView`,
  `LargeList`, `FixedSizeList`, `Null`, `Interval`, decimals with a negative scale, and dictionaries
  with other keys than `UInt32`. `arrow::compute::cast` converts most of them first. It also refuses
  list views, run-end encoded arrays and sparse unions.
- `FixedSizeBinary(16)` is a UUID if the field has the extension type `arrow.uuid`. Any other
  `FixedSizeBinary` is refused.
- The metadata of an Arrow schema and of its fields is not stored.
- Arrow has no nulls in unions. A column with nulls whose values have several types, for example
  from a JSON file, can be read with `read_column`, but not as an Arrow array or with SQL.
- `read_batches` with the schema `decode_dictionaries(&schema, |_| true)` gives plain arrays instead
  of dictionaries, and `to_arrow_array_as` does so for one column.

## SQL

This needs the feature `datafusion`, and `datafusion` 47 and `tokio` in your own `Cargo.toml`:

```toml
[dependencies]
protium = { version = "0.1", features = ["datafusion"] }
datafusion = { version = "47", default-features = false }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

A file becomes a table of a DataFusion session. Queries read only the columns that they need, and
skip stripes and pages where no row can match.

```rust
use datafusion::prelude::{SessionConfig, SessionContext};
use protium::schema::encodings::default_encodings;
use protium::sql::ProtiumTableProvider;
use protium::{CoderRegistry, ColumnSpec, LogicalColumn, LogicalType, ProtiumWriter, Schema};
use std::fs::File;
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let encodings = default_encodings(&LogicalType::Utf8);
    let schema = Schema::new(vec![ColumnSpec::new("State", LogicalType::Utf8, encodings)]);
    let path = std::env::temp_dir().join("sql.protium");
    let mut writer =
        ProtiumWriter::new(File::create(&path)?, schema, &CoderRegistry::default())?;
    writer.write_column("State", LogicalColumn::utf8(["ok", "failed", "ok"])?)?;
    writer.finish()?;

    // Without this option, `State` in a query means `state`.
    let config = SessionConfig::new()
        .set_bool("datafusion.sql_parser.enable_ident_normalization", false);
    let context = SessionContext::new_with_config(config);
    context.register_table("events", Arc::new(ProtiumTableProvider::try_new(&path)?))?;
    let query = "SELECT State, count(*) AS n FROM events GROUP BY State ORDER BY n";
    context.sql(query).await?.show().await?;
    Ok(())
}
```

The [command line guide](CLI.md#why-queries-are-fast) says which conditions can skip data.

## Parquet, Avro, CSV, JSON and ASN.1

Every module needs the [feature](#add-it-to-a-project) with its name, for example
`features = ["schema-parquet"]`.

| Module in `protium::schema` | Schema | Rows in | Rows out |
|---|---|---|---|
| `parquet` | `ParquetReader::schema()` | `ParquetReader::next_chunk(rows)` | `write_parquet` |
| `avro` | `read_avro_schema`, `avsc_to_schema` for an Avro schema alone | `read_avro_data`, `read_avro_data_chunked` | `write_avro_data` |
| `csv` | `schema_from_csv`, `CsvInferrer` for several files | – | `write_csv` |
| `json` | `schema_from_json`, `JsonInferrer` for several files | – | `write_json` |
| `asn1` | `Asn1Modules::schema(type)` | `Asn1Modules::ber_decoder(type)` | – |

All schemas have the default encodings. The writers take the columns as a `HashMap`, as `read_all`
returns them, so the whole table is in memory. Parquet files are written without compression, with
one row group.

```rust
use protium::schema::parquet::{ParquetReader, write_parquet};
use protium::{
    CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DEFAULT_STRIPE_ROWS, DataType,
    LogicalColumn, ProtiumReader, ProtiumWriter, Schema,
};
use std::{collections::HashMap, fs::File, io::Cursor};

fn main() -> protium::Result<()> {
    // A Parquet file to start with.
    let schema = Schema::new(vec![ColumnSpec::primitive(
        "id",
        DataType::I64,
        vec![CoderSpec::new("pcodec")],
    )]);
    let ids = LogicalColumn::Primitive(ColumnData::I64((0..200_000).collect()));
    let path = std::env::temp_dir().join("ids.parquet");
    write_parquet(&schema, &HashMap::from([("id".into(), ids)]), File::create(&path)?)?;

    // To Protium, one stripe after the other.
    let mut input = ParquetReader::open(&path)?;
    let schema = input.schema().clone();
    let registry = CoderRegistry::default();
    let mut writer = ProtiumWriter::new(Vec::new(), schema.clone(), &registry)?;
    while let Some(chunk) = input.next_chunk(DEFAULT_STRIPE_ROWS)? {
        for (column, data) in schema.columns.iter().zip(chunk.columns) {
            writer.write_column(&column.name, data)?;
        }
        writer.finish_stripe()?;
    }
    let file = writer.finish()?;

    // And back.
    let mut reader = ProtiumReader::new(Cursor::new(file), &registry)?;
    assert_eq!((reader.row_count(), reader.stripe_count()), (200_000, 2));
    let back = path.with_file_name("ids-back.parquet");
    write_parquet(&schema, &reader.read_all()?, File::create(back)?)?;
    Ok(())
}
```

For the rows of a CSV or JSON file, use the readers of Arrow: `protium` finds the types of such
files, but only the command line program reads their rows. This needs the feature `arrow` here, and
`csv` in the crate `arrow`:

```rust
use arrow::csv::ReaderBuilder;
use arrow::csv::reader::Format;
use arrow::datatypes::{DataType, Schema};
use protium::arrow::{from_arrow_array, schema_from_arrow};
use protium::{CoderRegistry, DEFAULT_STRIPE_ROWS, ProtiumWriter};
use std::sync::Arc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // For a file on disk: File::open(path)?, once for the types and once for the rows.
    let csv = "id,city,price\n1,Oslo,2.50\n2,,3.75\n3,Rome,1.25\n".as_bytes();
    let (types, _) = Format::default().with_header(true).infer_schema(csv, None)?;
    // A column without any value has the type Null, which Protium does not have. Take text.
    let fields = types.fields().iter().map(|field| match field.data_type() {
        DataType::Null => field.as_ref().clone().with_data_type(DataType::Utf8),
        _ => field.as_ref().clone(),
    });
    let types = Schema::new(fields.collect::<Vec<_>>());
    let schema = schema_from_arrow(&types)?;
    let batches = ReaderBuilder::new(Arc::new(types))
        .with_header(true)
        .with_batch_size(DEFAULT_STRIPE_ROWS)
        .build(csv)?;

    let registry = CoderRegistry::default();
    let mut writer = ProtiumWriter::new(Vec::new(), schema.clone(), &registry)?;
    for batch in batches {
        for (column, array) in schema.columns.iter().zip(batch?.columns()) {
            writer
                .write_column(&column.name, from_arrow_array(array, &column.logical_type)?)?;
        }
        writer.finish_stripe()?;
    }
    writer.finish()?;
    Ok(())
}
```

## Copy some columns

`reader.project_to(&["user", "time"], output, &registry)?` copies columns into a new file, in this
order. The stored bytes are copied as they are, so nothing is decoded or encoded again. The
checksums are compared, and stripes, statistics and filters stay. `Schema::project` does the same
for a schema alone, and `LogicalColumn::slice` takes some rows of a column in memory. On the command
line this is [`protium slice`](CLI.md#slice).

## One schema for many small files

With a **catalog**, a file has only the hash of its schema. The schema itself is in a directory, as
`<hash>.json`. This saves some hundred bytes per file, but nobody can read the files without the
directory.

```rust
use protium::catalog::Catalog;
use protium::{
    CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DataType, LogicalColumn, ProtiumReader,
    Schema,
};
use std::io::Cursor;

fn main() -> protium::Result<()> {
    let encoding = vec![CoderSpec::new("pcodec")];
    let schema = Schema::new(vec![ColumnSpec::primitive("id", DataType::I64, encoding)]);
    let ids = LogicalColumn::Primitive(ColumnData::I64(vec![1, 2, 3]));
    let registry = CoderRegistry::default();

    let catalog = Catalog::open(std::env::temp_dir().join("protium-schemas"))?;
    let mut writer = catalog.open_writer(Vec::new(), schema, &registry)?;
    writer.write_column("id", ids.clone())?;
    let file = writer.finish()?;

    let resolver = catalog.resolver();
    let mut reader = ProtiumReader::new_with_resolver(Cursor::new(file), &registry, resolver)?;
    assert_eq!(reader.read_column("id")?, ids);
    Ok(())
}
```

For SQL, `ProtiumTableProvider::try_new_with_catalog(path, catalog.resolver())?` opens such a file.
If the schemas are somewhere else, such as in a database, `ProtiumWriter::with_catalog_ref` writes a
file with a hash, and the resolver can be any function from a hash to a schema.

**Files with a few hundred rows** are much smaller without the [values that are stored to skip
data](#skip-data-that-cannot-match): `with_filters_disabled()` of the writer leaves them out. In
three 5G tables, this saved 45 to 53 % in files with 100 or 200 rows, and 5 to 11 % with 1,000 rows.

## Single arrays

`compress` needs no schema and no file. The bytes say which type and coders they have:

```rust
use protium::{ColumnData, compress, decompress};

fn main() -> protium::Result<()> {
    let times = ColumnData::I64((0..10_000).map(|i| 1_767_225_600 + i * 15).collect());
    let bytes = compress(times.clone())?;
    assert!(bytes.len() < 100);
    assert_eq!(decompress(&bytes)?, times);
    Ok(())
}
```

They have **no checksum**: `decompress` often does not notice damaged bytes, and returns wrong
numbers. Protect the bytes yourself, or write a file.

A `Pipeline` is a chain of coders of your choice:

```rust
use protium::{ColumnData, DataType, Delta, Leb128, Pipeline, StageCoder, Zstd};

fn main() -> protium::Result<()> {
    let stages = vec![
        StageCoder::NonBlock(Box::new(Delta::new(DataType::I64)?)),
        StageCoder::NonBlock(Box::new(Leb128::new(DataType::I64)?)),
        StageCoder::Block(Box::new(Zstd::new(5))),
    ];
    let pipeline = Pipeline::new(DataType::I64, stages)?;
    let values = ColumnData::I64((0..10_000).map(|i| 1_767_225_600 + i * 30).collect());
    let encoded = pipeline.encode(values.clone())?; // ColumnData::Bytes
    assert_eq!(pipeline.decode(encoded)?, values);
    Ok(())
}
```

`compress_with(values, &pipeline)?` adds the header, so that `decompress` can read the bytes. It
accepts only the coders of Protium. With a coder of your own, use `compress_with_pipeline` and
`decompress_with_pipeline`, which have no header.

## Coders

Every leaf of a column has a list of coders. The first one gets the values, and each other one gets
what the coder before it returns. The last one must return bytes.

- A **non-block** coder works value by value: it can write a value when it has seen only the values
  before it.
- A **block** coder needs all values first.

Non-block coders must come before block coders, and every coder must accept the type that the one
before it returns.

### The list

`CoderRegistry::default()` knows these coders. In a schema, a coder is written as
`{"id": "zstd", "params": {"level": 7}}`, or `CoderSpec::new("zstd").with_param("level", 7)`.

| Name | Kind | Accepts | Returns | What it does |
|---|---|---|---|---|
| `pcodec` | block | integers, `F16`, `F32`, `F64` | bytes | For numbers. Finds differences, common factors and repetitions by itself. `level`: 0 to 12, default 8 |
| `decimal_float` | block | `F32`, `F64` | bytes | For fractions that come from decimal text: stores the digits as integers. Other fractions as `pcodec` |
| `datetime_text` | block | bytes | bytes | For texts with a date and a time, year first, such as `2026-01-31 17:50:52.83`, if all have the same form. Other texts as `zstd` |
| `uuid` | block | bytes, 16 per value | bytes | The halves of the UUIDs as numbers, or every different UUID once |
| `zstd` | block | bytes | bytes | For all bytes. `level`: 1 to 22, default 3 |
| `lz4`, `snappy` | block | bytes | bytes | Faster than `zstd`, but larger |
| `delta` | non-block | integers | the same | The difference to the value before |
| `delta_of_delta` | non-block | integers | the same | The difference of the differences |
| `rle` | non-block | integers | the same | A value, and how often it repeats |
| `leb128` | non-block | integers | bytes | Small numbers get fewer bytes |
| `deltamin` | block | integers | the same | The smallest value, and the difference of the others to it |
| `bitpack_auto` | block | integers from 0 on | bytes | As many bits per value as the largest one needs |
| `bitpack_fixed` | non-block | integers from 0 on | bytes | `width` bits per value, which must be given. A larger value is an error |
| `elias_fano` | block | `U32`, `U64` | bytes | For sorted numbers without repetitions. Any other order is an error |
| `gorilla` | non-block | `F32`, `F64` | bytes | The bits that differ from the value before |

A parameter with an unknown name is ignored, so look twice at its spelling.

### Your own coder

Implement `Coder` and either `BlockCoder` or `NonBlockCoder`, and register a function that makes the
coder from its `CoderSpec`:

```rust
use protium::{
    BlockCoder, Coder, CoderKind, CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DataType,
    LogicalColumn, ProtiumError, ProtiumReader, ProtiumWriter, Result, Schema, StageCoder,
};
use std::io::Cursor;

/// Puts the first bytes of all records together, then the second bytes, and so on. This helps
/// zstd with records of a fixed width.
struct Shuffle {
    width: usize,
}

impl Shuffle {
    fn transpose(&self, input: &ColumnData, decode: bool) -> Result<ColumnData> {
        let coder = self.id().to_string();
        let ColumnData::Bytes(bytes) = input else {
            return Err(ProtiumError::RuntimeType { coder, expected: DataType::Bytes });
        };
        if bytes.len() % self.width != 0 {
            let reason = format!("{} bytes are no records of {}", bytes.len(), self.width);
            return Err(ProtiumError::CoderFailed { coder, reason });
        }
        let step = if decode { bytes.len() / self.width } else { self.width };
        let out = (0..step).flat_map(|start| bytes.iter().skip(start).step_by(step));
        Ok(ColumnData::Bytes(out.copied().collect()))
    }
}

impl Coder for Shuffle {
    fn id(&self) -> &'static str {
        "com.example.shuffle"
    }
    fn kind(&self) -> CoderKind {
        CoderKind::Block
    }
    fn accepted_input_type(&self) -> DataType {
        DataType::Bytes
    }
    fn produced_output_type(&self) -> DataType {
        DataType::Bytes
    }
}

impl BlockCoder for Shuffle {
    fn encode_block(&self, data: &ColumnData) -> Result<ColumnData> {
        self.transpose(data, false)
    }
    fn decode_block(&self, data: &ColumnData) -> Result<ColumnData> {
        self.transpose(data, true)
    }
}

fn main() -> Result<()> {
    let mut registry = CoderRegistry::default();
    registry.register("com.example.shuffle", |spec, _input_type| {
        let width = spec.get_u32("width")? as usize;
        if width == 0 {
            let (coder, param) = (spec.id.clone(), "width".into());
            let reason = "it must be at least 1".into();
            return Err(ProtiumError::InvalidParam { coder, param, reason });
        }
        Ok(StageCoder::Block(Box::new(Shuffle { width })))
    });

    let shuffle = CoderSpec::new("com.example.shuffle").with_param("width", 8);
    let bytes = vec![shuffle, CoderSpec::new("zstd")];
    let lengths = vec![CoderSpec::new("pcodec")];
    let schema = Schema::new(vec![ColumnSpec::binary("record", lengths, bytes)]);
    let records = LogicalColumn::binary((0..50_000u64).map(|i| (i * i).to_be_bytes()))?;
    let mut writer = ProtiumWriter::new(Vec::new(), schema, &registry)?;
    writer.write_column("record", records.clone())?;
    let file = writer.finish()?;

    // Everybody who reads the column needs the coder too.
    let mut reader = ProtiumReader::new(Cursor::new(&file), &registry)?;
    assert_eq!(reader.read_column("record")?, records);
    let mut reader = ProtiumReader::new(Cursor::new(&file), &CoderRegistry::default())?;
    assert!(reader.read_column("record").is_err());
    Ok(())
}
```

- The name is stored in every file, so it must never change its meaning. Give it a dot, such as
  `com.example.shuffle`: the coders of Protium never have one.
- If the bytes change, use a new name. A new name is also better than a parameter that switches
  between two ways of coding.
- The program `protium`, SQL, the Python package and the DuckDB extension know only the coders of
  Protium. They cannot read a column with yours, but the other columns of the file.
- A coder gets one page of a column at a time, not the whole column.
- Test it with no values, with one value, with equal values, and with the smallest and the largest
  ones.

## Errors

All functions return `ProtiumError`. Its text gives the reason, and usually the column:

| What happened | Variant |
|---|---|
| The schema is wrong, or the data does not fit it. The column does not exist, needs a coder that is not registered, or its bytes cannot be read | `Schema { column, reason }` |
| Not a Protium file, not a whole one, a newer version of the format, or a file that needs a catalog. Rows or stripes that do not exist. Data that cannot be converted from or to Arrow, Avro or Parquet, and files of these formats that cannot be opened or written | `Format(reason)` |
| Damaged data: a checksum is wrong | `Corrupted { coder, reason }`. `coder` is the name of the column, or of a part of the file, such as `<schema>` or `<footer>` |
| A `.protium` file cannot be written, for example because the disk is full, or its metadata cannot be read | `Io(error)` |
| The text for `Schema::from_json` is not JSON, or not a schema | `Json(error)` |

A [`Pipeline`](#single-arrays) and a `CoderRegistry` have more precise ones: `PipelineOrder` for a
non-block coder after a block coder, `TypeMismatch` for coders that do not fit each other,
`RuntimeType` for values of another type than the pipeline has, `CoderFailed` for values that a
coder cannot store, `UnknownCoder`, and `InvalidParam` for a wrong parameter, or a type that the
coder does not take.

Every page, the schema and the metadata have a checksum, which is compared before the bytes are
used. So damaged data is an error and never a wrong value:

```text
coder 'time': data appears corrupted (stripe 2 leaf 'values' CRC32C mismatch: stored 0xa1b2c3d4, computed 0xf00dfeed)
```
