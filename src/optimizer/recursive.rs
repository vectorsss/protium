//! Recursive nested-type optimizer.
//!
//! The core function [`optimize_type`] walks any `LogicalType`/`LogicalColumn`
//! pair and returns:
//! - An updated `LogicalType` with `FieldSpec::encodings` filled in for nested
//!   `Struct` nodes (which carry their field encodings inside the type itself).
//! - A flat `Vec<Vec<CoderSpec>>` of encoding vectors matching the type's
//!   [`LogicalType::expected_encodings_len()`].
//!
//! [`optimize_column`] wraps this into a full [`ColumnSpec`].

use std::hash::Hash;

use foldhash::HashSet;

use crate::{
    CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DateUnit, FieldSpec, LogicalColumn,
    LogicalType, ProtiumError,
};

type Result<T> = std::result::Result<T, ProtiumError>;

use super::measure_encoding;
use super::picker::pick_best_leaf;
use crate::core::pages::{PAGE_ROWS, count_pages, element_ends, page_ends};
use crate::core::schema::{lengths, lengths_and_data};

/// Upper bound on the number of distinct values for which a column is still a
/// dictionary candidate. The actual limit is `min(row_count / 2, MAX)`: a
/// column whose values are at least half-unique cannot benefit from dictionary
/// encoding (the index column alone would cost ~as much as the data), and the
/// 65 536 ceiling keeps the cardinality probe cheap on high-cardinality data —
/// [`few_distinct`] stops the moment the limit is exceeded.
const DICT_CARDINALITY_MAX: usize = 65_536;

/// Columns shorter than this are skipped entirely: per-column framing overhead
/// dominates and dictionary encoding cannot pay for the extra index leaf.
const DICT_MIN_ROWS: usize = 64;

