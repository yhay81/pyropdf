//! Bounded binary header inspection for JPEG, JPEG 2000, and PNG images.

use pyropdf_store::budget::Budget;

use super::DecodeError;

mod placement;
pub use placement::{Placement, image_placement};

/// PNG file signature (ISO/IEC 15948).
pub const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Minimum byte length for PNG signature plus `IHDR` header (width and height).
const MIN_PNG_IHDR_BYTES: usize = 24;

/// JPEG 2000 file signature box (ISO/IEC 15444-1).
pub const JP2_SIGNATURE: &[u8; 12] = b"\x00\x00\x00\x0cjP  \r\n\x87\n";

/// JPEG 2000 codestream `SOC` + `SIZ` marker prefix.
pub const J2K_SIGNATURE: &[u8; 4] = b"\xff\x4f\xff\x51";

/// UUID payload prefix identifying Exif TIFF metadata inside a JP2 `uuid` box.
const JP2_EXIF_UUID: &[u8; 16] = b"JpgTiffExif->JP2";

/// Maximum number of JP2 boxes inspected at one box level.
const MAX_JP2_BOXES: usize = 1024;

/// Maximum number of JPEG marker segments inspected before giving up.
const MAX_JPEG_MARKERS: usize = 65_536;

/// Returns whether `marker` is a JPEG Start Of Frame marker (ITU T.81 table B.1).
const fn is_jpeg_frame_marker(marker: u8) -> bool {
    matches!(
        marker,
        0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
    )
}

/// Returns a JPEG's `(width, height, components, adobe_app14)` from its frame
/// header without decoding pixel data, polling `budget` during the walk.
pub fn jpeg_frame(data: &[u8], budget: &Budget) -> Result<(u32, u32, u8, bool), DecodeError> {
    inspect_jpeg(data, budget, None)
}

/// State at a marker boundary. Scans end at the first entropy-coded scan or EOI.
#[derive(Clone, Copy)]
struct JpegSegments<'a> {
    rest: &'a [u8],
    markers: usize,
}

impl<'a> JpegSegments<'a> {
    fn next(
        &mut self,
        budget: &Budget,
        skip_stuffed_zero: bool,
    ) -> Result<Option<(u8, &'a [u8])>, DecodeError> {
        if self.markers.is_multiple_of(256) {
            budget.poll()?;
        }
        let Some(mut rest) = self.rest.strip_prefix(&[0xff]) else {
            return Ok(None);
        };
        while let Some(next) = rest.strip_prefix(&[0xff]) {
            if rest.len().is_multiple_of(65_536) {
                budget.poll()?;
            }
            rest = next;
        }
        let Some((&marker, rest)) = rest.split_first() else {
            return Ok(None);
        };
        if marker == 0xda || marker == 0xd9 {
            return Ok(None);
        }
        self.markers += 1;
        if (marker == 0 && skip_stuffed_zero) || marker == 1 || (0xd0..=0xd7).contains(&marker) {
            self.rest = rest;
            return Ok(Some((marker, &[])));
        }
        let Some(&length) = rest.first_chunk::<2>() else {
            return Ok(None);
        };
        let Some(size) = usize::from(u16::from_be_bytes(length)).checked_sub(2) else {
            return Ok(None);
        };
        // A truncated payload can still have a complete frame or density header.
        let (body, tail) = rest[2..].split_at(size.min(rest.len() - 2));
        self.rest = tail;
        Ok(Some((marker, body)))
    }
}

fn inspect_jpeg(
    data: &[u8],
    budget: &Budget,
    mut placement: Option<&mut placement::Metadata>,
) -> Result<(u32, u32, u8, bool), DecodeError> {
    budget.poll()?;
    let missing = || DecodeError::Invalid("the JPEG data has no frame header".to_owned());
    let mut segments = JpegSegments {
        rest: data.strip_prefix(&[0xff, 0xd8]).ok_or_else(missing)?,
        markers: 0,
    };
    let mut adobe = false;
    let mut frame = None;
    while frame.is_some() || segments.markers < MAX_JPEG_MARKERS {
        let mut before = segments;
        let Some((marker, body)) = segments.next(budget, true)? else {
            break;
        };
        if marker == 0
            && let Some(info) = placement.take()
        {
            // Before a scan, a stuffed zero is malformed. Frame detection has
            // historically skipped it, while density lookup treats it as a
            // length-bearing segment. Fork only this malformed tail.
            while let Some((kind, bytes)) = before.next(budget, false)? {
                info.jpeg_segment(kind, bytes, budget)?;
            }
            if frame.is_some() {
                break;
            }
        } else if let Some(info) = placement.as_deref_mut() {
            info.jpeg_segment(marker, body, budget)?;
        }
        if marker == 0xee && body.starts_with(b"Adobe") {
            adobe = true;
        }
        if frame.is_none() && is_jpeg_frame_marker(marker) && body.len() >= 6 {
            let height = u32::from(u16::from_be_bytes([body[1], body[2]]));
            let width = u32::from(u16::from_be_bytes([body[3], body[4]]));
            if width == 0 || height == 0 {
                return Err(DecodeError::Invalid(
                    "the JPEG frame header has non-positive dimensions".to_owned(),
                ));
            }
            frame = Some((width, height, body[5], adobe));
            if placement.is_none() {
                break;
            }
        }
    }
    frame.ok_or_else(missing)
}

