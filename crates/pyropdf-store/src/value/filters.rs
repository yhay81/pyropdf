//! Resolve ordinary stream filter entries against the revision that owns their bytes.

use std::borrow::Cow;
use std::io::{self, Read as _};

use flate2::read::ZlibDecoder;

use super::{Dict, MAX_NESTING, Reference, Stream, Value, copy_dict_for_edit, copy_for_edit};
use crate::budget::{Budget, BudgetVec, LimitCode, StreamKind};
use crate::index::Index;
use crate::version::{Slot, Version};
use crate::{Error, Result};

/// A lookup returns the exact generation named by a filter entry.
pub type FilterLookup<'a> = dyn Fn(Reference, &Budget) -> Result<Option<Value>> + 'a;

pub(crate) fn indexed_filter(
    index: &Index,
    reference: Reference,
    budget: &Budget,
) -> Result<Option<Value>> {
    index
        .object(reference, budget)?
        .map(|bytes| {
            budget.check(LimitCode::ObjectParseSize, bytes.len() as u64)?;
            Value::parse(&bytes, budget)
        })
        .transpose()
}

impl Version {
    /// Check filter aliases before publishing an edited or renumbered stream.
    pub(crate) fn check_stream_filters(&self, value: &Value, budget: &Budget) -> Result<()> {
        if let Value::Stream(stream) = value {
            resolved(stream.dict(), &|r, b| self.filter_object(r, b), budget)?;
        }
        Ok(())
    }

    /// Fetch the plain name, array or parameters used by a stream in this version.
    pub fn filter_object(&self, reference: Reference, budget: &Budget) -> Result<Option<Value>> {
        if self.generation(reference.number()) != Some(reference.generation()) {
            return Ok(None);
        }
        if let Some(Slot::Written(written)) = self.slot(reference.number()) {
            return copy_for_edit(&*written.value(budget)?, budget).map(Some);
        }
        if let Some(index) = self.base().file() {
            return indexed_filter(index, reference, budget);
        }
        self.get(reference.number(), budget)?
            .map(|obj| copy_for_edit(obj.value(), budget))
            .transpose()
    }
}

pub(crate) fn direct(
    value: &Value,
    key: &str,
    lookup: &FilterLookup<'_>,
    budget: &Budget,
) -> Result<Value> {
    let mut seen = BudgetVec::new(budget);
    let mut next = match value {
        Value::Reference(reference) => *reference,
        _ => return copy_for_edit(value, budget),
    };
    loop {
        budget.poll()?;
        let depth = seen.len() as u64 + 1;
        budget.check(LimitCode::ObjectDepth, depth)?;
        if depth > MAX_NESTING as u64 || seen.contains(&next) {
            return Err(Error::malformed(format!(
                "cyclic or too deeply nested /{key} reference"
            )));
        }
        seen.try_push(next)?;
        match lookup(next, budget)? {
            Some(Value::Reference(reference)) => next = reference,
            Some(value) => return Ok(value),
            None => return Err(Error::malformed(format!("unresolved /{key} reference"))),
        }
    }
}

// Only scalar parameters interpreted by the supported stream codecs or the
// security handler need dereferencing. Other entries retain their identity.
const PARAM_KEYS: &[&str] = &[
    "Name",
    "Type",
    "Predictor",
    "Colors",
    "BitsPerComponent",
    "Columns",
    "EarlyChange",
    "K",
    "EndOfLine",
    "EncodedByteAlign",
    "Rows",
    "EndOfBlock",
    "BlackIs1",
    "DamagedRowsBeforeError",
    "ColorTransform",
];

fn indirect(value: &Value) -> bool {
    match value {
        Value::Reference(_) => true,
        Value::Array(array) => array.iter().any(|v| {
            matches!(v, Value::Reference(_)) || matches!(v, Value::Dict(d) if indirect_param(d))
        }),
        Value::Dict(dict) => indirect_param(dict),
        _ => false,
    }
}

