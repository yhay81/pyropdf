//! Budgeted sample-buffer pixel operations for PDF images: bit-depth
//! unpacking and packing (1/2/4/8/16-bit), nearest-neighbor resampling, and
//! soft-mask `/Matte` un-premultiplication.

use pyropdf_store::LimitExceeded;
use pyropdf_store::budget::{Budget, BudgetVec, LimitCode};

use super::DecodeError;

/// Stack scratch buffer size for chunked writes into a pre-reserved `BudgetVec`.
const SCRATCH_LEN: usize = 4096;

/// Copies `bytes` into `out` in bounded chunks while polling `budget`.
fn extend_polled(
    out: &mut BudgetVec<'_, u8>,
    bytes: &[u8],
    budget: &Budget,
) -> Result<(), DecodeError> {
    for chunk in bytes.chunks(65_536) {
        budget.poll()?;
        out.try_extend_from_slice(chunk)?;
    }
    Ok(())
}

/// Unpacks stored samples of `bits` (1, 2, 4, 8, or 16) into one byte per
/// sample, removing row padding.
///
/// Samples of 1, 2, and 4 bits scale linearly to `0..=255` unless `keep` is
/// true, which preserves raw sample values (such as palette indexes). 16-bit
/// big-endian samples keep their high byte.
pub fn unpack_samples<'b>(
    data: &[u8],
    width: u32,
    height: u32,
    components: u8,
    bits: u8,
    keep: bool,
    budget: &'b Budget,
) -> Result<BudgetVec<'b, u8>, DecodeError> {
    budget.poll()?;
    if components == 0 {
        return Err(DecodeError::Invalid(
            "component count must be positive".to_owned(),
        ));
    }
    if !matches!(bits, 1 | 2 | 4 | 8 | 16) {
        return Err(DecodeError::Invalid(format!(
            "unsupported bits per component: {bits}"
        )));
    }
    let count = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(usize::from(components)))
        .ok_or_else(|| LimitExceeded::new(LimitCode::MemorySize))?;
    if count == 0 || height == 0 {
        return Ok(BudgetVec::new(budget));
    }
    let height_usize =
        usize::try_from(height).map_err(|_| LimitExceeded::new(LimitCode::MemorySize))?;
    if bits == 8 {
        let needed = count.saturating_mul(height_usize);
        let slice = &data[..data.len().min(needed)];
        let mut out = BudgetVec::new(budget);
        out.try_reserve_exact(slice.len())?;
        extend_polled(&mut out, slice, budget)?;
        return Ok(out);
    }
    if bits == 16 {
        let needed_bytes = count.saturating_mul(height_usize).saturating_mul(2);
        let src = &data[..data.len().min(needed_bytes)];
        let out_len = src.len().div_ceil(2);
        let mut out = BudgetVec::new(budget);
        out.try_reserve_exact(out_len)?;
        let mut scratch = [0_u8; SCRATCH_LEN];
        for chunk in src.chunks(SCRATCH_LEN * 2) {
            budget.poll()?;
            let mut pos = 0_usize;
            for &high in chunk.iter().step_by(2) {
                scratch[pos] = high;
                pos += 1;
            }
            out.try_extend_from_slice(&scratch[..pos])?;
        }
        return Ok(out);
    }
    let stride = count
        .checked_mul(usize::from(bits))
        .ok_or_else(|| LimitExceeded::new(LimitCode::MemorySize))?
        .div_ceil(8);
    let rows = height_usize.min(data.len() / stride);
    let out_len = rows
        .checked_mul(count)
        .ok_or_else(|| LimitExceeded::new(LimitCode::MemorySize))?;
    let mut out = BudgetVec::new(budget);
    out.try_reserve_exact(out_len)?;
    let top = (1_u8 << bits) - 1;
    let scale = if keep { 1_u8 } else { 255 / top };
    let per_byte = 8 / usize::from(bits);
    let mut scratch = [0_u8; SCRATCH_LEN];
    let mut pos = 0_usize;
    for row_idx in 0..rows {
        if row_idx.is_multiple_of(256) {
            budget.poll()?;
        }
        let row_bytes = &data[row_idx * stride..(row_idx + 1) * stride];
        let mut emitted = 0_usize;
        'row: for &byte in row_bytes {
            for slot in 0..per_byte {
                if emitted == count {
                    break 'row;
                }
                let shift = 8 - usize::from(bits) * (slot + 1);
                scratch[pos] = ((byte >> shift) & top) * scale;
                pos += 1;
                emitted += 1;
                if pos == SCRATCH_LEN {
                    out.try_extend_from_slice(&scratch)?;
                    pos = 0;
                }
            }
        }
    }
    if pos > 0 {
        out.try_extend_from_slice(&scratch[..pos])?;
    }
    Ok(out)
}

