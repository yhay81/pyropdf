//! The images of `python/pyropdf/_images.py`: an image's pixels as hayro
//! decodes them, its data as stored, and the PNG and JPEG helpers of image
//! replacement and rewriting.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use pyropdf_engine::bridge::{Bridged, preflight};
use pyropdf_engine::extract::{self, DecodedImage, Error};
use pyropdf_engine::pixmap::{
    headers as engine_headers, images as engine_images, samples as engine_samples,
};
use pyropdf_store::budget::{Budget, LimitCode, SharedBudget};
use pyropdf_store::memo::Reads;
use pyropdf_store::pages::{MAX_CHAIN, PageIndex};
use pyropdf_store::value::{Name, Reference, Stream, Value};
use pyropdf_store::version::Version;

use crate::document::_Document;
use crate::errors::{PdfError, StaleObjectError, limit_error, store_error};
use crate::pixmap::{Pixmap, bridge_error, decode_error};

fn map_extract_error(error: Error) -> PyErr {
    match error {
        Error::Limit(refusal) => limit_error(&refusal),
        Error::NoPage(_) | Error::Allocation(_) => PdfError::new_err(error.to_string()),
    }
}

fn resolve_thumb_state(
    version: &Version,
    value: Option<&Value>,
    budget: &Budget,
) -> pyropdf_store::Result<Option<(u32, bool)>> {
    let mut current = match value {
        Some(Value::Reference(reference)) => *reference,
        _ => return Ok(None),
    };
    for _ in 0..MAX_CHAIN {
        let Some(object) = version
            .get(current.number(), budget)?
            .filter(|object| object.generation() == current.generation())
        else {
            return Ok(None);
        };
        match object.value().as_ref() {
            Value::Reference(next) => current = *next,
            Value::Stream(stream) => {
                return match stream.dict().get("Subtype") {
                    None => Ok(Some((current.number(), false))),
                    Some(Value::Name(name)) if name.as_bytes() == b"Image" => {
                        Ok(Some((current.number(), true)))
                    }
                    _ => Ok(None),
                };
            }
            _ => return Ok(None),
        }
    }
    Ok(None)
}

/// Returns image `ordinal` of the page whose object is `number` and
/// `generation`, counted as `Page.content()` with `annotations` counts its
/// images, decoded by hayro with the GIL released; `None` when the page
/// paints fewer images or hayro cannot decode it.
#[pyfunction]
pub fn page_image(
    py: Python<'_>,
    document: &_Document,
    number: u32,
    generation: u16,
    ordinal: usize,
    annotations: bool,
) -> PyResult<Option<Pixmap>> {
    crate::errors::boundary(|| {
        let (version, index, budget) = crate::pages::index(document)?;
        let image = py.detach(
            || -> PyResult<Option<(pyropdf_engine::pixmap::Layout, Vec<u8>)>> {
                let at = index
                    .index_of(Reference::new(number, generation))
                    .ok_or_else(|| {
                        StaleObjectError::new_err(format!(
                            "page object {number} {generation} is no longer a page of the document"
                        ))
                    })?;
                document.preflight_page(&version, &index.pages()[at], &budget)?;
                let bridged = document
                    .bridge
                    .get(&version, &index, &budget)
                    .map_err(|e| bridge_error(&e))?;
                let decoded: Option<DecodedImage> =
                    extract::page_image(&bridged, at, ordinal, annotations, &budget)
                        .map_err(map_extract_error)?;
                decoded
                    .map(|img| engine_images::interleave_image(img).map_err(PdfError::new_err))
                    .transpose()
            },
        )?;
        Ok(image.map(|(layout, data)| {
            Pixmap::from_samples(
                layout.width,
                layout.height,
                layout.colorspace,
                layout.alpha,
                data,
            )
        }))
    })?
}

