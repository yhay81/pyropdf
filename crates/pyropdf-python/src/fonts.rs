//! The font programs of `python/pyropdf/_fonts.py`: the glyphs that the
//! pages draw with each font, as hayro resolves them, and the subset of a
//! program to those glyphs.

use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyFloat, PyList, PyString, PyTuple};
use pyropdf_engine::extract::{self, Error};
use pyropdf_engine::fonts::bitmap::{self, Bitmaps, DRAWING_PPI};
use pyropdf_engine::fonts::codec::{self, EncodedSegment, Type0Codec};
use pyropdf_engine::fonts::colour::{Painted, Refused, refused_canvas_glyph, refused_colour_glyph};
use pyropdf_engine::fonts::colr::{Colr, ColrError, Verdict};
use pyropdf_engine::fonts::embed::{Face, FaceError, GlyphId, Measure};
use pyropdf_engine::fonts::instance::InstanceError;
use pyropdf_engine::fonts::rich_layout::{
    self, Align as RichAlign, BaseDirection as RichBaseDirection, RichLayoutError,
    RichLayoutOptions, SpanInput as RichSpanInput,
};
use pyropdf_engine::fonts::shape::{
    FallbackShapeError, FallbackShapedGlyph, FallbackSource, ShapeError, ShapedGlyph, ShapingFace,
    WritingDirection, shape_with_fallback, shape_with_fallback_cached,
};
use pyropdf_engine::fonts::type3::{Code, Fonts, Glyph};
use pyropdf_engine::fonts::{self, Format};
use pyropdf_engine::render::{Fallback, FontFile, Language, Source};
use pyropdf_engine::standard::{self, Base14Font, LayoutError, LineMetrics, Placement};
use pyropdf_store::budget::{Budget, BudgetVec, LimitCode, SharedBudget};
use pyropdf_store::settle::Structure;
use pyropdf_store::value::{Name, Reference, Value};

use crate::document::_Document;
use crate::errors::{LimitError, PdfError, limit_error, store_error};
use crate::history::OperationBudget;
use crate::objects::{Root, Step, resolve_dict};
use crate::pixmap::bridge_error;
use crate::shadings::CanvasShadings;

type FontObjectId = (u32, u16);
type FontCandidate = (
    FontObjectId,
    &'static str,
    Vec<FontObjectId>,
    Vec<FontObjectId>,
);

fn font_object_id(reference: Reference) -> FontObjectId {
    (reference.number(), reference.generation())
}

/// Get each eligible program and the exact descriptor and font objects it serves.
#[pyfunction]
pub fn font_subset_candidates(
    py: Python<'_>,
    document: &_Document,
) -> PyResult<Vec<FontCandidate>> {
    crate::errors::boundary(|| {
        let (version, index, budget) = crate::pages::index(document)?;
        py.detach(|| {
            let mut rows = BudgetVec::new(&budget);
            let ids =
                |references: BudgetVec<'_, Reference>| -> pyropdf_store::Result<Vec<FontObjectId>> {
                    let mut out = BudgetVec::new(&budget);
                    out.try_extend(references.into_vec().into_iter().map(font_object_id))?;
                    Ok(out.into_vec())
                };
            for program in fonts::candidates::collect(&version, &index, &budget)?.into_vec() {
                rows.try_push((
                    font_object_id(program.stream),
                    program.format,
                    ids(program.descriptors)?,
                    ids(program.fonts)?,
                ))?;
            }
            Ok(rows.into_vec())
        })
        .map_err(|e| store_error(&e))
    })?
}

/// Returns, for each font dictionary of `fonts`, by object number and
/// generation, the sorted glyph IDs that the pages and their annotation
/// appearances draw with it, interpreted with the GIL released.
#[pyfunction]
pub fn used_glyphs(
    py: Python<'_>,
    document: &_Document,
    fonts: Vec<(u32, u16)>,
) -> PyResult<Vec<Vec<u32>>> {
    crate::errors::boundary(|| {
        let (version, index, budget) = crate::pages::index(document)?;
        py.detach(|| {
            for page in index.pages() {
                document.preflight_page(&version, page, &budget)?;
            }
            let bridged = document
                .bridge
                .get(&version, &index, &budget)
                .map_err(|e| bridge_error(&e))?;
            extract::used_glyphs_with_preflight(
                &bridged,
                &version,
                &index,
                &fonts,
                document.preflight_cache(),
                &budget,
            )
            .map_err(|e| match e {
                Error::Limit(refusal) => limit_error(&refusal),
                Error::NoPage(_) | Error::Allocation(_) => PdfError::new_err(e.to_string()),
            })
        })
    })?
}

/// Returns font program `data`, of `format` `"sfnt"` or `"cff"`, subset to
/// the glyphs of `keep` with the glyphs that they draw, and the counts of
/// its glyphs and of those kept; `None` when the program is not one that
/// the subsetter reads.
#[pyfunction(signature = (data, format, keep, lengths=None, document=None))]
pub fn subset_font_program<'py>(
    py: Python<'py>,
    data: &[u8],
    format: &str,
    keep: Vec<u32>,
    lengths: Option<(usize, usize)>,
    document: Option<&_Document>,
) -> PyResult<Option<(Bound<'py, PyBytes>, usize, usize)>> {
    crate::errors::boundary(|| {
        let subset = match format {
            "sfnt" | "cff" | "type1" if keep.contains(&u32::MAX) => None,
            "sfnt" => py.detach(|| fonts::subset(data, Format::Sfnt, &keep)),
            "cff" => py.detach(|| fonts::subset(data, Format::Cff, &keep)),
            "type1" => {
                let Some((clear, encrypted)) = lengths else {
                    return Ok(None);
                };
                let budget = document.map_or_else(|| Budget::default().share(), _Document::budget);
                py.detach(|| fonts::type1::subset(data, clear, encrypted, &keep, &budget))
                    .map_err(|e| limit_error(&e))?
            }
            _ => {
                return Err(PyValueError::new_err(format!(
                    "unknown font program format {format:?}"
                )));
            }
        };
        Ok(subset.map(|subset| (PyBytes::new(py, &subset.data), subset.glyphs, subset.kept)))
    })?
}

/// Marks the Type0 font `xref`, which `_fonts.py` wrote for an embedded
/// face, to be subset at save, in this thread's open transaction or in one
/// of its own (DESIGN.md section 7).
#[pyfunction]
pub fn mark_font_subset(py: Python<'_>, document: &_Document, xref: u32) -> PyResult<()> {
    crate::errors::boundary(|| {
        document.edit(py, |transaction, budget| {
            transaction
                .mark(Structure::FontSubset, xref, budget)
                .map_err(|e| store_error(&e))
        })
    })?
}

/// A new glyph of a Type 3 font, as `_canvas.py` gives it: its name, advance
/// in font units, the image's box in font units, and the image's object
/// number. A glyph with no image paints nothing.
type NewBitmap = (String, f64, Option<(f64, f64, f64, f64)>, Option<u32>);

/// Returns the font and code of each of `names` in the Type 3 fonts `fonts`
/// of a face of `units_per_em`, `None` for one that they do not hold.
#[pyfunction]
pub fn type3_codes(
    document: &_Document,
    fonts: Vec<u32>,
    units_per_em: u16,
    names: Vec<String>,
) -> PyResult<Vec<Option<(u32, u8)>>> {
    crate::errors::boundary(|| {
        let version = document.reading()?;
        let budget = document.budget();
        let held =
            Fonts::read(&version, &fonts, units_per_em, &budget).map_err(|e| store_error(&e))?;
        let mut codes = BudgetVec::new(&budget);
        codes
            .try_reserve_exact(names.len())
            .map_err(|error| limit_error(&error))?;
        for name in &names {
            codes
                .try_push(
                    held.find(name.as_bytes())
                        .map(|code| (code.font, code.code)),
                )
                .map_err(|error| limit_error(&error))?;
        }
        Ok(codes.into_vec())
    })?
}

/// Adds the bitmap glyphs `glyphs` and the COLR glyphs `painted`, each a name,
/// an advance, and a glyph ID of `face`, to the Type 3 fonts `fonts` of a face
/// of `units_per_em`, in this thread's open transaction or in one of its own,
/// and maps the glyph of each of `drawn`, a name with a text, to that text.
/// Returns the font, the code, and the text that the CMap maps of each of
/// `drawn`. Writes only what changed (DESIGN.md section 7). `shadings` shares
/// the document's shading objects.
#[pyfunction]
#[pyo3(signature = (document, fonts, units_per_em, glyphs, drawn, *, face=None, shadings=None, painted=Vec::new()))]
#[expect(
    clippy::too_many_arguments,
    reason = "what a drawing adds to the fonts"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "one tuple per code in the budgeted codes vector; mapped texts are bounded by the font CMap budget"
)]
pub fn type3_draw(
    py: Python<'_>,
    document: &_Document,
    fonts: Vec<u32>,
    units_per_em: u16,
    glyphs: Vec<NewBitmap>,
    drawn: Vec<(String, String)>,
    face: Option<PyRef<'_, _Font>>,
    shadings: Option<PyRef<'_, CanvasShadings>>,
    painted: Vec<(String, f64, u32)>,
) -> PyResult<Vec<(u32, u8, Option<String>)>> {
    crate::errors::boundary(|| {
        document.edit(py, |transaction, budget| {
            let mut held = Fonts::read(transaction.version(), &fonts, units_per_em, budget)
                .map_err(|e| store_error(&e))?;
            let mut new = BudgetVec::new(budget);
            new.try_reserve_exact(glyphs.len())
                .map_err(|e| limit_error(&e))?;
            for (name, width, rect, image) in &glyphs {
                new.try_push(bitmap_glyph(name, *width, *rect, *image))
                    .map_err(|e| limit_error(&e))?;
            }
            if !painted.is_empty() {
                let (Some(face), Some(shadings)) = (face.as_deref(), shadings.as_deref()) else {
                    return Err(PyValueError::new_err(
                        "a COLR glyph needs its face and shadings",
                    ));
                };
                let Kind::Embedded(face) = &face.kind else {
                    return Err(PyValueError::new_err("a Standard 14 font has no glyph IDs"));
                };
                new.try_reserve(painted.len())
                    .map_err(|e| limit_error(&e))?;
                Colr::of_face(face, |colr| {
                    let colr = colr
                        .ok_or_else(|| PdfError::new_err("the face has no COLR table to paint"))?;
                    let mut table = shadings.lock();
                    for (name, width, glyph) in &painted {
                        let glyph_id = GlyphId::new(*glyph);
                        let name = Name::from(name.as_str());
                        let glyph = colr
                            .paint(transaction, &mut table, glyph_id, name, *width, budget)
                            .map_err(|error| colr_error(face, *glyph, &error))?;
                        new.try_push(glyph).map_err(|e| limit_error(&e))?;
                    }
                    Ok::<_, PyErr>(())
                })?;
            }
            held.add(transaction, new.into_vec())
                .map_err(|e| store_error(&e))?;
            let mut codes = BudgetVec::<Code>::new(budget);
            codes
                .try_reserve_exact(drawn.len())
                .map_err(|e| limit_error(&e))?;
            for (name, text) in &drawn {
                let code = held.find(name.as_bytes()).ok_or_else(|| {
                    PdfError::new_err(format!("no Type 3 font holds the glyph {name}"))
                })?;
                held.map_text(code, text).map_err(|e| store_error(&e))?;
                codes.try_push(code).map_err(|e| limit_error(&e))?;
            }
            held.write(transaction).map_err(|e| store_error(&e))?;
            Ok(codes
                .iter()
                .map(|&code| (code.font, code.code, held.text(code).map(str::to_owned)))
                .collect())
        })
    })?
}