/// Walks ISO/IEC 15444-1 JP2 boxes inside `data`, bounded by `MAX_JP2_BOXES`
/// and polling `budget` on each box. Stops early if `visit` returns `Ok(false)`.
fn walk_jp2_boxes<'a>(
    data: &'a [u8],
    budget: &Budget,
    mut visit: impl FnMut([u8; 4], &'a [u8]) -> Result<bool, DecodeError>,
) -> Result<(), DecodeError> {
    let mut at = 0_usize;
    let mut seen = 0_usize;
    while at + 8 <= data.len() && seen < MAX_JP2_BOXES {
        budget.poll()?;
        let lbox = u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
        let tbox = [data[at + 4], data[at + 5], data[at + 6], data[at + 7]];
        let (header, box_end) = if lbox == 0 {
            (8_usize, data.len())
        } else if lbox == 1 {
            if at + 16 > data.len() {
                break;
            }
            let xlbox = u64::from_be_bytes([
                data[at + 8],
                data[at + 9],
                data[at + 10],
                data[at + 11],
                data[at + 12],
                data[at + 13],
                data[at + 14],
                data[at + 15],
            ]);
            let Ok(xlbox) = usize::try_from(xlbox) else {
                break;
            };
            let Some(end) = at.checked_add(xlbox) else {
                break;
            };
            if xlbox < 16 || end > data.len() {
                break;
            }
            (16_usize, end)
        } else {
            let lbox = lbox as usize;
            let Some(end) = at.checked_add(lbox) else {
                break;
            };
            if lbox < 8 || end > data.len() {
                break;
            }
            (8_usize, end)
        };
        if !visit(tbox, &data[at + header..box_end])? {
            break;
        }
        at = box_end;
        seen += 1;
    }
    Ok(())
}

/// Returns `(width, height)` from a JPEG 2000 codestream starting with `SOC` + `SIZ`.
fn j2k_codestream_size(data: &[u8], budget: &Budget) -> Result<(u32, u32), DecodeError> {
    budget.poll()?;
    if !data.starts_with(J2K_SIGNATURE) || data.len() < 24 {
        return Err(DecodeError::Invalid(
            "the JPEG 2000 data has no image header".to_owned(),
        ));
    }
    let xsiz = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);
    let ysiz = u32::from_be_bytes([data[12], data[13], data[14], data[15]]);
    let xosiz = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let yosiz = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    match (
        xsiz.checked_sub(xosiz).filter(|&w| w > 0),
        ysiz.checked_sub(yosiz).filter(|&h| h > 0),
    ) {
        (Some(width), Some(height)) => Ok((width, height)),
        _ => Err(DecodeError::Invalid(
            "the JPEG 2000 codestream header has non-positive dimensions".to_owned(),
        )),
    }
}

/// Returns `(width, height)` of JPEG 2000 data, either a JP2 file or a raw codestream.
pub fn jpx_size(data: &[u8], budget: &Budget) -> Result<(u32, u32), DecodeError> {
    budget.poll()?;
    if data.starts_with(JP2_SIGNATURE) {
        let mut ihdr_size: Option<(u32, u32)> = None;
        let mut codestream: Option<&[u8]> = None;
        walk_jp2_boxes(data, budget, |tbox, payload| {
            if &tbox == b"jp2h" {
                let mut found_bad = false;
                walk_jp2_boxes(payload, budget, |sub_type, sub_payload| {
                    if &sub_type == b"ihdr" && sub_payload.len() >= 8 {
                        let height = u32::from_be_bytes([
                            sub_payload[0],
                            sub_payload[1],
                            sub_payload[2],
                            sub_payload[3],
                        ]);
                        let width = u32::from_be_bytes([
                            sub_payload[4],
                            sub_payload[5],
                            sub_payload[6],
                            sub_payload[7],
                        ]);
                        if width > 0 && height > 0 {
                            ihdr_size = Some((width, height));
                        } else {
                            found_bad = true;
                        }
                        return Ok(false);
                    }
                    Ok(true)
                })?;
                if found_bad {
                    return Err(DecodeError::Invalid(
                        "the JPEG 2000 image header has non-positive dimensions".to_owned(),
                    ));
                }
                if ihdr_size.is_some() {
                    return Ok(false);
                }
            } else if &tbox == b"jp2c" && codestream.is_none() {
                codestream = Some(payload);
            }
            Ok(true)
        })?;
        if let Some(size) = ihdr_size {
            return Ok(size);
        }
        if let Some(codestream) = codestream {
            return j2k_codestream_size(codestream, budget);
        }
        return Err(DecodeError::Invalid(
            "the JPEG 2000 data has no image header".to_owned(),
        ));
    }
    j2k_codestream_size(data, budget)
}

