//! File format — the two storage modes (self-contained vs catalog) and the
//! zstd-compressed footer.
//!
//! The 9-byte header is `b"PROTIUM"` + version (1) + flags. Self-contained files
//! have flags `0x00`; catalog (external-schema) files set bit 0 → flags `0x01`.
//!
//! Covers:
//!
//! 1. Round-trip basic: write via `ProtiumWriter::new` → self-contained header
//!    at both ends → open with `ProtiumReader::new` → data matches.
//! 2. Multi-stripe round-trip: 3 stripes via `finish_stripe()` → all readable.
//! 3. Footer-compression effective: wide schema (50 columns × 3 stripes)
//!    → footer_len (on-disk compressed bytes) < raw JSON length;
//!    require at least 30% smaller.
//! 4. Footer CRC catches tampering: flip a byte inside the footer region
//!    → expect `ProtiumError::Corrupted` mentioning "footer CRC32C mismatch".
//! 5. Catalog round-trip: `Catalog::open_writer` → external-schema header
//!    → readable via `ProtiumReader::new_with_resolver`.

use std::io::{Cursor, Seek, SeekFrom};

use protium::{
    CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DataType, LogicalColumn, ProtiumError,
    ProtiumReader, ProtiumWriter, Schema, catalog::Catalog,
};

/// 9-byte header of a self-contained file: `PROTIUM` + version 1 + flags 0.
const HEADER_SELF_CONTAINED: &[u8; 9] = b"PROTIUM\x01\x00";
/// 9-byte header of a catalog (external-schema) file: flags bit 0 set.
const HEADER_CATALOG: &[u8; 9] = b"PROTIUM\x01\x01";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn zstd() -> CoderSpec {
    CoderSpec::new("zstd")
}
fn delta_leb_zstd() -> Vec<CoderSpec> {
    vec![CoderSpec::new("delta"), CoderSpec::new("leb128"), zstd()]
}
fn registry() -> CoderRegistry {
    CoderRegistry::default()
}

/// Write a simple single-column file and return the on-disk bytes.
fn write_simple_self_contained() -> Vec<u8> {
    let schema = Schema::new(vec![ColumnSpec::primitive(
        "ts",
        DataType::I64,
        delta_leb_zstd(),
    )]);
    let reg = registry();
    let mut buf = Cursor::new(Vec::<u8>::new());
    let mut w = ProtiumWriter::new(&mut buf, schema, &reg).expect("writer");
    let values: Vec<i64> = (0..1_000).map(|i| 1_700_000_000_i64 + i * 30).collect();
    w.write_column("ts", LogicalColumn::Primitive(ColumnData::I64(values)))
        .expect("write");
    w.finish().expect("finish");
    buf.into_inner()
}

// ---------------------------------------------------------------------------
// 1. Round-trip basic
// ---------------------------------------------------------------------------

#[test]
fn self_contained_header_at_both_ends() {
    let bytes = write_simple_self_contained();
    assert!(bytes.len() >= 16, "file too small");
    assert_eq!(
        &bytes[..9],
        HEADER_SELF_CONTAINED,
        "start header must be self-contained"
    );
    assert_eq!(
        &bytes[bytes.len() - 9..],
        HEADER_SELF_CONTAINED,
        "end header must be self-contained"
    );
}

#[test]
fn self_contained_basic_round_trip() {
    let bytes = write_simple_self_contained();
    let reg = registry();
    let mut reader = ProtiumReader::new(Cursor::new(bytes), &reg).expect("reader");
    let result = reader.read_column("ts").expect("read");
    let LogicalColumn::Primitive(ColumnData::I64(values)) = result else {
        panic!("expected I64 primitive");
    };
    let expected: Vec<i64> = (0..1_000).map(|i| 1_700_000_000_i64 + i * 30).collect();
    assert_eq!(values, expected);
}

// ---------------------------------------------------------------------------
// 2. Multi-stripe round-trip
// ---------------------------------------------------------------------------