/// Returns the Type 3 glyph that paints the image `image` over `rect`,
/// whose resources name the image as the glyph itself.
fn bitmap_glyph(
    name: &str,
    width: f64,
    rect: Option<(f64, f64, f64, f64)>,
    image: Option<u32>,
) -> Glyph {
    let glyph = Name::from(name);
    match (rect, image) {
        (Some((x, y, across, up)), Some(image)) => Glyph {
            name: glyph.clone(),
            width,
            ink: Some([x, y, x + across, y + up]),
            procedure: bitmap::procedure(width, [x, y, across, up], name),
            resources: vec![(
                Name::from("XObject"),
                glyph,
                Value::Reference(Reference::new(image, 0)),
            )],
        },
        _ => Glyph {
            name: glyph,
            width,
            ink: None,
            procedure: bitmap::empty_procedure(width),
            resources: Vec::new(),
        },
    }
}

/// The face of a `_Font`.
#[derive(Clone)]
enum Kind {
    Standard(Base14Font),
    Embedded(Arc<Face>),
}

/// How canvas text draws a glyph in a Type 3 font: the glyph's name there, its
/// advance in font units, and the pixels per em of its strike, 0 for a glyph
/// that paints nothing and `None` for one that COLR paints.
type ColourGlyph = (String, f64, Option<u16>);

/// A glyph that shaping placed, as Python receives it: the glyph ID, its
/// advance and offsets in font units, the range of the characters that it
/// draws, whether its run is right to left, and the range of its cluster.
type Placed = (u32, i32, i32, i32, i32, usize, usize, bool, usize, usize);

/// A glyph shaped across a fallback chain: the face index, followed by the
/// fields of [`Placed`].
type FallbackPlaced = (
    usize,
    u32,
    i32,
    i32,
    i32,
    i32,
    usize,
    usize,
    bool,
    usize,
    usize,
);

/// One styled span input passed from Python to [`layout_rich_text`]:
/// `(text, face_index, fallback_faces, size, underline, strikethrough, link_id)`.
type RichSpanArg = (String, usize, Vec<usize>, f64, bool, bool, Option<u32>);

/// One shaped glyph returned by [`layout_rich_text`]:
/// `(face_index, glyph_id, x_advance_units, y_advance_units, x_offset_units,
/// y_offset_units, text_start, text_end, rtl, cluster_start, cluster_end, extra_advance_pt)`.
type RichGlyphRecord = (
    usize,
    u32,
    i32,
    i32,
    i32,
    i32,
    usize,
    usize,
    bool,
    usize,
    usize,
    f64,
);

/// One visual run returned by [`layout_rich_text`]:
/// `(span_index, face_index, size, x, width, rtl, glyphs)`.
type RichRunRecord = (usize, usize, f64, f64, f64, bool, Vec<RichGlyphRecord>);

/// One laid-out line returned by [`layout_rich_text`]:
/// `(baseline_y, ascent, descent, width, is_rtl_paragraph, justified, runs)`.
type RichLineRecord = (f64, f64, f64, f64, bool, bool, Vec<RichRunRecord>);

/// One decoration rule returned by [`layout_rich_text`]:
/// `(span_index, is_strikethrough, x0, x1, y, thickness)`.
type RichDecorationRecord = (usize, bool, f64, f64, f64, f64);

/// One hyperlink hit-box returned by [`layout_rich_text`]:
/// `(link_id, x0, y0, x1, y1)`.
type RichLinkRecord = (u32, f64, f64, f64, f64);

/// Complete layout returned by [`layout_rich_text`]:
/// `(full_text, lines, decorations, links, height, spare_height)`.
type RichLayoutRecord = (
    String,
    Vec<RichLineRecord>,
    Vec<RichDecorationRecord>,
    Vec<RichLinkRecord>,
    f64,
    f64,
);

/// The face of `python/pyropdf/_fonts.py`'s `Font`: a Standard 14 font,
/// measured with Adobe's metrics and drawn in WinAnsi, or an embedded
/// OpenType face that harfrust shapes (DESIGN.md section 7).
#[pyclass(frozen, module = "pyropdf._core")]
pub struct _Font {
    kind: Kind,
}

impl _Font {
    fn metric(
        font: Base14Font,
        codepoint: u32,
    ) -> PyResult<&'static standard::CharacterMetric<'static>> {
        char::from_u32(codepoint)
            .and_then(|character| standard::char_metric(font, character))
            .ok_or_else(|| missing_glyph(font, codepoint))
    }

    fn em(&self) -> f64 {
        match &self.kind {
            Kind::Standard(_) => 1000.0,
            Kind::Embedded(face) => f64::from(face.units_per_em),
        }
    }

    /// Returns the embedded face, `None` for a Standard 14 font.
    pub(crate) fn embedded(&self) -> Option<&Face> {
        match &self.kind {
            Kind::Standard(_) => None,
            Kind::Embedded(face) => Some(face),
        }
    }

    fn line_metrics(&self) -> LineMetrics {
        match &self.kind {
            Kind::Standard(font) => standard::line_metrics(*font),
            Kind::Embedded(face) => LineMetrics {
                ascender: face.ascender / self.em(),
                descender: face.descender / self.em(),
            },
        }
    }
}

/// Shapes `text` in `face` and refuses a character that it has no glyph for.
fn shaped(face: &Face, text: &str, budget: &Budget) -> PyResult<Vec<ShapedGlyph>> {
    let shaper = ShapingFace::of(face).map_err(|error| shape_error(&error))?;
    let glyphs = shaper
        .shape(text, budget)
        .map_err(|error| shape_error(&error))?
        .into_vec();
    if let Some(character) = glyphs
        .iter()
        .filter(|glyph| glyph.glyph == 0)
        .filter_map(|glyph| text[glyph.cluster.clone()].chars().next())
        .find(|character| !character.is_control())
    {
        return Err(PdfError::new_err(format!(
            "{} does not contain all glyphs of the text: no glyph for U+{:04X} ({character:?})",
            face.full_name,
            u32::from(character)
        )));
    }
    Ok(glyphs)
}

fn face_error(error: &FaceError) -> PyErr {
    match error {
        FaceError::Font(message) => PdfError::new_err(format!("invalid font: {message}")),
        FaceError::Unsupported(message) => {
            PdfError::new_err(format!("unsupported font: {message}"))
        }
    }
}

fn shape_error(error: &ShapeError) -> PyErr {
    match error {
        ShapeError::Font(message) => PdfError::new_err(format!("invalid font: {message}")),
        ShapeError::Limit(refusal) => limit_error(refusal),
    }
}

/// Returns the width of `glyphs` at `size` in a face of `em` units.
fn advance(glyphs: &[ShapedGlyph], size: f64, em: f64) -> f64 {
    glyphs
        .iter()
        .map(|glyph| f64::from(glyph.x_advance))
        .sum::<f64>()
        * size
        / em
}

#[pymethods]
impl _Font {
    /// Returns the Standard 14 font of a PostScript name.
    #[staticmethod]
    fn standard(name: &str) -> PyResult<Self> {
        crate::errors::boundary(|| {
            standard::font(name)
                .map(|font| Self {
                    kind: Kind::Standard(font),
                })
                .ok_or_else(|| PyValueError::new_err(format!("unknown Standard 14 font: {name:?}")))
        })?
    }

    /// Reads face `index` of an OpenType font file or collection.
    #[staticmethod]
    fn from_bytes(py: Python<'_>, data: &[u8], index: u32) -> PyResult<Self> {
        crate::errors::boundary(|| {
            let face = py
                .detach(|| Face::read(data, index))
                .map_err(|error| face_error(&error))?;
            Ok(Self {
                kind: Kind::Embedded(Arc::new(face)),
            })
        })?
    }

    /// Returns the instance at `weight` on an embedded face's weight axis,
    /// whose static program stays within `max_size` bytes.
    fn at_weight(&self, py: Python<'_>, weight: u16, max_size: Option<u64>) -> PyResult<Self> {
        crate::errors::boundary(|| {
            let Kind::Embedded(face) = &self.kind else {
                return Err(PyValueError::new_err("a Standard 14 font has no instances"));
            };
            let budget = Budget::default().with_limit(LimitCode::FontInputSize, max_size);
            let instance = py
                .detach(|| face.at_weight(weight, &budget))
                .map_err(|error| match error {
                    InstanceError::Refused(message) => PdfError::new_err(message),
                    InstanceError::Font(error) => face_error(&error),
                    // The file passed its limit already; what it flattens to did not.
                    InstanceError::Limit(refusal) => LimitError::new_err((
                        refusal.code().as_str(),
                        format!(
                            "the program of this instance is over the {}-byte limit",
                            refusal.limit().unwrap_or_default()
                        ),
                    )),
                })?;
            Ok(Self {
                kind: Kind::Embedded(Arc::new(instance)),
            })
        })?
    }