/// Pick the encodings of a value of type `lt`, with `lc` as sample data.
///
/// Returns:
/// - The (possibly updated) `LogicalType`.  For `Struct`, the returned type
///   has all `FieldSpec::encodings` populated.  For other container types, the
///   returned type has an updated inner `LogicalType` if it contained a `Struct`.
/// - The flat list of encoding vectors (`Vec<Vec<CoderSpec>>`) matching
///   `lt.expected_encodings_len()`.
///
/// `dict_allowed` is `false` in positions where a `Dictionary<T>` leaf would be
/// structurally illegal — notably **Map keys**, which the writer requires to be
/// `Primitive`/`Utf8`/`Binary`. The flag is reset to `true` whenever recursion
/// descends into a position that *can* hold a dictionary (struct fields, list /
/// map values, nullable / union inner).
///
/// `ends` says after how many values the pages end. Encodings are measured on the same
/// pages as in a file: some of them depend on where a page starts.
fn optimize_type(
    lt: LogicalType,
    lc: LogicalColumn,
    ends: &[usize],
    terminal: &CoderSpec,
    registry: &CoderRegistry,
    context: &str,
    dict_allowed: bool,
) -> Result<(LogicalType, Vec<Vec<CoderSpec>>)> {
    match (lt, lc) {
        // ----------------------------------------------------------------
        // Primitive leaf
        // ----------------------------------------------------------------
        (LogicalType::Primitive { data_type }, LogicalColumn::Primitive(cd)) => {
            // Plain variant (always valid).
            let plain_lt = LogicalType::Primitive { data_type };
            let plain_coders =
                pick_best_leaf("values", cd.clone(), ends, terminal, registry, context)?;
            let plain = (plain_lt, vec![plain_coders]);

            if dict_allowed && is_dict_candidate(&cd) {
                let dict_col = LogicalColumn::dict_encode_primitive(cd.clone())?;
                let col = LogicalColumn::Primitive(cd);
                return pick_dictionary_if_smaller(
                    plain, col, dict_col, ends, terminal, registry, context,
                );
            }
            Ok(plain)
        }

        // ----------------------------------------------------------------
        // Utf8
        // ----------------------------------------------------------------
        (LogicalType::Utf8, LogicalColumn::Utf8(strings)) => {
            let [lengths, bytes] = lengths_and_data(strings.clone());
            let [len_enc, data_enc] =
                optimize_text(lengths, bytes, ends, terminal, registry, context)?;
            let plain = (LogicalType::Utf8, vec![len_enc, data_enc]);

            if dict_allowed && few_distinct(strings.iter(), strings.len()) {
                let dict_col = LogicalColumn::dict_encode_utf8(&strings)?;
                let col = LogicalColumn::Utf8(strings);
                return pick_dictionary_if_smaller(
                    plain, col, dict_col, ends, terminal, registry, context,
                );
            }
            Ok(plain)
        }

        // ----------------------------------------------------------------
        // Binary
        // ----------------------------------------------------------------
        (LogicalType::Binary, LogicalColumn::Binary(blobs)) => {
            let [lengths, bytes] = lengths_and_data(blobs);
            let [len_enc, data_enc] =
                optimize_text(lengths, bytes, ends, terminal, registry, context)?;
            Ok((LogicalType::Binary, vec![len_enc, data_enc]))
        }

        // ----------------------------------------------------------------
        // recursive Struct — encodings live in FieldSpec, not in ColumnSpec::encodings
        // ----------------------------------------------------------------
        (
            LogicalType::Struct {
                fields: spec_fields,
            },
            LogicalColumn::Struct { fields: col_fields },
        ) => {
            if spec_fields.len() != col_fields.len() {
                return Err(ProtiumError::Schema {
                    column: context.into(),
                    reason: format!(
                        "Struct: schema has {} fields, data has {} fields",
                        spec_fields.len(),
                        col_fields.len()
                    ),
                });
            }
            let mut new_fields = Vec::with_capacity(spec_fields.len());
            for (spec_f, (col_name, col_lc)) in spec_fields.into_iter().zip(col_fields) {
                if spec_f.name != col_name {
                    return Err(ProtiumError::Schema {
                        column: context.into(),
                        reason: format!(
                            "Struct field name mismatch: schema='{}', data='{}'",
                            spec_f.name, col_name
                        ),
                    });
                }
                let field_ctx = format!("{context}.{}", spec_f.name);
                let (updated_lt, encodings) = optimize_type(
                    spec_f.logical_type,
                    col_lc,
                    ends,
                    terminal,
                    registry,
                    &field_ctx,
                    true,
                )?;
                new_fields.push(FieldSpec::new(spec_f.name, updated_lt, encodings));
            }
            Ok((LogicalType::Struct { fields: new_fields }, vec![]))
        }

        // ----------------------------------------------------------------
        // recursive List
        // ----------------------------------------------------------------
        (LogicalType::List { inner }, LogicalColumn::List { offsets, values }) => {
            let lengths = lengths(&offsets);
            let inner_ends = element_ends(&lengths, ends, |n| n as usize);
            let lengths = ColumnData::U32(lengths);
            let len_enc = pick_best_leaf("lengths", lengths, ends, terminal, registry, context)?;
            let inner_ctx = format!("{context}[item]");
            let (updated_inner, inner_encs) = optimize_type(
                *inner,
                *values,
                &inner_ends,
                terminal,
                registry,
                &inner_ctx,
                true,
            )?;
            let mut encodings = vec![len_enc];
            encodings.extend(inner_encs);
            Ok((
                LogicalType::List {
                    inner: Box::new(updated_inner),
                },
                encodings,
            ))
        }

        // ----------------------------------------------------------------
        // recursive Map
        // ----------------------------------------------------------------
        (
            LogicalType::Map { key, value },
            LogicalColumn::Map {
                offsets,
                keys,
                values,
            },
        ) => {
            let lengths = lengths(&offsets);
            let inner_ends = element_ends(&lengths, ends, |n| n as usize);
            let lengths = ColumnData::U32(lengths);
            let len_enc = pick_best_leaf("lengths", lengths, ends, terminal, registry, context)?;
            let key_ctx = format!("{context}[key]");
            let val_ctx = format!("{context}[value]");
            // Map keys must remain Primitive/Utf8/Binary — never promote to Dictionary.
            let (updated_key, key_encs) = optimize_type(
                *key,
                *keys,
                &inner_ends,
                terminal,
                registry,
                &key_ctx,
                false,
            )?;
            let (updated_value, val_encs) = optimize_type(
                *value,
                *values,
                &inner_ends,
                terminal,
                registry,
                &val_ctx,
                true,
            )?;
            let mut encodings = vec![len_enc];
            encodings.extend(key_encs);
            encodings.extend(val_encs);
            Ok((
                LogicalType::Map {
                    key: Box::new(updated_key),
                    value: Box::new(updated_value),
                },
                encodings,
            ))
        }

        // ----------------------------------------------------------------
        // recursive Nullable
        // ----------------------------------------------------------------
        (LogicalType::Nullable { inner }, LogicalColumn::Nullable { present, value }) => {
            let inner_ends = element_ends(&present, ends, usize::from);
            let present = ColumnData::U8(present_to_bytes(&present));
            let pres_enc = pick_best_leaf("present", present, ends, terminal, registry, context)?;
            let inner_ctx = format!("{context}[nullable]");
            let (updated_inner, inner_encs) = optimize_type(
                *inner,
                *value,
                &inner_ends,
                terminal,
                registry,
                &inner_ctx,
                true,
            )?;
            let mut encodings = vec![pres_enc];
            encodings.extend(inner_encs);
            Ok((
                LogicalType::Nullable {
                    inner: Box::new(updated_inner),
                },
                encodings,
            ))
        }

        // ----------------------------------------------------------------
        // recursive Union
        // ----------------------------------------------------------------
        (
            LogicalType::Union {
                variants: spec_variants,
            },
            LogicalColumn::Union {
                tags,
                variants: col_variants,
            },
        ) => {
            if spec_variants.len() != col_variants.len() {
                return Err(ProtiumError::Schema {
                    column: context.into(),
                    reason: format!(
                        "Union: schema has {} variants, data has {} variants",
                        spec_variants.len(),
                        col_variants.len()
                    ),
                });
            }
            let variant_ends =
                |i: usize| element_ends(&tags, ends, |tag| usize::from(usize::from(tag) == i));
            let variant_ends: Vec<_> = (0..spec_variants.len()).map(variant_ends).collect();
            let tags = ColumnData::U8(tags);
            let tag_enc = pick_best_leaf("tag", tags, ends, terminal, registry, context)?;
            let mut encodings = vec![tag_enc];
            let mut new_variants = Vec::with_capacity(spec_variants.len());
            let variants = spec_variants.into_iter().zip(col_variants);
            for (((v_name, v_lt), (col_v_name, col_v_lc)), ends) in variants.zip(&variant_ends) {
                if v_name != col_v_name {
                    return Err(ProtiumError::Schema {
                        column: context.into(),
                        reason: format!(
                            "Union variant name mismatch: schema='{v_name}', data='{col_v_name}'"
                        ),
                    });
                }
                let v_ctx = format!("{context}[union:{v_name}]");
                let (updated_v_lt, v_encs) =
                    optimize_type(v_lt, col_v_lc, ends, terminal, registry, &v_ctx, true)?;
                encodings.extend(v_encs);
                new_variants.push((v_name, updated_v_lt));
            }
            Ok((
                LogicalType::Union {
                    variants: new_variants,
                },
                encodings,
            ))
        }

        // ----------------------------------------------------------------
        // Bool → single U8 leaf (1 = true).
        // ----------------------------------------------------------------
        (LogicalType::Bool, LogicalColumn::Bool(values)) => {
            let enc = pick_best_leaf(
                "bool",
                ColumnData::U8(present_to_bytes(&values)),
                ends,
                terminal,
                registry,
                context,
            )?;
            Ok((LogicalType::Bool, vec![enc]))
        }

        // ----------------------------------------------------------------
        // Decimal128 → two I64 leaves (high = (v >> 64) as i64, low = v as i64)
        // This split exactly mirrors the writer's decompose path in schema.rs.
        // ----------------------------------------------------------------
        (LogicalType::Decimal128 { precision, scale }, LogicalColumn::Decimal128 { values }) => {
            let highs: Vec<i64> = values.iter().map(|&v| (v >> 64) as i64).collect();
            let lows: Vec<i64> = values.iter().map(|&v| v as i64).collect();
            let high_enc = pick_best_leaf(
                "high",
                ColumnData::I64(highs),
                ends,
                terminal,
                registry,
                context,
            )?;
            let low_enc = pick_best_leaf(
                "low",
                ColumnData::I64(lows),
                ends,
                terminal,
                registry,
                context,
            )?;
            Ok((
                LogicalType::Decimal128 { precision, scale },
                vec![high_enc, low_enc],
            ))
        }

        // ----------------------------------------------------------------
        // Date32 → single I32 leaf (days since epoch).
        // ----------------------------------------------------------------
        (
            LogicalType::Date {
                unit: DateUnit::Days,
            },
            LogicalColumn::Date32 { values },
        ) => {
            let enc = pick_best_leaf(
                "values",
                ColumnData::I32(values),
                ends,
                terminal,
                registry,
                context,
            )?;
            Ok((
                LogicalType::Date {
                    unit: DateUnit::Days,
                },
                vec![enc],
            ))
        }

        // ----------------------------------------------------------------
        // Date64 → single I64 leaf (milliseconds since epoch).
        // ----------------------------------------------------------------
        (
            LogicalType::Date {
                unit: DateUnit::Millis,
            },
            LogicalColumn::Date64 { values },
        ) => {
            let enc = pick_best_leaf(
                "values",
                ColumnData::I64(values),
                ends,
                terminal,
                registry,
                context,
            )?;
            Ok((
                LogicalType::Date {
                    unit: DateUnit::Millis,
                },
                vec![enc],
            ))
        }

        // ----------------------------------------------------------------
        // Datetime → single I64 leaf (unit and timezone are schema metadata).
        // ----------------------------------------------------------------
        (LogicalType::Datetime { unit, timezone }, LogicalColumn::Datetime { values }) => {
            let enc = pick_best_leaf(
                "values",
                ColumnData::I64(values),
                ends,
                terminal,
                registry,
                context,
            )?;
            Ok((LogicalType::Datetime { unit, timezone }, vec![enc]))
        }

        // ----------------------------------------------------------------
        // Types whose leaves are optimized one by one.
        // ----------------------------------------------------------------
        (
            lt @ (LogicalType::Time { .. }
            | LogicalType::Duration { .. }
            | LogicalType::Decimal256 { .. }
            | LogicalType::Uuid),
            col,
        ) => {
            let bytes: Vec<usize> = ends.iter().map(|end| end * 16).collect();
            let ends = match lt {
                LogicalType::Uuid => &bytes,
                _ => ends,
            };
            let encodings = lt
                .physical_fields()
                .iter()
                .zip(col.decompose(&lt)?)
                .map(|(field, leaf)| {
                    pick_best_leaf(&field.role, leaf, ends, terminal, registry, context)
                })
                .collect::<Result<_>>()?;
            Ok((lt, encodings))
        }

        // ----------------------------------------------------------------
        // Dictionary{inner} — recursive dictionary encoding
        // ----------------------------------------------------------------
        (
            LogicalType::Dictionary { inner },
            LogicalColumn::Dictionary {
                dictionary,
                indices,
            },
        ) => {
            // Optimize inner type for the dictionary column. dict_allowed = false:
            // the dictionary values are already unique by construction, so nesting
            // a second Dictionary inside them is never a win and the inner leaf
            // (Utf8 / Primitive) must stay plain.
            let inner_ctx = format!("{context}[dict]");
            // The pages share the dictionary.
            let whole = [dictionary.row_count()];
            let (updated_inner, inner_encs) = optimize_type(
                *inner,
                *dictionary,
                &whole,
                terminal,
                registry,
                &inner_ctx,
                false,
            )?;
            // Optimize the indices leaf.
            let idx_enc = pick_best_leaf(
                "indices",
                ColumnData::U32(indices),
                ends,
                terminal,
                registry,
                context,
            )?;
            let mut encodings = inner_encs;
            encodings.push(idx_enc);
            Ok((
                LogicalType::Dictionary {
                    inner: Box::new(updated_inner),
                },
                encodings,
            ))
        }

        // ----------------------------------------------------------------
        // Type/data mismatch
        // ----------------------------------------------------------------
        (lt, _lc) => Err(ProtiumError::Schema {
            column: context.into(),
            reason: format!(
                "LogicalType/LogicalColumn mismatch: type={lt:?}, data variant is incompatible"
            ),
        }),
    }
}

