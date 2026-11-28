//! Content-stream operation serialization and tail validation, matching
//! `python/pyropdf/_operations.py` and `python/pyropdf/_clean.py`.

use std::fmt::Write as _;

use hayro::hayro_syntax::object::FromBytes;
use pyropdf_store::budget::{Budget, BudgetVec, LimitCode};
use pyropdf_store::value::{Dict, MAX_NESTING, Name, Value};
use pyropdf_store::{Error, LimitExceeded, Result};

use super::{Operation, Operations, WHITE_SPACE};

/// PDF delimiter characters (ISO 32000-2 section 7.2.3).
const DELIMITERS: &[u8] = b"()<>[]{}/%";

/// Hexadecimal uppercase digits.
const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// How many bytes between budget polls in string/name loops.
const BYTE_POLL_INTERVAL: usize = 16 * 1024;

/// Default maximum rewritten content stream size (64 MiB).
pub const DEFAULT_MAX_CONTENT_SIZE: usize = 64 * 1024 * 1024;

/// Returns whether `tail` holds only PDF white space and `%` comments.
#[must_use]
pub fn is_blank_tail(tail: &[u8]) -> bool {
    let mut comment = false;
    for &byte in tail {
        if byte == b'\r' || byte == b'\n' {
            comment = false;
        } else if byte == b'%' {
            comment = true;
        } else if !comment && !WHITE_SPACE.contains(&byte) {
            return false;
        }
    }
    true
}

/// Appends `chunk` to `out`, inserting `\n` where the previous token would
/// otherwise run into `chunk`.
pub fn append_chunk(
    out: &mut BudgetVec<'_, u8>,
    chunk: &[u8],
    after_image: bool,
    budget: &Budget,
) -> Result<()> {
    if !out.is_empty() && !chunk.is_empty() {
        let last = out[out.len() - 1];
        let first = chunk[0];
        let need_sep = (after_image && !WHITE_SPACE.contains(&first))
            || (!WHITE_SPACE.contains(&last)
                && !DELIMITERS.contains(&last)
                && !WHITE_SPACE.contains(&first)
                && !DELIMITERS.contains(&first));
        if need_sep {
            out.try_push(b'\n')?;
        }
    }
    if chunk.len() >= BYTE_POLL_INTERVAL {
        budget.poll()?;
        out.try_reserve(chunk.len())?;
    }
    out.try_extend_from_slice(chunk)?;
    Ok(())
}

/// Writes an `Operation` (operands followed by operator) into `chunk`, then
/// appends it to `out` using [`append_chunk`].
pub fn append_operation(
    out: &mut BudgetVec<'_, u8>,
    scratch: &mut BudgetVec<'_, u8>,
    operator: &[u8],
    operands: &[Value],
    after_image: bool,
    budget: &Budget,
) -> Result<()> {
    scratch.clear();
    for operand in operands {
        write_value(scratch, operand, budget)?;
        scratch.try_push(b' ')?;
    }
    scratch.try_extend_from_slice(operator)?;
    append_chunk(out, scratch.as_slice(), after_image, budget)
}

/// Writes a parsed [`Operation`] afresh (without comments/source span) to `out`.
pub fn append_clean_operation(
    out: &mut BudgetVec<'_, u8>,
    scratch: &mut BudgetVec<'_, u8>,
    ops: &Operations,
    op: &Operation,
    after_image: bool,
    budget: &Budget,
) -> Result<bool> {
    if let Some(image_data) = ops.image_data(op) {
        let dict = match ops.operands(op) {
            [Value::Dict(dict)] => dict,
            _ => {
                return Err(Error::malformed(
                    "an inline image is read without its dictionary",
                ));
            }
        };
        scratch.clear();
        write_inline_image(scratch, dict, image_data, budget)?;
        append_chunk(out, scratch.as_slice(), after_image, budget)?;
        Ok(true)
    } else {
        append_operation(
            out,
            scratch,
            ops.operator(op),
            ops.operands(op),
            after_image,
            budget,
        )?;
        Ok(false)
    }
}

