//! Rasterizing a page through hayro, as much as `page.pixmap`
//! (yhay81/pyropdf#35) needs, and converting it to SVG.

use hayro::hayro_interpret::font::GlyphRun;
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Device, DrawMode, DrawProps, Image, ImageDrawProps, InterpreterSettings,
    RenderContent, SoftMask,
};
use hayro::hayro_syntax::object::Dict;
use hayro::hayro_syntax::page::Page;
use hayro::kurbo::{BezPath, Rect};
use hayro::vello_cpu::Pixmap;
use hayro::vello_cpu::color::AlphaColor;
use hayro::{PixmapSettings, RenderCache, RenderSettings};

use std::cell::RefCell;
use std::sync::Arc;

use crate::display::Display;
use pyropdf_store::LimitExceeded;
use pyropdf_store::budget::{Budget, LimitCode};
use pyropdf_store::pages::PageIndex;

use crate::bridge::{Bridged, Error, Result};

mod batch;
mod cmyk;
mod fallback;
mod svg;
#[cfg(test)]
mod tests;

pub use crate::pixmap::Colorspace;
pub use batch::{MAX_WORKERS, batch, batch_scaled};
pub(crate) use cmyk::rgb_u8_to_cmyk;
pub use fallback::{Fallback, FontFile, Language, Source};
pub use svg::{svg, svg_with_text_layer};

/// Object-safe wrapper forwarding `hayro_interpret::Device` through dynamic
/// dispatch so custom devices across `render` and `extract` share one
/// monomorphization of `hayro-interpret` instead of duplicating it in release
/// wheels (#1285).
pub(crate) struct DynDevice<'r, 'a>(pub(crate) &'r mut dyn Device<'a>);

impl<'a> Device<'a> for DynDevice<'_, 'a> {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, draw_mode: &DrawMode) {
        self.0.draw_path(path, props, draw_mode);
    }

    fn draw_rect(&mut self, rect: &Rect, props: DrawProps<'a>, draw_mode: &DrawMode) {
        self.0.draw_rect(rect, props, draw_mode);
    }

    fn push_clip_path(&mut self, clip_path: &ClipPath) {
        self.0.push_clip_path(clip_path);
    }

    fn push_clip_rect(&mut self, rect: &Rect) {
        self.0.push_clip_rect(rect);
    }

    fn pop_clip(&mut self) {
        self.0.pop_clip();
    }

    fn push_transparency_group(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'a>>,
        blend_mode: BlendMode,
        isolated: bool,
        knockout: bool,
    ) {
        self.0
            .push_transparency_group(opacity, mask, blend_mode, isolated, knockout);
    }

    fn pop_transparency_group(&mut self) {
        self.0.pop_transparency_group();
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, 'a>,
        props: DrawProps<'a>,
        draw_mode: &DrawMode,
    ) {
        self.0.draw_glyph_run(glyph_run, props, draw_mode);
    }

    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        self.0.draw_image(image, props);
    }

    fn begin_marked_content(&mut self, tag: &[u8], properties: Option<&Dict<'_>>) {
        self.0.begin_marked_content(tag, properties);
    }

    fn end_marked_content(&mut self) {
        self.0.end_marked_content();
    }
}

/// The coverage threshold passed to hayro when [`Options::antialias`] is `false`.
///
/// `vello_common` paints a pixel when its quantized 8-bit coverage is at least
/// the threshold (`>=`), so `128` paints coverages `128..=255` (at least 50%)
/// and leaves coverages `0..=127` unpainted.
pub const ALIASED_THRESHOLD: u8 = 128;