/// The encodings of the lengths and the bytes of texts or byte strings.
fn optimize_text(
    lengths: ColumnData,
    bytes: ColumnData,
    ends: &[usize],
    terminal: &CoderSpec,
    registry: &CoderRegistry,
    context: &str,
) -> Result<[Vec<CoderSpec>; 2]> {
    let byte_ends = match &lengths {
        ColumnData::U32(lengths) => element_ends(lengths, ends, |n| n as usize),
        _ => vec![bytes.len()],
    };
    Ok([
        pick_best_leaf("lengths", lengths, ends, terminal, registry, context)?,
        pick_best_leaf("data", bytes, &byte_ends, terminal, registry, context)?,
    ])
}

/// Entry point: optimize a single top-level column.
///
/// `lt` is the structural skeleton; `lc` is the sample data.  Returns a
/// `ColumnSpec` with all encoding vectors chosen for minimal compressed size.
pub fn optimize_column(
    name: &str,
    lt: LogicalType,
    lc: LogicalColumn,
    terminal: &CoderSpec,
    registry: &CoderRegistry,
) -> Result<ColumnSpec> {
    let pages = count_pages(&lc, &lt, PAGE_ROWS).max(1);
    let ends = page_ends(lc.row_count(), pages, PAGE_ROWS);
    let (updated_lt, encodings) = optimize_type(lt, lc, &ends, terminal, registry, name, true)?;
    Ok(ColumnSpec::new(name, updated_lt, encodings))
}