/// Writes an inline image (`BI ... ID <data>\nEI`) into `out`.
pub fn write_inline_image(
    out: &mut BudgetVec<'_, u8>,
    dict: &Dict,
    data: &[u8],
    budget: &Budget,
) -> Result<()> {
    out.try_extend_from_slice(b"BI")?;
    for (key, value) in dict.iter() {
        out.try_push(b' ')?;
        write_name(out, key, budget)?;
        out.try_push(b' ')?;
        write_value(out, value, budget)?;
    }
    out.try_extend_from_slice(b" ID ")?;
    if data.len() >= BYTE_POLL_INTERVAL {
        budget.poll()?;
        out.try_reserve(data.len())?;
    }
    out.try_extend_from_slice(data)?;
    out.try_extend_from_slice(b"\nEI")?;
    Ok(())
}

/// Checks `len` against [`DEFAULT_MAX_CONTENT_SIZE`] and `LimitCode::ContentInputSize`,
/// and charges `LimitCode::MemorySize` for the finalized buffer.
pub fn check_content_output_size(len: usize, budget: &Budget) -> Result<()> {
    let len_u64 = u64::try_from(len).unwrap_or(u64::MAX);
    let default_u64 = u64::try_from(DEFAULT_MAX_CONTENT_SIZE).unwrap_or(u64::MAX);
    if len > DEFAULT_MAX_CONTENT_SIZE {
        return Err(LimitExceeded::over(LimitCode::ContentInputSize, default_u64, len_u64).into());
    }
    budget.check(LimitCode::ContentInputSize, len_u64)?;
    Ok(())
}

enum WriteFrame<'v> {
    Array {
        items: std::slice::Iter<'v, Value>,
        first: bool,
    },
    Dict {
        entries: std::slice::Iter<'v, (Name, Value)>,
        first: bool,
    },
}

/// Iteratively writes a PDF operand value, bounded by [`MAX_NESTING`].
pub fn write_value(out: &mut BudgetVec<'_, u8>, root: &Value, budget: &Budget) -> Result<()> {
    let mut stack: BudgetVec<'_, WriteFrame<'_>> = BudgetVec::new(budget);
    let mut steps = 0_u32;
    if let Some(frame) = write_scalar_or_open(out, root, 0, budget)? {
        stack.try_push(frame)?;
    } else {
        return Ok(());
    }
    while let Some(top) = stack.last_mut() {
        steps = steps.wrapping_add(1);
        if steps.is_multiple_of(1024) {
            budget.poll()?;
        }
        match top {
            WriteFrame::Array { items, first } => {
                if let Some(item) = items.next() {
                    if !*first {
                        out.try_push(b' ')?;
                    }
                    *first = false;
                    let depth = stack.len();
                    if let Some(frame) = write_scalar_or_open(out, item, depth, budget)? {
                        stack.try_push(frame)?;
                    }
                } else {
                    out.try_push(b']')?;
                    stack.pop();
                }
            }
            WriteFrame::Dict { entries, first } => {
                if let Some((key, item)) = entries.next() {
                    if !*first {
                        out.try_push(b' ')?;
                    }
                    *first = false;
                    write_name(out, key, budget)?;
                    out.try_push(b' ')?;
                    let depth = stack.len();
                    if let Some(frame) = write_scalar_or_open(out, item, depth, budget)? {
                        stack.try_push(frame)?;
                    }
                } else {
                    out.try_extend_from_slice(b">>")?;
                    stack.pop();
                }
            }
        }
    }
    Ok(())
}

fn write_scalar_or_open<'v>(
    out: &mut BudgetVec<'_, u8>,
    value: &'v Value,
    depth: usize,
    budget: &Budget,
) -> Result<Option<WriteFrame<'v>>> {
    match value {
        Value::Null | Value::Reference(_) => {
            out.try_extend_from_slice(b"null")?;
            Ok(None)
        }
        Value::Boolean(true) => {
            out.try_extend_from_slice(b"true")?;
            Ok(None)
        }
        Value::Boolean(false) => {
            out.try_extend_from_slice(b"false")?;
            Ok(None)
        }
        Value::Integer(n) => {
            write_display(out, n)?;
            Ok(None)
        }
        Value::Real(real) => {
            if let Some(lexeme) = real.lexeme() {
                out.try_extend_from_slice(lexeme)?;
            } else {
                write_real(out, real.value())?;
            }
            Ok(None)
        }
        Value::Name(name) => {
            write_name(out, name, budget)?;
            Ok(None)
        }
        Value::String(s) => {
            write_string_bytes(out, s.as_bytes(), budget)?;
            Ok(None)
        }
        Value::Array(array) => {
            if depth >= MAX_NESTING {
                return Err(LimitExceeded::over(
                    LimitCode::ObjectValueDepth,
                    MAX_NESTING as u64,
                    depth as u64 + 1,
                )
                .into());
            }
            out.try_push(b'[')?;
            Ok(Some(WriteFrame::Array {
                items: array.iter(),
                first: true,
            }))
        }
        Value::Dict(dict) => {
            if depth >= MAX_NESTING {
                return Err(LimitExceeded::over(
                    LimitCode::ObjectValueDepth,
                    MAX_NESTING as u64,
                    depth as u64 + 1,
                )
                .into());
            }
            out.try_extend_from_slice(b"<<")?;
            Ok(Some(WriteFrame::Dict {
                entries: dict.entries().iter(),
                first: true,
            }))
        }
        Value::Stream(stream) => {
            if depth >= MAX_NESTING {
                return Err(LimitExceeded::over(
                    LimitCode::ObjectValueDepth,
                    MAX_NESTING as u64,
                    depth as u64 + 1,
                )
                .into());
            }
            out.try_extend_from_slice(b"<<")?;
            Ok(Some(WriteFrame::Dict {
                entries: stream.dict().entries().iter(),
                first: true,
            }))
        }
    }
}