/// What hayro renders with: its defaults, with text hinted and glyphs
/// cached only on request, and anti-aliasing enabled by default.
///
/// hayro 0.9 hints text by default (LaurenzV/hayro#1705), which hayro 0.8
/// did not. Hinting reads more of a font program than the glyphs drawn, so
/// a program that pyropdf subsets would draw differently hinted
/// (evidence/hinted-subsets); pyropdf renders text unhinted unless asked,
/// as it did with hayro 0.8 (#18).
///
/// hayro 0.9 also reuses a rasterized glyph by default (LaurenzV/hayro#1706),
/// placed at a quarter of a pixel horizontally and at a whole pixel
/// vertically, which changes most pages of the corpus. pyropdf fills each
/// glyph where it lies, as it did with hayro 0.8 (#622), unless asked to
/// reuse rasterized glyphs, which renders text faster and less faithfully
/// (evidence/glyph-cache, #685).
///
/// When `antialias` is `false`, hayro receives
/// `aliasing_threshold: Some(ALIASED_THRESHOLD)` (LaurenzV/hayro#1611),
/// producing hard-edged fills, strokes, and text (bypassing hayro's glyph
/// cache) while preserving raster image drawing.
fn render_settings(hinting: bool, glyph_caching: bool, antialias: bool) -> RenderSettings {
    RenderSettings {
        aliasing_threshold: (!antialias).then_some(ALIASED_THRESHOLD),
        hinting,
        glyph_caching,
        ..RenderSettings::default()
    }
}

/// A rendered page: its size in pixels and its pixels, row by row from the
/// top, as premultiplied RGBA with 8 bits per channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rgba {
    /// The width in pixels.
    pub width: u16,
    /// The height in pixels.
    pub height: u16,
    /// Four bytes per pixel.
    pub data: Vec<u8>,
}

/// Renders page `index`, counted from 0, at `scale` pixels per point, on a
/// transparent background.
pub fn page(bridged: &Bridged, index: usize, scale: f32) -> Result<Rgba> {
    let (page, display) = bridged.page(index).ok_or(Error::NoPage(index))?;
    let cache = RenderCache::new();
    let settings = InterpreterSettings::default();
    let pixmap = if display.unit == 1.0 {
        hayro::render(
            page,
            &cache,
            &settings,
            &render_settings(false, false, true),
            &PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: AlphaColor::TRANSPARENT,
            },
        )
    } else {
        let scale = f64::from(scale);
        let options = Options::new((scale, 0.0, 0.0, scale), true);
        paint(page, display, &cache, &settings, &options).map_err(Error::Raster)?
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "the four bytes of each pixel of hayro's pixmap, which holds as many already"
    )]
    let data = pixmap
        .data()
        .iter()
        .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
        .collect();
    Ok(Rgba {
        width: pixmap.width(),
        height: pixmap.height(),
        data,
    })
}

/// The linear part `(a, b, c, d)` of a render matrix in the row-vector
/// convention of PDF: display point `(x, y)` maps to pixel
/// `(a x + c y, b x + d y)`, so the identity renders at 72 dpi.
pub type Matrix = (f64, f64, f64, f64);

/// How a render maps display points to pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scale {
    /// A fixed linear map `(a, b, c, d)` from display points to pixels.
    Matrix(Matrix),
    /// A uniform scale that fits the target box within `(width, height)` pixels.
    Fit(u32, u32),
}

/// The most pixels of one raster, as pylopdf bounds it.
pub const MAX_PIXELS: u64 = 64_000_000;

/// The widest raster vello_cpu 0.3 renders: a wider one overflows `u16`
/// when a filled span is rounded up to 128 pixels
/// (`TileAlignedSpan::from_tiles`). Raise it to 65,535 when a vello_cpu
/// release checks that overflow (issue 392).
pub const MAX_WIDTH: u16 = 65_408;

/// The tallest raster vello_cpu 0.3 renders: a taller one overflows `u16`
/// when `RenderContext::new` rounds it up to a whole tile of 4 pixels.
pub const MAX_HEIGHT: u16 = 65_532;

/// The longest side of a transformed page that a clip renders, in pixels.
/// vello_cpu rasterizes in `f32`, so an edge that reaches the clip from the
/// far side of the page moves by less than 1/16 of a pixel at this bound,
/// and by more beyond it (evidence/clip-precision-605).
pub const MAX_PAGE_SIDE: u32 = LimitCode::ClipPageSide
    .default_limit()
    .expect("clip_page_side has a fixed limit") as u32;

/// How far a page edge may fall short of a pixel boundary through
/// floating-point error and still cover that pixel, as MuPDF's
/// `fz_round_rect` allows.
const EDGE_TOLERANCE: f64 = 0.001;

