//! `protium` — converts, queries and checks `.protium` files.
//!
//! # Subcommands
//!
//! | Subcommand | Description |
//! |---|---|
//! | `convert` | Convert CSV, JSON, Parquet and Avro to `.protium` and back, and read BER |
//! | `infer-schema` | Write the schema that a file gets by default |
//! | `optimize-schema` | Write a schema with encodings chosen by measuring |
//! | `compare` | Compare zstd, lz4 and snappy on the data of a file |
//! | `slice` | Copy some columns of a `.protium` file into a new one |
//! | `stats` | Show the size, the smallest and the largest value of every column |
//! | `verify` | Read a whole `.protium` file and check it |
//! | `catalog list` | List the schemas in a catalog |
//! | `catalog verify` | Check the schemas in a catalog |
//! | `sql` | Run an SQL query on `.protium` files (needs the feature `datafusion`) |

// Safety-first: deny panicking unwrap/expect/panic in binary code too (the
// library is covered by the same deny in lib.rs). See lib.rs for rationale.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

mod cli;

// ---------------------------------------------------------------------------
// Delimiter helper
// ---------------------------------------------------------------------------

/// Parse a `--delimiter` string into a single ASCII byte.
///
/// Accepts any single ASCII character (e.g. `","`, `";"`, `"|"`).
/// Returns an error for empty strings, multi-character strings, or
/// non-ASCII characters.
fn parse_delimiter(s: &str) -> anyhow::Result<u8> {
    match s.as_bytes() {
        [b] if b.is_ascii() => Ok(*b),
        _ => anyhow::bail!("--delimiter must be a single ASCII character, got {s:?}"),
    }
}

// ---------------------------------------------------------------------------
// Examples for `--help`. In doc comments, clap would join the lines.
// ---------------------------------------------------------------------------

const CONVERT_EXAMPLES: &str = "\
Examples:
  protium convert data.csv -o data.protium
  protium convert data.csv -o data.protium --optimize
  protium convert data.csv -o data.protium --delimiter ';' --null-value -
  protium convert data.txt -o data.protium --from csv
  protium convert data.csv -o data.protium --schema data.schema.json --strict-schema
  protium convert data.protium -o data.parquet
  protium convert cdr.ber -o cdr.protium --asn1 GPRSChargingDataTypes.asn --asn1 modules/";

const OPTIMIZE_SCHEMA_EXAMPLES: &str = "\
Examples:
  protium optimize-schema events.csv --out events.schema.json
  protium optimize-schema day*.csv --out events.schema.json";

const SLICE_EXAMPLES: &str = "\
Examples:
  protium slice events.protium -o subset.protium --columns ts,user_id
  protium slice events.protium -o subset.protium --columns ts --catalog schemas/";

#[cfg(feature = "datafusion")]
const SQL_EXAMPLES: &str = "\
Examples:
  protium sql \"SELECT count(*) FROM events\" events.protium
  protium sql \"SELECT a.id, b.label FROM a JOIN b ON a.id = b.id\" a.protium b.protium
  protium sql \"SELECT * FROM january LIMIT 5\" january=2026-01.protium";

// ---------------------------------------------------------------------------
// CLI definitions
// ---------------------------------------------------------------------------

