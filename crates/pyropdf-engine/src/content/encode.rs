//! Content-stream operator and inline-image serialization under F6 budgets.

use pyropdf_store::Result;
use pyropdf_store::budget::{Budget, BudgetVec, LimitCode};
use pyropdf_store::value::{Dict, Value};
use pyropdf_store::write::{content_name, content_value};

const POLL_INTERVAL: usize = 1024;
const WHITESPACE: &[u8] = b"\x00\t\n\x0c\r ";
const DELIMITERS: &[u8] = b"()<>[]{}/%";

/// One item in a content stream to be serialized.
#[derive(Clone, Copy, Debug)]
pub enum ContentItem<'a> {
    /// Preserved original bytes of a parsed operation or inline image.
    Raw {
        /// Exact source bytes including leading whitespace/comments.
        bytes: &'a [u8],
        /// Whether this item is an inline image (`BI ... ID ... EI`).
        is_inline_image: bool,
    },
    /// A newly constructed or modified content operation.
    Operation {
        /// Raw operator token bytes (e.g. `b"Tj"`).
        operator: &'a [u8],
        /// Operands preceding the operator.
        operands: &'a [Value],
    },
    /// A newly constructed or modified inline image.
    InlineImage {
        /// Inline image dictionary entries.
        dict: &'a Dict,
        /// Encoded image payload bytes between `ID ` and `\nEI`.
        data: &'a [u8],
    },
}

fn check_output_size(budget: &Budget, projected: usize) -> Result<()> {
    budget.check(
        LimitCode::ContentInputSize,
        u64::try_from(projected).unwrap_or(u64::MAX),
    )?;
    Ok(())
}

fn needs_separator(out: &[u8], first: u8, after_image: bool) -> bool {
    let Some(&last) = out.last() else {
        return false;
    };
    (after_image && !WHITESPACE.contains(&first))
        || (!WHITESPACE.contains(&last)
            && !DELIMITERS.contains(&last)
            && !WHITESPACE.contains(&first)
            && !DELIMITERS.contains(&first))
}

pub(super) fn append_chunk(
    out: &mut BudgetVec<'_, u8>,
    chunk: &[u8],
    after_image: bool,
    budget: &Budget,
) -> Result<()> {
    let Some(&first) = chunk.first() else {
        return Ok(());
    };
    let sep = needs_separator(out, first, after_image);
    let projected = out
        .len()
        .saturating_add(usize::from(sep))
        .saturating_add(chunk.len());
    check_output_size(budget, projected)?;
    out.try_reserve(usize::from(sep) + chunk.len())?;
    if sep {
        out.try_push(b'\n')?;
    }
    out.try_extend_from_slice(chunk)?;
    Ok(())
}

/// Serializes `items` and trailing `tail` bytes into a PDF content stream,
/// enforcing `budget`'s [`LimitCode::ContentInputSize`], [`LimitCode::MemorySize`],
/// deadline, and cancellation limits.
pub fn serialize_operations<'b>(
    items: &[ContentItem<'_>],
    tail: &[u8],
    budget: &'b Budget,
) -> Result<BudgetVec<'b, u8>> {
    budget.poll()?;
    let mut out = BudgetVec::new(budget);
    let mut scratch = BudgetVec::new(budget);
    let mut previous_image = false;

    for (index, item) in items.iter().enumerate() {
        if index.is_multiple_of(POLL_INTERVAL) {
            budget.poll()?;
        }
        match *item {
            ContentItem::Raw {
                bytes,
                is_inline_image,
            } => {
                append_chunk(&mut out, bytes, previous_image, budget)?;
                previous_image = is_inline_image;
            }
            ContentItem::Operation { operator, operands } => {
                scratch.clear();
                for operand in operands {
                    content_value(&mut scratch, operand)?;
                    scratch.try_push(b' ')?;
                    check_output_size(budget, out.len().saturating_add(scratch.len()))?;
                }
                scratch.try_extend_from_slice(operator)?;
                append_chunk(&mut out, &scratch, previous_image, budget)?;
                previous_image = false;
            }
            ContentItem::InlineImage { dict, data } => {
                scratch.clear();
                scratch.try_extend_from_slice(b"BI")?;
                for (key, value) in dict.iter() {
                    scratch.try_push(b' ')?;
                    content_name(&mut scratch, key)?;
                    scratch.try_push(b' ')?;
                    content_value(&mut scratch, value)?;
                    check_output_size(budget, out.len().saturating_add(scratch.len()))?;
                }
                scratch.try_extend_from_slice(b" ID ")?;
                let total_chunk = scratch.len().saturating_add(data.len()).saturating_add(3);
                let sep = usize::from(needs_separator(&out, b'B', previous_image));
                check_output_size(
                    budget,
                    out.len().saturating_add(sep).saturating_add(total_chunk),
                )?;
                out.try_reserve(sep + total_chunk)?;
                if sep != 0 {
                    out.try_push(b'\n')?;
                }
                out.try_extend_from_slice(&scratch)?;
                out.try_extend_from_slice(data)?;
                out.try_extend_from_slice(b"\nEI")?;
                previous_image = true;
            }
        }
    }

    if !tail.is_empty() {
        append_chunk(&mut out, tail, previous_image, budget)?;
    }

    Ok(out)
}