/// A rendered page as `Pixmap` holds it: gray, RGB, or CMYK, with or without
/// straight alpha, row by row from the top.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Raster {
    /// The width in pixels.
    pub width: u16,
    /// The height in pixels.
    pub height: u16,
    /// Whether each pixel ends with an alpha byte.
    pub alpha: bool,
    /// The sample color space (gray, RGB, or CMYK).
    pub colorspace: Colorspace,
    /// One to five bytes per pixel.
    pub data: Vec<u8>,
    /// The dots per inch along each axis, which encoded images record.
    pub resolution: (u32, u32),
}

/// How [`raster`] renders a page: pylopdf's options of `page.pixmap`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Options {
    /// The linear map from display points to pixels.
    pub matrix: Matrix,
    /// Whether the raster keeps a straight alpha channel.
    pub alpha: bool,
    /// The target sample color space (`Gray`, `Rgb`, or `Cmyk`).
    pub colorspace: Colorspace,
    /// The straight RGBA color beneath the page, which must be opaque
    /// without `alpha`.
    pub background: [u8; 4],
    /// The display rectangle `(x0, y0, x1, y1)` to rasterize, or the whole
    /// page.
    pub clip: Option<(f64, f64, f64, f64)>,
    /// Whether annotation appearances are drawn.
    pub annotations: bool,
    /// Whether text is hinted, as hayro's default settings hint it.
    pub hinting: bool,
    /// Whether text filled in one color is drawn through hayro's glyph
    /// cache, as hayro's default settings draw it: each glyph is rasterized
    /// once at each size and placed at a whole pixel vertically.
    pub glyph_cache: bool,
    /// Whether fills, strokes, and text are anti-aliased. When `false`,
    /// hayro renders with [`ALIASED_THRESHOLD`] while preserving image
    /// drawing.
    pub antialias: bool,
}

impl Options {
    /// Renders through `matrix` in RGB, on white without `alpha` and on
    /// transparency with it, with annotations, no clip, no hinting, no
    /// glyph cache, and anti-aliasing enabled.
    pub const fn new(matrix: Matrix, alpha: bool) -> Self {
        Self {
            matrix,
            alpha,
            colorspace: Colorspace::Rgb,
            background: if alpha { [0; 4] } else { [255; 4] },
            clip: None,
            annotations: true,
            hinting: false,
            glyph_cache: false,
            antialias: true,
        }
    }
}

/// Why a raster was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RasterError {
    /// The operation exceeded its output or memory budget.
    Limit(LimitExceeded),
    /// The document has no such page.
    NoPage(usize),
    /// The matrix or the page size gives no raster, or one above the
    /// limits [`MAX_WIDTH`], [`MAX_HEIGHT`], and [`MAX_PIXELS`], or the
    /// options are inconsistent.
    Geometry(String),
    /// A clip was requested and a transformed page side exceeds [`MAX_PAGE_SIDE`].
    ClipPageSide(String),
    /// The clip leaves no pixel of the page.
    Clip(String),
}

impl From<LimitExceeded> for RasterError {
    fn from(refusal: LimitExceeded) -> Self {
        Self::Limit(refusal)
    }
}