fn indirect_param(dict: &Dict) -> bool {
    PARAM_KEYS
        .iter()
        .any(|key| matches!(dict.get(key), Some(Value::Reference(_))))
}

fn member(value: &mut Value, key: &str, lookup: &FilterLookup<'_>, budget: &Budget) -> Result<()> {
    if matches!(value, Value::Reference(_)) {
        *value = direct(value, key, lookup, budget)?;
    }
    if let Value::Dict(params) = value
        && key == "DecodeParms"
    {
        for name in PARAM_KEYS {
            if let Some(v @ Value::Reference(_)) = params.get_mut(name) {
                *v = direct(v, name, lookup, budget)?;
                let valid = match *name {
                    "Type" | "Name" => matches!(v, Value::Name(_)),
                    "EndOfLine" | "EncodedByteAlign" | "EndOfBlock" | "BlackIs1" => {
                        matches!(v, Value::Boolean(_))
                    }
                    _ => matches!(v, Value::Integer(_)),
                };
                if !valid {
                    return Err(Error::malformed(format!(
                        "invalid /{name} in stream decode parameters"
                    )));
                }
            }
        }
    } else if !matches!(
        (key, &*value),
        ("Filter", Value::Name(_)) | ("DecodeParms", Value::Null)
    ) {
        return Err(Error::malformed(format!(
            "invalid /{key} stream filter entry"
        )));
    }
    Ok(())
}

pub(crate) fn has_indirect(dict: &Dict, budget: &Budget) -> Result<bool> {
    let keys = ["Filter", "DecodeParms"];
    for key in keys {
        if let Some(Value::Array(a)) = dict.get(key) {
            budget.check(LimitCode::StreamFilterCount, a.len() as u64)?;
        }
    }
    Ok(keys.iter().any(|key| dict.get(key).is_some_and(indirect)))
}

