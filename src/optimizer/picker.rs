//! Pipeline measurement and candidate selection.
//!
//! The core primitive is [`measure_pipeline`] which encodes a column with a
//! given pipeline and returns the compressed byte count.  The selector
//! [`pick_best_leaf`] wraps it and runs the candidate set returned by the
//! [`crate::optimizer::candidates`] module.

use crate::{CoderRegistry, CoderSpec, ColumnData, DataType, Pipeline, ProtiumError, Result};

use crate::core::pages::{PAGE_ROWS, page_ends, split};

use super::candidates::{LeafCandidate, data_candidates, structural_candidates};
use crate::schema::encodings::prim_coders;

/// Encode `data` through the pipeline described by `coders` and return the
/// number of output bytes.
///
/// Returns `Err` if any stage fails (type mismatch, unknown coder, etc.).
/// The pipeline must terminate with a `Bytes`-producing stage; otherwise an
/// error is returned.
pub fn measure_pipeline(
    input_type: DataType,
    coders: &[CoderSpec],
    data: ColumnData,
    registry: &CoderRegistry,
) -> Result<usize> {
    // Build stages
    let mut stages = Vec::with_capacity(coders.len());
    let mut current_type = input_type;
    for spec in coders {
        let stage = registry.build(spec, current_type)?;
        current_type = stage.produced_output_type();
        stages.push(stage);
    }
    let pipeline = Pipeline::new(input_type, stages)?;
    if pipeline.output_type() != DataType::Bytes {
        return Err(ProtiumError::CoderFailed {
            coder: "optimizer".into(),
            reason: format!(
                "pipeline did not terminate in Bytes (output type: {:?})",
                pipeline.output_type()
            ),
        });
    }
    // The pages of nested values and of text have other lengths, but this is close enough
    // to compare encodings.
    let page = match input_type {
        DataType::Bytes => 16 * PAGE_ROWS,
        _ => PAGE_ROWS,
    };
    let ends = page_ends(data.len(), data.len().div_ceil(page).max(1), page);
    let (shared, pages) = pipeline.encode_pages(split(data, &ends)?)?;
    Ok(shared.len() + pages.iter().map(Vec::len).sum::<usize>())
}

/// Try a list of candidates and return `(best_label, best_coders)` for the one
/// producing the smallest encoded byte count.
///
/// Candidates that fail encoding (e.g. an unknown terminal coder) are silently
/// skipped.  Returns an error only if **all** candidates fail.
pub fn pick_from_candidates(
    input_type: DataType,
    candidates: Vec<LeafCandidate>,
    data: ColumnData,
    registry: &CoderRegistry,
    context_label: &str,
) -> Result<(String, Vec<CoderSpec>)> {
    let mut best: Option<(usize, String, Vec<CoderSpec>)> = None;
    for cand in candidates {
        match measure_pipeline(input_type, &cand.coders, data.clone(), registry) {
            Ok(size) => {
                if best.as_ref().is_none_or(|(s, _, _)| size < *s) {
                    best = Some((size, cand.label, cand.coders));
                }
            }
            Err(_) => {
                // Skip invalid candidates (e.g. type mismatch).
            }
        }
    }
    match best {
        Some((_, label, coders)) => Ok((label, coders)),
        None => Err(ProtiumError::Schema {
            column: context_label.into(),
            reason: "optimizer: no valid encoding candidate found for this leaf".into(),
        }),
    }
}

/// Pick the best encoding for a **structural** leaf (lengths, present, tag, indices).
pub fn pick_best_structural(
    role: &str,
    data: ColumnData,
    terminal: &CoderSpec,
    registry: &CoderRegistry,
    context: &str,
) -> Result<Vec<CoderSpec>> {
    let input_type = data.data_type();
    let candidates = structural_candidates(role, &data, terminal);
    let (_label, coders) = pick_from_candidates(input_type, candidates, data, registry, context)?;
    Ok(coders)
}

/// Pick the best encoding for a **data** leaf (values, dict values, raw data).
pub fn pick_best_data(
    data: ColumnData,
    terminal: &CoderSpec,
    registry: &CoderRegistry,
    context: &str,
) -> Result<Vec<CoderSpec>> {
    let input_type = data.data_type();
    // Nothing to measure, for example because a column has only nulls in the sample. Use
    // what suits most data of the type.
    if data.is_empty() && !matches!(input_type, DataType::U8 | DataType::Bytes) {
        return Ok(prim_coders(input_type));
    }
    let candidates = data_candidates(&data, terminal);
    let (_label, coders) = pick_from_candidates(input_type, candidates, data, registry, context)?;
    Ok(coders)
}

/// Pick the best encoding for a leaf given its role name.
///
/// Structural roles (`lengths`, `present`, `tag`, `indices`, `data`, `dict_data`) use role-driven heuristics; all other roles fall through
/// to data-driven candidates.
pub fn pick_best_leaf(
    role: &str,
    data: ColumnData,
    terminal: &CoderSpec,
    registry: &CoderRegistry,
    context: &str,
) -> Result<Vec<CoderSpec>> {
    let is_structural = matches!(
        role,
        "lengths" | "present" | "tag" | "indices" | "data" | "dict_data" | "uuid"
    );
    let coders = if is_structural {
        pick_best_structural(role, data.clone(), terminal, registry, context)?
    } else {
        pick_best_data(data.clone(), terminal, registry, context)?
    };
    pick_zstd_level(coders, data, registry)
}

/// The higher level to consider for zstd. Beyond it, text gets only a little smaller for
/// much more work. How fast it is to read does not depend on the level.
const HIGHER_LEVEL: i32 = 7;

/// Use a higher level of zstd where it saves more than 1/32, because it takes about three
/// times as long to write: worth it for most text, but not for most numbers.
fn pick_zstd_level(
    coders: Vec<CoderSpec>,
    data: ColumnData,
    registry: &CoderRegistry,
) -> Result<Vec<CoderSpec>> {
    let mut higher = coders.clone();
    match higher.last_mut() {
        Some(last) if last.id == "zstd" && last.params.is_empty() => {
            *last = CoderSpec::new("zstd").with_param("level", HIGHER_LEVEL);
        }
        _ => return Ok(coders),
    }
    let input_type = data.data_type();
    let size = measure_pipeline(input_type, &coders, data.clone(), registry)?;
    let smaller = measure_pipeline(input_type, &higher, data, registry)?;
    Ok(if smaller < size - size / 32 {
        higher
    } else {
        coders
    })
}