/// Converts, queries and checks `.protium` files.
#[derive(Parser)]
#[command(
    name    = "protium",
    about   = "Converts, queries and checks .protium files",
    version,
    propagate_version = true,
    // No-args invocation prints help instead of clap's terse error.
    // Inherited by every subcommand below: `protium`, `protium convert`,
    // `protium catalog`, etc. all show their own help when called bare.
    arg_required_else_help = true,
    subcommand_required = true,
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Convert CSV, JSON, Parquet and Avro files to `.protium` and back.
    ///
    /// The extensions of the two files say which formats they have. If they do not, use
    /// `--from` and `--to`. One of the two must be a `.protium` file.
    ///
    /// Files with the extensions .ber and .der have records in the encodings BER and DER of
    /// ASN.1, such as the charging records of mobile networks. They can only be read, and
    /// need the ASN.1 modules that describe them.
    #[command(arg_required_else_help = true, after_long_help = CONVERT_EXAMPLES)]
    Convert(Box<ConvertArgs>),

    /// Write the schema that a file gets by default, as JSON.
    ///
    /// Also reads schemas without data: Avro schemas (.avsc) and ASN.1 modules (.asn, .asn1).
    #[command(arg_required_else_help = true)]
    InferSchema {
        /// Input file (.csv, .json, .ndjson, .parquet, .avro, .avsc, .asn or .asn1)
        input: PathBuf,
        /// The ASN.1 type to convert: a SEQUENCE, SET or CHOICE. Only for .asn / .asn1
        /// inputs. Not needed if the input has only one type that no other type uses.
        #[arg(long = "type", value_name = "NAME")]
        type_name: Option<String>,
        /// More ASN.1 modules that the input refers to: a file, or a directory of
        /// .asn / .asn1 files. Can be given several times.
        #[arg(long = "import", value_name = "PATH")]
        imports: Vec<PathBuf>,
        /// Write the schema to this file instead of standard output
        #[arg(long, value_name = "SCHEMA.json")]
        out: Option<PathBuf>,
        /// The character between the fields of CSV files, such as `;`
        #[arg(long, value_name = "CHAR", default_value = ",")]
        delimiter: String,
        /// A text in CSV inputs that means null, such as `-` or `-999`, so that a column
        /// of numbers stays one. Can be given several times. Replaces the default, which
        /// is NULL, null and NA. The empty text always means null. The schema keeps the
        /// texts, so `convert --schema` needs no option for them.
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        null_value: Vec<String>,
    },

    /// Write a schema with encodings that are chosen by measuring, as JSON.
    ///
    /// Tries several encodings for every column on the first rows, and takes the smallest.
    /// Use the schema with `convert --schema`, for these files and for others of the same
    /// kind.
    ///
    /// With several files, the types fit all values of all of them, and the encodings
    /// are those that make the files smallest together. Notes say which file made a type
    /// wider.
    #[command(arg_required_else_help = true, after_long_help = OPTIMIZE_SCHEMA_EXAMPLES)]
    OptimizeSchema {
        /// Input files (.csv, .json, .ndjson, .parquet or .avro), all in the same format
        #[arg(required = true, value_name = "INPUT")]
        inputs: Vec<PathBuf>,
        /// Write the schema to this file instead of standard output
        #[arg(long, value_name = "SCHEMA.json")]
        out: Option<PathBuf>,
        /// The character between the fields of CSV files, such as `;`
        #[arg(long, value_name = "CHAR", default_value = ",")]
        delimiter: String,
        /// A text in CSV inputs that means null, such as `-` or `-999`, so that a column
        /// of numbers stays one. Can be given several times. Replaces the default, which
        /// is NULL, null and NA. The empty text always means null. The schema keeps the
        /// texts, so `convert --schema` needs no option for them.
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        null_value: Vec<String>,
        /// How many rows to measure, in all files together. 0 means all rows, which takes
        /// longer. The types always fit all rows.
        #[arg(long, value_name = "N", default_value_t = cli::optimize_schema::SAMPLE_ROWS)]
        sample_rows: usize,
        /// The level where zstd is used, 1 to 22. Without this option it is 3, or 7 for
        /// columns that get more than 3 % smaller with it. Higher levels take longer to
        /// write, but not to read.
        #[arg(long, value_name = "LEVEL")]
        zstd_level: Option<i32>,
    },

    /// Compare zstd, lz4 and snappy on the data of a file.
    ///
    /// Chooses the encodings of every column once with each of them, and prints the sizes as
    /// a table in Markdown. Writes no file.
    #[command(arg_required_else_help = true)]
    Compare {
        /// Input file (.csv, .json, .ndjson, .parquet or .avro)
        input: PathBuf,
        /// What to compare, comma-separated
        #[arg(long, default_value = "zstd,lz4,snappy", value_name = "CODEC,...")]
        codecs: String,
        /// The character between the fields of CSV files, such as `;`
        #[arg(long, value_name = "CHAR", default_value = ",")]
        delimiter: String,
    },

    /// Copy some columns of a `.protium` file into a new one.
    ///
    /// Copies the stored bytes as they are, after comparing their checksums. So this is fast,
    /// and the columns keep their encodings, stripes and statistics. The new file has its
    /// schema inside, also if the old one needs a catalog.
    #[command(arg_required_else_help = true, after_long_help = SLICE_EXAMPLES)]
    Slice {
        /// Input `.protium` file
        input: PathBuf,
        /// Output `.protium` file
        #[arg(short = 'o', long, value_name = "OUTPUT")]
        output: PathBuf,
        /// The columns to copy, comma-separated, in the order of the new file
        #[arg(long, value_name = "COL,...", value_delimiter = ',', required = true)]
        columns: Vec<String>,
        /// The directory with the schema of the input, if it was written with `--catalog`
        #[arg(long, value_name = "DIR")]
        catalog: Option<PathBuf>,
    },

    /// Read a whole `.protium` file and check it.
    ///
    /// Compares all checksums and decodes every value.
    #[command(arg_required_else_help = true)]
    Verify {
        /// The `.protium` file to check
        file: PathBuf,
        /// The directory with the schema of the file, if it was written with `--catalog`
        #[arg(long, value_name = "DIR")]
        catalog: Option<PathBuf>,
    },

    /// Show the size, the smallest and the largest value of every column.
    ///
    /// All of this is stored in the file next to the data, so it is fast for large files too.
    #[command(arg_required_else_help = true)]
    Stats {
        /// The `.protium` file
        file: PathBuf,
        /// Show only the sizes
        #[arg(long)]
        no_values: bool,
        /// Print JSON for other programs instead of a table in Markdown
        #[arg(long)]
        json: bool,
        /// The directory with the schema of the file, if it was written with `--catalog`
        #[arg(long, value_name = "DIR")]
        catalog: Option<PathBuf>,
    },

    /// List or check the schemas in a catalog.
    ///
    /// A catalog is a directory with schemas. Files that were written with
    /// `convert --catalog` have only the hash of their schema, and cannot be read without
    /// the catalog.
    #[command(arg_required_else_help = true, subcommand_required = true)]
    Catalog {
        #[command(subcommand)]
        op: CatalogOp,
    },

    /// Run an SQL query on one or more `.protium` files.
    ///
    /// Every file is a table with the name of the file, without folder and extension. For
    /// another name, write `name=path`. The SQL is that of Apache DataFusion. Without
    /// ORDER BY, the rows come in any order.
    ///
    /// Files that were written with `convert --catalog` cannot be queried directly. Copy
    /// their columns with `protium slice` first.
    #[cfg(feature = "datafusion")]
    #[command(arg_required_else_help = true, after_long_help = SQL_EXAMPLES)]
    Sql {
        /// The query, in quotes
        query: String,
        /// The files, as `path` or `name=path`
        #[arg(required = true)]
        files: Vec<String>,
    },
}