#[test]
fn self_contained_multi_stripe_round_trip() {
    let schema = Schema::new(vec![ColumnSpec::primitive(
        "x",
        DataType::I64,
        delta_leb_zstd(),
    )]);
    let reg = registry();
    let mut buf = Cursor::new(Vec::<u8>::new());
    let mut w = ProtiumWriter::new(&mut buf, schema, &reg).expect("writer");

    // Stripe 1
    w.write_column(
        "x",
        LogicalColumn::Primitive(ColumnData::I64(vec![1, 2, 3])),
    )
    .expect("s1");
    w.finish_stripe().expect("stripe 1");
    // Stripe 2
    w.write_column(
        "x",
        LogicalColumn::Primitive(ColumnData::I64(vec![4, 5, 6, 7])),
    )
    .expect("s2");
    w.finish_stripe().expect("stripe 2");
    // Stripe 3
    w.write_column("x", LogicalColumn::Primitive(ColumnData::I64(vec![8, 9])))
        .expect("s3");
    w.finish().expect("finish");

    let bytes = buf.into_inner();
    assert_eq!(&bytes[..9], HEADER_SELF_CONTAINED);
    assert_eq!(&bytes[bytes.len() - 9..], HEADER_SELF_CONTAINED);

    let mut r = ProtiumReader::new(Cursor::new(bytes), &reg).expect("reader");
    assert_eq!(r.stripe_count(), 3);
    let all = r.read_column("x").expect("read");
    assert_eq!(
        all,
        LogicalColumn::Primitive(ColumnData::I64(vec![1, 2, 3, 4, 5, 6, 7, 8, 9]))
    );
}

// ---------------------------------------------------------------------------
// 3. Metadata of a file with many columns
// ---------------------------------------------------------------------------

#[test]
fn wide_file_reads_only_what_a_column_needs() {
    let columns = 3000;
    let name = |column: usize| format!("measurement_{column}");
    let specs =
        (0..columns).map(|c| ColumnSpec::primitive(name(c), DataType::I64, delta_leb_zstd()));
    let schema = Schema::new(specs.collect());
    let mut writer = ProtiumWriter::new(Cursor::new(Vec::new()), schema, &registry()).unwrap();
    let data = |column: usize, stripe: usize| {
        let row = |row: usize| (row * (column + 1) + stripe) as i64 * 7919;
        LogicalColumn::Primitive(ColumnData::I64((0..50).map(row).collect()))
    };
    let stripes = 5;
    for stripe in 0..stripes {
        for column in 0..columns {
            writer
                .write_column(&name(column), data(column, stripe))
                .unwrap();
        }
        writer.finish_stripe().unwrap();
    }
    let bytes = writer.finish().unwrap().into_inner();

    let mut source = CountingReader {
        inner: Cursor::new(bytes),
        read: 0,
    };
    let mut reader = ProtiumReader::new(&mut source, &registry()).unwrap();
    let (header, body, footer) = reader.region_sizes();
    // Per leaf 4 bytes of checksum, and at most as many as the values need for the rest.
    let leaves = (columns * stripes) as u64;
    assert!(footer < leaves * 20, "{footer} bytes for {leaves} leaves");
    assert!(body > 300_000 && footer > 150_000, "{body} {footer}");
    for column in [0, 1234, columns - 1] {
        let read = reader.read_column_at_stripe(&name(column), 3).unwrap();
        assert_eq!(read, data(column, 3));
        let stats = reader.stripe_column_stats(3, &name(column)).unwrap();
        let first = 3 * 7919;
        assert_eq!(stats[0].min, Some(protium::MinMaxValue::I64(first)));
    }
    drop(reader);
    // The end of the file, and for every column a part of the metadata.
    let read = source.read as u64;
    assert!(read < header + 64 * 1024 + 3 * 60_000, "{read} bytes read");
}

// ---------------------------------------------------------------------------
// 4. Footer CRC catches tampering
// ---------------------------------------------------------------------------