/// Decodes the `/Thumb` thumbnail stream of the page whose object is `number`
/// and `generation` through hayro with the GIL released; `None` when absent or
/// unreadable.
#[pyfunction]
pub fn thumbnail_image(
    py: Python<'_>,
    document: &_Document,
    number: u32,
    generation: u16,
) -> PyResult<Option<Pixmap>> {
    crate::errors::boundary(|| {
        let (version, index, budget) = crate::pages::index(document)?;
        let at = index
            .index_of(Reference::new(number, generation))
            .ok_or_else(|| {
                StaleObjectError::new_err(format!(
                    "page object {number} {generation} is no longer a page of the document"
                ))
            })?;
        let Some((thumb_number, has_subtype)) =
            resolve_thumb_state(&version, index.pages()[at].dict().get("Thumb"), &budget)
                .map_err(|e| store_error(&e))?
        else {
            return Ok(None);
        };
        let image = if has_subtype {
            py.detach(
                || -> PyResult<Option<(pyropdf_engine::pixmap::Layout, Vec<u8>)>> {
                    document.preflight_page(&version, &index.pages()[at], &budget)?;
                    let bridged = document
                        .bridge
                        .get(&version, &index, &budget)
                        .map_err(|e| bridge_error(&e))?;
                    let decoded = extract::page_thumbnail(&bridged, at, &budget)
                        .map_err(map_extract_error)?;
                    decoded
                        .map(|img| engine_images::interleave_image(img).map_err(PdfError::new_err))
                        .transpose()
                },
            )?
        } else {
            let Some((scratch_version, scratch_pages)) =
                document.scratch(py, |transaction, scratch_budget| {
                    let Some(object) = transaction
                        .version()
                        .get(thumb_number, scratch_budget)
                        .map_err(|e| store_error(&e))?
                    else {
                        return Ok(None);
                    };
                    let Value::Stream(stream) = object.value().as_ref() else {
                        return Ok(None);
                    };
                    let mut dict = stream.dict().clone();
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inserts only the fixed /Subtype key"
                    )]
                    dict.insert(Name::from("Subtype"), Value::Name(Name::from("Image")));
                    let tagged = Stream::new(dict, stream.data().clone());
                    transaction
                        .write(
                            thumb_number,
                            &Value::Stream(Box::new(tagged)),
                            scratch_budget,
                        )
                        .map_err(|e| store_error(&e))?;
                    let snapshot = transaction.snapshot();
                    let pages = PageIndex::build(&mut Reads::new(&snapshot, scratch_budget))
                        .map_err(|e| store_error(&e))?;
                    Ok(Some((snapshot, pages)))
                })?
            else {
                return Ok(None);
            };
            py.detach(
                || -> PyResult<Option<(pyropdf_engine::pixmap::Layout, Vec<u8>)>> {
                    let Some(scratch_at) =
                        scratch_pages.index_of(Reference::new(number, generation))
                    else {
                        return Err(StaleObjectError::new_err(format!(
                            "page object {number} {generation} is no longer a page of the document"
                        )));
                    };
                    preflight::validate_page(
                        &mut Reads::new(&scratch_version, &budget),
                        &scratch_pages.pages()[scratch_at],
                        None,
                    )
                    .map_err(|e| store_error(&e))?;
                    let bridged = Bridged::new(&scratch_version, &scratch_pages, &budget)
                        .map_err(|e| bridge_error(&e))?;
                    let decoded = extract::page_thumbnail(&bridged, scratch_at, &budget)
                        .map_err(map_extract_error)?;
                    decoded
                        .map(|img| engine_images::interleave_image(img).map_err(PdfError::new_err))
                        .transpose()
                },
            )?
        };
        Ok(image.map(|(layout, data)| {
            Pixmap::from_samples(
                layout.width,
                layout.height,
                layout.colorspace,
                layout.alpha,
                data,
            )
        }))
    })?
}