    /// The PostScript name of a Standard 14 font, `None` for an embedded face.
    #[getter]
    fn standard_name(&self) -> PyResult<Option<&'static str>> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(font) => Some(font.pdf_base_name()),
            Kind::Embedded(_) => None,
        })
    }

    /// The name that a PDF font dictionary gives the face.
    #[getter]
    fn postscript_name(&self) -> PyResult<&str> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(font) => font.pdf_base_name(),
            Kind::Embedded(face) => &face.postscript_name,
        })
    }

    #[getter(name)]
    fn full_name(&self) -> PyResult<&str> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(font) => font.pdf_base_name(),
            Kind::Embedded(face) => &face.full_name,
        })
    }

    #[getter]
    fn family(&self) -> PyResult<&str> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(font) => {
                let name = font.pdf_base_name();
                name.split('-').next().unwrap_or(name)
            }
            Kind::Embedded(face) => &face.family,
        })
    }

    #[getter]
    fn bold(&self) -> PyResult<bool> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(font) => font.pdf_base_name().contains("Bold"),
            Kind::Embedded(face) => face.bold,
        })
    }

    #[getter]
    fn italic(&self) -> PyResult<bool> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(font) => {
                let name = font.pdf_base_name();
                name.contains("Italic") || name.contains("Oblique")
            }
            Kind::Embedded(face) => face.italic,
        })
    }

    #[getter]
    fn serif(&self) -> PyResult<bool> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(font) => font.pdf_base_name().starts_with("Times"),
            Kind::Embedded(face) => face.serif,
        })
    }

    #[getter]
    fn weight(&self) -> PyResult<u16> {
        crate::errors::boundary(|| {
            Ok(match &self.kind {
                Kind::Standard(_) if self.bold()? => 700,
                Kind::Standard(_) => 400,
                Kind::Embedded(face) => face.weight,
            })
        })?
    }

    /// The minimum, default, and maximum of an embedded face's weight axis;
    /// `None` for an instance, whose program has no axes.
    #[getter]
    fn weight_axis(&self) -> PyResult<Option<(f32, f32, f32)>> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(_) => None,
            Kind::Embedded(face) => face
                .weight_axis
                .map(|[low, default, high]| (low, default, high)),
        })
    }

    #[getter]
    fn units_per_em(&self) -> PyResult<u16> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(_) => 1000,
            Kind::Embedded(face) => face.units_per_em,
        })
    }

    #[getter]
    fn ascender(&self) -> PyResult<f64> {
        crate::errors::boundary(|| self.line_metrics().ascender)
    }

    #[getter]
    fn descender(&self) -> PyResult<f64> {
        crate::errors::boundary(|| self.line_metrics().descender)
    }

    /// The face's box in fractions of the em.
    #[getter]
    fn bbox(&self) -> PyResult<(f64, f64, f64, f64)> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(font) => {
                let [x0, y0, x1, y1] = standard::font_bbox(*font);
                (x0, y0, x1, y1)
            }
            Kind::Embedded(face) => {
                let em = self.em();
                let [x0, y0, x1, y1] = face.bbox;
                (x0 / em, y0 / em, x1 / em, y1 / em)
            }
        })
    }

    /// The cap height and the italic angle that a font descriptor records,
    /// in font units scaled to 1000 per em and in degrees.
    #[getter]
    fn descriptor_metrics(&self) -> PyResult<(f64, f64)> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(_) => (0.0, 0.0),
            Kind::Embedded(face) => (face.cap_height * 1000.0 / self.em(), face.italic_angle),
        })
    }

    #[getter]
    fn glyph_count(&self) -> PyResult<usize> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(font) => font.metrics().character_metrics.len(),
            Kind::Embedded(face) => face.glyph_count as usize,
        })
    }

    #[getter]
    fn monospaced(&self) -> PyResult<bool> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(font) => font.metrics().is_fixed_pitch,
            Kind::Embedded(face) => face.monospaced,
        })
    }

    /// Whether an embedded face has outlines, which a CIDFont needs.
    #[getter]
    fn outlines(&self) -> PyResult<bool> {
        crate::errors::boundary(|| !matches!(&self.kind, Kind::Embedded(face) if !face.outlines))
    }

    /// Whether the embedded program has CFF outlines.
    #[getter]
    fn cff(&self) -> PyResult<bool> {
        crate::errors::boundary(|| matches!(&self.kind, Kind::Embedded(face) if face.cff))
    }

    /// The embedded program with all its glyphs, `None` for a Standard 14 font.
    fn program<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyBytes>>> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(_) => None,
            Kind::Embedded(face) => Some(PyBytes::new(py, &face.program)),
        })
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "Standard 14 has fixed tables; skrifa's CmapIterLimits cap monotonic mappings at char::MAX, so UTF-8 needs at most four bytes per codepoint"
    )]
    fn chars(&self) -> PyResult<String> {
        crate::errors::boundary(|| match &self.kind {
            Kind::Standard(font) => standard::chars(*font).collect(),
            Kind::Embedded(face) => Measure::new(face).chars().collect(),
        })
    }

    fn has_glyph(&self, codepoint: u32) -> PyResult<bool> {
        crate::errors::boundary(|| {
            char::from_u32(codepoint).is_some_and(|character| match &self.kind {
                Kind::Standard(font) => standard::glyph_code(*font, character).is_some(),
                Kind::Embedded(face) => Measure::new(face).glyph(character).is_some(),
            })
        })
    }

    /// Returns the advance of each character drawn alone, at `size`.
    #[pyo3(signature = (text, size, max_text_size=Some(1_048_576)))]
    fn char_widths<'py>(
        &self,
        py: Python<'py>,
        text: &Bound<'_, PyString>,
        size: f64,
        max_text_size: Option<u64>,
    ) -> PyResult<Bound<'py, PyTuple>> {
        crate::errors::boundary(|| {
            let (budget, text) =
                text_budget(text, None, &[(LimitCode::TextInputSize, max_text_size)])?;
            let mut widths = BudgetVec::new(&budget);
            for character in text.chars() {
                let width = match &self.kind {
                    Kind::Standard(font) => {
                        f64::from(Self::metric(*font, u32::from(character))?.width_x) * size
                            / 1000.0
                    }
                    Kind::Embedded(face) => {
                        let measure = Measure::new(face);
                        let glyph = measure
                            .glyph(character)
                            .ok_or_else(|| embedded_missing(face, character))?;
                        measure.advance(glyph) * size / self.em()
                    }
                };
                widths
                    .try_push(width)
                    .map_err(|error| limit_error(&error))?;
            }
            let count = u64::try_from(widths.len()).unwrap_or(u64::MAX);
            let tuple_size = py
                .get_type::<PyTuple>()
                .getattr("__basicsize__")?
                .extract::<u64>()?;
            let float_size = py
                .get_type::<PyFloat>()
                .getattr("__basicsize__")?
                .extract::<u64>()?;
            let slot_size = u64::try_from(std::mem::size_of::<usize>()).unwrap_or(u64::MAX);
            let output_size = tuple_size
                .saturating_add(count.saturating_mul(float_size.saturating_add(slot_size)));
            budget
                .charge(LimitCode::MemorySize, output_size)
                .map_err(|error| limit_error(&error))?;
            PyTuple::new(py, widths.iter().copied())
        })?
    }

    /// Returns the ink box of a character's glyph in fractions of the em.
    fn char_bbox(&self, codepoint: u32) -> PyResult<(f64, f64, f64, f64)> {
        crate::errors::boundary(|| {
            match &self.kind {
                Kind::Standard(font) => {
                    let metric = Self::metric(*font, codepoint)?;
                    Ok(metric.bbox.as_ref().map_or((0.0, 0.0, 0.0, 0.0), |bbox| {
                        (
                            f64::from(bbox.llx) / 1000.0,
                            f64::from(bbox.lly) / 1000.0,
                            f64::from(bbox.urx) / 1000.0,
                            f64::from(bbox.ury) / 1000.0,
                        )
                    }))
                }
                Kind::Embedded(face) => {
                    let measure = Measure::new(face);
                    let Some(character) = char::from_u32(codepoint) else {
                        return Err(PdfError::new_err(format!(
                            "{} does not contain all glyphs of the text: no glyph for U+{codepoint:04X}",
                            face.full_name
                        )));
                    };
                    let glyph = measure
                        .glyph(character)
                        .ok_or_else(|| embedded_missing(face, character))?;
                    let em = self.em();
                    // A strike's image is what a canvas paints; a damaged table
                    // measures as the outline, as it does when nothing is drawn.
                    let font = face.font();
                    let painted = Bitmaps::read(&font)
                        .ok()
                        .and_then(|bitmaps| bitmaps.best(glyph, f64::from(u16::MAX)))
                        .map(|found| {
                            let [x, y, width, height] = found.rect;
                            [x, y, x + width, y + height]
                        });
                    Ok(painted
                        .or_else(|| measure.ink(glyph))
                        .map_or((0.0, 0.0, 0.0, 0.0), |[x0, y0, x1, y1]| {
                            (x0 / em, y0 / em, x1 / em, y1 / em)
                        }))
                }
            }
        })?
    }

    /// Returns the width of one line of `text` at `size`.
    #[pyo3(signature = (text, size, max_text_size=Some(1_048_576)))]
    fn text_width(
        &self,
        py: Python<'_>,
        text: &Bound<'_, PyString>,
        size: f64,
        max_text_size: Option<u64>,
    ) -> PyResult<f64> {
        crate::errors::boundary(|| {
            let (budget, text) =
                text_budget(text, None, &[(LimitCode::TextInputSize, max_text_size)])?;
            match &self.kind {
                Kind::Standard(font) => {
                    if let Some(character) = text
                        .chars()
                        .find(|character| standard::glyph_code(*font, *character).is_none())
                    {
                        return Err(missing_glyph(*font, u32::from(character)));
                    }
                    standard::text_width(text, *font, size)
                        .ok_or_else(|| PdfError::new_err(LayoutError::NotWinAnsi.to_string()))
                }
                Kind::Embedded(face) => {
                    let em = self.em();
                    py.detach(|| Ok(advance(&shaped(face, text, &budget)?, size, em)))
                }
            }
        })?
    }

    /// Shapes one line of `text` to draw it on a canvas in an embedded face,
    /// in visual order, and refuses a colour glyph that it cannot paint and
    /// that has no outline, which would draw nothing under text that reads
    /// back. With `operation`, as for [`_Font::encode`].
    #[pyo3(signature = (text, *, operation=None))]
    #[expect(
        clippy::disallowed_methods,
        reason = "the character index is charged above; the returned records map budgeted shaped glyphs one to one"
    )]
    fn shape(
        &self,
        py: Python<'_>,
        text: &str,
        operation: Option<PyRef<'_, OperationBudget>>,
    ) -> PyResult<Vec<Placed>> {
        crate::errors::boundary(|| {
            let Kind::Embedded(face) = &self.kind else {
                return Err(PyValueError::new_err("a Standard 14 font is not shaped"));
            };
            let budget = match operation.as_deref() {
                Some(operation) => {
                    operation.ensure_active()?;
                    TextBudget::shared(operation.operation.clone())
                }
                None => TextBudget {
                    budget: Budget::default().share(),
                    start: None,
                },
            };
            // The character index of each byte, and the glyphs that Python
            // receives.
            let index_size = u64::try_from(text.len().saturating_add(1))
                .unwrap_or(u64::MAX)
                .saturating_mul(u64::try_from(std::mem::size_of::<usize>()).unwrap_or(u64::MAX));
            budget
                .charge(LimitCode::MemorySize, index_size)
                .map_err(|error| limit_error(&error))?;
            let budget = &budget;
            py.detach(|| {
                // Python indexes text by character, the shaper by UTF-8 byte.
                let mut characters = vec![0; text.len() + 1];
                for (index, (at, character)) in text.char_indices().enumerate() {
                    characters[at..at + character.len_utf8()].fill(index);
                }
                characters[text.len()] = text.chars().count();
                let glyphs = shaped(face, text, budget)?;
                let font = face.font();
                let bitmaps = Bitmaps::read(&font).map_err(|error| shape_error(&error))?;
                let refused = Colr::of_face(face, |colr| {
                    let painted = Painted {
                        colr,
                        bitmaps: &bitmaps,
                    };
                    refused_canvas_glyph(face, text, &glyphs, painted, budget)
                })
                .map_err(|error| shape_error(&error))?;
                if let Some(refused) = refused {
                    return Err(colour_refused(face, &refused));
                }
                Ok(glyphs
                    .into_iter()
                    .map(|glyph| {
                        (
                            glyph.glyph,
                            glyph.x_advance,
                            glyph.y_advance,
                            glyph.x_offset,
                            glyph.y_offset,
                            characters[glyph.text.start],
                            characters[glyph.text.end],
                            glyph.rtl,
                            characters[glyph.cluster.start],
                            characters[glyph.cluster.end],
                        )
                    })
                    .collect())
            })
        })?
    }

    /// Returns how a drawing at `size` points paints each of `glyphs` of an
    /// embedded face in a Type 3 font: `None` for a glyph that a CIDFont
    /// draws. COLR paints what it can, then a strike holds the glyph at
    /// [`DRAWING_PPI`] when it can, and a face with no outlines draws in
    /// Type 3 fonts alone. With `operation`, as for [`_Font::encode`].
    #[pyo3(signature = (glyphs, size, *, operation=None))]
    fn colour_glyphs(
        &self,
        py: Python<'_>,
        glyphs: Vec<u32>,
        size: f64,
        operation: Option<PyRef<'_, OperationBudget>>,
    ) -> PyResult<Vec<Option<ColourGlyph>>> {
        crate::errors::boundary(|| {
            let Kind::Embedded(face) = &self.kind else {
                return Err(PyValueError::new_err("a Standard 14 font has no glyph IDs"));
            };
            let budget = match operation.as_deref() {
                Some(operation) => {
                    operation.ensure_active()?;
                    TextBudget::shared(operation.operation.clone())
                }
                None => TextBudget {
                    budget: Budget::default().share(),
                    start: None,
                },
            };
            let budget = &budget;
            let ppem = size * DRAWING_PPI / 72.0;
            py.detach(|| {
                let font = face.font();
                let bitmaps = Bitmaps::read(&font).map_err(|error| shape_error(&error))?;
                let measure = Measure::new(face);
                let mut drawn = BudgetVec::new(budget);
                drawn
                    .try_reserve_exact(glyphs.len())
                    .map_err(|e| limit_error(&e))?;
                let verdicts = Colr::of_face(face, |colr| {
                    let mut verdicts = BudgetVec::new(budget);
                    verdicts.try_reserve_exact(glyphs.len())?;
                    for &glyph in &glyphs {
                        let verdict = match colr {
                            Some(colr) => colr.check(GlyphId::new(glyph), budget)?,
                            None => None,
                        };
                        verdicts.try_push(verdict)?;
                    }
                    Ok(verdicts)
                })
                .map_err(|e| limit_error(&e))?;
                for (&glyph, &verdict) in glyphs.iter().zip(&verdicts) {
                    budget.poll().map_err(|e| limit_error(&e))?;
                    let id = GlyphId::new(glyph);
                    let advance = measure.advance(id);
                    let colour = if verdict == Some(Verdict::Paints) {
                        Some((format!("g{glyph}c"), advance, None))
                    } else {
                        match bitmaps.best(id, ppem) {
                            Some(found) => {
                                let ppem = found.ppem;
                                Some((format!("g{glyph}s{ppem}"), advance, Some(ppem)))
                            }
                            None if face.outlines => None,
                            None => Some((format!("g{glyph}"), advance, Some(0))),
                        }
                    };
                    drawn.try_push(colour).map_err(|e| limit_error(&e))?;
                }
                Ok(drawn.into_vec())
            })
        })?
    }

    /// Returns the PNG of `glyph` in the strike of `ppem` that
    /// [`_Font::colour_glyphs`] named, and where its image lies in font units:
    /// `x`, `y`, the width, and the height.
    fn bitmap<'py>(
        &self,
        py: Python<'py>,
        glyph: u32,
        ppem: u16,
    ) -> PyResult<(Bound<'py, PyBytes>, f64, f64, f64, f64)> {
        crate::errors::boundary(|| {
            let Kind::Embedded(face) = &self.kind else {
                return Err(PyValueError::new_err("a Standard 14 font has no glyph IDs"));
            };
            let font = face.font();
            let found = Bitmaps::read(&font)
                .map_err(|error| shape_error(&error))?
                .best(GlyphId::new(glyph), f64::from(ppem))
                .ok_or_else(|| PdfError::new_err(format!("no strike holds the glyph {glyph}")))?;
            let [x, y, width, height] = found.rect;
            Ok((PyBytes::new(py, found.png), x, y, width, height))
        })?
    }

    /// Returns the advances of `glyphs` of an embedded face in thousandths
    /// of the em, as a CIDFont's `W` array records them.
    #[expect(
        clippy::disallowed_methods,
        reason = "the internal callers deduplicate glyph IDs from budgeted shaping, at most the loaded face's glyph count"
    )]
    fn glyph_widths(&self, glyphs: Vec<u32>) -> PyResult<Vec<f64>> {
        crate::errors::boundary(|| {
            let Kind::Embedded(face) = &self.kind else {
                return Err(PyValueError::new_err("a Standard 14 font has no glyph IDs"));
            };
            let measure = Measure::new(face);
            let em = self.em();
            Ok(glyphs
                .into_iter()
                .map(|glyph| measure.advance(GlyphId::new(glyph)) * 1000.0 / em)
                .collect())
        })?
    }

    /// Returns `(w1_y, v_x, v_y)` in thousandths of the em for each glyph ID
    /// in `glyphs`, as a CIDFont's `W2` array records them for `Identity-V`.
    #[pyo3(signature = (glyphs, *, operation=None))]
    fn glyph_v_metrics(
        &self,
        py: Python<'_>,
        glyphs: Vec<u32>,
        operation: Option<PyRef<'_, OperationBudget>>,
    ) -> PyResult<Vec<(f64, f64, f64)>> {
        crate::errors::boundary(|| {
            let Kind::Embedded(face) = &self.kind else {
                return Err(PyValueError::new_err("a Standard 14 font has no glyph IDs"));
            };
            let budget = match operation.as_deref() {
                Some(operation) => {
                    operation.ensure_active()?;
                    TextBudget::shared(operation.operation.clone())
                }
                None => TextBudget {
                    budget: Budget::default().share(),
                    start: None,
                },
            };
            let em = self.em();
            let budget = &budget;
            py.detach(|| {
                let shaper = ShapingFace::of(face).map_err(|error| shape_error(&error))?;
                let metrics = shaper
                    .vertical_metrics(&glyphs, budget)
                    .map_err(|error| shape_error(&error))?;
                let scale = 1000.0 / em;
                let mut result = BudgetVec::new(budget);
                result
                    .try_reserve_exact(metrics.len())
                    .map_err(|error| limit_error(&error))?;
                for &(v_adv, v_x, v_y) in metrics.iter() {
                    result
                        .try_push((
                            f64::from(v_adv) * scale,
                            f64::from(v_x) * scale,
                            f64::from(v_y) * scale,
                        ))
                        .map_err(|error| limit_error(&error))?;
                }
                Ok(result.into_vec())
            })
        })?
    }

    /// Returns the distance between baselines at `size`: `line_height` em,
    /// by default the font's own line height.
    #[pyo3(signature = (size, line_height=None))]
    fn leading(&self, size: f64, line_height: Option<f64>) -> PyResult<f64> {
        crate::errors::boundary(|| {
            self.line_metrics()
                .leading(size, line_height)
                .ok_or_else(|| PyValueError::new_err(LayoutError::InvalidGeometry.to_string()))
        })?
    }

    /// Returns the WinAnsi bytes that draw `text` in a Standard 14 font.
    ///
    /// With `operation`, a canvas's, the call charges the operation and
    /// observes its limits, deadline and cancellation.
    #[pyo3(signature = (text, max_text_size=Some(1_048_576), *, operation=None))]
    fn encode<'py>(
        &self,
        py: Python<'py>,
        text: &Bound<'_, PyString>,
        max_text_size: Option<u64>,
        operation: Option<PyRef<'_, OperationBudget>>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        crate::errors::boundary(|| {
            let Kind::Standard(font) = &self.kind else {
                return Err(PyValueError::new_err(
                    "an embedded face is not encoded in WinAnsi",
                ));
            };
            let font = *font;
            let (budget, text) = text_budget(
                text,
                operation.as_deref(),
                &[(LimitCode::TextInputSize, max_text_size)],
            )?;
            let mut bytes = BudgetVec::new(&budget);
            for character in text.chars() {
                if standard::glyph_code(font, character).is_none() {
                    return Err(missing_glyph(font, u32::from(character)));
                }
                let byte = standard::winansi_byte(character)
                    .ok_or_else(|| PdfError::new_err(LayoutError::NotWinAnsi.to_string()))?;
                bytes.try_push(byte).map_err(|error| limit_error(&error))?;
            }
            let base_size = py
                .get_type::<PyBytes>()
                .getattr("__basicsize__")?
                .extract::<u64>()?;
            let output_size = u64::try_from(bytes.len())
                .unwrap_or(u64::MAX)
                .saturating_add(base_size)
                .saturating_add(1);
            budget
                .charge(LimitCode::MemorySize, output_size)
                .map_err(|error| limit_error(&error))?;
            PyBytes::new_with(py, bytes.len(), |output| {
                output.copy_from_slice(&bytes);
                Ok(())
            })
        })?
    }

    /// Lays out `text` in a box `width` by `height`, its lines placed as
    /// canvas text places them, and returns the lines with their widths
    /// and whether each justifies, the height that they need, the spare
    /// height, the first baseline's depth in em, and the leading. At most
    /// `max_lines` lines, or any number for `None`. With `operation`, as for
    /// [`_Font::encode`].
    #[pyo3(signature = (text, width, height, size, line_height, justify, max_lines, max_text_size=Some(1_048_576), normalize=false, *, operation=None))]
    #[expect(clippy::too_many_arguments, reason = "the options of a text box")]
    fn layout(
        &self,
        py: Python<'_>,
        text: &Bound<'_, PyString>,
        width: f64,
        height: f64,
        size: f64,
        line_height: Option<f64>,
        justify: bool,
        max_lines: Option<u64>,
        max_text_size: Option<u64>,
        normalize: bool,
        operation: Option<PyRef<'_, OperationBudget>>,
    ) -> PyResult<Py<PyTuple>> {
        crate::errors::boundary(|| {
            let (budget, text) = text_budget(
                text,
                operation.as_deref(),
                &[
                    (LimitCode::TextInputSize, max_text_size),
                    (LimitCode::TextLineCount, max_lines),
                ],
            )?;
            let placement = Placement::lines(self.line_metrics(), line_height);
            let em = self.em();
            py.detach(|| {
                let normalized = if normalize {
                    let mut bytes = BudgetVec::new(&budget);
                    let mut chars = text.chars().peekable();
                    while let Some(char) = chars.next() {
                        let char = match char {
                            '\r' => {
                                if chars.peek() == Some(&'\n') {
                                    chars.next();
                                }
                                '\n'
                            }
                            '\t' => ' ',
                            char => char,
                        };
                        let mut encoded = [0; 4];
                        bytes
                            .try_extend_from_slice(char.encode_utf8(&mut encoded).as_bytes())
                            .map_err(|error| limit_error(&error))?;
                    }
                    Some(String::from_utf8(bytes.into_vec()).expect("normalized text is UTF-8"))
                } else {
                    None
                };
                let text = normalized.as_deref().unwrap_or(text);
                let layout = match &self.kind {
                    Kind::Standard(font) => standard::textbox_layout(
                        text,
                        (width, height),
                        *font,
                        size,
                        placement,
                        justify,
                        &budget,
                    ),
                    Kind::Embedded(face) => {
                        for line in text.lines() {
                            shaped(face, line, &budget)?;
                        }
                        let mut shape_failure: Option<PyErr> = None;
                        let result = standard::layout(
                            text,
                            (width, height),
                            size,
                            placement,
                            justify,
                            &budget,
                            |line| {
                                if shape_failure.is_some() {
                                    return f64::INFINITY;
                                }
                                match shaped(face, line, &budget) {
                                    Ok(glyphs) => advance(&glyphs, size, em),
                                    Err(error) => {
                                        shape_failure = Some(error);
                                        f64::INFINITY
                                    }
                                }
                            },
                        );
                        if let Some(error) = shape_failure {
                            return Err(error);
                        }
                        result
                    }
                }
                .map_err(|error| layout_error(&error, max_lines))?;
                let mut lines = BudgetVec::new(&budget);
                for line in &layout.lines {
                    let mut bytes = BudgetVec::new(&budget);
                    bytes
                        .try_extend_from_slice(line.text.as_bytes())
                        .map_err(|error| limit_error(&error))?;
                    // A line is a slice of the valid UTF-8 input.
                    let line_text = String::from_utf8(bytes.into_vec())
                        .expect("a layout line contains valid UTF-8");
                    lines
                        .try_push((line_text, line.width, line.justify))
                        .map_err(|error| limit_error(&error))?;
                }
                Python::attach(|py| {
                    let count = u64::try_from(lines.len()).unwrap_or(u64::MAX);
                    let tuple_size = py
                        .get_type::<PyTuple>()
                        .getattr("__basicsize__")?
                        .extract::<u64>()?;
                    let list_size = py
                        .get_type::<PyList>()
                        .getattr("__basicsize__")?
                        .extract::<u64>()?;
                    let string_size = py
                        .get_type::<PyString>()
                        .getattr("__basicsize__")?
                        .extract::<u64>()?;
                    let float_size = py
                        .get_type::<PyFloat>()
                        .getattr("__basicsize__")?
                        .extract::<u64>()?;
                    let slot = u64::try_from(std::mem::size_of::<usize>()).unwrap_or(u64::MAX);
                    let mut output_size = list_size
                        .saturating_add(count.saturating_mul(slot))
                        .saturating_add(tuple_size)
                        .saturating_add(5u64.saturating_mul(slot))
                        .saturating_add(count.saturating_add(4).saturating_mul(float_size));
                    for (text, _, _) in &lines {
                        let len = u64::try_from(text.len()).unwrap_or(u64::MAX);
                        output_size = output_size
                            .saturating_add(tuple_size)
                            .saturating_add(3u64.saturating_mul(slot))
                            .saturating_add(string_size)
                            .saturating_add(len.saturating_add(1).saturating_mul(4));
                    }
                    budget
                        .charge(LimitCode::MemorySize, output_size)
                        .map_err(|error| limit_error(&error))?;
                    let result = (
                        lines.into_vec(),
                        layout.height,
                        layout.spare_height,
                        layout.ascent,
                        layout.leading,
                    );
                    Ok(result.into_pyobject(py)?.unbind())
                })
            })
        })?
    }

    fn __repr__(&self) -> PyResult<String> {
        crate::errors::boundary(|| {
            let name = match &self.kind {
                Kind::Standard(font) => font.pdf_base_name(),
                Kind::Embedded(face) => &face.full_name,
            };
            format!("_Font({name:?})")
        })
    }
}