#[test]
fn footer_crc_catches_byte_flip() {
    let mut bytes = write_simple_self_contained();
    let file_len = bytes.len();

    // The trailer is 21 bytes from the end: [footer_len(8) | footer_crc(4) | header(9)].
    // The footer body sits immediately before the trailer.
    let footer_len = u64::from_le_bytes(
        bytes[file_len - 21..file_len - 13]
            .try_into()
            .expect("footer_len slice"),
    ) as usize;

    // Flip one byte inside the compressed footer bytes.
    let footer_start = file_len - 21 - footer_len;
    bytes[footer_start] ^= 0xAB;

    let reg = registry();
    let err = ProtiumReader::new(Cursor::new(bytes), &reg).expect_err("tampered footer must error");
    match err {
        ProtiumError::Corrupted { reason, .. } => {
            assert!(
                reason.contains("footer CRC32C mismatch"),
                "expected 'footer CRC32C mismatch' in reason; got: {reason}"
            );
        }
        other => panic!("expected ProtiumError::Corrupted, got: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 5. Catalog (external-schema) round-trip
// ---------------------------------------------------------------------------

#[test]
fn catalog_round_trip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let catalog = Catalog::open(dir.path()).expect("catalog open");
    let schema = Schema::new(vec![ColumnSpec::primitive(
        "x",
        DataType::I64,
        delta_leb_zstd(),
    )]);

    let mut buf = Cursor::new(Vec::<u8>::new());
    let mut w = catalog
        .open_writer(&mut buf, schema.clone(), &registry())
        .expect("open_writer");
    w.write_column(
        "x",
        LogicalColumn::Primitive(ColumnData::I64(vec![10, 20, 30])),
    )
    .expect("write");
    w.finish().expect("finish");

    let bytes = buf.get_ref();
    // File must use the external-schema (catalog) header.
    assert_eq!(
        &bytes[..9],
        HEADER_CATALOG,
        "catalog writer must set the external-schema flag"
    );
    assert_eq!(
        &bytes[bytes.len() - 9..],
        HEADER_CATALOG,
        "end header must match"
    );

    buf.seek(SeekFrom::Start(0)).expect("rewind");
    let mut reader = ProtiumReader::new_with_resolver(&mut buf, &registry(), catalog.resolver())
        .expect("reader");
    let result = reader.read_column("x").expect("read");
    assert_eq!(
        result,
        LogicalColumn::Primitive(ColumnData::I64(vec![10, 20, 30]))
    );
}

#[test]
fn header_flags_distinguish_modes() {
    // Both modes share the magic + version; only the flags byte (index 8)
    // differs: bit 0 set = external schema (catalog mode).
    assert_eq!(&HEADER_SELF_CONTAINED[..8], &HEADER_CATALOG[..8]);
    assert_eq!(HEADER_SELF_CONTAINED[8], 0x00);
    assert_eq!(HEADER_CATALOG[8], 0x01);
}

// ---------------------------------------------------------------------------
// Sharing parsed metadata between readers
// ---------------------------------------------------------------------------

/// `Cursor` that counts the bytes read through it.
struct CountingReader {
    inner: Cursor<Vec<u8>>,
    read: usize,
}

impl std::io::Read for &mut CountingReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n;
        Ok(n)
    }
}

impl std::io::Seek for &mut CountingReader {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// A reader built from shared metadata must not read the header or footer again, nor
/// the metadata of columns that another reader already needed: the only bytes it reads
/// are those of the requested column.
#[test]
fn from_metadata_reads_only_column_bytes() {
    let bytes = write_simple_self_contained();
    let mut first = ProtiumReader::new(Cursor::new(bytes.clone()), &registry()).unwrap();
    let (name, size) = first.column_byte_sizes().unwrap().remove(0);
    let expected = first.read_column(&name).unwrap();

    let mut source = CountingReader {
        inner: Cursor::new(bytes),
        read: 0,
    };
    let mut second = ProtiumReader::from_metadata(&mut source, first.metadata()).unwrap();
    assert_eq!(second.read_column(&name).unwrap(), expected);
    drop(second);
    assert_eq!(source.read as u64, size);
}

#[test]
fn from_metadata_rejects_a_file_of_another_length() {
    let bytes = write_simple_self_contained();
    let meta = ProtiumReader::new(Cursor::new(bytes.clone()), &registry())
        .unwrap()
        .metadata();
    let mut longer = bytes;
    longer.push(0);
    let err = ProtiumReader::from_metadata(Cursor::new(longer), meta).unwrap_err();
    assert!(err.to_string().contains("file changed"), "{err}");
}
