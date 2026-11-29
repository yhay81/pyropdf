//! Density and Exif orientation for image-backed PDF pages. Every slice
//! borrows the encoded input, including skipped pixel data.

use pyropdf_store::budget::Budget;

use super::{
    DecodeError, J2K_SIGNATURE, JP2_SIGNATURE, PNG_SIGNATURE, inspect_jpeg, jp2_exif, jpx_size,
    png_size,
};

/// Image dimensions, embedded x/y dots per inch and Exif orientation (1–8).
pub type Placement = (u32, u32, Option<(f64, f64)>, u8);

#[derive(Default)]
pub(super) struct Metadata {
    density: Option<(f64, f64)>,
    exif: Option<(Option<(f64, f64)>, u8)>,
}

impl Metadata {
    fn first_exif(&mut self, tiff: &[u8], budget: &Budget) -> Result<(), DecodeError> {
        if self.exif.is_none() {
            self.exif = Some(exif_placement(tiff, budget)?);
        }
        Ok(())
    }

    pub(super) fn jpeg_segment(
        &mut self,
        marker: u8,
        body: &[u8],
        budget: &Budget,
    ) -> Result<(), DecodeError> {
        if marker == 0xe0
            && self.density.is_none()
            && body.starts_with(b"JFIF\0")
            && body.len() >= 12
        {
            let x = u16::from_be_bytes([body[8], body[9]]);
            let y = u16::from_be_bytes([body[10], body[11]]);
            if x != 0 && y != 0 && matches!(body[7], 1 | 2) {
                let scale = if body[7] == 2 { 2.54 } else { 1.0 };
                self.density = Some((f64::from(x) * scale, f64::from(y) * scale));
            }
        } else if marker == 0xe1
            && let Some(tiff) = body.strip_prefix(b"Exif\0\0")
        {
            self.first_exif(tiff, budget)?;
        }
        Ok(())
    }

    fn png(&mut self, data: &[u8], budget: &Budget) -> Result<(), DecodeError> {
        let mut rest = &data[PNG_SIGNATURE.len()..];
        while let Some(header) = rest.first_chunk::<8>() {
            budget.poll()?;
            let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
            let Some((body, trailer)) = rest[8..].split_at_checked(length) else {
                break;
            };
            let Some(next) = trailer.get(4..) else { break }; // Skip the CRC.
            match &header[4..8] {
                b"pHYs" if self.density.is_none() && body.len() == 9 && body[8] == 1 => {
                    let x = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                    let y = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                    if x != 0 && y != 0 {
                        self.density = Some((png_dpi(x), png_dpi(y)));
                    }
                }
                b"eXIf" => self.first_exif(body, budget)?,
                b"IEND" => break,
                _ => {}
            }
            rest = next;
        }
        Ok(())
    }
}

// Round to one decimal only when that DPI still encodes exactly the original
// integer pixels per metre. In particular, keep exact very small resolutions.
fn png_dpi(ppm: u32) -> f64 {
    let exact = f64::from(ppm) * 0.0254;
    let rounded = (exact * 10.0).round_ties_even() / 10.0;
    if (rounded / 0.0254).round_ties_even() == f64::from(ppm) {
        rounded
    } else {
        exact
    }
}

fn exif_placement(tiff: &[u8], budget: &Budget) -> Result<(Option<(f64, f64)>, u8), DecodeError> {
    let little = match tiff.get(..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return Ok((None, 1)),
    };
    let short = |bytes: &[u8]| {
        bytes.first_chunk().copied().map_or(0, |b| {
            if little {
                u16::from_le_bytes(b)
            } else {
                u16::from_be_bytes(b)
            }
        })
    };
    let long = |bytes: &[u8]| {
        bytes.first_chunk().copied().map_or(0, |b| {
            if little {
                u32::from_le_bytes(b)
            } else {
                u32::from_be_bytes(b)
            }
        })
    };
    let at = long(tiff.get(4..).unwrap_or_default()) as usize;
    let directory = tiff.get(at..).unwrap_or_default();
    let count = usize::from(short(directory));
    let mut resolution = [0.0; 2];
    let mut unit = 2; // TIFF defaults to inches.
    let mut orientation = 1;
    for (i, entry) in directory
        .get(2..)
        .unwrap_or_default()
        .as_chunks::<12>()
        .0
        .iter()
        .take(count)
        .enumerate()
    {
        if i.is_multiple_of(256) {
            budget.poll()?;
        }
        let tag = short(entry);
        let value = &entry[8..];
        match (tag, short(&entry[2..])) {
            (0x11a | 0x11b, 5) => {
                let field = tiff.get(long(value) as usize..).unwrap_or_default();
                let den = long(field.get(4..).unwrap_or_default());
                resolution[usize::from(tag - 0x11a)] = if den == 0 {
                    0.0
                } else {
                    f64::from(long(field)) / f64::from(den)
                };
            }
            (0x128, 3) => unit = short(value),
            (0x112, 3) if (1..=8).contains(&short(value)) => orientation = short(value) as u8,
            _ => {}
        }
    }
    let [x, y] = resolution;
    let dpi = match unit {
        2 if x > 0.0 && y > 0.0 => Some((x, y)),
        3 if x > 0.0 && y > 0.0 => Some((2.54 * x, 2.54 * y)),
        _ => None,
    };
    Ok((dpi, orientation))
}

/// Inspect an image's native placement without decoding its pixel data.
/// Unknown formats return `None` so the optional Pillow path can handle them.
pub fn image_placement(data: &[u8], budget: &Budget) -> Result<Option<Placement>, DecodeError> {
    budget.poll()?;
    let mut info = Metadata::default();
    let (width, height) = if data.starts_with(&[0xff, 0xd8, 0xff]) {
        let (w, h, _, _) = inspect_jpeg(data, budget, Some(&mut info))?;
        (w, h)
    } else if data.starts_with(PNG_SIGNATURE) {
        let size = png_size(data, budget)?;
        info.png(data, budget)?;
        size
    } else if data.starts_with(JP2_SIGNATURE) || data.starts_with(J2K_SIGNATURE) {
        let size = jpx_size(data, budget)?;
        if let Some(tiff) = jp2_exif(data, budget)? {
            info.first_exif(tiff, budget)?;
        }
        size
    } else {
        return Ok(None);
    };
    let (exif_dpi, orientation) = info.exif.unwrap_or((None, 1));
    Ok(Some((
        width,
        height,
        info.density.or(exif_dpi),
        orientation,
    )))
}
