//! `.protium` file format — writer and reader. `docs/FORMAT.md` describes every byte.
//!
//! # Header, version and flags
//!
//! Every file begins with a 9-byte header: a stable 7-byte magic `b"PROTIUM"`,
//! a 1-byte format generation (`version`), and a 1-byte `flags`. Matching the
//! magic first lets a reader recognise the file type and report an unsupported
//! generation rather than mistaking it for a foreign file.
//!
//! - `version` (byte 7) is bumped only on a core layout change an older reader
//!   cannot parse; a reader rejects a generation newer than it supports.
//! - `flags` (byte 8) is split into two nibbles. The **low nibble** holds
//!   *incompatible* features: an unknown set bit there means the reader cannot
//!   safely parse the file and must reject it. The **high nibble** holds
//!   *compatible* features an older reader can safely ignore. This is the
//!   forward-compatibility contract — it must stay fixed once shipped.
//!
//! Two storage modes are selected by a flag bit, not by separate versions:
//!
//! - **Self-contained** (`flags = 0x00`) — the schema JSON is embedded in the
//!   header. Emitted by [`ProtiumWriter::new`].
//! - **Catalog / external-schema** (`flags` bit 0 set → `0x01`) — the header
//!   carries a 36-byte hash reference (32-byte BLAKE3 + 4-byte CRC32C) instead
//!   of an embedded schema; the reader resolves the hash via a caller-provided
//!   closure. Emitted by [`ProtiumWriter::with_catalog_ref`].
//!
//! The header is final when it is written, and so is everything after it: writing a file
//! never goes back. What a writer learns later is in the metadata blocks at the end, which
//! say on their own whether a reader has to know them.
//!
//! Every physical column, the schema, the metadata blocks and the footer carry a CRC32C,
//! and readers reject any bytes whose CRC fails — errors include the column/stripe
//! context so a caller can isolate the bad byte range.
//!
//! # Self-contained binary layout
//!
//! ```text
//! [0..7]          magic = b"PROTIUM"
//! [7]             version: u8
//! [8]             flags: u8  (0x00 = self-contained, 0x01 = catalog)
//! [9..13]         schema_len: u32 LE        (length of the COMPRESSED schema bytes)
//! [13..13+S]      zstd-compressed schema JSON
//! [body_start..]  stripes laid out in order; each stripe is a contiguous run
//!                 of its logical columns' physical-column encoded bytes.
//! [..tail-21]     Bloom filters, metadata blocks and footer (see `footer.rs`)
//! [tail-21..-13]  footer_len: u64 LE
//! [tail-13..-9]   footer_crc32c: u32 LE
//! [tail-9..]      the 9-byte header, echoed as a completeness sentinel
//! ```
//!
//! # Catalog binary layout
//!
//! Same as self-contained except `flags` has bit 0 set and the `[9..13+S]`
//! region (`schema_len` + embedded schema JSON) is replaced by a fixed 36-byte
//! schema slot — 32-byte BLAKE3 hash + 4-byte CRC32C of the hash — which the
//! reader resolves to a `Schema` via a caller-provided closure.

mod concat;
#[cfg(test)]
mod damage;
mod footer;
#[cfg(test)]
mod future;
mod parts;
mod reader;
mod values;
mod writer;

use super::error::{ProtiumError, Result};
use super::schema::Schema;

pub use super::footer_stats::{
    bloom_might_contain, filter_might_contain_mmv, min_max_value_to_hash_bytes,
};
pub use reader::{FileMetadata, ProtiumReader};
#[cfg(feature = "arrow")]
pub(crate) use reader::{Numbers, number_type};
pub use writer::ProtiumWriter;

/// How many rows per stripe suit most data: what the `protium` command uses by default.
///
/// Stripes with more rows hardly make a file smaller, but need more memory to write, and
/// queries can skip less.
pub const DEFAULT_STRIPE_ROWS: usize = 8 * super::pages::PAGE_ROWS;

/// Stable file-type magic — the first 7 bytes of every `.protium` file, identical
/// across all format generations. A reader matches this first, so an unknown
/// generation surfaces as "unsupported version" rather than a foreign magic.
pub const MAGIC: &[u8; 7] = b"PROTIUM";

/// Where the version and the flags are in the header, and how long it is.
const VERSION_AT: usize = MAGIC.len();
const FLAGS_AT: usize = VERSION_AT + 1;
const HEADER_LEN: usize = FLAGS_AT + 1;

/// The end of the file: `footer_len` (8) + `footer_crc32c` (4) + the header again.
const TRAILER_LEN: u64 = 8 + 4 + HEADER_LEN as u64;

/// On-disk format generation, written after the magic in the header. Bumped
/// only when the core layout changes such that an older reader cannot parse it.
pub const FORMAT_VERSION: u8 = 1;

/// Highest format generation this build can read.
const MAX_FORMAT_VERSION: u8 = 1;

/// Header flags byte. The layout splits into two halves so a reader
/// knows how to treat a flag it does not recognise:
/// - **low nibble = incompatible features**: if an unknown bit here is set, the
///   reader cannot safely parse the file and must reject it.
/// - **high nibble = compatible features**: an unknown bit here is additive and
///   safe to ignore (an older reader still reads the data correctly).
const FLAGS_INCOMPAT_MASK: u8 = 0b0000_1111;

/// Incompatible flag: the schema is stored externally (catalog mode) — the
/// header carries a hash slot instead of an embedded schema.
const FLAG_EXTERNAL_SCHEMA: u8 = 0b0000_0001;

/// Incompatible flags this build understands. A set incompatible bit outside
/// this set means the file uses a feature we cannot read.
const KNOWN_INCOMPAT_FLAGS: u8 = FLAG_EXTERNAL_SCHEMA;

/// Build the file header: magic + version (1) + flags (1).
fn file_header(flags: u8) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[..VERSION_AT].copy_from_slice(MAGIC);
    h[VERSION_AT] = FORMAT_VERSION;
    h[FLAGS_AT] = flags;
    h
}

/// Compare the CRC32C of `bytes` with the `stored` one. If it differs, it is the error.
fn check_crc32c(bytes: &[u8], stored: u32) -> std::result::Result<(), u32> {
    #[cfg(test)]
    if damage::ignores_checksums() {
        return Ok(());
    }
    match crc32c::crc32c(bytes) {
        actual if actual == stored => Ok(()),
        actual => Err(actual),
    }
}

/// zstd level for the schema and the metadata blocks. They are small, and higher levels
/// save next to nothing.
const METADATA_ZSTD_LEVEL: i32 = 3;

/// Total size of the catalog-mode schema slot on disk: 32 bytes raw
/// BLAKE3 hash plus 4 bytes CRC32C of the hash bytes (LE).
pub const CATALOG_SCHEMA_SLOT_LEN: usize = 36;

/// Trait-object form of the catalog schema resolver — used internally by
/// `ProtiumReader::new_inner` to avoid type-complexity lints on
/// `Option<&dyn Fn(...)>`.
type SchemaResolver<'a> = &'a dyn Fn(&blake3::Hash) -> Result<Schema>;

/// Name the column in an error of the schema.
fn in_column(name: &str, e: ProtiumError) -> ProtiumError {
    match e {
        ProtiumError::Schema { reason, .. } => ProtiumError::Schema {
            column: name.into(),
            reason,
        },
        other => other,
    }
}