/// Maps a fallback shaping failure to a Python exception matching the
/// single-face contract when `faces` has one face.
fn fallback_shape_error(faces: &[Kind], error: &FallbackShapeError) -> PyErr {
    match error {
        FallbackShapeError::Shape(error) => shape_error(error),
        FallbackShapeError::VerticalStandard => PyValueError::new_err(
            "vertical writing requires embedded OpenType fonts; Standard 14 fonts only support horizontal text",
        ),
        FallbackShapeError::NotWinAnsi(_) => PyValueError::new_err(
            "Standard 14 fonts can only print WinAnsi (Latin-1-equivalent) characters; load an OpenType face with Font.from_file() for other text",
        ),
        FallbackShapeError::MissingGlyph(character) => {
            if let [Kind::Embedded(face)] = faces {
                embedded_missing(face, *character)
            } else {
                PdfError::new_err(format!(
                    "none of the configured fonts contain a glyph for U+{:04X} ({character:?})",
                    u32::from(*character)
                ))
            }
        }
    }
}

fn kind_em(kind: &Kind) -> f64 {
    match kind {
        Kind::Standard(_) => 1000.0,
        Kind::Embedded(face) => f64::from(face.units_per_em),
    }
}

fn kind_line_metrics(kind: &Kind) -> LineMetrics {
    match kind {
        Kind::Standard(font) => standard::line_metrics(*font),
        Kind::Embedded(face) => LineMetrics {
            ascender: face.ascender / f64::from(face.units_per_em),
            descender: face.descender / f64::from(face.units_per_em),
        },
    }
}

