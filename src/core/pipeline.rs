use std::fmt;

#[cfg(feature = "arrow")]
use super::coder::NumbersMut;
use super::coder::{AccessPattern, CoderKind, ColumnData, DataType, StageCoder};
use super::error::{ProtiumError, Result};
use super::sections::{push_section, take_section};

/// An ordered chain of [`StageCoder`]s that encodes or decodes a single
/// physical column.
///
/// Pipelines enforce two invariants at construction time (see
/// [`Pipeline::new`]):
///
/// 1. **Block-after-non-block ordering**: no [`NonBlockCoder`] may appear after
///    a [`BlockCoder`] in the same pipeline.
/// 2. **Type compatibility**: the output type of each stage must match the input
///    type of the next stage.
///
/// [`NonBlockCoder`]: crate::NonBlockCoder
/// [`BlockCoder`]: crate::BlockCoder
pub struct Pipeline {
    stages: Vec<StageCoder>,
    input_type: DataType,
    output_type: DataType,
}

impl fmt::Debug for Pipeline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ids: Vec<&str> = self.stages.iter().map(|s| s.id()).collect();
        f.debug_struct("Pipeline")
            .field("input_type", &self.input_type)
            .field("output_type", &self.output_type)
            .field("stages", &ids)
            .finish()
    }
}

impl Pipeline {
    /// Build a pipeline, validating both the non-block-then-block ordering rule
    /// and the input/output type chain.
    pub fn new(input_type: DataType, stages: Vec<StageCoder>) -> Result<Self> {
        let mut seen_block = false;
        for stage in &stages {
            match stage.kind() {
                CoderKind::Block => seen_block = true,
                CoderKind::NonBlock if seen_block => {
                    return Err(ProtiumError::PipelineOrder(stage.id().to_string()));
                }
                CoderKind::NonBlock => {}
            }
        }

        let mut current_type = input_type;
        for stage in &stages {
            if stage.accepted_input_type() != current_type {
                return Err(ProtiumError::TypeMismatch {
                    coder: stage.id().to_string(),
                    expected: stage.accepted_input_type(),
                    got: current_type,
                });
            }
            current_type = stage.produced_output_type();
        }

        Ok(Self {
            stages,
            input_type,
            output_type: current_type,
        })
    }

    /// The [`DataType`] this pipeline expects as its input.
    pub fn input_type(&self) -> DataType {
        self.input_type
    }

    /// The [`DataType`] this pipeline produces after encoding (or after
    /// decoding, reading backwards).
    pub fn output_type(&self) -> DataType {
        self.output_type
    }

    /// Weakest-link combination of every stage's access pattern. A pipeline
    /// is `RandomAccess` only if *every* stage is; any `SequentialOnly`
    /// stage downgrades the whole chain. Empty pipeline is trivially RA
    /// (pass-through).
    pub fn access_pattern(&self) -> AccessPattern {
        self.stages
            .iter()
            .fold(AccessPattern::RandomAccess, |acc, s| {
                acc.combine(s.access_pattern())
            })
    }

    /// Encode `input` by passing it through every stage in forward order.
    pub fn encode(&self, input: ColumnData) -> Result<ColumnData> {
        if input.data_type() != self.input_type {
            return Err(ProtiumError::RuntimeType {
                coder: "<pipeline input>".into(),
                expected: self.input_type,
            });
        }
        let mut current = input;
        for stage in &self.stages {
            current = match stage {
                StageCoder::NonBlock(c) => c.encode(&current)?,
                StageCoder::Block(c) => c.encode_block(&current)?,
            };
        }
        Ok(current)
    }

    /// Decode by walking the pipeline in reverse. Each stage decodes its own
    /// input to exhaustion — intermediate row counts are not threaded through
    /// this layer; that is a file-format concern and will be
    /// added when the schema / stripe layer lands.
    pub fn decode(&self, input: ColumnData) -> Result<ColumnData> {
        if input.data_type() != self.output_type {
            return Err(ProtiumError::RuntimeType {
                coder: "<pipeline output>".into(),
                expected: self.output_type,
            });
        }
        let mut current = input;
        for stage in self.stages.iter().rev() {
            current = match stage {
                StageCoder::Block(c) => c.decode_block(&current)?,
                StageCoder::NonBlock(c) => c.decode(&current)?,
            };
        }
        Ok(current)
    }

    /// Encode a column in pages that can be decoded on their own. Returns what the pages
    /// share, which may be nothing, and the bytes of every page. A single page is encoded
    /// like in [`encode`](Pipeline::encode), and shares nothing.
    ///
    /// The pipeline must end in [`DataType::Bytes`].
    pub fn encode_pages(&self, mut pages: Vec<ColumnData>) -> Result<(Vec<u8>, Vec<Vec<u8>>)> {
        if pages.iter().any(|page| page.data_type() != self.input_type) {
            return Err(ProtiumError::RuntimeType {
                coder: "<pipeline input>".into(),
                expected: self.input_type,
            });
        }
        let mut shared = Vec::new();
        for stage in &self.stages {
            pages = match stage {
                StageCoder::NonBlock(c) => {
                    let pages = pages.iter().map(|page| c.encode(page));
                    pages.collect::<Result<_>>()?
                }
                StageCoder::Block(c) if pages.len() == 1 => vec![c.encode_block(&pages[0])?],
                StageCoder::Block(c) => {
                    let encoded = c.encode_pages(&pages)?;
                    shared.push(encoded.shared);
                    encoded.pages
                }
            };
        }
        let pages = pages.into_iter().map(|page| match page {
            ColumnData::Bytes(bytes) => Ok(bytes),
            _ => Err(ProtiumError::RuntimeType {
                coder: "<pipeline output>".into(),
                expected: DataType::Bytes,
            }),
        });
        Ok((join_shared(&shared), pages.collect::<Result<_>>()?))
    }