impl std::fmt::Display for RasterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Limit(refusal) => {
                if refusal.code() == LimitCode::SvgOutputSize
                    && let Some(limit) = refusal.limit()
                {
                    write!(
                        f,
                        "rendered SVG exceeds the {limit}-byte UTF-8 output limit"
                    )
                } else {
                    refusal.fmt(f)
                }
            }
            Self::NoPage(index) => write!(f, "the document has no page {index}"),
            Self::Geometry(message) | Self::ClipPageSide(message) | Self::Clip(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for RasterError {}

/// The render cache of the bridge that this thread rendered last: fonts,
/// images, and glyph outlines, which every page of one version shares, as
/// pylopdf keeps one cache per snapshot, and, after a render with
/// [`Options::glyph_cache`], the glyphs that hayro rasterized, which
/// nothing bounds or charges to a budget. hayro's cache is not `Send`, so
/// each thread keeps its own, and the bridge that it borrows from, until it
/// renders another version. The fonts that it holds were resolved through
/// the fallback faces, so other faces start another cache too (DESIGN.md
/// section 5).
struct Cached {
    // Declared first, so that they drop before the bridge that they borrow.
    cache: RenderCache<'static>,
    cmyk_cache: cmyk::CmykCache<'static>,
    bridged: Arc<Bridged>,
    fallback: Fallback,
    antialias: bool,
}

thread_local! {
    static CACHE: RefCell<Option<Cached>> = const { RefCell::new(None) };
}

/// Runs `render` with hayro's document of `bridged` and this thread's cache
/// for it, `fallback`, and `antialias`.
fn with_cache<T>(
    bridged: &Arc<Bridged>,
    fallback: &Fallback,
    antialias: bool,
    render: impl FnOnce(&'static Bridged, &RenderCache<'static>, &cmyk::CmykCache<'static>) -> T,
) -> T {
    CACHE.with(|cell| {
        let mut held = cell.borrow_mut();
        if !held.as_ref().is_some_and(|cached| {
            Arc::ptr_eq(&cached.bridged, bridged)
                && cached.fallback.same(fallback)
                && cached.antialias == antialias
        }) {
            // Drop the old cache before its bridge, then start one for this bridge.
            *held = None;
            *held = Some(Cached {
                cache: RenderCache::new(),
                cmyk_cache: cmyk::CmykCache::new(),
                bridged: Arc::clone(bridged),
                fallback: fallback.clone(),
                antialias,
            });
        }
        let cached = held.as_ref().expect("the cache was just set");
        // SAFETY: the caches borrow the PDF inside this immutable bridge.
        // The Arc holds it at a fixed address and the caches drop first.
        // Neither reference outlives this call.
        let bridged: &'static Bridged = unsafe { &*Arc::as_ptr(&cached.bridged) };
        render(bridged, &cached.cache, &cached.cmyk_cache)
    })
}

/// Renders page `index` as pylopdf's `page.pixmap` renders it: the raster
/// covers the whole pixels inside the page transformed by the matrix, or
/// those of them inside the clip. `fallback` draws the CJK fonts that the
/// document does not embed.
pub fn raster(
    bridged: &Arc<Bridged>,
    fallback: &Fallback,
    index: usize,
    options: &Options,
) -> std::result::Result<Raster, RasterError> {
    raster_scaled(
        bridged,
        None,
        fallback,
        index,
        options,
        Scale::Matrix(options.matrix),
        &Budget::default(),
    )
}

/// Renders page `index` as [`raster`] does, charging CMYK raster allocations
/// and polling deadlines/cancellation against `budget`.
pub fn raster_budgeted(
    bridged: &Arc<Bridged>,
    fallback: &Fallback,
    index: usize,
    options: &Options,
    budget: &Budget,
) -> std::result::Result<Raster, RasterError> {
    raster_scaled(
        bridged,
        None,
        fallback,
        index,
        options,
        Scale::Matrix(options.matrix),
        budget,
    )
}

/// Renders page `index` as [`raster`] does, with `scale` choosing the page's
/// or clip's linear map from its display size in `pages` (or `bridged` when
/// `pages` is `None`).
pub fn raster_scaled(
    bridged: &Arc<Bridged>,
    pages: Option<&PageIndex>,
    fallback: &Fallback,
    index: usize,
    options: &Options,
    scale: Scale,
    budget: &Budget,
) -> std::result::Result<Raster, RasterError> {
    if matches!(scale, Scale::Fit(0, _) | Scale::Fit(_, 0)) {
        return Err(RasterError::Geometry(
            "fit dimensions must be positive".to_owned(),
        ));
    }
    with_cache(
        bridged,
        fallback,
        options.antialias,
        |bridged, cache, cmyk_cache| {
            draw(
                bridged, pages, cache, cmyk_cache, fallback, index, options, scale, budget,
            )
        },
    )
}

/// The display width and height of page `index`, in points: the unrounded
/// size from `pages` when given, as `Page.rect` reports it, or `display`'s.
fn page_size(pages: Option<&PageIndex>, index: usize, display: Display) -> (f64, f64) {
    pages
        .and_then(|p| p.pages().get(index))
        .map_or_else(|| display.size(), |page| Display::from_page(page).size())
}

/// Resolves `scale` into the linear matrix of `options` for a page whose
/// unclipped display size is `page_size`.
fn scaled_options(
    options: &Options,
    scale: Scale,
    page_size: (f64, f64),
) -> std::result::Result<Options, RasterError> {
    match scale {
        Scale::Matrix(matrix) => Ok(Options { matrix, ..*options }),
        Scale::Fit(max_width, max_height) => {
            if max_width == 0 || max_height == 0 {
                return Err(RasterError::Geometry(
                    "fit dimensions must be positive".to_owned(),
                ));
            }
            let (width, height) = match options.clip {
                Some((cx0, cy0, cx1, cy1)) => {
                    if ![cx0, cy0, cx1, cy1].into_iter().all(f64::is_finite)
                        || cx0 >= cx1
                        || cy0 >= cy1
                    {
                        return Err(RasterError::Geometry(
                            "clip must be a finite rectangle with x0 < x1 and y0 < y1".to_owned(),
                        ));
                    }
                    (cx1 - cx0, cy1 - cy0)
                }
                None => page_size,
            };
            if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
                return Err(RasterError::Geometry(
                    "scale is too small, or the PDF page size is invalid".to_owned(),
                ));
            }
            let factor = (f64::from(max_width) / width).min(f64::from(max_height) / height);
            if factor.is_infinite() {
                if options.clip.is_some() {
                    return Err(RasterError::ClipPageSide(format!(
                        "transformed page exceeds the limit of {MAX_PAGE_SIDE} pixels a side for a clip"
                    )));
                }
                return Err(RasterError::Geometry(format!(
                    "render size exceeds the limit of {MAX_WIDTH} pixels wide and {MAX_HEIGHT} pixels high"
                )));
            }
            Ok(Options {
                matrix: (factor, 0.0, 0.0, factor),
                ..*options
            })
        }
    }
}

/// The smallest rectangle `(x0, y0, x1, y1)` holding `corners`.
fn bounds(corners: [hayro::kurbo::Point; 4]) -> (f64, f64, f64, f64) {
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for corner in corners {
        x0 = x0.min(corner.x);
        y0 = y0.min(corner.y);
        x1 = x1.max(corner.x);
        y1 = y1.max(corner.y);
    }
    (x0, y0, x1, y1)
}

/// The pixels of a `width` by `height` raster that the display rectangle
/// `clip` covers under `linear`: its bounding box rounded outward to pixel
/// boundaries and intersected with the raster, as an origin and a size.
fn clip_viewport(
    linear: hayro::kurbo::Affine,
    width: f64,
    height: f64,
    clip: (f64, f64, f64, f64),
) -> std::result::Result<(f64, f64, f64, f64), RasterError> {
    use hayro::kurbo::Point;

    let (cx0, cy0, cx1, cy1) = clip;
    if ![cx0, cy0, cx1, cy1].into_iter().all(f64::is_finite) || cx0 >= cx1 || cy0 >= cy1 {
        return Err(RasterError::Geometry(
            "clip must be a finite rectangle with x0 < x1 and y0 < y1".to_owned(),
        ));
    }
    let corners =
        [(cx0, cy0), (cx1, cy0), (cx0, cy1), (cx1, cy1)].map(|(x, y)| linear * Point::new(x, y));
    let (x0, y0, x1, y1) = bounds(corners);
    let x0 = x0.floor().clamp(0.0, width);
    let y0 = y0.floor().clamp(0.0, height);
    let x1 = x1.ceil().clamp(0.0, width);
    let y1 = y1.ceil().clamp(0.0, height);
    if x0 >= x1 || y0 >= y1 {
        return Err(RasterError::Clip(
            "clip does not intersect the rendered page".to_owned(),
        ));
    }
    Ok((x0, y0, x1 - x0, y1 - y0))
}

/// The whole pixels that `page` covers through the matrix of `options`:
/// the offset of their raster from the transformed page's origin and its
/// size, refused when it holds no pixel.
fn page_extent(
    display: Display,
    options: &Options,
) -> std::result::Result<(f64, f64, f64, f64), RasterError> {
    use hayro::kurbo::{Affine, Point};

    let (a, b, c, d) = options.matrix;
    if ![a, b, c, d].into_iter().all(f64::is_finite) || a * d - b * c == 0.0 {
        return Err(RasterError::Geometry(
            "matrix must be finite and invertible".to_owned(),
        ));
    }
    if !options.alpha && options.background[3] != u8::MAX {
        return Err(RasterError::Geometry(
            "alpha=False needs an opaque background".to_owned(),
        ));
    }
    let (width, height) = display.size();
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err(RasterError::Geometry(
            "scale is too small, or the PDF page size is invalid".to_owned(),
        ));
    }
    let linear = Affine::new([a, b, c, d, 0.0, 0.0]);
    let corners = [(0.0, 0.0), (width, 0.0), (0.0, height), (width, height)]
        .map(|(x, y)| linear * Point::new(x, y));
    let (x0, y0, x1, y1) = bounds(corners);
    let (x0, y0) = ((x0 - EDGE_TOLERANCE).ceil(), (y0 - EDGE_TOLERANCE).ceil());
    let pixel_width = (x1 + EDGE_TOLERANCE).floor() - x0;
    let pixel_height = (y1 + EDGE_TOLERANCE).floor() - y0;
    if pixel_width.is_nan() || pixel_height.is_nan() || pixel_width < 1.0 || pixel_height < 1.0 {
        return Err(RasterError::Geometry(
            "scale is too small, or the PDF page size is invalid".to_owned(),
        ));
    }
    Ok((x0, y0, pixel_width, pixel_height))
}