fn fallback_sources<'a>(kinds: &'a [Kind], budget: &Budget) -> PyResult<Vec<FallbackSource<'a>>> {
    let mut sources = BudgetVec::new(budget);
    sources
        .try_reserve_exact(kinds.len())
        .map_err(|error| limit_error(&error))?;
    for kind in kinds {
        let source = match kind {
            Kind::Standard(font) => FallbackSource::Standard(*font),
            Kind::Embedded(face) => FallbackSource::Embedded(face),
        };
        sources
            .try_push(source)
            .map_err(|error| limit_error(&error))?;
    }
    Ok(sources.into_vec())
}

fn fallback_advance(
    kinds: &[Kind],
    glyphs: &[FallbackShapedGlyph],
    size: f64,
    vertical: bool,
) -> f64 {
    glyphs
        .iter()
        .map(|glyph| {
            let adv = if vertical {
                f64::from(-glyph.y_advance)
            } else {
                f64::from(glyph.x_advance)
            };
            adv * size / kind_em(&kinds[glyph.face_index])
        })
        .sum()
}

/// Shapes one line of `text` across an ordered fallback sequence of `faces`,
/// horizontally or vertically. `colour_check` controls colour-glyph validation:
/// `0` skips colour checks (e.g. invisible text), `1` refuses colour glyphs
/// that neither COLR/bitmap painting nor outlines cover (canvas drawing), and
/// `2` refuses any colour glyph lacking an outline (e.g. text clipping paths).
#[pyfunction]
#[pyo3(signature = (faces, text, *, vertical=false, colour_check=1, operation=None))]
#[expect(
    clippy::disallowed_methods,
    reason = "the character index is charged above; returned records map budgeted shaped glyphs one to one"
)]
pub fn shape_text_fallback(
    py: Python<'_>,
    faces: Vec<PyRef<'_, _Font>>,
    text: &str,
    vertical: bool,
    colour_check: u8,
    operation: Option<PyRef<'_, OperationBudget>>,
) -> PyResult<Vec<FallbackPlaced>> {
    crate::errors::boundary(|| {
        if faces.is_empty() {
            return Err(PyValueError::new_err("at least one font face is required"));
        }
        if colour_check > 2 {
            return Err(PyValueError::new_err(format!(
                "invalid colour_check mode: {colour_check}"
            )));
        }
        let budget = match operation.as_deref() {
            Some(operation) => {
                operation.ensure_active()?;
                TextBudget::shared(operation.operation.clone())
            }
            None => TextBudget {
                budget: Budget::default().share(),
                start: None,
            },
        };
        let mut kinds = BudgetVec::new(&budget);
        kinds
            .try_reserve_exact(faces.len())
            .map_err(|error| limit_error(&error))?;
        for face in &faces {
            kinds
                .try_push(face.kind.clone())
                .map_err(|error| limit_error(&error))?;
        }
        let kinds = kinds.into_vec();
        let index_size = u64::try_from(text.len().saturating_add(1))
            .unwrap_or(u64::MAX)
            .saturating_mul(u64::try_from(std::mem::size_of::<usize>()).unwrap_or(u64::MAX));
        budget
            .charge(LimitCode::MemorySize, index_size)
            .map_err(|error| limit_error(&error))?;
        let direction = if vertical {
            WritingDirection::Vertical
        } else {
            WritingDirection::Horizontal
        };
        let budget = &budget;
        py.detach(|| {
            let mut characters = vec![0; text.len() + 1];
            for (index, (at, character)) in text.char_indices().enumerate() {
                characters[at..at + character.len_utf8()].fill(index);
            }
            characters[text.len()] = text.chars().count();
            let sources = fallback_sources(&kinds, budget)?;
            let glyphs = shape_with_fallback(&sources, text, direction, budget)
                .map_err(|error| fallback_shape_error(&kinds, &error))?;
            if colour_check != 0 {
                for (face_index, kind) in kinds.iter().enumerate() {
                    budget.poll().map_err(|error| limit_error(&error))?;
                    let Kind::Embedded(face) = kind else {
                        continue;
                    };
                    let mut per_face = BudgetVec::new(budget);
                    for glyph in glyphs.iter().filter(|g| g.face_index == face_index) {
                        per_face
                            .try_push(ShapedGlyph {
                                glyph: glyph.glyph,
                                x_advance: glyph.x_advance,
                                y_advance: glyph.y_advance,
                                x_offset: glyph.x_offset,
                                y_offset: glyph.y_offset,
                                cluster: glyph.cluster.clone(),
                                text: glyph.text.clone(),
                                rtl: glyph.rtl,
                            })
                            .map_err(|error| limit_error(&error))?;
                    }
                    if per_face.is_empty() {
                        continue;
                    }
                    if colour_check == 2 {
                        if !face.outlines {
                            return Err(PdfError::new_err(format!(
                                "{} has colour bitmaps and no outlines, so it cannot clip text",
                                face.full_name
                            )));
                        }
                        let refused = refused_colour_glyph(face, text, &per_face, budget)
                            .map_err(|error| shape_error(&error))?;
                        if let Some(character) = refused {
                            return Err(colour_refused(
                                face,
                                &Refused {
                                    character,
                                    glyph: 0,
                                    verdict: None,
                                },
                            ));
                        }
                    } else {
                        let font = face.font();
                        let bitmaps = Bitmaps::read(&font).map_err(|error| shape_error(&error))?;
                        let refused = Colr::of_face(face, |colr| {
                            let painted = Painted {
                                colr,
                                bitmaps: &bitmaps,
                            };
                            refused_canvas_glyph(face, text, &per_face, painted, budget)
                        })
                        .map_err(|error| shape_error(&error))?;
                        if let Some(refused) = refused {
                            return Err(colour_refused(face, &refused));
                        }
                    }
                }
            }
            Ok(glyphs
                .into_iter()
                .map(|glyph| {
                    (
                        glyph.face_index,
                        glyph.glyph,
                        glyph.x_advance,
                        glyph.y_advance,
                        glyph.x_offset,
                        glyph.y_offset,
                        characters[glyph.text.start],
                        characters[glyph.text.end],
                        glyph.rtl,
                        characters[glyph.cluster.start],
                        characters[glyph.cluster.end],
                    )
                })
                .collect())
        })
    })?
}