/// Returns the image filter and the data as stored of the image stream
/// `root`, its other filters decoded within the document's limits; `None`
/// when the last filter is not an image filter or the stream is not one.
#[pyfunction]
pub fn image_stored<'py>(
    py: Python<'py>,
    document: &_Document,
    root: (u32, u16),
) -> PyResult<Option<(String, Bound<'py, PyBytes>)>> {
    crate::errors::boundary(|| {
        let version = document.reading()?;
        let budget = document.budget();
        let stored = py
            .detach(|| engine_images::stored_image(&version, root, &budget))
            .map_err(|e| store_error(&e))?;
        Ok(stored.map(|(filter, data)| (filter, PyBytes::new(py, data.as_ref()))))
    })?
}

/// A decoded PNG: width, height, whether gray, the color samples, and the
/// alpha samples, 8 bits each.
type DecodedPng<'py> = (
    u32,
    u32,
    bool,
    Bound<'py, PyBytes>,
    Option<Bound<'py, PyBytes>>,
);

/// Decodes PNG `data` to 8-bit samples, its palette and transparency
/// expanded, refusing more than 64,000,000 pixels with `LimitError`
/// `total_decompressed_size`.
#[pyfunction]
pub fn decode_png<'py>(
    py: Python<'py>,
    document: &_Document,
    data: &[u8],
) -> PyResult<DecodedPng<'py>> {
    crate::errors::boundary(|| {
        let budget = document.budget();
        // Decoding and splitting a frame can take long enough for another Python
        // thread to cancel it. Keep Python allocation outside the detached work.
        let (width, height, gray, color, alpha) = py
            .detach(|| engine_images::decode_png_buffers(data, &budget))
            .map_err(decode_error)?;
        budget.poll().map_err(|e| limit_error(&e))?;
        Ok((
            width,
            height,
            gray,
            PyBytes::new(py, &color),
            alpha.map(|samples| PyBytes::new(py, &samples)),
        ))
    })?
}

/// Width, height, color components, 8-bit samples, and the alpha that
/// JPEG 2000 data may carry.
type Samples<'py> = (
    u32,
    u32,
    u8,
    Bound<'py, PyBytes>,
    Option<Bound<'py, PyBytes>>,
);

/// Decodes the JPEG (or, with `jpx`, JPEG 2000) data of an image to the
/// samples that hayro-syntax's `DCTDecode` and `JPXDecode` filters give
/// its color space, without converting them to RGB: CMYK as stored, YCCK
/// as pdf.js turns it into CMYK, and JPEG 2000's palette indexes kept.
#[pyfunction]
pub fn image_samples<'py>(
    py: Python<'py>,
    document: &_Document,
    data: &[u8],
    jpx: bool,
) -> PyResult<Samples<'py>> {
    crate::errors::boundary(|| {
        document.document()?;
        let budget = document.budget();
        let (width, height, components, color, alpha) = py
            .detach(|| engine_images::image_samples(data, jpx, &budget))
            .map_err(decode_error)?;
        let charged = (color.len() as u64)
            .saturating_add(alpha.as_ref().map_or(0, |samples| samples.len() as u64));
        let poll = budget.poll();
        if let Err(refusal) = poll {
            budget.release(LimitCode::MemorySize, charged);
            return Err(limit_error(&refusal));
        }
        let result = (
            width,
            height,
            components,
            PyBytes::new(py, &color),
            alpha.map(|alpha| PyBytes::new(py, &alpha)),
        );
        budget.release(LimitCode::MemorySize, charged);
        Ok(result)
    })?
}