/// Cross-reference stream dictionaries cannot require their own index to interpret them.
pub(crate) fn check_xref(dict: &Dict, budget: &Budget) -> Result<()> {
    let mut values = BudgetVec::new(budget);
    for key in ["Filter", "DecodeParms"] {
        if let Some(value) = dict.get(key) {
            values.try_push(value)?;
        }
    }
    while let Some(value) = values.pop() {
        budget.poll()?;
        match value {
            Value::Array(array) => values.try_extend(array.iter())?,
            Value::Dict(params) => values.try_extend(params.iter().map(|(_, v)| v))?,
            Value::Reference(_) => {
                return Err(Error::malformed(
                    "cross-reference stream filter entries must be direct",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// A decoder reads the direct view. Serializers keep the original references.
pub(crate) fn resolved<'a>(
    dict: &'a Dict,
    lookup: &FilterLookup<'_>,
    budget: &Budget,
) -> Result<Cow<'a, Dict>> {
    let keys = ["Filter", "DecodeParms"];
    if matches!(dict.get("Type"),Some(Value::Name(n)) if n.as_bytes()==b"XRef") {
        check_xref(dict, budget)?;
        return Ok(Cow::Borrowed(dict));
    }
    if !has_indirect(dict, budget)? {
        return Ok(Cow::Borrowed(dict));
    }
    let mut result = copy_dict_for_edit(dict, budget)?;
    for key in keys {
        let Some(value) = result.get_mut(key) else {
            continue;
        };
        if !indirect(value) {
            continue;
        }
        *value = direct(value, key, lookup, budget)?;
        if let Value::Array(array) = value {
            budget.check(LimitCode::StreamFilterCount, array.len() as u64)?;
            for v in array.iter_mut() {
                budget.poll()?;
                member(v, key, lookup, budget)?;
            }
        } else {
            if !matches!(
                (key, &*value),
                ("Filter", Value::Name(_)) | ("DecodeParms", Value::Dict(_) | Value::Null)
            ) {
                return Err(Error::malformed(format!(
                    "invalid /{key} stream filter entry"
                )));
            }
            member(value, key, lookup, budget)?;
        }
    }
    Ok(Cow::Owned(result))
}

impl Stream {
    /// Decode the stream with filter names and parameters from this version.
    pub fn decoded_in(&self, version: &Version, budget: &Budget) -> Result<Vec<u8>> {
        let lookup = |reference, budget: &Budget| version.filter_object(reference, budget);
        match resolved(self.dict(), &lookup, budget)? {
            Cow::Borrowed(_) => self.decoded(budget),
            Cow::Owned(dict) => Self::new(dict, self.data().clone()).decoded(budget),
        }
    }
}

const INLINE_POLL_INTERVAL: usize = 4096;
const INLINE_FLATE_CHUNK: usize = 16 * 1024;

/// Decodes inline image `data` through `filters` (`AHx`/`ASCIIHexDecode`,
/// `A85`/`ASCII85Decode`, `Fl`/`FlateDecode`), charging decoded bytes and
/// allocations to `budget` (DESIGN.md F6).
///
/// Returns `Ok(None)` when a filter is unsupported or the encoded stream is
/// malformed, and `Err(Error::Limit(_))` when any budget limit is exceeded.
/// When `max_flate_bytes` is `Some(cap)`, each Flate stage stops once `cap`
/// bytes have been produced.
pub fn decode_inline_filters(
    filters: &[&[u8]],
    data: &[u8],
    max_flate_bytes: Option<usize>,
    budget: &Budget,
) -> Result<Option<Vec<u8>>> {
    budget.check(
        LimitCode::StreamFilterCount,
        u64::try_from(filters.len()).unwrap_or(u64::MAX),
    )?;
    if filters.is_empty() {
        let size = u64::try_from(data.len()).unwrap_or(u64::MAX);
        budget.decode(StreamKind::Any).charge(size)?;
        let mut out = BudgetVec::new(budget);
        out.try_extend_from_slice(data)?;
        return Ok(Some(out.into_vec()));
    }

    let mut current: Cow<'_, [u8]> = Cow::Borrowed(data);
    for &filter in filters {
        budget.poll()?;
        let next = match filter {
            b"AHx" | b"ASCIIHexDecode" => decode_ascii_hex(&current, budget)?,
            b"A85" | b"ASCII85Decode" => decode_ascii85(&current, budget)?,
            b"Fl" | b"FlateDecode" => decode_flate(&current, max_flate_bytes, budget)?,
            _ => None,
        };
        let Some(decoded) = next else {
            return Ok(None);
        };
        current = Cow::Owned(decoded);
    }
    Ok(Some(current.into_owned()))
}

fn is_pdf_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b'\x0c' | b'\x00')
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_ascii_hex(data: &[u8], budget: &Budget) -> Result<Option<Vec<u8>>> {
    let mut meter = budget.decode(StreamKind::Any);
    let mut out = BudgetVec::new(budget);
    let mut high: Option<u8> = None;
    let mut pending = 0_u64;

    for (index, &byte) in data.iter().enumerate() {
        if index.is_multiple_of(INLINE_POLL_INTERVAL) {
            budget.poll()?;
        }
        if byte == b'>' {
            break;
        }
        if is_pdf_whitespace(byte) {
            continue;
        }
        let Some(nibble) = hex_nibble(byte) else {
            return Ok(None);
        };
        if let Some(hi) = high.take() {
            out.try_push((hi << 4) | nibble)?;
            pending += 1;
            if pending >= INLINE_POLL_INTERVAL as u64 {
                meter.charge(pending)?;
                pending = 0;
            }
        } else {
            high = Some(nibble);
        }
    }
    if let Some(hi) = high {
        out.try_push(hi << 4)?;
        pending += 1;
    }
    if pending > 0 {
        meter.charge(pending)?;
    }
    Ok(Some(out.into_vec()))
}

fn decode_ascii85(data: &[u8], budget: &Budget) -> Result<Option<Vec<u8>>> {
    let mut meter = budget.decode(StreamKind::Any);
    let mut out = BudgetVec::new(budget);
    let mut acc = 0_u64;
    let mut count = 0_usize;
    let mut pending = 0_u64;

    for (index, &byte) in data.iter().enumerate() {
        if index.is_multiple_of(INLINE_POLL_INTERVAL) {
            budget.poll()?;
        }
        if is_pdf_whitespace(byte) {
            continue;
        }
        if byte == b'~' {
            if data.get(index + 1) == Some(&b'>') {
                break;
            }
            return Ok(None);
        }
        if byte == b'z' {
            if count != 0 {
                return Ok(None);
            }
            out.try_extend_from_slice(&[0; 4])?;
            pending += 4;
        } else if (b'!'..=b'u').contains(&byte) {
            acc = acc * 85 + u64::from(byte - b'!');
            count += 1;
            if count == 5 {
                let Ok(word) = u32::try_from(acc) else {
                    return Ok(None);
                };
                out.try_extend_from_slice(&word.to_be_bytes())?;
                pending += 4;
                acc = 0;
                count = 0;
            }
        } else {
            return Ok(None);
        }
        if pending >= INLINE_POLL_INTERVAL as u64 {
            meter.charge(pending)?;
            pending = 0;
        }
    }
    if count == 1 {
        return Ok(None);
    }
    if count >= 2 {
        for _ in count..5 {
            acc = acc * 85 + 84;
        }
        let Ok(word) = u32::try_from(acc) else {
            return Ok(None);
        };
        let tail = &word.to_be_bytes()[..(count - 1)];
        out.try_extend_from_slice(tail)?;
        pending += tail.len() as u64;
    }
    if pending > 0 {
        meter.charge(pending)?;
    }
    Ok(Some(out.into_vec()))
}

fn decode_flate(
    data: &[u8],
    max_flate_bytes: Option<usize>,
    budget: &Budget,
) -> Result<Option<Vec<u8>>> {
    let mut meter = budget.decode(StreamKind::Any);
    let mut out = BudgetVec::new(budget);
    let mut decoder = ZlibDecoder::new(data);
    let mut buf = [0_u8; INLINE_FLATE_CHUNK];

    loop {
        let want = match max_flate_bytes {
            Some(cap) if out.len() >= cap => break,
            Some(cap) => buf.len().min(cap - out.len()),
            None => buf.len(),
        };
        match decoder.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => {
                meter.charge(n as u64)?;
                out.try_extend_from_slice(&buf[..n])?;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Ok(None),
        }
    }
    Ok(Some(out.into_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::CancellationToken;
    use crate::value::{Bytes, Name};

    fn dictionary(bytes: &'static [u8]) -> Dict {
        let Value::Dict(dict) = Value::parse(&Bytes::from(bytes), &Budget::default()).unwrap()
        else {
            panic!("dictionary fixture");
        };
        dict
    }

    #[test]
    fn reference_resolution_charges_count_depth_memory_and_cancellation() {
        let dict = dictionary(b"<< /Filter 1 0 R >>");
        let lookup = |r: Reference, _: &Budget| {
            Ok(Some(match r.number() {
                1 => Value::Reference(Reference::new(2, 0)),
                _ => Value::Array(
                    [
                        Value::Name(Name::from("FlateDecode")),
                        Value::Name(Name::from("FlateDecode")),
                    ]
                    .into_iter()
                    .collect(),
                ),
            }))
        };
        for code in [
            LimitCode::StreamFilterCount,
            LimitCode::ObjectDepth,
            LimitCode::MemorySize,
        ] {
            let budget = Budget::default().with_limit(code, Some(1));
            assert_eq!(
                resolved(&dict, &lookup, &budget)
                    .unwrap_err()
                    .limit()
                    .unwrap()
                    .code(),
                code
            );
        }
        let token = CancellationToken::new();
        token.cancel();
        let budget = Budget::default().with_cancellation(token);
        assert_eq!(
            resolved(&dict, &lookup, &budget)
                .unwrap_err()
                .limit()
                .unwrap()
                .code(),
            LimitCode::Cancelled
        );
    }

    #[test]
    fn cross_reference_filter_entries_must_remain_direct() {
        let dict = dictionary(b"<< /Type /XRef /Filter [1 0 R] >>");
        let error = resolved(
            &dict,
            &|_, _| panic!("xref streams never follow a reference"),
            &Budget::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("must be direct"));
    }

    #[test]
    fn inline_filters_decode_hex_a85_flate_and_enforce_budgets() {
        let budget = Budget::default();
        assert_eq!(
            decode_inline_filters(&[], b"raw", None, &budget).unwrap(),
            Some(b"raw".to_vec())
        );
        assert_eq!(
            decode_inline_filters(&[b"AHx"], b"10 20\n30f>ignored", None, &budget).unwrap(),
            Some(vec![0x10, 0x20, 0x30, 0xf0])
        );
        assert_eq!(
            decode_inline_filters(&[b"A85"], b"z 9jqo^~>trailing", None, &budget).unwrap(),
            Some(b"\x00\x00\x00\x00Man ".to_vec())
        );
        // Partial ASCII85 tails (2..=4 digits -> 1..=3 bytes) and invalid inputs.
        assert_eq!(
            decode_inline_filters(&[b"ASCII85Decode"], b"5s~>", None, &budget).unwrap(),
            Some(b"A".to_vec())
        );
        assert_eq!(
            decode_inline_filters(&[b"A85"], b"!~>", None, &budget).unwrap(),
            None
        );
        assert_eq!(
            decode_inline_filters(&[b"A85"], b"!z~>", None, &budget).unwrap(),
            None
        );
        assert_eq!(
            decode_inline_filters(&[b"A85"], b"s8W-!~>", None, &budget).unwrap(),
            Some(vec![0xff, 0xff, 0xff, 0xff])
        );
        assert_eq!(
            decode_inline_filters(&[b"A85"], b"s8W-\"~>", None, &budget).unwrap(),
            None
        );
        assert_eq!(
            decode_inline_filters(&[b"LZWDecode"], b"abc", None, &budget).unwrap(),
            None
        );

        let payload = vec![0xAB_u8; 4096];
        let compressed = crate::save::deflate(&payload, 6, usize::MAX, &budget)
            .unwrap()
            .unwrap();
        assert_eq!(
            decode_inline_filters(&[b"Fl"], &compressed, Some(1024), &budget).unwrap(),
            Some(vec![0xAB; 1024])
        );
        assert_eq!(
            decode_inline_filters(&[b"FlateDecode"], b"not-deflate", Some(1024), &budget).unwrap(),
            None
        );

        let tight_stream = Budget::default().with_limit(LimitCode::DecompressedSize, Some(512));
        assert_eq!(
            decode_inline_filters(&[b"Fl"], &compressed, Some(4096), &tight_stream)
                .unwrap_err()
                .limit()
                .unwrap()
                .code(),
            LimitCode::DecompressedSize
        );

        let tight_total =
            Budget::default().with_limit(LimitCode::TotalDecompressedSize, Some(1000));
        assert_eq!(
            decode_inline_filters(&[b"Fl"], &compressed, Some(4096), &tight_total)
                .unwrap_err()
                .limit()
                .unwrap()
                .code(),
            LimitCode::TotalDecompressedSize
        );

        let tight_filters = Budget::default().with_limit(LimitCode::StreamFilterCount, Some(1));
        assert_eq!(
            decode_inline_filters(&[b"AHx", b"Fl"], b"789c", None, &tight_filters)
                .unwrap_err()
                .limit()
                .unwrap()
                .code(),
            LimitCode::StreamFilterCount
        );

        let token = CancellationToken::new();
        token.cancel();
        let cancelled = Budget::default().with_cancellation(token);
        assert_eq!(
            decode_inline_filters(&[b"Fl"], &compressed, Some(4096), &cancelled)
                .unwrap_err()
                .limit()
                .unwrap()
                .code(),
            LimitCode::Cancelled
        );
    }
}