/// Lays out `text` in a box across an ordered fallback sequence of `faces`,
/// horizontally or vertically.
#[pyfunction]
#[pyo3(signature = (faces, text, width, height, size, line_height, justify, max_lines, max_text_size=Some(1_048_576), normalize=false, vertical=false, *, operation=None))]
#[expect(
    clippy::too_many_arguments,
    reason = "the options of a text box with fallback and direction"
)]
pub fn layout_text_fallback(
    py: Python<'_>,
    faces: Vec<PyRef<'_, _Font>>,
    text: &Bound<'_, PyString>,
    width: f64,
    height: f64,
    size: f64,
    line_height: Option<f64>,
    justify: bool,
    max_lines: Option<u64>,
    max_text_size: Option<u64>,
    normalize: bool,
    vertical: bool,
    operation: Option<PyRef<'_, OperationBudget>>,
) -> PyResult<Py<PyTuple>> {
    crate::errors::boundary(|| {
        if faces.is_empty() {
            return Err(PyValueError::new_err("at least one font face is required"));
        }
        let (budget, text) = text_budget(
            text,
            operation.as_deref(),
            &[
                (LimitCode::TextInputSize, max_text_size),
                (LimitCode::TextLineCount, max_lines),
            ],
        )?;
        let mut kinds = BudgetVec::new(&budget);
        kinds
            .try_reserve_exact(faces.len())
            .map_err(|error| limit_error(&error))?;
        for face in &faces {
            kinds
                .try_push(face.kind.clone())
                .map_err(|error| limit_error(&error))?;
        }
        let kinds = kinds.into_vec();
        let metrics = kind_line_metrics(&kinds[0]);
        let placement = if vertical {
            Placement {
                ascent: 0.5,
                descent: 0.5,
                line_height: metrics.line_height(line_height),
            }
        } else {
            Placement::lines(metrics, line_height)
        };
        let direction = if vertical {
            WritingDirection::Vertical
        } else {
            WritingDirection::Horizontal
        };
        py.detach(|| {
            let normalized = if normalize {
                let mut bytes = BudgetVec::new(&budget);
                let mut chars = text.chars().peekable();
                while let Some(char) = chars.next() {
                    let char = match char {
                        '\r' => {
                            if chars.peek() == Some(&'\n') {
                                chars.next();
                            }
                            '\n'
                        }
                        '\t' => ' ',
                        char => char,
                    };
                    let mut encoded = [0; 4];
                    bytes
                        .try_extend_from_slice(char.encode_utf8(&mut encoded).as_bytes())
                        .map_err(|error| limit_error(&error))?;
                }
                Some(String::from_utf8(bytes.into_vec()).expect("normalized text is UTF-8"))
            } else {
                None
            };
            let text = normalized.as_deref().unwrap_or(text);
            let sources = fallback_sources(&kinds, &budget)?;
            let mut shapers: BudgetVec<'_, Option<ShapingFace>> = BudgetVec::new(&budget);
            shapers
                .try_reserve_exact(sources.len())
                .map_err(|error| limit_error(&error))?;
            for _ in 0..sources.len() {
                shapers
                    .try_push(None)
                    .map_err(|error| limit_error(&error))?;
            }
            for (line_idx, line) in text.lines().enumerate() {
                budget
                    .check(
                        LimitCode::TextLineCount,
                        u64::try_from(line_idx.saturating_add(1)).unwrap_or(u64::MAX),
                    )
                    .map_err(|error| limit_error(&error))?;
                shape_with_fallback_cached(&sources, &mut shapers, line, direction, &budget)
                    .map_err(|error| fallback_shape_error(&kinds, &error))?;
            }
            let mut shape_failure: Option<PyErr> = None;
            let layout = standard::layout(
                text,
                (width, height),
                size,
                placement,
                justify,
                &budget,
                |line| {
                    if shape_failure.is_some() {
                        return f64::INFINITY;
                    }
                    match shape_with_fallback_cached(
                        &sources,
                        &mut shapers,
                        line,
                        direction,
                        &budget,
                    ) {
                        Ok(glyphs) => fallback_advance(&kinds, &glyphs, size, vertical),
                        Err(error) => {
                            shape_failure = Some(fallback_shape_error(&kinds, &error));
                            f64::INFINITY
                        }
                    }
                },
            );
            if let Some(error) = shape_failure {
                return Err(error);
            }
            let layout = layout.map_err(|error| layout_error(&error, max_lines))?;
            let mut lines = BudgetVec::new(&budget);
            for line in &layout.lines {
                let mut bytes = BudgetVec::new(&budget);
                bytes
                    .try_extend_from_slice(line.text.as_bytes())
                    .map_err(|error| limit_error(&error))?;
                let line_text = String::from_utf8(bytes.into_vec())
                    .expect("a layout line contains valid UTF-8");
                lines
                    .try_push((line_text, line.width, line.justify))
                    .map_err(|error| limit_error(&error))?;
            }
            Python::attach(|py| {
                let count = u64::try_from(lines.len()).unwrap_or(u64::MAX);
                let tuple_size = py
                    .get_type::<PyTuple>()
                    .getattr("__basicsize__")?
                    .extract::<u64>()?;
                let list_size = py
                    .get_type::<PyList>()
                    .getattr("__basicsize__")?
                    .extract::<u64>()?;
                let string_size = py
                    .get_type::<PyString>()
                    .getattr("__basicsize__")?
                    .extract::<u64>()?;
                let float_size = py
                    .get_type::<PyFloat>()
                    .getattr("__basicsize__")?
                    .extract::<u64>()?;
                let slot = u64::try_from(std::mem::size_of::<usize>()).unwrap_or(u64::MAX);
                let mut output_size = list_size
                    .saturating_add(count.saturating_mul(slot))
                    .saturating_add(tuple_size)
                    .saturating_add(5u64.saturating_mul(slot))
                    .saturating_add(count.saturating_add(4).saturating_mul(float_size));
                for (text, _, _) in &lines {
                    let len = u64::try_from(text.len()).unwrap_or(u64::MAX);
                    output_size = output_size
                        .saturating_add(tuple_size)
                        .saturating_add(3u64.saturating_mul(slot))
                        .saturating_add(string_size)
                        .saturating_add(len.saturating_add(1).saturating_mul(4));
                }
                budget
                    .charge(LimitCode::MemorySize, output_size)
                    .map_err(|error| limit_error(&error))?;
                let result = (
                    lines.into_vec(),
                    layout.height,
                    layout.spare_height,
                    layout.ascent,
                    layout.leading,
                );
                Ok(result.into_pyobject(py)?.unbind())
            })
        })
    })?
}

