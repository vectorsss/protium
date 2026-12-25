//! `protium verify` — read all columns from a `.protium` file and verify integrity.

use std::collections::HashSet;
use std::fs::File;
use std::path::Path;

use anyhow::Context;
use protium::catalog::Catalog;
use protium::{CoderRegistry, ProtiumReader};

/// Run the `verify` subcommand.
///
/// Opens the `.protium` file, reads every column in every stripe, and verifies
/// CRC32C integrity.  The CRC check is built into [`ProtiumReader`], so any
/// corruption surfaces as a [`protium::ProtiumError::Corrupted`] error.
///
/// When `catalog_dir` is `Some`, uses [`ProtiumReader::new_with_resolver`] so
/// catalog-mode files are readable.
///
/// On success, prints a summary:
/// ```text
/// OK: 42 columns × 100000 rows (3 stripes)
/// ```
pub fn run(path: &Path, catalog_dir: Option<&Path>) -> anyhow::Result<()> {
    let registry = CoderRegistry::default();
    let file = File::open(path).with_context(|| format!("opening '{}'", path.display()))?;

    let mut reader = if let Some(cat_dir) = catalog_dir {
        let catalog = Catalog::open(cat_dir)
            .with_context(|| format!("opening catalog at '{}'", cat_dir.display()))?;
        ProtiumReader::new_with_resolver(file, &registry, catalog.resolver())
            .with_context(|| format!("reading '{}' with catalog resolver", path.display()))?
    } else {
        ProtiumReader::new(file, &registry)
            .with_context(|| format!("reading '{}'", path.display()))?
    };

    let schema = reader.schema().clone();
    let row_count = reader.row_count();
    let stripe_count = reader.stripe_count();

    let mut ok = 0usize;
    let mut failed = HashSet::new();

    for spec in &schema.columns {
        match reader.read_column(&spec.name) {
            Ok(_) => ok += 1,
            Err(e) => {
                eprintln!("  FAIL column '{}': {e}", spec.name);
                failed.insert(&spec.name);
            }
        }
    }

    for si in 0..stripe_count {
        for spec in &schema.columns {
            if let Err(e) = reader.stripe_column_filter(si, &spec.name) {
                eprintln!("  FAIL stripe {si} filters of column '{}': {e}", spec.name);
                failed.insert(&spec.name);
            }
        }
    }

    if !failed.is_empty() {
        anyhow::bail!(
            "{} column(s) failed verification in '{}'",
            failed.len(),
            path.display()
        );
    }

    println!(
        "OK: {} column(s) × {row_count} rows ({stripe_count} stripe(s)) — '{}'",
        ok,
        path.display()
    );
    Ok(())
}
