//! Whole files with random damage that no checksum finds: opening and reading them gives
//! errors, or other values, but never panics.

use std::cell::RefCell;
use std::io::Cursor;
use std::path::PathBuf;

use super::ProtiumReader;
use crate::catalog::Catalog;
use crate::core::error::Result;
use crate::core::registry::CoderRegistry;

#[path = "../../../tests/common/random.rs"]
mod random;

use random::Random;

thread_local! {
    /// While this is set, checksums are not compared, and metadata may get damaged after it
    /// was decompressed.
    static DAMAGE: RefCell<Option<Random>> = const { RefCell::new(None) };
}

pub(super) fn ignores_checksums() -> bool {
    DAMAGE.with_borrow(Option::is_some)
}

/// `raw` as it is, or with some damage.
pub(super) fn of_metadata(mut raw: Vec<u8>) -> Vec<u8> {
    DAMAGE.with_borrow_mut(|damage| {
        if let Some(random) = damage
            && random.below(4) == 0
        {
            random.damage(&mut raw);
        }
    });
    raw
}

/// Read everything that can be read. A column must have as many rows as the file says.
fn read_all(file: &[u8], catalog: &Catalog) -> Result<()> {
    let registry = CoderRegistry::default();
    let file = Cursor::new(file);
    let mut reader = ProtiumReader::new_with_resolver(file, &registry, catalog.resolver())?;
    let rows = reader.row_count();
    let names: Vec<String> = reader.column_names().map(str::to_owned).collect();
    let _ = (reader.shared_bytes(), reader.bloom_filter_bytes());
    let _ = (reader.column_byte_sizes(), reader.region_sizes());
    for name in &names {
        for stripe in 0..reader.stripe_count().min(4) {
            if let Ok(column) = reader.read_column_at_stripe(name, stripe) {
                let rows = reader.stripe_row_count(stripe);
                assert_eq!(Some(column.row_count() as u64), rows, "{name}");
            }
            let _ = reader.stripe_column_stats(stripe, name);
            let _ = reader.stripe_column_filter(stripe, name);
            let _ = reader.stripe_column_groups(stripe);
        }
        let middle = rows / 3..rows / 2;
        if let Ok(column) = reader.read_rows(name, middle.clone()) {
            assert_eq!(column.row_count() as u64, middle.end - middle.start);
        }
        if let Ok(column) = reader.read_column(name) {
            assert_eq!(column.row_count() as u64, rows);
        }
    }
    #[cfg(feature = "arrow")]
    for stripe in 0..reader.stripe_count().min(4) {
        let _ = reader.read_record_batch(stripe);
    }
    let some: Vec<&str> = names.iter().map(String::as_str).step_by(2).collect();
    reader.project_to(&some, Cursor::new(Vec::new()), &registry)?;
    Ok(())
}

/// Files that are damaged in the first bytes, which have the schema, in the last ones,
/// which have the metadata, or anywhere.
fn damaged(name: &str, times: u64) {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/archive");
    let catalog = Catalog::open(&directory).unwrap();
    let file = std::fs::read(directory.join(name).with_extension("protium")).unwrap();
    read_all(&file, &catalog).unwrap();
    for seed in 0..times {
        let mut random = Random(seed);
        let part = match random.below(4) {
            0 => 9..file.len().min(60),
            1 => file.len().saturating_sub(120)..file.len() - 21,
            2 => file.len().saturating_sub(3000).max(9)..file.len() - 21,
            _ => 9..file.len() - 21,
        };
        let mut middle = file[part.clone()].to_vec();
        random.damage(&mut middle);
        let mut damaged = [&file[..part.start], &middle, &file[part.end..]].concat();
        // The length of the footer.
        if random.below(8) == 0 {
            let at = damaged.len() - 21;
            damaged[at] ^= 1 << random.below(8);
        }
        DAMAGE.set(Some(random));
        let _ = read_all(&damaged, &catalog);
        DAMAGE.set(None);
    }
}

#[test]
fn damaged_types() {
    damaged("types", 100);
}

#[test]
fn damaged_coders() {
    damaged("coders", 60);
}

#[test]
fn damaged_groups() {
    damaged("repeated", 500);
}

#[test]
fn damaged_catalog_files() {
    damaged("catalog", 500);
}

#[test]
fn damaged_files_without_rows() {
    damaged("empty", 1000);
}