/// Lays out styled rich-text spans with UAX #9 BiDi resolution, UAX #14 +
/// UAX #29 wrapping, mixed Standard 14 / OpenType faces and sizes, decoration
/// rules, and hyperlink hit-boxes.
#[pyfunction]
#[pyo3(signature = (
    faces,
    spans,
    width,
    height,
    base_direction,
    align,
    line_height=None,
    max_lines=None,
    max_text_size=Some(1_048_576),
    /,
    *,
    check_colour=true,
    operation=None,
))]
#[expect(
    clippy::too_many_arguments,
    reason = "styled rich-text layout geometry, direction, alignment, and budget options"
)]
pub fn layout_rich_text(
    py: Python<'_>,
    faces: Vec<PyRef<'_, _Font>>,
    spans: Vec<RichSpanArg>,
    width: Option<f64>,
    height: f64,
    base_direction: &str,
    align: &str,
    line_height: Option<f64>,
    max_lines: Option<u64>,
    max_text_size: Option<u64>,
    check_colour: bool,
    operation: Option<PyRef<'_, OperationBudget>>,
) -> PyResult<RichLayoutRecord> {
    crate::errors::boundary(|| {
        if faces.is_empty() {
            return Err(PyValueError::new_err("at least one font face is required"));
        }
        let parsed_dir = match base_direction {
            "auto" => RichBaseDirection::Auto,
            "ltr" => RichBaseDirection::Ltr,
            "rtl" => RichBaseDirection::Rtl,
            other => {
                return Err(PyValueError::new_err(format!(
                    "base_direction must be one of auto, ltr, rtl: {other:?}"
                )));
            }
        };
        let parsed_align = match align {
            "left" => RichAlign::Left,
            "center" => RichAlign::Center,
            "right" => RichAlign::Right,
            "justify" => RichAlign::Justify,
            "start" => RichAlign::Start,
            "end" => RichAlign::End,
            other => {
                return Err(PyValueError::new_err(format!(
                    "align must be one of left, center, right, justify, start, end: {other:?}"
                )));
            }
        };
        let limits = [
            (LimitCode::TextInputSize, max_text_size),
            (LimitCode::TextLineCount, max_lines),
        ];
        let budget = match operation.as_deref() {
            Some(operation) => {
                operation.ensure_active()?;
                let mut shared = operation.operation.clone();
                for &(code, limit) in &limits {
                    if let Some(limit) = limit {
                        shared = shared
                            .tightened(code, limit)
                            .map_err(|error| limit_error(&error))?;
                    }
                }
                TextBudget::shared(shared)
            }
            None => TextBudget {
                budget: limits
                    .iter()
                    .fold(Budget::default(), |budget, &(code, limit)| {
                        budget.with_limit(code, limit)
                    })
                    .share(),
                start: None,
            },
        };
        let mut kinds = BudgetVec::new(&budget);
        kinds
            .try_reserve_exact(faces.len())
            .map_err(|error| limit_error(&error))?;
        for face in &faces {
            kinds
                .try_push(face.kind.clone())
                .map_err(|error| limit_error(&error))?;
        }
        let kinds = kinds.into_vec();
        let options = RichLayoutOptions {
            max_width: width,
            max_height: height,
            base_direction: parsed_dir,
            align: parsed_align,
            line_height,
        };
        let budget = &budget;
        py.detach(|| {
            let sources = fallback_sources(&kinds, budget)?;
            let mut span_inputs = BudgetVec::new(budget);
            span_inputs
                .try_reserve_exact(spans.len())
                .map_err(|error| limit_error(&error))?;
            for (text, face_index, fallback_faces, size, underline, strikethrough, link_id) in
                &spans
            {
                span_inputs
                    .try_push(RichSpanInput {
                        text: text.as_str(),
                        face_index: *face_index,
                        fallback_faces: fallback_faces.as_slice(),
                        size: *size,
                        underline: *underline,
                        strikethrough: *strikethrough,
                        link_id: *link_id,
                    })
                    .map_err(|error| limit_error(&error))?;
            }
            let layout = rich_layout::layout_rich_text(&sources, &span_inputs, options, budget)
                .map_err(|error| rich_layout_error(&kinds, &error))?;

            if check_colour && (width.is_none() || layout.fits()) {
                for (face_index, kind) in kinds.iter().enumerate() {
                    let Kind::Embedded(face) = kind else {
                        continue;
                    };
                    let mut per_face = BudgetVec::new(budget);
                    for line in &layout.lines {
                        for run in &line.runs {
                            for glyph in run.glyphs.iter().filter(|g| g.face_index == face_index) {
                                per_face
                                    .try_push(ShapedGlyph {
                                        glyph: glyph.glyph_id,
                                        x_advance: glyph.x_advance_units,
                                        y_advance: glyph.y_advance_units,
                                        x_offset: glyph.x_offset_units,
                                        y_offset: glyph.y_offset_units,
                                        cluster: glyph.cluster.clone(),
                                        text: glyph.text.clone(),
                                        rtl: glyph.rtl,
                                    })
                                    .map_err(|error| limit_error(&error))?;
                            }
                        }
                    }
                    if per_face.is_empty() {
                        continue;
                    }
                    let font = face.font();
                    let bitmaps = Bitmaps::read(&font).map_err(|error| shape_error(&error))?;
                    let refused = Colr::of_face(face, |colr| {
                        let painted = Painted {
                            colr,
                            bitmaps: &bitmaps,
                        };
                        refused_canvas_glyph(face, &layout.text, &per_face, painted, budget)
                    })
                    .map_err(|error| shape_error(&error))?;
                    if let Some(refused) = refused {
                        return Err(colour_refused(face, &refused));
                    }
                }
            }

            // Map UTF-8 byte offsets in `layout.text` to Python character indices.
            let mut characters = BudgetVec::new(budget);
            characters
                .try_reserve_exact(layout.text.len().saturating_add(1))
                .map_err(|error| limit_error(&error))?;
            for _ in 0..=layout.text.len() {
                characters
                    .try_push(0usize)
                    .map_err(|error| limit_error(&error))?;
            }
            let mut total_chars = 0usize;
            for (index, (at, character)) in layout.text.char_indices().enumerate() {
                characters[at..at + character.len_utf8()].fill(index);
                total_chars = index + 1;
            }
            characters[layout.text.len()] = total_chars;

            let mut out_lines = BudgetVec::new(budget);
            out_lines
                .try_reserve_exact(layout.lines.len())
                .map_err(|error| limit_error(&error))?;
            for line in &layout.lines {
                let mut out_runs = BudgetVec::new(budget);
                out_runs
                    .try_reserve_exact(line.runs.len())
                    .map_err(|error| limit_error(&error))?;
                for run in &line.runs {
                    let mut out_glyphs = BudgetVec::new(budget);
                    out_glyphs
                        .try_reserve_exact(run.glyphs.len())
                        .map_err(|error| limit_error(&error))?;
                    for glyph in &run.glyphs {
                        out_glyphs
                            .try_push((
                                glyph.face_index,
                                glyph.glyph_id,
                                glyph.x_advance_units,
                                glyph.y_advance_units,
                                glyph.x_offset_units,
                                glyph.y_offset_units,
                                characters[glyph.text.start],
                                characters[glyph.text.end],
                                glyph.rtl,
                                characters[glyph.cluster.start],
                                characters[glyph.cluster.end],
                                glyph.extra_advance,
                            ))
                            .map_err(|error| limit_error(&error))?;
                    }
                    out_runs
                        .try_push((
                            run.span_index,
                            run.face_index,
                            run.size,
                            run.x,
                            run.width,
                            run.rtl,
                            out_glyphs.into_vec(),
                        ))
                        .map_err(|error| limit_error(&error))?;
                }
                out_lines
                    .try_push((
                        line.baseline_y,
                        line.ascent,
                        line.descent,
                        line.width,
                        line.is_rtl_paragraph,
                        line.justified,
                        out_runs.into_vec(),
                    ))
                    .map_err(|error| limit_error(&error))?;
            }

            let mut out_decs = BudgetVec::new(budget);
            out_decs
                .try_reserve_exact(layout.decorations.len())
                .map_err(|error| limit_error(&error))?;
            for dec in &layout.decorations {
                out_decs
                    .try_push((
                        dec.span_index,
                        dec.is_strikethrough,
                        dec.x0,
                        dec.x1,
                        dec.y,
                        dec.thickness,
                    ))
                    .map_err(|error| limit_error(&error))?;
            }

            let mut out_links = BudgetVec::new(budget);
            out_links
                .try_reserve_exact(layout.links.len())
                .map_err(|error| limit_error(&error))?;
            for link in &layout.links {
                out_links
                    .try_push((link.link_id, link.x0, link.y0, link.x1, link.y1))
                    .map_err(|error| limit_error(&error))?;
            }

            Ok((
                layout.text,
                out_lines.into_vec(),
                out_decs.into_vec(),
                out_links.into_vec(),
                layout.height,
                layout.spare_height,
            ))
        })
    })?
}

fn rich_layout_error(faces: &[Kind], error: &RichLayoutError) -> PyErr {
    match error {
        RichLayoutError::InvalidGeometry => PyValueError::new_err(error.to_string()),
        RichLayoutError::NotWinAnsi(_) => PyValueError::new_err(
            "Standard 14 fonts can only print WinAnsi (Latin-1-equivalent) characters; load an OpenType face with Font.from_file() for other text",
        ),
        RichLayoutError::MissingGlyph(character) => {
            if let [Kind::Embedded(face)] = faces {
                embedded_missing(face, *character)
            } else {
                PdfError::new_err(format!(
                    "none of the configured fonts contain a glyph for U+{:04X} ({character:?})",
                    u32::from(*character)
                ))
            }
        }
        RichLayoutError::Narrow | RichLayoutError::BreakContext | RichLayoutError::Font(_) => {
            PdfError::new_err(error.to_string())
        }
        RichLayoutError::Limit(refusal) => limit_error(refusal),
    }
}

/// A font file of an installed font package, which rendering reads the
/// first time that a page needs it, at most `max_size` bytes; one object
/// serves every document that renders with it, so the file is read once.
#[pyclass(frozen, module = "pyropdf._core")]
pub struct _FontFile(Arc<FontFile>);

#[pymethods]
impl _FontFile {
    #[new]
    fn new(path: PathBuf, max_size: Option<u64>) -> PyResult<Self> {
        crate::errors::boundary(|| Self(Arc::new(FontFile::new(path, max_size))))
    }
}

/// A face that renders the CJK fonts of one language that a document does
/// not embed: a loaded OpenType face or an installed font file.
#[derive(FromPyObject)]
pub enum FallbackFace<'py> {
    Font(PyRef<'py, _Font>),
    File(PyRef<'py, _FontFile>),
}

/// Sets the faces that render the CJK fonts that `document` does not
/// embed, replacing all of them: each of `faces` holds a language tag,
/// `ja`, `ko`, `zh-CN`, or `zh-TW`, whether the face is the serif one, and
/// the face.
#[pyfunction]
pub fn set_fallback_faces(
    document: &_Document,
    faces: Vec<(String, bool, FallbackFace<'_>)>,
) -> PyResult<()> {
    crate::errors::boundary(|| {
        let mut fallback = Fallback::default();
        for (tag, serif, face) in faces {
            let language = Language::from_tag(&tag).ok_or_else(|| {
                PyValueError::new_err(format!(
                    "a fallback font language is 'ja', 'ko', 'zh-CN', or 'zh-TW': {tag:?}"
                ))
            })?;
            let source = match face {
                FallbackFace::Font(font) => match &font.kind {
                    Kind::Embedded(face) => Source::Face(Arc::clone(face)),
                    Kind::Standard(_) => {
                        return Err(PdfError::new_err(
                            "a Standard 14 font cannot render CJK text",
                        ));
                    }
                },
                FallbackFace::File(file) => Source::File(Arc::clone(&file.0)),
            };
            fallback.set(language, serif, Some(source));
        }
        document.set_fallback(fallback);
        Ok(())
    })?
}

/// Bounds a text operation before input-derived collections grow.
fn text_budget<'a>(
    text: &'a Bound<'_, PyString>,
    operation: Option<&OperationBudget>,
    limits: &[(LimitCode, Option<u64>)],
) -> PyResult<(TextBudget, &'a str)> {
    let budget = match operation {
        Some(operation) => {
            operation.ensure_active()?;
            let mut budget = operation.operation.clone();
            for &(code, limit) in limits {
                if let Some(limit) = limit {
                    budget = budget
                        .tightened(code, limit)
                        .map_err(|error| limit_error(&error))?;
                }
            }
            TextBudget::shared(budget)
        }
        None => TextBudget {
            budget: limits
                .iter()
                .fold(Budget::default(), |budget, &(code, limit)| {
                    budget.with_limit(code, limit)
                })
                .share(),
            start: None,
        },
    };
    // Call str's own length method: a subclass may override __len__.
    let chars = text
        .py()
        .get_type::<PyString>()
        .getattr("__len__")?
        .call1((text,))?
        .extract::<u64>()?;
    budget
        .check(LimitCode::TextInputSize, chars)
        .map_err(|error| limit_error(&error))?;
    // CPython may create a UTF-8 cache while converting a non-ASCII string.
    budget
        .charge(
            LimitCode::MemorySize,
            chars.saturating_mul(4).saturating_add(1),
        )
        .map_err(|error| limit_error(&error))?;
    let text = text.to_str()?;
    let len = u64::try_from(text.len()).unwrap_or(u64::MAX);
    budget
        .check(LimitCode::TextInputSize, len)
        .map_err(|error| limit_error(&error))?;
    Ok((budget, text))
}

/// Refuses a character that the font has no glyph for, naming it.
fn missing_glyph(font: Base14Font, codepoint: u32) -> PyErr {
    let shown =
        char::from_u32(codepoint).map_or_else(String::new, |character| format!("{character:?} "));
    PdfError::new_err(format!(
        "{} has no glyph for {shown}(U+{codepoint:04X}); a Standard 14 font draws WinAnsi text",
        font.pdf_base_name()
    ))
}

/// Refuses a character that an embedded face has no glyph for, naming it.
fn embedded_missing(face: &Face, character: char) -> PyErr {
    PdfError::new_err(format!(
        "{} does not contain all glyphs of the text: no glyph for U+{:04X} ({character:?})",
        face.full_name,
        u32::from(character)
    ))
}

/// Refuses a character whose glyph is a colour glyph with no outline, or whose
/// COLR paints do not read, naming it and the paint that stands in the way.
fn colour_refused(face: &Face, refused: &Refused) -> PyErr {
    let Refused {
        character,
        glyph,
        verdict,
    } = *refused;
    let name = &face.full_name;
    let code = u32::from(character);
    let no_outline = format!(
        "{name} cannot draw U+{code:04X} ({character:?}): its glyph is a colour glyph with no outline"
    );
    PdfError::new_err(match verdict {
        Some(Verdict::Damaged(reason)) => format!(
            "{name} cannot draw U+{code:04X} ({character:?}): its colour glyph {glyph} does not paint: {reason}"
        ),
        Some(Verdict::Cannot(paint)) => {
            format!(
                "{no_outline}, and colour glyph {glyph} needs {paint}, which the canvas does not paint"
            )
        }
        Some(Verdict::Paints) | None => no_outline,
    })
}

/// Maps a refused COLR glyph, naming it, or what the budget refused.
fn colr_error(face: &Face, glyph: u32, error: &ColrError) -> PyErr {
    match error {
        ColrError::Store(error) => store_error(error),
        _ => PdfError::new_err(format!(
            "{} cannot draw its colour glyph {glyph}: {error}",
            face.full_name,
        )),
    }
}

/// Maps a refused layout: too many lines is the limit `text_line_count`.
fn layout_error(error: &LayoutError, max_lines: Option<u64>) -> PyErr {
    match error {
        LayoutError::Lines => LimitError::new_err((
            LimitCode::TextLineCount.as_str(),
            format!(
                "the text lays out in more than {} lines",
                max_lines.unwrap_or(u64::MAX)
            ),
        )),
        LayoutError::Limit(refusal) => limit_error(refusal),
        LayoutError::InvalidGeometry => PyValueError::new_err(error.to_string()),
        _ => PdfError::new_err(error.to_string()),
    }
}

/// The budget of one text call: its own, or a view of a canvas operation.
///
/// A canvas charges the bytes that it keeps of a call's result itself, so
/// a call returns to the operation, when it ends, the memory that it
/// charged and did not release.
struct TextBudget {
    budget: SharedBudget,
    /// The operation's memory in use when the call began.
    start: Option<u64>,
}

impl TextBudget {
    fn shared(budget: SharedBudget) -> Self {
        let start = Some(budget.used(LimitCode::MemorySize));
        Self { budget, start }
    }
}

impl Deref for TextBudget {
    type Target = Budget;

    fn deref(&self) -> &Budget {
        &self.budget
    }
}

fn codec_budget(
    document: &_Document,
    operation: Option<&OperationBudget>,
) -> PyResult<SharedBudget> {
    if let Some(op) = operation {
        op.ensure_active()?;
        Ok(op.operation.clone())
    } else {
        Ok(document.budget())
    }
}

/// Returns `(vertical, can_extend, base_font)` for a Type 0 font handle
/// `(root, path)`, or `None` when it is not a valid Type 0 composite font.
///
/// Uses lightweight metadata inspection without decompressing embedded font
/// programs.
#[pyfunction(signature = (document, root, path, *, operation=None))]
pub fn type0_inspect(
    py: Python<'_>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    operation: Option<PyRef<'_, OperationBudget>>,
) -> PyResult<Option<(bool, bool, Option<String>)>> {
    crate::errors::boundary(|| {
        let budget = codec_budget(document, operation.as_deref())?;
        let version = document.reading()?;
        let Some(dict) = resolve_dict(&version, root, &path, &budget)? else {
            return Ok(None);
        };
        let summary = py
            .detach(|| Type0Codec::inspect(&version, &dict, &budget))
            .map_err(|error| store_error(&error))?;
        Ok(summary.map(|s| (s.vertical, s.can_extend, s.base_font)))
    })?
}

/// Decodes a batch of raw PDF strings through a Type 0 font handle, returning
/// `(vertical, decoded_per_string)` where each decoded item is
/// `(code_bytes, unicode_text, advance)`.
type DecodedType0Batch<'py> = (bool, Vec<Vec<(Bound<'py, PyBytes>, String, f64)>>);

