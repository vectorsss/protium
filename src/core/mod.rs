//! Core compression framework: coders, pipelines, schema, file format.
//!
//! All public items are re-exported at the crate root for convenience.

/// Schema canonicalization and BLAKE3 hashing for catalog mode.
pub mod canonicalize;
/// Core coder traits ([`Coder`], [`NonBlockCoder`], [`BlockCoder`]) and
/// the physical [`DataType`] / [`ColumnData`] enums.
pub mod coder;
/// [`ProtiumError`] and the [`Result`] type alias.
pub mod error;
/// [`ProtiumWriter`] and [`ProtiumReader`] — the `.protium` file format.
pub mod file;
mod float_order;
/// Per-stripe column statistics (`MinMaxValue`, `PhysicalColumnStats`) and
/// containment filters (`ContainmentFilter`) stored in the `.protium` footer.
pub mod footer_stats;
mod int256;
pub(crate) mod pages;
/// Runs work on several threads.
pub(crate) mod parallel;
/// [`Pipeline`] — validated, ordered sequence of [`StageCoder`]s.
pub mod pipeline;
/// [`CoderRegistry`] and [`CoderSpec`] — coder factory registry.
pub mod registry;
pub(crate) mod rows;
/// [`Schema`], [`LogicalType`], [`LogicalColumn`] and physical-field decomposition.
pub mod schema;
pub(crate) mod sections;
/// [`SliceColumn`]: the values of a text or binary column.
pub(crate) mod slices;
mod uuid;
pub(crate) mod varint;

pub use canonicalize::{canonicalize_json, schema_hash};
pub use coder::{
    AccessPattern, BlockCoder, Coder, CoderKind, ColumnData, DataType, EncodedPages, NonBlockCoder,
    NumbersMut, StageCoder,
};
pub use error::{ProtiumError, Result};
pub use file::{
    CATALOG_SCHEMA_SLOT_LEN, DEFAULT_STRIPE_ROWS, FORMAT_VERSION, FileMetadata, MAGIC,
    ProtiumReader, ProtiumWriter,
};
pub use footer_stats::{
    ContainmentFilter, MinMaxValue, PhysicalColumnStats, bloom_might_contain,
    filter_might_contain_mmv, min_max_value_to_hash_bytes,
};
/// A 16-bit float, from the `half` crate.
pub use half::f16;
pub use int256::{I256, ParseI256Error};
pub use pipeline::Pipeline;
pub use registry::{CoderRegistry, CoderSpec};
pub use schema::{
    CURRENT_SCHEMA_VERSION, ColumnSpec, DateUnit, FieldSpec, LogicalColumn, LogicalType,
    MAX_NESTED_DEPTH, PhysicalField, Schema, TimeUnit,
};
pub use slices::{BytesColumn, Iter as SliceIter, Slice, SliceColumn, StringColumn};
pub use uuid::{format_uuid, parse_uuid};