// ---------------------------------------------------------------------------
// Dictionary-promotion helpers
// ---------------------------------------------------------------------------

/// The distinct-count limit for a column of `row_count` rows, or `0` if the
/// column is too small to be a dictionary candidate at all.
///
/// A column only benefits from dict encoding when its values repeat heavily, so
/// we cap the distinct count at `row_count / 2` (above that the index leaf costs
/// roughly as much as the data) and at [`DICT_CARDINALITY_MAX`] (keeps the probe
/// cheap). Columns under [`DICT_MIN_ROWS`] are excluded.
fn dict_limit(row_count: usize) -> usize {
    if row_count < DICT_MIN_ROWS {
        return 0;
    }
    (row_count / 2).min(DICT_CARDINALITY_MAX)
}

/// Whether a column of `row_count` rows has few enough distinct values for a
/// dictionary to be worth measuring.
fn few_distinct<T: Eq + Hash>(values: impl Iterator<Item = T>, row_count: usize) -> bool {
    let limit = dict_limit(row_count);
    let mut seen = HashSet::default();
    limit > 0
        && values.into_iter().all(|v| {
            seen.insert(v);
            seen.len() <= limit
        })
}

/// Whether to measure a dictionary for `cd`. Floats count by their bits, the way
/// [`LogicalColumn::dict_encode_primitive`] tells them apart.
fn is_dict_candidate(cd: &ColumnData) -> bool {
    let rows = cd.len();
    match cd {
        ColumnData::I8(v) => few_distinct(v.iter(), rows),
        ColumnData::I16(v) => few_distinct(v.iter(), rows),
        ColumnData::I32(v) => few_distinct(v.iter(), rows),
        ColumnData::I64(v) => few_distinct(v.iter(), rows),
        ColumnData::U8(v) => few_distinct(v.iter(), rows),
        ColumnData::U16(v) => few_distinct(v.iter(), rows),
        ColumnData::U32(v) => few_distinct(v.iter(), rows),
        ColumnData::U64(v) => few_distinct(v.iter(), rows),
        ColumnData::F16(v) => few_distinct(v.iter().map(|x| x.to_bits()), rows),
        ColumnData::F32(v) => few_distinct(v.iter().map(|x| x.to_bits()), rows),
        ColumnData::F64(v) => few_distinct(v.iter().map(|x| x.to_bits()), rows),
        ColumnData::Bytes(_) => false,
    }
}