fn write_display(out: &mut BudgetVec<'_, u8>, value: impl std::fmt::Display) -> Result<()> {
    struct Sink<'a, 'b> {
        out: &'a mut BudgetVec<'b, u8>,
        err: Option<LimitExceeded>,
    }
    impl std::fmt::Write for Sink<'_, '_> {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.out.try_extend_from_slice(s.as_bytes()).map_err(|e| {
                self.err = Some(e);
                std::fmt::Error
            })
        }
    }
    let mut sink = Sink { out, err: None };
    if write!(sink, "{value}").is_ok() {
        return Ok(());
    }
    Err(sink
        .err
        .unwrap_or_else(|| LimitExceeded::new(LimitCode::MemorySize))
        .into())
}

fn write_real(out: &mut BudgetVec<'_, u8>, value: f64) -> Result<()> {
    if !value.is_finite() {
        return Err(Error::malformed(format!("a PDF number is finite: {value}")));
    }
    let normalized = if value == 0.0 { 0.0 } else { value };
    let start = out.len();
    write_display(out, normalized)?;
    // Ensure hayro-syntax parses the exact f64 back (same safeguard as store writer).
    let parsed_exact = hayro::hayro_syntax::object::Number::from_bytes(&out[start..])
        .is_some_and(|n| n.as_f64().to_bits() == normalized.to_bits());
    if parsed_exact {
        return Ok(());
    }
    if !out[start..].contains(&b'.') {
        out.try_extend_from_slice(b".0")?;
    }
    let sig_digits = out[start..]
        .iter()
        .filter(|b| b.is_ascii_digit())
        .skip_while(|&&b| b == b'0')
        .count();
    for _ in sig_digits..21 {
        out.try_push(b'0')?;
    }
    Ok(())
}

fn write_name(out: &mut BudgetVec<'_, u8>, name: &Name, budget: &Budget) -> Result<()> {
    out.try_push(b'/')?;
    for chunk in name.as_bytes().chunks(BYTE_POLL_INTERVAL) {
        budget.poll()?;
        for &byte in chunk {
            if matches!(byte, 0x21..=0x7E) && !DELIMITERS.contains(&byte) && byte != b'#' {
                out.try_push(byte)?;
            } else {
                out.try_extend_from_slice(&[
                    b'#',
                    HEX[usize::from(byte >> 4)],
                    HEX[usize::from(byte & 0x0F)],
                ])?;
            }
        }
    }
    Ok(())
}

fn write_string_bytes(out: &mut BudgetVec<'_, u8>, bytes: &[u8], budget: &Budget) -> Result<()> {
    out.try_push(b'(')?;
    for chunk in bytes.chunks(BYTE_POLL_INTERVAL) {
        budget.poll()?;
        for &byte in chunk {
            match byte {
                b'(' | b')' | b'\\' => out.try_extend_from_slice(&[b'\\', byte])?,
                0x20..=0x7E => out.try_push(byte)?,
                _ => out.try_extend_from_slice(&[
                    b'\\',
                    b'0' + (byte >> 6),
                    b'0' + ((byte >> 3) & 7),
                    b'0' + (byte & 7),
                ])?,
            }
        }
    }
    out.try_push(b')')?;
    Ok(())
}