/// The pixels that `options` renders of `page`: the offset of their raster
/// from the transformed page's origin and its size, refused past the limits
/// of one raster, or with a clip of a page longer than [`MAX_PAGE_SIDE`].
fn extent(
    display: Display,
    options: &Options,
) -> std::result::Result<(f64, f64, u16, u16), RasterError> {
    use hayro::kurbo::Affine;

    let (x0, y0, page_width, page_height) = page_extent(display, options)?;
    let (left, top, width, height) = match options.clip {
        Some(clip) => {
            let side = f64::from(MAX_PAGE_SIDE);
            if page_width > side || page_height > side {
                return Err(RasterError::ClipPageSide(format!(
                    "page size {page_width:.0}x{page_height:.0} exceeds the limit of \
                     {MAX_PAGE_SIDE} pixels a side for a clip"
                )));
            }
            let (a, b, c, d) = options.matrix;
            let page_to_raster =
                Affine::translate((-x0, -y0)) * Affine::new([a, b, c, d, 0.0, 0.0]);
            clip_viewport(page_to_raster, page_width, page_height, clip)?
        }
        None => (0.0, 0.0, page_width, page_height),
    };
    if width > f64::from(MAX_WIDTH) || height > f64::from(MAX_HEIGHT) {
        return Err(RasterError::Geometry(format!(
            "render size {width:.0}x{height:.0} exceeds the limit of \
             {MAX_WIDTH} pixels wide and {MAX_HEIGHT} pixels high"
        )));
    }
    // Both sides are whole numbers within the u16 limits, so the casts are exact.
    let (width, height) = (width as u16, height as u16);
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_PIXELS {
        return Err(RasterError::Geometry(format!(
            "render size {width}x{height} ({pixels} pixels) exceeds the {MAX_PIXELS}-pixel limit"
        )));
    }
    Ok((x0 + left, y0 + top, width, height))
}

