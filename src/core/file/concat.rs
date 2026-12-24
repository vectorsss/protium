//! Joining the pieces of a column that are in different stripes.

use crate::core::coder::{ColumnData, DataType};
use crate::core::error::{ProtiumError, Result};
use crate::core::schema::{LogicalColumn, LogicalType};

pub(super) fn concat_logical_columns(
    pieces: Vec<LogicalColumn>,
    lt: &LogicalType,
) -> Result<LogicalColumn> {
    use LogicalColumn as LC;
    match lt {
        LogicalType::Primitive { .. } => {
            let mut out: Option<ColumnData> = None;
            for p in pieces {
                let LC::Primitive(d) = p else {
                    return Err(schema_err("concat: expected Primitive pieces"));
                };
                out = Some(match out {
                    None => d,
                    Some(acc) => concat_column_data(acc, d)?,
                });
            }
            out.map(LC::Primitive)
                .ok_or_else(|| schema_err("concat: no pieces provided for Primitive"))
        }
        LogicalType::Utf8 => {
            let mut all: Vec<String> = Vec::new();
            for p in pieces {
                let LC::Utf8(v) = p else {
                    return Err(schema_err("concat: expected Utf8 pieces"));
                };
                all.extend(v);
            }
            Ok(LC::Utf8(all))
        }
        LogicalType::Binary => {
            let mut all: Vec<Vec<u8>> = Vec::new();
            for p in pieces {
                let LC::Binary(v) = p else {
                    return Err(schema_err("concat: expected Binary pieces"));
                };
                all.extend(v);
            }
            Ok(LC::Binary(all))
        }
        LogicalType::Dictionary { inner } => {
            // Put the stripes' dictionaries one after another and shift each
            // stripe's indices to match.
            let mut dictionaries = Vec::with_capacity(pieces.len());
            let mut indices: Vec<u32> = Vec::new();
            let mut base: u32 = 0;
            for piece in pieces {
                let LC::Dictionary {
                    dictionary,
                    indices: piece_indices,
                } = piece
                else {
                    return Err(schema_err("concat: expected Dictionary pieces"));
                };
                let next = u32::try_from(dictionary.row_count())
                    .ok()
                    .and_then(|len| base.checked_add(len))
                    .ok_or_else(|| schema_err("concat: merged dictionary exceeds u32 indices"))?;
                indices.extend(piece_indices.iter().map(|i| base + i));
                dictionaries.push(*dictionary);
                base = next;
            }
            let all = concat_logical_columns(dictionaries, inner)?;

            // Values that several stripes share are now repeated. Encoding the
            // joined dictionary finds them, for the types that support it.
            let encoded = match all {
                LC::Utf8(values) => LC::dict_encode_utf8(values),
                LC::Primitive(values) if values.data_type() != DataType::Bytes => {
                    LC::dict_encode_primitive(values)?
                }
                other => {
                    return Ok(LC::Dictionary {
                        dictionary: Box::new(other),
                        indices,
                    });
                }
            };
            let LC::Dictionary {
                dictionary,
                indices: merged,
            } = encoded
            else {
                return Err(schema_err("concat: expected a Dictionary encoding"));
            };
            for i in &mut indices {
                *i = merged[*i as usize];
            }
            Ok(LC::Dictionary {
                dictionary,
                indices,
            })
        }
        LogicalType::List { inner } => {
            // Concat outer offsets (rebasing each stripe), then concat inner values.
            let mut acc_offsets: Vec<u32> = vec![0];
            let mut value_pieces: Vec<LogicalColumn> = Vec::new();
            for piece in pieces {
                let LC::List { offsets, values } = piece else {
                    return Err(schema_err("concat: expected List pieces"));
                };
                // acc_offsets always has at least one element (initialized with vec![0]).
                let Some(&base) = acc_offsets.last() else {
                    return Err(schema_err("concat: acc_offsets unexpectedly empty"));
                };
                for &o in &offsets[1..] {
                    acc_offsets.push(base + o);
                }
                value_pieces.push(*values);
            }
            let concatenated_values = concat_logical_columns(value_pieces, inner)?;
            Ok(LC::List {
                offsets: acc_offsets,
                values: Box::new(concatenated_values),
            })
        }
        LogicalType::Union {
            variants: spec_variants,
        } => {
            // Concat tags; concat each variant's compacted data independently.
            let n = spec_variants.len();
            let mut acc_tags: Vec<u8> = Vec::new();
            let mut var_pieces: Vec<Vec<LogicalColumn>> = (0..n).map(|_| Vec::new()).collect();
            for piece in pieces {
                let LC::Union { tags, variants } = piece else {
                    return Err(schema_err("concat: expected Union pieces"));
                };
                acc_tags.extend(tags);
                for (i, (_, v_col)) in variants.into_iter().enumerate() {
                    var_pieces[i].push(v_col);
                }
            }
            let mut result_variants = Vec::with_capacity(n);
            for ((v_name, v_lt), pieces) in spec_variants.iter().zip(var_pieces) {
                let concat = concat_logical_columns(pieces, v_lt)?;
                result_variants.push((v_name.clone(), concat));
            }
            Ok(LC::Union {
                tags: acc_tags,
                variants: result_variants,
            })
        }
        LogicalType::Nullable { inner } => {
            // Concat present bitmaps; concat compacted inner values independently.
            let mut acc_present: Vec<bool> = Vec::new();
            let mut value_pieces: Vec<LogicalColumn> = Vec::new();
            for piece in pieces {
                let LC::Nullable { present, value } = piece else {
                    return Err(schema_err("concat: expected Nullable pieces"));
                };
                acc_present.extend(present);
                value_pieces.push(*value);
            }
            let concat_value = concat_logical_columns(value_pieces, inner)?;
            Ok(LC::Nullable {
                present: acc_present,
                value: Box::new(concat_value),
            })
        }
        LogicalType::Map { key, value } => {
            // Concat offsets (rebasing), then concat keys and values independently.
            let mut acc_offsets: Vec<u32> = vec![0];
            let mut key_pieces: Vec<LogicalColumn> = Vec::new();
            let mut value_pieces: Vec<LogicalColumn> = Vec::new();
            for piece in pieces {
                let LC::Map {
                    offsets,
                    keys,
                    values,
                } = piece
                else {
                    return Err(schema_err("concat: expected Map pieces"));
                };
                // acc_offsets always has at least one element (initialized with vec![0]).
                let Some(&base) = acc_offsets.last() else {
                    return Err(schema_err("concat: acc_offsets unexpectedly empty"));
                };
                for &o in &offsets[1..] {
                    acc_offsets.push(base + o);
                }
                key_pieces.push(*keys);
                value_pieces.push(*values);
            }
            let concat_keys = concat_logical_columns(key_pieces, key)?;
            let concat_values = concat_logical_columns(value_pieces, value)?;
            Ok(LC::Map {
                offsets: acc_offsets,
                keys: Box::new(concat_keys),
                values: Box::new(concat_values),
            })
        }
        LogicalType::Struct {
            fields: spec_fields,
        } => {
            // Collect pieces per field, then concatenate each field independently.
            let n_fields = spec_fields.len();
            let mut per_field: Vec<Vec<LogicalColumn>> =
                (0..n_fields).map(|_| Vec::new()).collect();
            for piece in pieces {
                let LC::Struct {
                    fields: piece_fields,
                } = piece
                else {
                    return Err(schema_err("concat: expected Struct pieces"));
                };
                if piece_fields.len() != n_fields {
                    return Err(schema_err(
                        "concat: Struct field count mismatch across stripes",
                    ));
                }
                for (i, (_, field_col)) in piece_fields.into_iter().enumerate() {
                    per_field[i].push(field_col);
                }
            }
            let mut result_fields = Vec::with_capacity(n_fields);
            for (spec_field, field_pieces) in spec_fields.iter().zip(per_field) {
                let concatenated = concat_logical_columns(field_pieces, &spec_field.logical_type)?;
                result_fields.push((spec_field.name.clone(), concatenated));
            }
            Ok(LC::Struct {
                fields: result_fields,
            })
        }

        // Semantic types: simple Vec concatenation.
        LogicalType::Bool => {
            let mut all: Vec<bool> = Vec::new();
            for p in pieces {
                let LC::Bool(values) = p else {
                    return Err(schema_err("concat: expected Bool pieces"));
                };
                all.extend(values);
            }
            Ok(LC::Bool(all))
        }
        LogicalType::Decimal128 { .. } => {
            let mut all: Vec<i128> = Vec::new();
            for p in pieces {
                let LC::Decimal128 { values } = p else {
                    return Err(schema_err("concat: expected Decimal128 pieces"));
                };
                all.extend(values);
            }
            Ok(LC::Decimal128 { values: all })
        }
        LogicalType::Date {
            unit: crate::core::schema::DateUnit::Days,
        } => {
            let mut all: Vec<i32> = Vec::new();
            for p in pieces {
                let LC::Date32 { values } = p else {
                    return Err(schema_err("concat: expected Date32 pieces"));
                };
                all.extend(values);
            }
            Ok(LC::Date32 { values: all })
        }
        LogicalType::Date {
            unit: crate::core::schema::DateUnit::Millis,
        } => {
            let mut all: Vec<i64> = Vec::new();
            for p in pieces {
                let LC::Date64 { values } = p else {
                    return Err(schema_err("concat: expected Date64 pieces"));
                };
                all.extend(values);
            }
            Ok(LC::Date64 { values: all })
        }
        LogicalType::Datetime { .. } => {
            let mut all: Vec<i64> = Vec::new();
            for p in pieces {
                let LC::Datetime { values } = p else {
                    return Err(schema_err("concat: expected Datetime pieces"));
                };
                all.extend(values);
            }
            Ok(LC::Datetime { values: all })
        }
        LogicalType::Time { .. } => {
            let mut all: Vec<i64> = Vec::new();
            for p in pieces {
                let LC::Time { values } = p else {
                    return Err(schema_err("concat: expected Time pieces"));
                };
                all.extend(values);
            }
            Ok(LC::Time { values: all })
        }
        LogicalType::Duration { .. } => {
            let mut all: Vec<i64> = Vec::new();
            for p in pieces {
                let LC::Duration { values } = p else {
                    return Err(schema_err("concat: expected Duration pieces"));
                };
                all.extend(values);
            }
            Ok(LC::Duration { values: all })
        }
        LogicalType::Decimal256 { .. } => {
            let mut all = Vec::new();
            for p in pieces {
                let LC::Decimal256 { values } = p else {
                    return Err(schema_err("concat: expected Decimal256 pieces"));
                };
                all.extend(values);
            }
            Ok(LC::Decimal256 { values: all })
        }
        LogicalType::Uuid => {
            let mut all = Vec::new();
            for p in pieces {
                let LC::Uuid(values) = p else {
                    return Err(schema_err("concat: expected Uuid pieces"));
                };
                all.extend(values);
            }
            Ok(LC::Uuid(all))
        }
    }
}

