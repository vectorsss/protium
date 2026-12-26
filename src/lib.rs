#![warn(missing_docs)]
#![warn(rustdoc::broken_intra_doc_links)]
#![warn(rustdoc::private_intra_doc_links)]
// Safety-first: no panicking unwrap/expect/panic in library code. Scoped to the
// library crate (and the binary, in main.rs) on purpose — integration tests,
// examples, and benches are separate crates that don't inherit this, so test
// code may unwrap freely. clippy.toml's allow-*-in-tests covers the inline
// `#[cfg(test)]` modules within src/. Restructure to fallible/Option handling
// rather than silencing; narrow #[allow] + a // SAFETY: note only where a guard
// makes the call provably infallible and rewriting would hurt clarity.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! protium — columnar compression framework.
//!
//! The main parts:
//!
//! - [`Coder`] + [`NonBlockCoder`] / [`BlockCoder`] traits with the two-way split.
//! - [`Pipeline`] executor that statically validates non-block-then-block ordering.
//! - Reference coders spanning the 2×2 of block/non-block and integer/byte coders.
//! - [`Schema`] + [`CoderRegistry`] — a declarative, JSON-serializable schema.
//! - [`ProtiumWriter`] / [`ProtiumReader`] — a versioned `.protium` file format.
//!
//! The [library guide](https://github.com/protium-data/protium/blob/main/docs/LIBRARY.md) explains
//! them with complete programs, and [the format of the files][format] is described byte by byte.
//!
//! [format]: https://github.com/protium-data/protium/blob/main/docs/FORMAT.md
//!
//! # Feature flags
//!
//! | Feature | Module | Description |
//! |---|---|---|
//! | `schema-avro` *(default)* | `schema::avro` | Avro files and `.avsc` schemas |
//! | `schema-csv` | `schema::csv` | CSV files |
//! | `schema-json` | `schema::json` | JSON and NDJSON files |
//! | `schema-parquet` | `schema::parquet` | Parquet files |
//! | `schema-asn1` | `schema::asn1` | Records in BER and DER, with the ASN.1 modules that describe them |
//! | `cli` | — | Enables the `protium` binary |
//! | `arrow` | `arrow` | Arrow `ArrayRef` ↔ `LogicalColumn` bridge |
//! | `datafusion` | `sql` | DataFusion `TableProvider` for `.protium` files |

/// Arrow `ArrayRef` ↔ [`crate::LogicalColumn`] bridge.
///
/// Feature gate: `arrow`.
#[cfg(feature = "arrow")]
pub mod arrow;
/// Opt-in shared-schema catalog for catalog-mode (hash-reference) `.protium` files.
///
/// See [`crate::catalog::Catalog`] for the filesystem-backed entry point.
pub mod catalog;
/// Typed, self-describing compression API (the "zstd-style" surface).
///
/// See [`compress`] / [`decompress`] for the simplest usage, or
/// [`TypedCodec`] for named pre-fabricated pipelines.
pub mod codec;
/// Concrete coder implementations (`delta`, `leb128`, `zstd`, `pcodec`, …).
///
/// Callers normally reach these through [`CoderRegistry::default()`] and
/// [`CoderSpec`] rather than instantiating them directly.
pub mod coders;
/// Core framework: traits, schema, file format.
///
/// All public items are re-exported at the crate root.
pub mod core;
/// Measured-optimal encoding picker.
///
/// See [`crate::optimizer::Optimizer`] for the primary entry point.
pub mod optimizer;
/// Source-format → [`crate::Schema`] conversion adapters.
///
/// Each adapter is behind its own feature flag (`schema-avro`, `schema-csv`, etc.).
pub mod schema;
/// DataFusion SQL query support for `.protium` files.
///
/// Feature gate: `datafusion`. See [`crate::sql::ProtiumTableProvider`].
#[cfg(feature = "datafusion")]
pub mod sql;

// Convenience re-exports.
pub use codec::{
    TypedCodec, compress, compress_with, compress_with_pipeline, decompress,
    decompress_with_pipeline,
};
pub use coders::{
    BitpackAuto, BitpackFixed, DatetimeText, DecimalFloat, Delta, DeltaMin, DeltaOfDelta,
    EliasFano, GorillaXor, Leb128, Lz4, Pcodec, Rle, Snappy, UuidCoder, Zstd,
};
pub use core::{
    AccessPattern, BlockCoder, BytesColumn, CATALOG_SCHEMA_SLOT_LEN, CURRENT_SCHEMA_VERSION, Coder,
    CoderKind, CoderRegistry, CoderSpec, ColumnData, ColumnSpec, ContainmentFilter,
    DEFAULT_STRIPE_ROWS, DataType, DateUnit, EncodedPages, FORMAT_VERSION, FieldSpec, FileMetadata,
    I256, LogicalColumn, LogicalType, MAGIC, MAX_NESTED_DEPTH, MinMaxValue, NonBlockCoder,
    NumbersMut, ParseI256Error, PhysicalColumnStats, PhysicalField, Pipeline, ProtiumError,
    ProtiumReader, ProtiumWriter, Result, Schema, Slice, SliceColumn, SliceIter, StageCoder,
    StringColumn, TimeUnit, bloom_might_contain, canonicalize_json, f16, filter_might_contain_mmv,
    format_uuid, min_max_value_to_hash_bytes, parse_uuid, schema_hash,
};

/// `cargo test --all-features --doc` compiles and runs the examples of the documents.
#[cfg(all(doctest, feature = "schema-parquet", feature = "datafusion"))]
mod documents {
    #[doc = include_str!("../README.md")]
    mod readme {}
    #[doc = include_str!("../docs/LIBRARY.md")]
    mod library {}
}