/// Optimize `dict_col`, the dictionary form of `col`, and return it if it takes
/// fewer bytes than `plain`. On a tie the plain form wins, because it is cheaper to
/// read.
fn pick_dictionary_if_smaller(
    plain: (LogicalType, Vec<Vec<CoderSpec>>),
    col: LogicalColumn,
    dict_col: LogicalColumn,
    ends: &[usize],
    terminal: &CoderSpec,
    registry: &CoderRegistry,
    context: &str,
) -> Result<(LogicalType, Vec<Vec<CoderSpec>>)> {
    let dict_lt = LogicalType::Dictionary {
        inner: Box::new(plain.0.clone()),
    };
    let dict_ctx = format!("{context}[dict-candidate]");
    let dict = optimize_type(
        dict_lt,
        dict_col.clone(),
        ends,
        terminal,
        registry,
        &dict_ctx,
        true,
    )?;
    let size = |(lt, encodings): &(LogicalType, Vec<Vec<CoderSpec>>), col| {
        let spec = ColumnSpec::new(context, lt.clone(), encodings.clone());
        measure_encoding(&spec, col, registry)
    };
    if size(&dict, dict_col)? < size(&plain, col)? {
        Ok(dict)
    } else {
        Ok(plain)
    }
}

// ---------------------------------------------------------------------------
// Internal helpers (mirrors schema.rs private helpers)
// ---------------------------------------------------------------------------

/// Convert a `&[bool]` present bitmap to a `Vec<u8>` (1 = present, 0 = null).
pub(crate) fn present_to_bytes(present: &[bool]) -> Vec<u8> {
    present.iter().map(|&p| if p { 1u8 } else { 0u8 }).collect()
}