fn schema_err(msg: &str) -> ProtiumError {
    ProtiumError::Schema {
        column: "<concat>".into(),
        reason: msg.into(),
    }
}

fn concat_column_data(a: ColumnData, b: ColumnData) -> Result<ColumnData> {
    if a.data_type() != b.data_type() {
        return Err(schema_err(&format!(
            "concat: type mismatch {:?} vs {:?}",
            a.data_type(),
            b.data_type()
        )));
    }
    Ok(match (a, b) {
        (ColumnData::I8(mut x), ColumnData::I8(y)) => {
            x.extend(y);
            ColumnData::I8(x)
        }
        (ColumnData::I16(mut x), ColumnData::I16(y)) => {
            x.extend(y);
            ColumnData::I16(x)
        }
        (ColumnData::I32(mut x), ColumnData::I32(y)) => {
            x.extend(y);
            ColumnData::I32(x)
        }
        (ColumnData::I64(mut x), ColumnData::I64(y)) => {
            x.extend(y);
            ColumnData::I64(x)
        }
        (ColumnData::U8(mut x), ColumnData::U8(y)) => {
            x.extend(y);
            ColumnData::U8(x)
        }
        (ColumnData::U16(mut x), ColumnData::U16(y)) => {
            x.extend(y);
            ColumnData::U16(x)
        }
        (ColumnData::U32(mut x), ColumnData::U32(y)) => {
            x.extend(y);
            ColumnData::U32(x)
        }
        (ColumnData::U64(mut x), ColumnData::U64(y)) => {
            x.extend(y);
            ColumnData::U64(x)
        }
        (ColumnData::F16(mut x), ColumnData::F16(y)) => {
            x.extend(y);
            ColumnData::F16(x)
        }
        (ColumnData::F32(mut x), ColumnData::F32(y)) => {
            x.extend(y);
            ColumnData::F32(x)
        }
        (ColumnData::F64(mut x), ColumnData::F64(y)) => {
            x.extend(y);
            ColumnData::F64(x)
        }
        (ColumnData::Bytes(mut x), ColumnData::Bytes(y)) => {
            x.extend(y);
            ColumnData::Bytes(x)
        }
        _ => unreachable!("types compared above"),
    })
}
