//! The measurements in `data/`: every value survives, and the files stay small. The package on
//! crates.io has neither `data/` nor this test.
#![cfg(feature = "cli")]

use std::fs::File;
use std::path::Path;

use assert_cmd::Command;
use parquet::file::reader::{FileReader, SerializedFileReader};

fn convert(input: &Path, output: &Path, options: &[&str]) -> u64 {
    let mut command = Command::cargo_bin("protium").unwrap();
    command.arg("convert").arg(input).arg("-o").arg(output);
    command.args(options).assert().success();
    output.metadata().unwrap().len()
}

fn assert_same_rows(a: &Path, b: &Path) {
    let [a, b] = [a, b].map(|path| SerializedFileReader::new(File::open(path).unwrap()).unwrap());
    let [mut a, mut b] = [&a, &b].map(|file| file.get_row_iter(None).unwrap());
    for row in 0.. {
        let (a, b) = (a.next(), b.next());
        if a.is_none() && b.is_none() {
            break;
        }
        assert_eq!(a.map(Result::unwrap), b.map(Result::unwrap), "row {row}");
    }
}

/// The limits are 3 to 4 % above the sizes when this test was written.
fn check(name: &str, max_default: u64, max_optimized: u64) {
    let original = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("data")
        .join(name);
    let dir = tempfile::tempdir().unwrap();
    let (file, back) = (dir.path().join("a.protium"), dir.path().join("a.parquet"));
    for (options, max) in [(&[][..], max_default), (&["--optimize"], max_optimized)] {
        let size = convert(&original, &file, options);
        convert(&file, &back, &[]);
        assert_same_rows(&original, &back);
        assert!(size <= max, "{name} {options:?}: {size} bytes");
    }
}

#[test]
fn ucc_4g() {
    check("ucc-4g.parquet", 845_000, 765_000);
}

#[test]
fn dtu_4g() {
    check("dtu-4g.parquet", 415_000, 325_000);
}