// The arguments of `Commands::Convert`. clap shows doc comments, so this is not one.
#[derive(Args)]
struct ConvertArgs {
    /// Input file
    input: PathBuf,
    /// A schema with the types and encodings of the columns, from `infer-schema` or
    /// `optimize-schema`. Only for writing .protium
    ///
    /// If a value does not fit its type in the schema, the column gets a type that
    /// all values fit, and a warning says so. Columns that the schema does not have
    /// are left out, also with a warning.
    #[arg(long, value_name = "SCHEMA.json")]
    schema: Option<PathBuf>,
    /// Treat the schema as a contract: fail if a value does not fit its type, or if
    /// the input has columns that the schema does not have. No output is written then.
    #[arg(long, requires = "schema")]
    strict_schema: bool,
    /// Choose the encodings by measuring them on the first rows of the input,
    /// for smaller files. Same as `optimize-schema` followed by `--schema`,
    /// but measures on one stripe (10,000 to 131,072 rows). To convert many
    /// files of the same kind, run `optimize-schema` once instead.
    /// Also finds columns that repeat together, as if given with `--group`, if that
    /// makes the sample at least 0.5 % smaller.
    /// Only for writing .protium.
    #[arg(long, conflicts_with = "schema")]
    optimize: bool,
    /// Output file
    #[arg(short = 'o', long, value_name = "OUTPUT")]
    output: PathBuf,
    /// Format of the input: csv, json, ndjson, parquet, avro, ber, der or protium.
    /// Without this option, the extension of the file says it
    #[arg(long, value_name = "FMT")]
    from: Option<String>,
    /// Format of the output: csv, json, ndjson, parquet, avro or protium.
    /// Without this option, the extension of the file says it
    #[arg(long, value_name = "FMT")]
    to: Option<String>,
    /// A directory for schemas. The output gets only the hash of its schema, and the schema
    /// goes there. Also needed to read a .protium file that was written with this option
    #[arg(long, value_name = "DIR")]
    catalog: Option<PathBuf>,
    /// Only for writing CSV: fail if a column has lists, maps or unions, instead of writing
    /// them as JSON text. A struct is always written as one column per field.
    #[arg(long)]
    csv_strict: bool,
    /// Split the output into stripes of at most N rows each. The default is 131072.
    /// With 0 all rows are in one stripe, which needs memory for all of them. Only for
    /// writing .protium.
    #[arg(long, value_name = "N")]
    stripe_rows: Option<usize>,
    /// Columns to write Bloom filters for, comma-separated. SQL queries of the
    /// form `WHERE col = x` then skip stripes without the value. Worth it for
    /// columns with many distinct values that are looked up by value, such as
    /// subscriber IDs; costs about 1.2 bytes per distinct value per stripe. Booleans,
    /// decimals and nested types cannot have one. Only for writing .protium.
    #[arg(long, value_name = "COLUMNS", value_delimiter = ',')]
    bloom: Vec<String>,
    /// Columns that repeat together, comma-separated, such as
    /// `operator,frequency,cell_id`. Their distinct combinations are stored once,
    /// with a number per row, in the stripes where that is smaller. Can be given
    /// several times, for other columns. Replaces the groups that `--optimize`
    /// or `--schema` has. Reading one of the columns alone gets a
    /// little slower. Only for writing .protium.
    #[arg(long, value_name = "COLUMNS")]
    group: Vec<String>,
    /// The character between the fields of CSV files, such as `;`, in the input or the output
    #[arg(long, value_name = "CHAR", default_value = ",")]
    delimiter: String,
    /// A text in CSV inputs that means null, such as `-` or `-999`, so that a column
    /// of numbers stays one. Can be given several times. Replaces the default, which
    /// is NULL, null and NA, or the texts that `--schema` has. The empty text always
    /// means null, but not in text columns that are not nullable in the schema.
    #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
    null_value: Vec<String>,
    /// ASN.1 modules that describe a BER input: a file, or a directory of .asn /
    /// .asn1 files. Can be given several times; start with the module that defines
    /// the records.
    #[arg(long, value_name = "PATH")]
    asn1: Vec<PathBuf>,
    /// The ASN.1 type of the records in a BER input. A CHOICE, such as GPRSRecord,
    /// reads files with several kinds of records, into one column. Not needed if
    /// the first module has only one type that no other type uses.
    #[arg(long = "type", value_name = "NAME")]
    type_name: Option<String>,
    /// Leave out records and components of a BER input that the ASN.1 modules do
    /// not define, and print how many. Without this flag they are an error.
    #[arg(long)]
    skip_unknown: bool,
    /// ASN.1 types to keep as bytes, comma-separated. By default the times and
    /// numbers of 3GPP in a BER input, such as TimeStamp, IMSI and MSISDN, become
    /// datetimes and text, and a value that is not valid is an error.
    #[arg(long, value_name = "TYPES", value_delimiter = ',')]
    raw: Vec<String>,
    /// Write a file for every kind of record in a BER input: `-o cdr.protium` gives
    /// `cdr.sGWRecord.protium`, `cdr.pGWRecord.protium` and so on, with a column per component.
    /// Without this flag, all records are in one file with one column. Needs a type
    /// that is a CHOICE.
    #[arg(long, conflicts_with = "schema")]
    split: bool,
}