/// Returns the Exif TIFF payload from a JP2 `uuid` box, or `None` if absent.
pub fn jp2_exif<'a>(data: &'a [u8], budget: &Budget) -> Result<Option<&'a [u8]>, DecodeError> {
    budget.poll()?;
    if !data.starts_with(JP2_SIGNATURE) {
        return Ok(None);
    }
    let mut found = None;
    walk_jp2_boxes(data, budget, |tbox, payload| {
        if &tbox == b"uuid"
            && let Some(body) = payload.strip_prefix(JP2_EXIF_UUID)
        {
            found = Some(body.strip_prefix(b"Exif\x00\x00").unwrap_or(body));
            return Ok(false);
        }
        Ok(true)
    })?;
    Ok(found)
}

/// Returns `(width, height)` from a PNG `IHDR` chunk without decoding pixels.
pub fn png_size(data: &[u8], budget: &Budget) -> Result<(u32, u32), DecodeError> {
    budget.poll()?;
    if !data.starts_with(PNG_SIGNATURE)
        || data.len() < MIN_PNG_IHDR_BYTES
        || &data[12..16] != b"IHDR"
    {
        return Err(DecodeError::Invalid(
            "the PNG data has no IHDR header".to_owned(),
        ));
    }
    let width = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let height = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    if width == 0 || height == 0 {
        return Err(DecodeError::Invalid(
            "the PNG image header has non-positive dimensions".to_owned(),
        ));
    }
    Ok((width, height))
}