    /// Decode some of the pages that [`encode_pages`](Pipeline::encode_pages) returned.
    pub fn decode_pages(&self, shared: &[u8], pages: Vec<Vec<u8>>) -> Result<Vec<ColumnData>> {
        let mut shared = split_shared(shared, self.block_stages())?;
        let pages = pages.into_iter().map(ColumnData::Bytes).collect();
        decode_stages(&self.stages, &mut shared, pages)
    }

    /// Like [`decode_pages`](Pipeline::decode_pages), but joins the values of the pages. There
    /// must be at least one page.
    pub(crate) fn decode_joined(&self, shared: &[u8], pages: Vec<Vec<u8>>) -> Result<ColumnData> {
        let mut shared = split_shared(shared, self.block_stages())?;
        let pages = pages.into_iter().map(ColumnData::Bytes).collect();
        // The stages after the first one need to know where the pages end.
        let Some((StageCoder::Block(first), stages)) = self.stages.split_first() else {
            return ColumnData::concat(decode_stages(&self.stages, &mut shared, pages)?);
        };
        let pages = decode_stages(stages, &mut shared, pages)?;
        first.decode_joined(shared.pop().unwrap_or_default(), &pages)
    }

    /// Like [`decode_joined`](Pipeline::decode_joined), but only the first `count` values are
    /// needed. May return more.
    pub(crate) fn decode_start(
        &self,
        shared: &[u8],
        pages: Vec<Vec<u8>>,
        count: usize,
    ) -> Result<ColumnData> {
        let Some((StageCoder::Block(first), stages)) = self.stages.split_first() else {
            return self.decode_joined(shared, pages);
        };
        let mut shared = split_shared(shared, self.block_stages())?;
        let pages = pages.into_iter().map(ColumnData::Bytes).collect();
        let pages = decode_stages(stages, &mut shared, pages)?;
        first.decode_start(shared.pop().unwrap_or_default(), &pages, count)
    }

    /// Like [`decode_joined`](Pipeline::decode_joined), but writes the values to `out`, which
    /// they must fill.
    #[cfg(feature = "arrow")]
    pub(crate) fn decode_into(
        &self,
        shared: &[u8],
        pages: Vec<Vec<u8>>,
        out: NumbersMut<'_>,
    ) -> Result<()> {
        let Some((StageCoder::Block(first), stages)) = self.stages.split_first() else {
            return out.copy_from(&self.decode_joined(shared, pages)?);
        };
        let mut shared = split_shared(shared, self.block_stages())?;
        let pages = pages.into_iter().map(ColumnData::Bytes).collect();
        let pages = decode_stages(stages, &mut shared, pages)?;
        first.decode_into(shared.pop().unwrap_or_default(), &pages, out)
    }

    fn block_stages(&self) -> usize {
        let stages = self.stages.iter();
        stages.filter(|s| s.kind() == CoderKind::Block).count()
    }
}

/// Undo `stages` for some pages. Takes what the pages share in these stages from the end of
/// `shared`.
fn decode_stages(
    stages: &[StageCoder],
    shared: &mut Vec<&[u8]>,
    mut pages: Vec<ColumnData>,
) -> Result<Vec<ColumnData>> {
    for stage in stages.iter().rev() {
        let one_by_one: Result<Vec<_>> = match stage {
            StageCoder::NonBlock(c) => pages.iter().map(|page| c.decode(page)).collect(),
            StageCoder::Block(c) => match shared.pop() {
                Some(shared) if !shared.is_empty() => c.decode_pages(shared, &pages),
                _ => pages.iter().map(|page| c.decode_block(page)).collect(),
            },
        };
        pages = one_by_one?;
    }
    Ok(pages)
}

/// Put what the pages share in every block stage into one buffer. It is empty if they
/// share nothing at all.
fn join_shared(stages: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some((last, others)) = stages.split_last()
        && stages.iter().any(|shared| !shared.is_empty())
    {
        for shared in others {
            push_section(&mut out, shared);
        }
        out.extend_from_slice(last);
    }
    out
}

/// The inverse of [`join_shared`].
fn split_shared(mut shared: &[u8], stages: usize) -> Result<Vec<&[u8]>> {
    if shared.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(stages);
    for _ in 1..stages {
        out.push(take_section("<pipeline>", &mut shared)?);
    }
    out.push(shared);
    Ok(out)
}