/// What can be done with a catalog.
#[derive(Subcommand)]
enum CatalogOp {
    /// Print the hashes of the schemas in a catalog, one per line.
    ///
    /// They are sorted. The schema with the hash `<hash>` is in the file `<hash>.json`.
    #[command(arg_required_else_help = true)]
    List {
        /// The directory with the schemas
        dir: PathBuf,
    },
    /// Check that no schema in a catalog was changed.
    ///
    /// Compares the hash of every schema with the name of its file.
    #[command(arg_required_else_help = true)]
    Verify {
        /// The directory with the schemas
        dir: PathBuf,
    },
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Commands::Convert(args) => parse_delimiter(&args.delimiter).and_then(|delim| {
            cli::convert::run(cli::convert::ConvertOptions {
                input: &args.input,
                schema_path: args.schema.as_deref(),
                strict_schema: args.strict_schema,
                optimize: args.optimize,
                output: &args.output,
                from_flag: args.from.as_deref(),
                to_flag: args.to.as_deref(),
                catalog_dir: args.catalog.as_deref(),
                csv_strict: args.csv_strict,
                stripe_rows: args.stripe_rows,
                bloom: &args.bloom,
                groups: &args
                    .group
                    .iter()
                    .map(|names| names.split(',').map(str::to_owned).collect())
                    .collect::<Vec<_>>(),
                delimiter: delim,
                null_values: &args.null_value,
                asn1: &args.asn1,
                type_name: args.type_name.as_deref(),
                skip_unknown: args.skip_unknown,
                raw: &args.raw,
                split: args.split,
            })
        }),
        Commands::InferSchema {
            input,
            type_name,
            imports,
            out,
            delimiter,
            null_value,
        } => parse_delimiter(&delimiter).and_then(|delim| {
            cli::infer_schema::run(
                &input,
                type_name.as_deref(),
                &imports,
                out.as_deref(),
                delim,
                &null_value,
            )
        }),
        Commands::OptimizeSchema {
            inputs,
            out,
            delimiter,
            null_value,
            sample_rows,
            zstd_level,
        } => parse_delimiter(&delimiter).and_then(|delim| {
            let opts = cli::loader::LoadOptions {
                delimiter: delim,
                null_values: &null_value,
                ber: None,
            };
            cli::optimize_schema::run(&inputs, out.as_deref(), &opts, sample_rows, zstd_level)
        }),
        Commands::Compare {
            input,
            codecs,
            delimiter,
        } => {
            let codec_list: Vec<String> = codecs.split(',').map(|s| s.trim().to_string()).collect();
            parse_delimiter(&delimiter)
                .and_then(|delim| cli::compare::run(&input, &codec_list, delim))
        }
        Commands::Slice {
            input,
            output,
            columns,
            catalog,
        } => cli::slice::run(&input, &output, &columns, catalog.as_deref()),
        Commands::Verify { file, catalog } => cli::verify::run(&file, catalog.as_deref()),
        Commands::Stats {
            file,
            no_values,
            json,
            catalog,
        } => cli::stats::run(&file, no_values, json, catalog.as_deref()),
        Commands::Catalog { op } => match op {
            CatalogOp::List { dir } => cli::catalog::run_list(&dir),
            CatalogOp::Verify { dir } => cli::catalog::run_verify(&dir),
        },
        #[cfg(feature = "datafusion")]
        Commands::Sql { query, files } => cli::sql::run(&query, &files),
    };

    if let Err(e) = result {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