/// Packs one-byte samples into rows of `width` samples at `bits` (1, 2, 4, or 8)
/// per sample, padding each row to whole bytes.
///
/// When `quantize` is true, 8-bit samples are rounded to the nearest level of
/// `bits` before packing.
pub fn pack_samples<'b>(
    data: &[u8],
    width: usize,
    bits: u8,
    quantize: bool,
    budget: &'b Budget,
) -> Result<BudgetVec<'b, u8>, DecodeError> {
    budget.poll()?;
    if width == 0 {
        return Err(DecodeError::Invalid(
            "sample row width must be positive".to_owned(),
        ));
    }
    if !matches!(bits, 1 | 2 | 4 | 8) {
        return Err(DecodeError::Invalid(format!(
            "unsupported bits per component: {bits}"
        )));
    }
    if bits == 8 {
        let mut out = BudgetVec::new(budget);
        out.try_reserve_exact(data.len())?;
        extend_polled(&mut out, data, budget)?;
        return Ok(out);
    }
    let per_byte = 8 / usize::from(bits);
    let stride = width.div_ceil(per_byte);
    let rows = data.len().div_ceil(width);
    let out_len = rows
        .checked_mul(stride)
        .ok_or_else(|| LimitExceeded::new(LimitCode::MemorySize))?;
    let mut out = BudgetVec::new(budget);
    out.try_reserve_exact(out_len)?;
    let top = (1_u8 << bits) - 1;
    let levels: [u8; 256] =
        std::array::from_fn(|value| ((value * usize::from(top) + 127) / 255) as u8);
    let mut scratch = [0_u8; SCRATCH_LEN];
    let mut pos = 0_usize;
    for (row_idx, row) in data.chunks(width).enumerate() {
        if row_idx.is_multiple_of(256) {
            budget.poll()?;
        }
        for byte_idx in 0..stride {
            let mut packed = 0_u8;
            for slot in 0..per_byte {
                let sample_idx = byte_idx * per_byte + slot;
                if let Some(&raw) = row.get(sample_idx) {
                    let sample = if quantize {
                        levels[usize::from(raw)]
                    } else {
                        raw & top
                    };
                    packed |= sample << (8 - usize::from(bits) * (slot + 1));
                }
            }
            scratch[pos] = packed;
            pos += 1;
            if pos == SCRATCH_LEN {
                out.try_extend_from_slice(&scratch)?;
                pos = 0;
            }
        }
    }
    if pos > 0 {
        out.try_extend_from_slice(&scratch[..pos])?;
    }
    Ok(out)
}

/// Resamples `width` by `height` interleaved `components`-byte samples to
/// `target_width` by `target_height` using nearest-neighbor sampling, which
/// preserves exact sample values (such as palette indexes).
pub fn nearest_resample<'b>(
    data: &[u8],
    width: u32,
    height: u32,
    components: u8,
    target_width: u32,
    target_height: u32,
    budget: &'b Budget,
) -> Result<BudgetVec<'b, u8>, DecodeError> {
    budget.poll()?;
    if width == 0 || height == 0 || target_width == 0 || target_height == 0 || components == 0 {
        return Err(DecodeError::Invalid(
            "image dimensions and component count must be positive".to_owned(),
        ));
    }
    let comps = usize::from(components);
    let width_usize =
        usize::try_from(width).map_err(|_| LimitExceeded::new(LimitCode::MemorySize))?;
    let height_usize =
        usize::try_from(height).map_err(|_| LimitExceeded::new(LimitCode::MemorySize))?;
    let stride = width_usize
        .checked_mul(comps)
        .ok_or_else(|| LimitExceeded::new(LimitCode::MemorySize))?;
    let expected_in = stride
        .checked_mul(height_usize)
        .ok_or_else(|| LimitExceeded::new(LimitCode::MemorySize))?;
    if data.len() < expected_in {
        return Err(DecodeError::Invalid(
            "the sample buffer holds fewer bytes than its dimensions need".to_owned(),
        ));
    }

    let tw_usize =
        usize::try_from(target_width).map_err(|_| LimitExceeded::new(LimitCode::MemorySize))?;
    let th_usize =
        usize::try_from(target_height).map_err(|_| LimitExceeded::new(LimitCode::MemorySize))?;
    let out_len = tw_usize
        .checked_mul(th_usize)
        .and_then(|pixels| pixels.checked_mul(comps))
        .ok_or_else(|| LimitExceeded::new(LimitCode::MemorySize))?;

    let mut xs = BudgetVec::new(budget);
    xs.try_reserve_exact(tw_usize)?;
    let w64 = u64::from(width);
    let tw64 = u64::from(target_width);
    for x in 0..target_width {
        if x.is_multiple_of(4096) {
            budget.poll()?;
        }
        let sx = (((2 * u64::from(x) + 1) * w64) / (2 * tw64)).min(w64 - 1) as usize;
        xs.try_push(sx * comps)?;
    }

    let mut out = BudgetVec::new(budget);
    out.try_reserve_exact(out_len)?;
    let h64 = u64::from(height);
    let th64 = u64::from(target_height);
    let mut scratch = [0_u8; SCRATCH_LEN];
    let mut pos = 0_usize;
    for y in 0..target_height {
        if y.is_multiple_of(256) {
            budget.poll()?;
        }
        let sy = (((2 * u64::from(y) + 1) * h64) / (2 * th64)).min(h64 - 1) as usize;
        let row = &data[sy * stride..(sy + 1) * stride];
        for &x_off in xs.as_slice() {
            let sample = &row[x_off..x_off + comps];
            if comps <= SCRATCH_LEN {
                if pos + comps > SCRATCH_LEN {
                    out.try_extend_from_slice(&scratch[..pos])?;
                    pos = 0;
                }
                scratch[pos..pos + comps].copy_from_slice(sample);
                pos += comps;
            } else {
                out.try_extend_from_slice(sample)?;
            }
        }
    }
    if pos > 0 {
        out.try_extend_from_slice(&scratch[..pos])?;
    }
    Ok(out)
}

