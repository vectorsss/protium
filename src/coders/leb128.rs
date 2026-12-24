use crate::core::coder::{Coder, CoderKind, ColumnData, DataType, NonBlockCoder};
use crate::core::error::{ProtiumError, Result};

/// LEB128 variable-length integer encoder.
///
/// - Signed types (`i8..i64`): zigzag-transformed, then LEB128.
/// - Unsigned types (`u8..u64`): LEB128 directly.
///
/// Output is always `DataType::Bytes`.
pub struct Leb128 {
    data_type: DataType,
}

impl Leb128 {
    /// Create a new LEB128 coder for `data_type` (must be an integer type).
    pub fn new(data_type: DataType) -> Result<Self> {
        if !data_type.is_integer() {
            return Err(ProtiumError::InvalidParam {
                coder: "leb128".into(),
                param: "<input_type>".into(),
                reason: format!("leb128 only supports integer types, got {data_type:?}"),
            });
        }
        Ok(Self { data_type })
    }
}

impl Coder for Leb128 {
    fn id(&self) -> &'static str {
        "leb128"
    }
    fn kind(&self) -> CoderKind {
        CoderKind::NonBlock
    }
    fn accepted_input_type(&self) -> DataType {
        self.data_type
    }
    fn produced_output_type(&self) -> DataType {
        DataType::Bytes
    }
}

impl NonBlockCoder for Leb128 {
    fn encode(&self, input: &ColumnData) -> Result<ColumnData> {
        let mut out = Vec::with_capacity(input.len() * 2);
        match (self.data_type, input) {
            (DataType::I8, ColumnData::I8(xs)) => {
                for &n in xs {
                    write_leb128(&mut out, zigzag_enc(n as i64));
                }
            }
            (DataType::I16, ColumnData::I16(xs)) => {
                for &n in xs {
                    write_leb128(&mut out, zigzag_enc(n as i64));
                }
            }
            (DataType::I32, ColumnData::I32(xs)) => {
                for &n in xs {
                    write_leb128(&mut out, zigzag_enc(n as i64));
                }
            }
            (DataType::I64, ColumnData::I64(xs)) => {
                for &n in xs {
                    write_leb128(&mut out, zigzag_enc(n));
                }
            }
            (DataType::U8, ColumnData::U8(xs)) => {
                for &n in xs {
                    write_leb128(&mut out, n as u64);
                }
            }
            (DataType::U16, ColumnData::U16(xs)) => {
                for &n in xs {
                    write_leb128(&mut out, n as u64);
                }
            }
            (DataType::U32, ColumnData::U32(xs)) => {
                for &n in xs {
                    write_leb128(&mut out, n as u64);
                }
            }
            (DataType::U64, ColumnData::U64(xs)) => {
                for &n in xs {
                    write_leb128(&mut out, n);
                }
            }
            _ => {
                return Err(ProtiumError::RuntimeType {
                    coder: self.id().into(),
                    expected: self.data_type,
                });
            }
        }
        Ok(ColumnData::Bytes(out))
    }

    fn decode(&self, input: &ColumnData) -> Result<ColumnData> {
        let ColumnData::Bytes(bytes) = input else {
            return Err(ProtiumError::RuntimeType {
                coder: self.id().into(),
                expected: DataType::Bytes,
            });
        };
        fn unsigned<T: TryFrom<u64>>(value: u64) -> Option<T> {
            value.try_into().ok()
        }
        fn signed<T: TryFrom<i64>>(value: u64) -> Option<T> {
            zigzag_dec(value).try_into().ok()
        }
        Ok(match self.data_type {
            DataType::I8 => ColumnData::I8(read_all(bytes, signed)?),
            DataType::I16 => ColumnData::I16(read_all(bytes, signed)?),
            DataType::I32 => ColumnData::I32(read_all(bytes, signed)?),
            DataType::I64 => ColumnData::I64(read_all(bytes, signed)?),
            DataType::U8 => ColumnData::U8(read_all(bytes, unsigned)?),
            DataType::U16 => ColumnData::U16(read_all(bytes, unsigned)?),
            DataType::U32 => ColumnData::U32(read_all(bytes, unsigned)?),
            DataType::U64 => ColumnData::U64(read_all(bytes, unsigned)?),
            _ => {
                return Err(ProtiumError::RuntimeType {
                    coder: self.id().into(),
                    expected: self.data_type,
                });
            }
        })
    }
}

#[inline]
fn zigzag_enc(n: i64) -> u64 {
    ((n << 1) ^ (n >> 63)) as u64
}

#[inline]
fn zigzag_dec(u: u64) -> i64 {
    ((u >> 1) as i64) ^ -((u & 1) as i64)
}

fn write_leb128(out: &mut Vec<u8>, mut u: u64) {
    loop {
        let byte = (u & 0x7f) as u8;
        u >>= 7;
        if u == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Read all values, and convert them with `convert`, which returns `None` for values that do
/// not fit into the type.
fn read_all<T>(bytes: &[u8], convert: impl Fn(u64) -> Option<T>) -> Result<Vec<T>> {
    let corrupted = |reason: &str| ProtiumError::Corrupted {
        coder: "leb128".into(),
        reason: reason.into(),
    };
    // Every value ends with a byte below 0x80.
    let count = bytes.iter().filter(|&&byte| byte < 0x80).count();
    let mut out = Vec::with_capacity(count);
    let mut rest = bytes.iter();
    while let Some(&first) = rest.next() {
        let mut value = u64::from(first & 0x7f);
        let mut byte = first;
        let mut shift = 7;
        while byte >= 0x80 {
            if shift >= 64 {
                return Err(corrupted("a value exceeds 64 bits"));
            }
            byte = *rest
                .next()
                .ok_or_else(|| corrupted("the last value has no end"))?;
            value |= u64::from(byte & 0x7f) << shift;
            shift += 7;
        }
        out.push(convert(value).ok_or_else(|| corrupted("a value is out of range for its type"))?);
    }
    Ok(out)
}