/// Encodes interleaved 8-bit samples of one, three, or four components as
/// JPEG data that decodes to them: four components as CMYK with an Adobe
/// APP14 marker of transform 0 when `adobe`, and without one otherwise.
#[pyfunction]
#[expect(
    clippy::too_many_arguments,
    reason = "document budget plus raw sample buffer, dimensions, component count, quality, and Adobe flag"
)]
pub fn encode_jpeg_samples<'py>(
    py: Python<'py>,
    document: &_Document,
    data: &[u8],
    width: u16,
    height: u16,
    components: u8,
    quality: u8,
    adobe: bool,
) -> PyResult<Bound<'py, PyBytes>> {
    crate::errors::boundary(|| {
        document.document()?;
        let budget = document.budget();
        let out = py
            .detach(|| {
                engine_images::encode_jpeg_samples(
                    data, width, height, components, quality, adobe, &budget,
                )
            })
            .map_err(|e| match e {
                pyropdf_engine::pixmap::EncodeError::Limit(refusal) => limit_error(&refusal),
                pyropdf_engine::pixmap::EncodeError::Other(message) => {
                    PyValueError::new_err(message)
                }
            })?;
        let len = out.len() as u64;
        if let Err(refusal) = budget.poll() {
            budget.release(LimitCode::MemorySize, len);
            return Err(limit_error(&refusal));
        }
        let bytes = PyBytes::new(py, &out);
        budget.release(LimitCode::MemorySize, len);
        Ok(bytes)
    })?
}

fn resolve_budget(document: Option<&_Document>) -> PyResult<SharedBudget> {
    match document {
        Some(document) => {
            document.document()?;
            Ok(document.budget())
        }
        None => Ok(Budget::default().share()),
    }
}

/// Native placement metadata (dimensions, embedded dpi, and Exif orientation).
#[pyfunction]
#[pyo3(signature = (data, document = None))]
pub fn image_placement(
    py: Python<'_>,
    data: &[u8],
    document: Option<&_Document>,
) -> PyResult<Option<engine_headers::Placement>> {
    crate::errors::boundary(|| {
        let budget = resolve_budget(document)?;
        budget
            .check(LimitCode::ImageInputSize, data.len() as u64)
            .map_err(|e| limit_error(&e))?;
        py.detach(|| engine_headers::image_placement(data, &budget))
            .map_err(decode_error)
    })?
}

/// Inspects a JPEG frame header, returning `(width, height, components, adobe_app14)`.
#[pyfunction]
#[pyo3(signature = (data, document = None))]
pub fn jpeg_frame(
    py: Python<'_>,
    data: &[u8],
    document: Option<&_Document>,
) -> PyResult<(u32, u32, u8, bool)> {
    crate::errors::boundary(|| {
        let budget = resolve_budget(document)?;
        py.detach(|| engine_headers::jpeg_frame(data, &budget))
            .map_err(decode_error)
    })?
}

/// Inspects a JPEG 2000 file or codestream header, returning `(width, height)`.
#[pyfunction]
#[pyo3(signature = (data, document = None))]
pub fn jpx_size(py: Python<'_>, data: &[u8], document: Option<&_Document>) -> PyResult<(u32, u32)> {
    crate::errors::boundary(|| {
        let budget = resolve_budget(document)?;
        py.detach(|| engine_headers::jpx_size(data, &budget))
            .map_err(decode_error)
    })?
}

/// Returns the Exif TIFF payload from a JP2 `uuid` box, or `None` if absent.
#[pyfunction]
#[pyo3(signature = (data, document = None))]
pub fn jp2_exif<'py>(
    py: Python<'py>,
    data: &[u8],
    document: Option<&_Document>,
) -> PyResult<Option<Bound<'py, PyBytes>>> {
    crate::errors::boundary(|| {
        let budget = resolve_budget(document)?;
        let exif = py
            .detach(|| engine_headers::jp2_exif(data, &budget))
            .map_err(decode_error)?;
        Ok(exif.map(|slice| PyBytes::new(py, slice)))
    })?
}

/// Returns `(width, height)` from JPEG, JPEG 2000, or PNG headers without
/// decoding pixels, or `None` for any other image format.
#[pyfunction]
#[pyo3(signature = (data, document = None))]
pub fn encoded_image_size(
    py: Python<'_>,
    data: &[u8],
    document: Option<&_Document>,
) -> PyResult<Option<(u32, u32)>> {
    crate::errors::boundary(|| {
        let budget = resolve_budget(document)?;
        py.detach(|| engine_headers::encoded_image_size(data, &budget))
            .map_err(decode_error)
    })?
}