#[expect(clippy::too_many_arguments, reason = "internal render dispatcher")]
fn draw<'a>(
    bridged: &'a Bridged,
    pages: Option<&PageIndex>,
    cache: &RenderCache<'a>,
    cmyk_cache: &cmyk::CmykCache<'a>,
    fallback: &Fallback,
    index: usize,
    options: &Options,
    scale: Scale,
    budget: &Budget,
) -> std::result::Result<Raster, RasterError> {
    let (page, display) = bridged.page(index).ok_or(RasterError::NoPage(index))?;
    let resolved = scaled_options(options, scale, page_size(pages, index, display))?;
    let settings = InterpreterSettings {
        render_content: if resolved.annotations {
            RenderContent::all()
        } else {
            RenderContent::PAGE
        },
        ..fallback.settings()
    };
    if resolved.colorspace == Colorspace::Cmyk {
        return cmyk::render_cmyk(page, display, cmyk_cache, &settings, &resolved, budget);
    }
    let pixmap = paint(page, display, cache, &settings, &resolved)?;
    Ok(Raster {
        width: pixmap.width(),
        height: pixmap.height(),
        alpha: resolved.alpha,
        colorspace: resolved.colorspace,
        data: take_samples(pixmap, resolved.colorspace.is_gray(), resolved.alpha),
        resolution: resolution(resolved.matrix),
    })
}