/// Converts samples premultiplied with a soft mask `/Matte` color into
/// straight samples: `c = m + (c' - m) / a` (ISO 32000-2 11.6.5.3).
///
/// Pixels with `alpha == 0` or `alpha == 255` keep their samples unchanged.
/// Uses IEEE-754 round-half-to-even (`round_ties_even`) matching Python `round()`.
pub fn unmatte_samples<'b>(
    color: &[u8],
    alpha: &[u8],
    matte: &[f64],
    components: u8,
    budget: &'b Budget,
) -> Result<BudgetVec<'b, u8>, DecodeError> {
    budget.poll()?;
    if components == 0 {
        return Err(DecodeError::Invalid(
            "component count must be positive".to_owned(),
        ));
    }
    let comps = usize::from(components);
    let expected = alpha
        .len()
        .checked_mul(comps)
        .ok_or_else(|| LimitExceeded::new(LimitCode::MemorySize))?;
    if color.len() != expected {
        return Err(DecodeError::Invalid(
            "color and alpha sample lengths do not match".to_owned(),
        ));
    }
    let mut mattes = BudgetVec::new(budget);
    let matte_count = matte.len().min(comps);
    mattes.try_reserve_exact(matte_count)?;
    for &raw in &matte[..matte_count] {
        let clamped = if raw.is_nan() {
            0.0
        } else {
            raw.clamp(0.0, 1.0)
        };
        mattes.try_push((255.0 * clamped).round_ties_even() as i32)?;
    }

    let mut out = BudgetVec::new(budget);
    out.try_reserve_exact(color.len())?;
    extend_polled(&mut out, color, budget)?;

    for (pixel_idx, (pixel, &opacity)) in out
        .as_mut_slice()
        .chunks_exact_mut(comps)
        .zip(alpha.iter())
        .enumerate()
    {
        if pixel_idx.is_multiple_of(16_384) {
            budget.poll()?;
        }
        if opacity == 0 || opacity == 255 {
            continue;
        }
        let op = f64::from(opacity);
        for (sample, &m) in pixel.iter_mut().zip(mattes.as_slice()) {
            let val =
                (f64::from(m) + f64::from((i32::from(*sample) - m) * 255) / op).round_ties_even();
            *sample = val.clamp(0.0, 255.0) as u8;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use pyropdf_store::budget::{CancellationToken, LimitCode};

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn pack_and_unpack_round_trip_all_bit_depths(
            bits in prop_oneof![Just(1_u8), Just(2_u8), Just(4_u8), Just(8_u8)],
            width in 1_u32..=37,
            height in 1_u32..=19,
            components in 1_u8..=4,
            seed in any::<u8>(),
        ) {
            let budget = Budget::default();
            let top = (1_u16 << bits) - 1;
            let row_samples = width as usize * usize::from(components);
            let total = row_samples * height as usize;
            let samples: Vec<u8> = (0..total)
                .map(|i| ((i * 31 + usize::from(seed)) % usize::from(top + 1)) as u8)
                .collect();

            let packed = pack_samples(&samples, row_samples, bits, false, &budget).unwrap();
            let unpacked = unpack_samples(&packed, width, height, components, bits, true, &budget).unwrap();
            prop_assert_eq!(unpacked.as_slice(), samples.as_slice());

            if bits < 8 {
                let scaled = unpack_samples(&packed, width, height, components, bits, false, &budget).unwrap();
                let factor = 255 / (top as u8);
                let expected: Vec<u8> = samples.iter().map(|&s| s * factor).collect();
                prop_assert_eq!(scaled.as_slice(), expected.as_slice());
            }
        }

        #[test]
        fn nearest_resample_preserves_sample_alphabet(
            width in 1_u32..=24,
            height in 1_u32..=24,
            target_width in 1_u32..=24,
            target_height in 1_u32..=24,
            components in 1_u8..=4,
            seed in any::<u8>(),
        ) {
            let budget = Budget::default();
            let total = width as usize * height as usize * usize::from(components);
            let data: Vec<u8> = (0..total)
                .map(|i| ((i * 17 + usize::from(seed)) % 7) as u8)
                .collect();
            let resampled = nearest_resample(
                &data,
                width,
                height,
                components,
                target_width,
                target_height,
                &budget,
            )
            .unwrap();
            prop_assert_eq!(
                resampled.len(),
                target_width as usize * target_height as usize * usize::from(components)
            );
            for pixel in resampled.chunks_exact(usize::from(components)) {
                prop_assert!(data.chunks_exact(usize::from(components)).any(|src| src == pixel));
            }
        }
    }

    #[test]
    fn unpack_16_bit_keeps_high_bytes_and_pack_quantizes() {
        let budget = Budget::default();
        let data = [0x12, 0x34, 0xAB, 0xCD, 0xFF, 0x00, 0x01, 0xFE];
        let unpacked = unpack_samples(&data, 2, 2, 1, 16, false, &budget).unwrap();
        assert_eq!(unpacked.as_slice(), &[0x12, 0xAB, 0xFF, 0x01]);

        // Quantized 2-bit packing rounds (v * 3 + 127) / 255
        let src = [0, 85, 170, 255];
        let packed = pack_samples(&src, 4, 2, true, &budget).unwrap();
        assert_eq!(packed.as_slice(), &[0b00_01_10_11]);
    }

    #[test]
    fn unmatte_matches_python_tie_to_even_rounding_and_preserves_0_and_255() {
        let budget = Budget::default();
        // opacity = 6, m = 0, sample = 1 -> 255 / 6 = 42.5 -> round_ties_even(42.5) = 42
        // opacity = 10, m = 0, sample = 3 -> 765 / 10 = 76.5 -> round_ties_even(76.5) = 76
        // opacity = 0 -> unchanged; opacity = 255 -> unchanged
        let color = [1, 3, 99, 200];
        let alpha = [6, 10, 0, 255];
        let out = unmatte_samples(&color, &alpha, &[0.0], 1, &budget).unwrap();
        assert_eq!(out.as_slice(), &[42, 76, 99, 200]);

        // Matte half-way: 0.5 -> 255 * 0.5 = 127.5 -> 128; NaN treated as 0
        let c2 = [128, 200];
        let a2 = [128];
        let out2 = unmatte_samples(&c2, &a2, &[0.5, f64::NAN], 2, &budget).unwrap();
        assert_eq!(out2.as_slice(), &[128, 255]);
    }

    #[test]
    fn sample_operations_enforce_budget_memory_and_cancellation() {
        let tight = Budget::default().with_limit(LimitCode::MemorySize, Some(8));
        assert!(matches!(
            unpack_samples(&[0xFF; 32], 16, 2, 1, 8, false, &tight),
            Err(DecodeError::Limit(r)) if r.code() == LimitCode::MemorySize
        ));
        assert!(matches!(
            pack_samples(&[1; 64], 8, 2, false, &tight),
            Err(DecodeError::Limit(r)) if r.code() == LimitCode::MemorySize
        ));
        assert!(matches!(
            nearest_resample(&[0; 16], 4, 4, 1, 8, 8, &tight),
            Err(DecodeError::Limit(r)) if r.code() == LimitCode::MemorySize
        ));
        assert!(matches!(
            unmatte_samples(&[0; 32], &[128; 32], &[0.0], 1, &tight),
            Err(DecodeError::Limit(r)) if r.code() == LimitCode::MemorySize
        ));

        let token = CancellationToken::new();
        token.cancel();
        let cancelled = Budget::default().with_cancellation(token);
        assert!(matches!(
            unpack_samples(&[0; 4], 2, 2, 1, 8, false, &cancelled),
            Err(DecodeError::Limit(r)) if r.code() == LimitCode::Cancelled
        ));
        assert!(matches!(
            pack_samples(&[0; 4], 2, 2, false, &cancelled),
            Err(DecodeError::Limit(r)) if r.code() == LimitCode::Cancelled
        ));
        assert!(matches!(
            nearest_resample(&[0; 4], 2, 2, 1, 1, 1, &cancelled),
            Err(DecodeError::Limit(r)) if r.code() == LimitCode::Cancelled
        ));
        assert!(matches!(
            unmatte_samples(&[0; 4], &[128; 4], &[0.0], 1, &cancelled),
            Err(DecodeError::Limit(r)) if r.code() == LimitCode::Cancelled
        ));
    }
}