/// Unpacks stored samples of 1, 2, 4, 8, or 16 bits into one byte per sample.
#[pyfunction]
#[pyo3(signature = (data, width, height, components, bits, keep = false, document = None))]
#[expect(
    clippy::too_many_arguments,
    reason = "sample buffer, shape, bit depth, keep flag, and optional document budget"
)]
pub fn unpack_image_samples<'py>(
    py: Python<'py>,
    data: &[u8],
    width: u32,
    height: u32,
    components: u8,
    bits: u8,
    keep: bool,
    document: Option<&_Document>,
) -> PyResult<Bound<'py, PyBytes>> {
    crate::errors::boundary(|| {
        let budget = resolve_budget(document)?;
        let out = py
            .detach(|| {
                engine_samples::unpack_samples(data, width, height, components, bits, keep, &budget)
            })
            .map_err(decode_error)?;
        budget.poll().map_err(|e| limit_error(&e))?;
        Ok(PyBytes::new(py, &out))
    })?
}

/// Packs one-byte samples into rows of `width` samples at `bits` (1, 2, 4, or 8).
#[pyfunction]
#[pyo3(signature = (data, width, bits, quantize = false, document = None))]
pub fn pack_image_samples<'py>(
    py: Python<'py>,
    data: &[u8],
    width: usize,
    bits: u8,
    quantize: bool,
    document: Option<&_Document>,
) -> PyResult<Bound<'py, PyBytes>> {
    crate::errors::boundary(|| {
        let budget = resolve_budget(document)?;
        let out = py
            .detach(|| engine_samples::pack_samples(data, width, bits, quantize, &budget))
            .map_err(decode_error)?;
        budget.poll().map_err(|e| limit_error(&e))?;
        Ok(PyBytes::new(py, &out))
    })?
}

/// Resamples interleaved 8-bit samples to `(target_width, target_height)` via
/// nearest-neighbor selection.
#[pyfunction]
#[pyo3(signature = (data, width, height, components, target_width, target_height, document = None))]
#[expect(
    clippy::too_many_arguments,
    reason = "sample buffer, source shape, target shape, and optional document budget"
)]
pub fn nearest_image_samples<'py>(
    py: Python<'py>,
    data: &[u8],
    width: u32,
    height: u32,
    components: u8,
    target_width: u32,
    target_height: u32,
    document: Option<&_Document>,
) -> PyResult<Bound<'py, PyBytes>> {
    crate::errors::boundary(|| {
        let budget = resolve_budget(document)?;
        let out = py
            .detach(|| {
                engine_samples::nearest_resample(
                    data,
                    width,
                    height,
                    components,
                    target_width,
                    target_height,
                    &budget,
                )
            })
            .map_err(decode_error)?;
        budget.poll().map_err(|e| limit_error(&e))?;
        Ok(PyBytes::new(py, &out))
    })?
}

/// Converts soft-mask `/Matte` premultiplied samples back to straight samples.
#[pyfunction]
#[pyo3(signature = (color, alpha, matte, components, document = None))]
pub fn unmatte_image_samples<'py>(
    py: Python<'py>,
    color: &[u8],
    alpha: &[u8],
    matte: Vec<f64>,
    components: u8,
    document: Option<&_Document>,
) -> PyResult<Bound<'py, PyBytes>> {
    crate::errors::boundary(|| {
        let budget = resolve_budget(document)?;
        let out = py
            .detach(|| engine_samples::unmatte_samples(color, alpha, &matte, components, &budget))
            .map_err(decode_error)?;
        budget.poll().map_err(|e| limit_error(&e))?;
        Ok(PyBytes::new(py, &out))
    })?
}
