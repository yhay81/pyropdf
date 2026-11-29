//! Checked ranges into the immutable input of a PDF signature (ISO 32000-2 §12.8.1).

use std::ops::Range;

use pyropdf_store::LimitExceeded;
use pyropdf_store::budget::{Budget, BudgetVec};
use pyropdf_store::index::Index;
use pyropdf_store::value::Bytes;

use super::Error;

/// A validated pair of ranges and the bytes of the original revision that they select.
pub struct SignedRanges {
    data: Bytes,
    first: Range<usize>,
    second: Range<usize>,
    starts_at_origin: bool,
}

impl SignedRanges {
    /// Resolves file-relative offsets without overflowing or admitting overlaps.
    pub fn new(data: Bytes, origin: usize, raw: [i128; 4]) -> Result<Self, &'static str> {
        const OUTSIDE: &str = "the /ByteRange is outside the document or overlaps";
        if raw.iter().any(|&value| value < 0) {
            return Err("the /ByteRange contains negative values");
        }
        let [start, first, second, length] = raw;
        let offset = |value| {
            usize::try_from(value)
                .ok()
                .and_then(|n| n.checked_add(origin))
                .ok_or(OUTSIDE)
        };
        let a = offset(start)?;
        let b = offset(start.checked_add(first).ok_or(OUTSIDE)?)?;
        let c = offset(second)?;
        let end = offset(second.checked_add(length).ok_or(OUTSIDE)?)?;
        if b > c || end > data.len() {
            return Err(OUTSIDE);
        }
        Ok(Self {
            data,
            first: a..b,
            second: c..end,
            starts_at_origin: start == 0,
        })
    }

    /// The input slices, retained by the original store and contiguous only within each range.
    #[must_use]
    pub fn parts(&self) -> [&[u8]; 2] {
        [
            &self.data[self.first.clone()],
            &self.data[self.second.clone()],
        ]
    }

    /// Hashes both ranges without copying; runtime-specific legacy algorithms can be handled by the caller.
    pub fn digest(&self, name: &str, budget: &Budget) -> Result<Option<Vec<u8>>, LimitExceeded> {
        super::DigestAlgorithm::named(name)
            .map(|algorithm| algorithm.digest_with(&self.parts(), || budget.poll()))
            .transpose()
    }

    /// Whether the signed ranges start at the file origin and enclose a hexadecimal string.
    #[must_use]
    pub fn encloses_contents(&self) -> bool {
        let gap = &self.data[self.first.end..self.second.start];
        self.starts_at_origin && gap.starts_with(b"<") && gap.ends_with(b">")
    }

    /// Decodes the excluded hexadecimal digits, allowing ASCII whitespace between complete bytes.
    pub fn contents<'b>(&self, budget: &'b Budget) -> Result<BudgetVec<'b, u8>, Error> {
        let invalid = || {
            Error::Invalid(
                "the /Contents between the byte ranges is not a hexadecimal string".into(),
            )
        };
        let gap = &self.data[self.first.end..self.second.start];
        let digits = gap.get(1..gap.len().saturating_sub(1)).unwrap_or_default();
        let mut out = BudgetVec::new(budget);
        let mut high = None;
        for chunk in digits.chunks(64 * 1024) {
            budget.poll().map_err(Error::Limit)?;
            for &byte in chunk {
                if high.is_none() && (byte.is_ascii_whitespace() || byte == 0x0b) {
                    continue;
                }
                let nibble = match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    b'A'..=b'F' => byte - b'A' + 10,
                    _ => return Err(invalid()),
                };
                if let Some(first) = high.take() {
                    out.try_push(first << 4 | nibble).map_err(Error::Limit)?;
                } else {
                    high = Some(nibble);
                }
            }
        }
        if high.is_some() {
            return Err(invalid());
        }
        Ok(out)
    }
}

/// Finds a revision whose end differs from the signed end only by CR/LF bytes.
pub fn revision(
    index: &Index,
    signed_end: i128,
    budget: &Budget,
) -> Result<Option<usize>, LimitExceeded> {
    let Some(end) = usize::try_from(signed_end)
        .ok()
        .and_then(|n| n.checked_add(index.origin()))
    else {
        return Ok(None);
    };
    for (number, revision) in index.revisions().iter().enumerate() {
        budget.poll()?;
        if let Some(suffix) = revision.end().and_then(|last| index.bytes().get(end..last)) {
            for chunk in suffix.chunks(64 * 1024) {
                budget.poll()?;
                if chunk.iter().any(|byte| !matches!(byte, b'\r' | b'\n')) {
                    // All later revisions contain this same non-newline byte.
                    return Ok(None);
                }
            }
            return Ok(Some(number));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyropdf_store::budget::LimitCode;

    fn sample() -> Bytes {
        Bytes::from(b"!AB<01 23>CD".to_vec())
    }

    #[test]
    fn respects_the_header_origin_and_hexadecimal_byte_boundaries() {
        let budget = Budget::default();
        let ranges = SignedRanges::new(sample(), 1, [0, 2, 9, 2]).unwrap();
        assert!(ranges.encloses_contents());
        assert_eq!(ranges.parts(), [b"AB", b"CD"]);
        assert_eq!(ranges.contents(&budget).unwrap().as_slice(), [1, 0x23]);
        let broken = SignedRanges::new(Bytes::from(b"A<0 1>B".to_vec()), 0, [0, 1, 6, 1]).unwrap();
        assert!(matches!(broken.contents(&budget), Err(Error::Invalid(_))));
    }

    #[test]
    fn refuses_overlapping_overflowing_and_unbudgeted_ranges() {
        for raw in [
            [0, 4, 2, 2],
            [0, 1, i128::MAX, 1],
            [0, -1, 0, 0],
            [0, 0, 0, 100],
        ] {
            assert!(SignedRanges::new(sample(), 1, raw).is_err());
        }
        let ranges = SignedRanges::new(sample(), 1, [0, 2, 9, 2]).unwrap();
        let tiny = Budget::default().with_limit(LimitCode::MemorySize, Some(0));
        assert!(matches!(ranges.contents(&tiny), Err(Error::Limit(_))));
    }
}