fn paint<'a>(
    page: &'a Page<'a>,
    display: Display,
    cache: &RenderCache<'a>,
    settings: &InterpreterSettings,
    options: &Options,
) -> Result<Pixmap, RasterError> {
    use hayro::kurbo::Affine;
    use hayro::vello_cpu::{RasterizerSettings, RenderContext, Resources, TargetInit};

    let (left, top, raster_width, raster_height) = extent(display, options)?;
    let (a, b, c, d) = options.matrix;
    let transform = Affine::translate((-left, -top))
        * Affine::new([a, b, c, d, 0.0, 0.0])
        * display.transform();
    let mut context = RenderContext::new(raster_width, raster_height);
    hayro::render_into(
        page,
        cache,
        settings,
        &render_settings(options.hinting, options.glyph_cache, options.antialias),
        &mut context,
        transform,
    );
    context.flush();
    let [red, green, blue, opacity] = options.background;
    let mut pixmap = hayro::vello_cpu::Pixmap::new(raster_width, raster_height);
    context.render_with(
        &mut pixmap,
        &mut Resources::default(),
        RasterizerSettings {
            target_init: TargetInit::Clear(AlphaColor::from_rgba8(red, green, blue, opacity)),
            ..Default::default()
        },
    );
    Ok(pixmap)
}

/// Takes the straight-alpha samples of `pixmap` in the layout of `gray` and
/// `alpha`. RGB without alpha goes through vello_cpu's SIMD narrowing, which
/// returns RGB whenever the pixmap is opaque, as an opaque background leaves
/// it; anything else narrows through `to_layout`.
fn take_samples(pixmap: hayro::vello_cpu::Pixmap, gray: bool, alpha: bool) -> Vec<u8> {
    use hayro::vello_cpu::Pixels;
    use hayro::vello_cpu::peniko::ImageAlphaType;

    let mut data = if !gray && !alpha {
        match pixmap.try_take_rgb8(ImageAlphaType::Alpha) {
            Pixels::Rgb8(data) => return data,
            Pixels::Rgba8(data) => data,
        }
    } else {
        pixmap.take_rgba8(ImageAlphaType::Alpha)
    };
    to_layout(&mut data, gray, alpha);
    data
}

/// The ITU-R BT.601 luma of an RGBA pixel's color, rounded, as pylopdf
/// computes it.
fn luma(pixel: &[u8]) -> u8 {
    ((77 * u32::from(pixel[0]) + 150 * u32::from(pixel[1]) + 29 * u32::from(pixel[2]) + 128) >> 8)
        as u8
}

/// Narrows straight-alpha RGBA samples in place: without `alpha` the alpha
/// bytes go, and with `gray` the color components become their luma. Each
/// pixel is read before its narrower replacement is written, which never
/// reaches a later pixel.
fn to_layout(data: &mut Vec<u8>, gray: bool, alpha: bool) {
    let count = data.len() / 4;
    let channels = usize::from(!gray) * 2 + 1 + usize::from(alpha);
    if channels == 4 {
        return;
    }
    for at in 0..count {
        let pixel: [u8; 4] = data[at * 4..at * 4 + 4]
            .try_into()
            .expect("four bytes per pixel");
        let out = &mut data[at * channels..at * channels + channels];
        if gray {
            out[0] = luma(&pixel);
        } else {
            out[..3].copy_from_slice(&pixel[..3]);
        }
        if alpha {
            out[channels - 1] = pixel[3];
        }
    }
    data.truncate(count * channels);
}

/// The pixels per inch of the page along each raster axis, rounded, from 1
/// through 65,535: a diagonal matrix gives `72 a` by `72 d`, and a quarter
/// turn keeps the resolution of the upright page.
fn resolution((a, b, c, d): Matrix) -> (u32, u32) {
    let determinant = (a * d - b * c).abs();
    let per_inch = |length: f64| (72.0 * determinant / length).round().clamp(1.0, 65_535.0) as u32;
    (per_inch(b.hypot(d)), per_inch(a.hypot(c)))
}
