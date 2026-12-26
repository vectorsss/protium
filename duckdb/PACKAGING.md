# Platforms, versions and publishing

## Platforms

An extension works on one platform. Run `bash duckdb/packaging/package.sh` on a computer of each:

| Name in DuckDB | System | Runner on GitHub |
|---|---|---|
| `linux_amd64` | Linux on x86-64 | `ubuntu-latest` |
| `linux_arm64` | Linux on ARM | `ubuntu-24.04-arm` |
| `osx_arm64` | macOS on ARM | `macos-15` |
| `osx_amd64` | macOS on x86-64 | `macos-15-intel` |

CI builds and tests the extension only on `linux_amd64`, with DuckDB 2.0.1.
[ci/extension-matrix.yml](ci/extension-matrix.yml) has a job for all four platforms. To use it, copy
its `jobs:` entry into `.github/workflows/ci.yml`.

## Versions of DuckDB

The extension uses the stable C interface of DuckDB, version 1.2.0. DuckDB loads it if it has the
same or a later version of this interface. Only DuckDB 2.0 and later is supported, because older
versions do not know all types.

The version of the interface is in `CAPI_VERSION` in `packaging/package.sh`, and must fit the crate
`duckdb` in `Cargo.lock`. Change both together.

This interface tells an extension which columns a query needs, but not its filters.
`src/prune.rs` finds the stripes that a filter can skip, and is tested, but nothing calls it yet.
DuckDB 2.0 has another C interface with filters, but it is not stable: an extension that uses it
works with exactly one version of DuckDB.

## Publish it

DuckDB builds and signs [community extensions](https://duckdb.org/community_extensions/) from their
source. Users then need neither `-unsigned` nor Rust:

```sql
INSTALL protium_duckdb FROM community;
LOAD protium_duckdb;
```

This has not been done yet. The steps are:

1. Add a `Makefile` to this folder, as in DuckDB's
   [template for Rust](https://github.com/duckdb/extension-template-rs): their builds start `make`.
2. Describe the extension in a file `extensions/protium_duckdb/description.yml`, and open a pull
   request with it in [their repository](https://github.com/duckdb/community-extensions). DuckDB's
   [documentation](https://duckdb.org/community_extensions/documentation) lists the keys. This
   extension also needs `build_directory: duckdb` under `repo:`, because it is not in the top
   folder, and `excluded_platforms` for Windows and WebAssembly.
3. For every new version, change `version` and `ref` in that file.