#[pyfunction(signature = (document, root, path, strings, *, operation=None))]
pub fn type0_decode<'py>(
    py: Python<'py>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    strings: Vec<Vec<u8>>,
    operation: Option<PyRef<'_, OperationBudget>>,
) -> PyResult<Option<DecodedType0Batch<'py>>> {
    crate::errors::boundary(|| {
        let budget = codec_budget(document, operation.as_deref())?;
        let version = document.reading()?;
        let Some(dict) = resolve_dict(&version, root, &path, &budget)? else {
            return Ok(None);
        };
        let result = py
            .detach(|| {
                let Some(codec) = Type0Codec::load_for_decode(&version, &dict, &budget)? else {
                    return Ok(None);
                };
                #[expect(
                    clippy::disallowed_methods,
                    reason = "slice views of the caller-provided strings vector"
                )]
                let refs: Vec<&[u8]> = strings.iter().map(Vec::as_slice).collect();
                let decoded = codec.decode_strings(&refs, &budget)?;
                Ok(Some((codec.is_vertical(), decoded)))
            })
            .map_err(|error| store_error(&error))?;
        let Some((vertical, batches)) = result else {
            return Ok(None);
        };
        let mut out_batches: BudgetVec<'_, Vec<(Bound<'py, PyBytes>, String, f64)>> =
            BudgetVec::new(&budget);
        for batch in batches {
            let mut out_items: BudgetVec<'_, (Bound<'py, PyBytes>, String, f64)> =
                BudgetVec::new(&budget);
            for item in batch {
                out_items
                    .try_push((PyBytes::new(py, &item.bytes), item.text, item.advance))
                    .map_err(|error| limit_error(&error))?;
            }
            out_batches
                .try_push(out_items.into_vec())
                .map_err(|error| limit_error(&error))?;
        }
        Ok(Some((vertical, out_batches.into_vec())))
    })?
}

/// Encodes `text` through a Type 0 font handle, returning
/// `(vertical, segments, extensions, existing_tounicode)` where each segment is
/// `(is_glyph, code_bytes, text, advance, kern_after)` and each extension is
/// `(gid, width, v_metrics, text)`.
type GlyphExtensionTuple = (u16, f64, Option<(f64, f64, f64)>, String);

type EncodedType0Plan<'py> = (
    bool,
    Vec<(bool, Bound<'py, PyBytes>, String, f64, f64)>,
    Vec<GlyphExtensionTuple>,
    Vec<(u16, String)>,
);

#[pyfunction(signature = (document, root, path, text, *, operation=None))]
pub fn type0_encode<'py>(
    py: Python<'py>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    text: &str,
    operation: Option<PyRef<'_, OperationBudget>>,
) -> PyResult<Option<EncodedType0Plan<'py>>> {
    crate::errors::boundary(|| {
        let budget = codec_budget(document, operation.as_deref())?;
        let version = document.reading()?;
        let Some(dict) = resolve_dict(&version, root, &path, &budget)? else {
            return Ok(None);
        };
        let result = py
            .detach(|| {
                let Some(codec) = Type0Codec::load(&version, &dict, &budget)? else {
                    return Ok(None);
                };
                let plan = codec.encode_text(text, &budget)?;
                Ok(Some(plan))
            })
            .map_err(|error| store_error(&error))?;
        let Some(plan) = result else {
            return Ok(None);
        };
        let mut segs: BudgetVec<'_, (bool, Bound<'py, PyBytes>, String, f64, f64)> =
            BudgetVec::new(&budget);
        for seg in plan.segments {
            match seg {
                EncodedSegment::Glyph {
                    bytes,
                    text,
                    advance,
                    kern_after,
                } => {
                    segs.try_push((true, PyBytes::new(py, &bytes), text, advance, kern_after))
                        .map_err(|error| limit_error(&error))?;
                }
                EncodedSegment::Missing { text } => {
                    segs.try_push((false, PyBytes::new(py, b""), text, 0.0, 0.0))
                        .map_err(|error| limit_error(&error))?;
                }
            }
        }
        let mut exts: BudgetVec<'_, GlyphExtensionTuple> = BudgetVec::new(&budget);
        for ext in plan.extensions {
            exts.try_push((ext.gid, ext.width, ext.v_metrics, ext.text))
                .map_err(|error| limit_error(&error))?;
        }
        Ok(Some((
            plan.vertical,
            segs.into_vec(),
            exts.into_vec(),
            plan.existing_tounicode,
        )))
    })?
}

/// Inspects a Type 3 font handle, returning `(advances, drawable, to_unicode)`
/// for byte codes `0..256`.
type InspectedType3 = (Vec<f64>, Vec<bool>, Vec<(u8, String)>);

#[pyfunction(signature = (document, root, path, *, operation=None))]
pub fn type3_inspect(
    py: Python<'_>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    operation: Option<PyRef<'_, OperationBudget>>,
) -> PyResult<Option<InspectedType3>> {
    crate::errors::boundary(|| {
        let budget = codec_budget(document, operation.as_deref())?;
        let version = document.reading()?;
        let Some(dict) = resolve_dict(&version, root, &path, &budget)? else {
            return Ok(None);
        };
        let result = py
            .detach(|| codec::inspect_type3(&version, &dict, &budget))
            .map_err(|error| store_error(&error))?;
        let Some(info) = result else {
            return Ok(None);
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "fixed 256-entry Type 3 metric tables"
        )]
        Ok(Some((
            info.advances.to_vec(),
            info.drawable.to_vec(),
            info.to_unicode,
        )))
    })?
}

/// Inspects a simple font handle (`Type1`, `MMType1`, `TrueType`), returning
/// `(advances, texts)` for byte codes `0..256`.
type InspectedSimple = (Vec<f64>, Vec<(u8, String)>);

#[pyfunction(signature = (document, root, path, *, operation=None))]
pub fn simple_inspect(
    py: Python<'_>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    operation: Option<PyRef<'_, OperationBudget>>,
) -> PyResult<Option<InspectedSimple>> {
    crate::errors::boundary(|| {
        let budget = codec_budget(document, operation.as_deref())?;
        let version = document.reading()?;
        let Some(dict) = resolve_dict(&version, root, &path, &budget)? else {
            return Ok(None);
        };
        let result = py
            .detach(|| codec::inspect_simple(&version, &dict, &budget))
            .map_err(|error| store_error(&error))?;
        let Some(info) = result else {
            return Ok(None);
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "fixed 256-entry simple font advance table"
        )]
        Ok(Some((info.advances.to_vec(), info.texts)))
    })?
}

/// Parses a decoded `/ToUnicode` CMap stream into `(code, text)` pairs for
/// codes below `glyph_count`, bounded by `document`'s budget when provided.
#[pyfunction(signature = (data, glyph_count, document = None))]
pub fn parse_tounicode(
    py: Python<'_>,
    data: &[u8],
    glyph_count: u32,
    document: Option<&_Document>,
) -> PyResult<Vec<(u16, String)>> {
    crate::errors::boundary(|| {
        let budget = match document {
            Some(document) => {
                document.document()?;
                document.call_budget(&[])?
            }
            None => Budget::default().share(),
        };
        py.detach(|| codec::parse_tounicode(data, glyph_count, &budget))
            .map_err(|error| store_error(&error))
    })?
}

impl Drop for TextBudget {
    fn drop(&mut self) {
        if let Some(start) = self.start {
            let used = self.budget.used(LimitCode::MemorySize);
            self.budget
                .release(LimitCode::MemorySize, used.saturating_sub(start));
        }
    }
}