/// Returns `(width, height)` from JPEG, JPEG 2000, or PNG headers without
/// decoding pixels, or `None` for any other image format.
pub fn encoded_image_size(data: &[u8], budget: &Budget) -> Result<Option<(u32, u32)>, DecodeError> {
    budget.poll()?;
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        let (width, height, _, _) = jpeg_frame(data, budget)?;
        return Ok(Some((width, height)));
    }
    if data.starts_with(JP2_SIGNATURE) || data.starts_with(J2K_SIGNATURE) {
        return Ok(Some(jpx_size(data, budget)?));
    }
    if data.starts_with(PNG_SIGNATURE) {
        return Ok(Some(png_size(data, budget)?));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use pyropdf_store::budget::{CancellationToken, LimitCode};

    use super::*;

    #[test]
    fn jpeg_frame_parses_sof_and_adobe_and_rejects_malformed() {
        let budget = Budget::default();
        // SOI + APP14("Adobe") + SOF0(16x12, 4 components)
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend_from_slice(&[0xFF, 0xEE, 0x00, 0x07, b'A', b'd', b'o', b'b', b'e']);
        // Fill bytes before SOF0
        jpeg.extend_from_slice(&[0xFF, 0xFF, 0xFF]);
        jpeg.extend_from_slice(&[0xC0, 0x00, 0x11, 8, 0x00, 0x0C, 0x00, 0x10, 4]);
        jpeg.extend_from_slice(&[0; 12]);
        assert_eq!(jpeg_frame(&jpeg, &budget).unwrap(), (16, 12, 4, true));

        // Zero dimensions rejected
        let bad_dims = [
            0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 8, 0, 0, 0, 10, 3, 1, 0, 0,
        ];
        assert!(matches!(
            jpeg_frame(&bad_dims, &budget),
            Err(DecodeError::Invalid(msg)) if msg.contains("non-positive")
        ));

        // Zero-length segment does not hang
        let zero_len = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x00, 0xFF, 0xD9];
        assert!(matches!(
            jpeg_frame(&zero_len, &budget),
            Err(DecodeError::Invalid(msg)) if msg.contains("no frame header")
        ));

        // Truncated or missing SOI
        assert!(matches!(
            jpeg_frame(b"not jpeg", &budget),
            Err(DecodeError::Invalid(_))
        ));
    }

    #[test]
    fn jpx_size_and_jp2_exif_handle_boxes_extended_lengths_and_underflow() {
        let budget = Budget::default();

        // Standard JP2 with ihdr
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&16_u32.to_be_bytes());
        ihdr.extend_from_slice(b"ihdr");
        ihdr.extend_from_slice(&20_u32.to_be_bytes()); // height
        ihdr.extend_from_slice(&30_u32.to_be_bytes()); // width
        let mut jp2 = JP2_SIGNATURE.to_vec();
        jp2.extend_from_slice(&((8 + ihdr.len()) as u32).to_be_bytes());
        jp2.extend_from_slice(b"jp2h");
        jp2.extend_from_slice(&ihdr);
        assert_eq!(jpx_size(&jp2, &budget).unwrap(), (30, 20));
        assert_eq!(encoded_image_size(&jp2, &budget).unwrap(), Some((30, 20)));

        // Extended box length (lbox == 1, xlbox) carrying Exif UUID without Exif\0\0
        let mut jp2_exif_box = JP2_SIGNATURE.to_vec();
        let mut uuid_payload = JP2_EXIF_UUID.to_vec();
        uuid_payload.extend_from_slice(b"Exif\x00\x00II*\x00");
        let xlbox = (16 + uuid_payload.len()) as u64;
        jp2_exif_box.extend_from_slice(&1_u32.to_be_bytes());
        jp2_exif_box.extend_from_slice(b"uuid");
        jp2_exif_box.extend_from_slice(&xlbox.to_be_bytes());
        jp2_exif_box.extend_from_slice(&uuid_payload);
        assert_eq!(
            jp2_exif(&jp2_exif_box, &budget).unwrap(),
            Some(&b"II*\x00"[..])
        );

        // Non-JP2 returns None for exif
        assert_eq!(jp2_exif(b"other", &budget).unwrap(), None);

        // J2K codestream fallback inside jp2c and underflow protection
        let mut j2k = J2K_SIGNATURE.to_vec();
        j2k.extend_from_slice(&[0; 4]);
        j2k.extend_from_slice(&15_u32.to_be_bytes()); // xsiz
        j2k.extend_from_slice(&25_u32.to_be_bytes()); // ysiz
        j2k.extend_from_slice(&5_u32.to_be_bytes()); // xosiz
        j2k.extend_from_slice(&5_u32.to_be_bytes()); // yosiz
        assert_eq!(jpx_size(&j2k, &budget).unwrap(), (10, 20));

        // xsiz < xosiz must return Invalid without u32 underflow panic
        let mut j2k_neg = J2K_SIGNATURE.to_vec();
        j2k_neg.extend_from_slice(&[0; 4]);
        j2k_neg.extend_from_slice(&5_u32.to_be_bytes());
        j2k_neg.extend_from_slice(&10_u32.to_be_bytes());
        j2k_neg.extend_from_slice(&20_u32.to_be_bytes());
        j2k_neg.extend_from_slice(&0_u32.to_be_bytes());
        assert!(matches!(
            jpx_size(&j2k_neg, &budget),
            Err(DecodeError::Invalid(msg)) if msg.contains("non-positive")
        ));
    }

    #[test]
    fn png_size_and_encoded_image_size_validate_headers_and_budget() {
        let budget = Budget::default();
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&13_u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&64_u32.to_be_bytes());
        png.extend_from_slice(&32_u32.to_be_bytes());
        assert_eq!(png_size(&png, &budget).unwrap(), (64, 32));
        assert_eq!(encoded_image_size(&png, &budget).unwrap(), Some((64, 32)));
        assert_eq!(encoded_image_size(b"GIF89a", &budget).unwrap(), None);

        // Zero width rejected
        let mut bad_png = png.clone();
        bad_png[16..20].copy_from_slice(&0_u32.to_be_bytes());
        assert!(matches!(
            png_size(&bad_png, &budget),
            Err(DecodeError::Invalid(msg)) if msg.contains("non-positive")
        ));

        // Cancelled budget refuses header inspection
        let token = CancellationToken::new();
        token.cancel();
        let cancelled = Budget::default().with_cancellation(token);
        assert!(matches!(
            jpeg_frame(&[0xFF, 0xD8], &cancelled),
            Err(DecodeError::Limit(r)) if r.code() == LimitCode::Cancelled
        ));
        assert!(matches!(
            jpx_size(&bad_png, &cancelled),
            Err(DecodeError::Limit(r)) if r.code() == LimitCode::Cancelled
        ));
        assert!(matches!(
            png_size(&png, &cancelled),
            Err(DecodeError::Limit(r)) if r.code() == LimitCode::Cancelled
        ));
        assert!(matches!(
            jp2_exif(JP2_SIGNATURE, &cancelled),
            Err(DecodeError::Limit(r)) if r.code() == LimitCode::Cancelled
        ));
    }
}
