//! Sample conversion for PDF inline-image rewriting. Device CMYK uses the
//! additive ink equations for rewriting, distinct from display rendering.

use pyropdf_store::LimitExceeded;
use pyropdf_store::budget::{Budget, BudgetVec};

use super::{Colorspace, DeviceCurve};

/// Enumerates used 8-bit tint or palette codes in their original encounter order.
/// A missing or unsupported entry matters only when the image actually uses it.
pub fn used_codes<'b>(data: &[u8], budget: &'b Budget) -> Result<BudgetVec<'b, u8>, LimitExceeded> {
    budget.poll()?;
    let mut seen = [false; 256];
    let mut out = BudgetVec::new(budget);
    for block in data.chunks(1024) {
        budget.poll()?;
        for &code in block {
            if !std::mem::replace(&mut seen[usize::from(code)], true) {
                out.try_push(code)?;
                if out.len() == 256 {
                    return Ok(out);
                }
            }
        }
    }
    Ok(out)
}

/// A PDF device space or the already-resolved palette of a one-component
/// Indexed or Separation space. Palette entries contain target samples.
pub enum InlineSource<'a> {
    Device(Colorspace),
    Palette(&'a [u8]),
}

/// Precision of floating-point sum used by the calling Python runtime.
/// Python 3.12 introduced compensated summation, which can change a gray
/// result by one byte at an exact rounding boundary.
pub enum GraySum {
    Sequential,
    Compensated,
}

impl GraySum {
    fn luma(&self, rgb: [f64; 3]) -> f64 {
        let [r, g, b] = rgb;
        let terms = [0.299 * r, 0.587 * g, 0.114 * b];
        if matches!(self, Self::Sequential) {
            return (terms[0] + terms[1]) + terms[2];
        }
        let mut sum: f64 = 0.0;
        let mut correction = 0.0;
        for value in terms {
            let next = sum + value;
            correction += if sum >= value {
                (sum - next) + value
            } else {
                (value - next) + sum
            };
            sum = next;
        }
        sum + correction
    }
}

/// Color conversion options captured once for an inline image.
pub struct InlineConversion<'a> {
    pub source: InlineSource<'a>,
    pub target: Colorspace,
    pub black: Option<&'a DeviceCurve>,
    pub removal: Option<&'a DeviceCurve>,
    pub gray_sum: GraySum,
}

fn to_byte(value: f64) -> u8 {
    (value * 255.0).round_ties_even() as u8
}

impl InlineConversion<'_> {
    fn device(
        &self,
        source: Colorspace,
        pixel: &[u8],
        ink_cache: &mut [Option<(f64, f64)>; 256],
    ) -> Option<[u8; 4]> {
        let norm = |i: usize| f64::from(pixel[i]) / 255.0;
        if source == self.target {
            let mut result = [0; 4];
            result[..pixel.len()].copy_from_slice(pixel);
            return Some(result);
        }
        let rgb = match source {
            Colorspace::Gray => [norm(0); 3],
            Colorspace::Rgb => [norm(0), norm(1), norm(2)],
            Colorspace::Cmyk => [0, 1, 2].map(|i| 1.0 - (norm(i) + norm(3)).min(1.0)),
        };
        Some(match self.target {
            Colorspace::Gray => [to_byte(self.gray_sum.luma(rgb)), 0, 0, 0],
            Colorspace::Rgb => [to_byte(rgb[0]), to_byte(rgb[1]), to_byte(rgb[2]), 0],
            Colorspace::Cmyk => {
                let [c, m, y] = rgb.map(|v| 1.0 - v);
                let k = c.min(m).min(y);
                let (black, removal) = if source == Colorspace::Rgb
                    && (self.black.is_some() || self.removal.is_some())
                {
                    // Every curve sees one of at most 256 input values on this path.
                    let key = usize::from(pixel[0].max(pixel[1]).max(pixel[2]));
                    if let Some(cached) = ink_cache[key] {
                        cached
                    } else {
                        let curve = |f: Option<&DeviceCurve>| {
                            f.map_or(Some(k), |f| f.evaluate(k as f32).map(f64::from))
                        };
                        let pair = (
                            curve(self.black)?.clamp(0.0, 1.0),
                            curve(self.removal)?.clamp(-1.0, 1.0),
                        );
                        ink_cache[key] = Some(pair);
                        pair
                    }
                } else {
                    (k, k)
                };
                [
                    to_byte((c - removal).clamp(0.0, 1.0)),
                    to_byte((m - removal).clamp(0.0, 1.0)),
                    to_byte((y - removal).clamp(0.0, 1.0)),
                    to_byte(black),
                ]
            }
        })
    }

    /// Convert exactly the declared pixels, ignoring any trailing input bytes.
    /// A short buffer, invalid palette or unevaluable curve leaves the image untouched.
    pub fn samples<'b>(
        &self,
        data: &[u8],
        pixels: usize,
        budget: &'b Budget,
    ) -> Result<Option<BudgetVec<'b, u8>>, LimitExceeded> {
        budget.poll()?;
        let width = self.target.components();
        let step = match self.source {
            InlineSource::Device(space) => space.components(),
            InlineSource::Palette(table) if table.len() == 256 * width => 1,
            InlineSource::Palette(_) => return Ok(None),
        };
        let Some(data) = pixels.checked_mul(step).and_then(|end| data.get(..end)) else {
            return Ok(None);
        };
        let Some(size) = pixels.checked_mul(width) else {
            return Ok(None);
        };
        let mut out = BudgetVec::new(budget);
        out.try_reserve_exact(size)?;
        let mut scratch = [0; 4096];
        let mut ink_cache = [None; 256];
        for block in data.chunks(1024 * step) {
            budget.poll()?;
            let len = block.len() / step * width;
            for (pixel, dest) in block
                .chunks_exact(step)
                .zip(scratch[..len].chunks_exact_mut(width))
            {
                match self.source {
                    InlineSource::Device(space) => {
                        let Some(color) = self.device(space, pixel, &mut ink_cache) else {
                            return Ok(None);
                        };
                        dest.copy_from_slice(&color[..width]);
                    }
                    InlineSource::Palette(table) => {
                        let at = usize::from(pixel[0]) * width;
                        dest.copy_from_slice(&table[at..at + width]);
                    }
                }
            }
            out.try_extend_from_slice(&scratch[..len])?;
        }
        budget.poll()?;
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyropdf_store::budget::{CancellationToken, LimitCode};

    #[test]
    fn conversion_checks_the_operation_budget() {
        let conversion = InlineConversion {
            source: InlineSource::Device(Colorspace::Gray),
            target: Colorspace::Cmyk,
            black: None,
            removal: None,
            gray_sum: GraySum::Compensated,
        };
        let limited = Budget::default().with_limit(LimitCode::MemorySize, Some(32));
        assert!(matches!(conversion.samples(&[0; 16], 16, &limited),
            Err(error) if error.code() == LimitCode::MemorySize));
        let token = CancellationToken::new();
        token.cancel();
        let cancelled = Budget::default().with_cancellation(token);
        assert!(matches!(conversion.samples(&[0; 16], 16, &cancelled),
            Err(error) if error.code() == LimitCode::Cancelled));
        assert!(matches!(used_codes(&[0; 16], &cancelled),
            Err(error) if error.code() == LimitCode::Cancelled));
    }
}
