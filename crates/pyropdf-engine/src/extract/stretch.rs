//! The stretch of a substitute font's glyphs.
//!
//! hayro draws a font in a substitute when a document does not embed its
//! program or when the program does not load, and stretches each glyph to the
//! width that the PDF gives it. It keeps the stretch in the glyph's transform,
//! where an advance taken through the transform is stretched too, so a reader
//! of advances takes it out again. Ink boxes keep it, because a rendering
//! draws it.
//!
//! `hayro_interpret` keeps the stretch to itself, and only its font crate tells
//! it, of a font that it loads. Loading a font again costs as much as the first
//! time, and which program hayro read does not show in a font's dictionary, so
//! a run's glyphs decide: most text in an embedded program has none that a
//! stretch could have touched, and loads nothing.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;

use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::hayro_cmap::{CMap, CMapName, CidRange};
use hayro::hayro_interpret::{CacheKey, InterpreterSettings};
use hayro::hayro_syntax::object::dict::keys::{ENCODING, SUBTYPE, TYPE0, USE_CMAP};
use hayro::hayro_syntax::object::{Dict, Name, Object};
use hayro::kurbo::Affine;
use hayro_font::{CMapResolverFn, CharCode, Font, FontCache, FontResolverFn};

/// Maximum depth of `/UseCMap` chaining when resolving a Type 0 `/Encoding`,
/// matching `hayro-font`.
const MAX_ENCODING_CMAP_DEPTH: u32 = 16;

/// Maximum resolved non-Identity Type 0 encoding CMaps cached on one
/// [`Stretches`] instance.
const MAX_CMAP_CACHE: usize = 256;

/// The largest difference, relative to the length of a glyph's y basis, that
/// leaves its x basis the same length: rounding, or a stretch of no effect.
const SAME_LENGTH: f64 = 1e-9;

/// How a font determines the byte length of a character code.
#[derive(Clone)]
enum CodeLength {
    Fixed(u8),
    CMap(Arc<CMap>),
}

impl CodeLength {
    fn char_code(&self, value: u32) -> CharCode {
        match self {
            Self::Fixed(len) => CharCode { value, len: *len },
            Self::CMap(cmap) => {
                let min_len = if value <= 0xFF {
                    1
                } else if value <= 0xFFFF {
                    2
                } else if value <= 0xFF_FFFF {
                    3
                } else {
                    4
                };
                for len in min_len..=4 {
                    if std::iter::successors(Some(cmap.as_ref()), |current| current.base()).any(
                        |current| {
                            has_cid_code(current.cid_ranges(len), value)
                                || has_cid_code(current.notdef_ranges(len), value)
                        },
                    ) {
                        return CharCode { value, len };
                    }
                }
                CharCode {
                    value,
                    len: min_len,
                }
            }
        }
    }
}

fn has_cid_code(ranges: &[CidRange], value: u32) -> bool {
    let idx = ranges.partition_point(|range| range.end() < value);
    ranges
        .get(idx)
        .is_some_and(|range| range.start() <= value && value <= range.end())
}

fn read_encoding_cmap(
    object: &Object<'_>,
    cmap_resolver: &CMapResolverFn,
    depth: u32,
) -> Option<CMap> {
    if depth >= MAX_ENCODING_CMAP_DEPTH {
        return None;
    }
    match object {
        Object::Name(name) => {
            let cmap_name = CMapName::from_bytes(name.deref());
            match cmap_name {
                CMapName::IdentityH => Some(CMap::identity_h()),
                CMapName::IdentityV => Some(CMap::identity_v()),
                _ => {
                    let data = (cmap_resolver)(cmap_name)?;
                    let resolver = cmap_resolver.clone();
                    CMap::parse(data, move |nested| (resolver)(nested))
                }
            }
        }
        Object::Stream(stream) => {
            if let Some(base @ (Object::Name(_) | Object::Stream(_))) =
                stream.dict().get::<Object<'_>>(USE_CMAP)
            {
                let base = read_encoding_cmap(&base, cmap_resolver, depth + 1)?;
                return CMap::parse_with_base(&stream.decoded_data().ok()?, base);
            }
            let decoded = stream.decoded_data().ok()?;
            let resolver = cmap_resolver.clone();
            CMap::parse(&decoded, move |nested| (resolver)(nested))
        }
        _ => None,
    }
}

/// A resolved `hayro_font::Font` paired with its character-code length rule.
pub(crate) struct StretchedFont<'a> {
    font: Font<'a>,
    code_len: CodeLength,
}

/// Loads the fonts of the runs that hayro may have stretched, with the
/// resolvers that it uses.
pub(crate) struct Stretches<'a> {
    cache: FontCache<'a>,
    embedded: FontCache<'a>,
    code_lens: RefCell<HashMap<u128, CodeLength>>,
    no_substitution: FontResolverFn,
    font_resolver: FontResolverFn,
    cmap_resolver: CMapResolverFn,
}

impl<'a> Stretches<'a> {
    pub(crate) fn new(settings: &InterpreterSettings) -> Self {
        Self {
            cache: FontCache::new(),
            embedded: FontCache::new(),
            code_lens: RefCell::new(HashMap::new()),
            no_substitution: std::sync::Arc::new(|_| None),
            font_resolver: settings.font_resolver.clone(),
            cmap_resolver: settings.cmap_resolver.clone(),
        }
    }

    pub(super) fn resolve(&self, dict: &hayro::hayro_syntax::object::Dict<'a>) -> Option<Font<'a>> {
        self.cache
            .font(dict, &self.font_resolver, &self.cmap_resolver)
    }

    /// A declared embedded program must load without asking for a substitute.
    /// Keep that result apart from the normal resolver's dictionary cache.
    pub(super) fn embedded_font(
        &self,
        dict: &hayro::hayro_syntax::object::Dict<'a>,
    ) -> Option<Font<'a>> {
        self.embedded
            .font(dict, &self.no_substitution, &self.cmap_resolver)
    }

    fn code_length(&self, dict: &Dict<'a>) -> CodeLength {
        if dict.get::<Name<'_>>(SUBTYPE).as_deref() != Some(TYPE0) {
            return CodeLength::Fixed(1);
        }
        let Some(encoding) = dict.get::<Object<'_>>(ENCODING) else {
            return CodeLength::Fixed(1);
        };
        if let Object::Name(ref name) = encoding
            && matches!(name.as_ref(), b"Identity-H" | b"Identity-V")
        {
            return CodeLength::Fixed(2);
        }
        let key = dict.cache_key();
        if let Some(cached) = self.code_lens.borrow().get(&key) {
            return cached.clone();
        }
        let resolved = read_encoding_cmap(&encoding, &self.cmap_resolver, 0)
            .map_or(CodeLength::Fixed(1), |cmap| {
                CodeLength::CMap(Arc::new(cmap))
            });
        let mut cache = self.code_lens.borrow_mut();
        if cache.len() < MAX_CMAP_CACHE {
            #[expect(
                clippy::disallowed_methods,
                reason = "bounded to at most MAX_CMAP_CACHE entries per Stretches instance"
            )]
            cache.insert(key, resolved.clone());
        }
        resolved
    }

    /// The font that tells the stretches of `run`'s glyphs, or `None` when
    /// they have none. A run without a font dictionary shows hayro's fallback
    /// font, which has no PDF widths to stretch to.
    pub(crate) fn font_of(&self, run: &GlyphRun<'_, 'a>) -> Option<StretchedFont<'a>> {
        let dict = run.font_dict()?;
        let font = run
            .glyphs()
            .iter()
            .any(|glyph| {
                matches!(&**glyph, Glyph::Outline(_)) && may_be_stretched(glyph.transform())
            })
            .then(|| self.resolve(dict))??;
        Some(StretchedFont {
            font,
            code_len: self.code_length(dict),
        })
    }
}

/// Whether a glyph's transform from its glyph space to text space may hold a
/// stretch, which leaves its x basis another length than its y basis. So do
/// `Tz` and a text matrix that is no similarity, for which the font tells a
/// stretch of 1. Only a stretch that `Tz` cancels exactly goes unseen.
fn may_be_stretched(transform: Affine) -> bool {
    let [a, b, c, d, _, _] = transform.as_coeffs();
    if b == 0.0 && c == 0.0 {
        let (x, y) = (a.abs(), d.abs());
        return (x - y).abs() > y * SAME_LENGTH;
    }
    let (x, y) = (a.hypot(b), c.hypot(d));
    (x - y).abs() > y * SAME_LENGTH
}

/// `transform` of a glyph of `font` without the stretch that hayro keeps in
/// it, so that the glyph's advance through it is the PDF's width. A width of 0
/// stretches the glyph to nothing, which leaves no x basis to scale back: the
/// y basis then gives its direction, in display space, whose y axis points
/// down.
pub(crate) fn without_stretch(
    transform: Affine,
    font: Option<&StretchedFont<'_>>,
    glyph: &Glyph<'_>,
) -> Affine {
    let (Some(stretched), Glyph::Outline(outline)) = (font, glyph) else {
        return transform;
    };
    let code = stretched.code_len.char_code(outline.char_code());
    let stretch = stretched.font.glyph_stretch(outline.glyph_id(), code);
    if stretch == 0.0 {
        let [_, _, c, d, e, f] = transform.as_coeffs();
        return Affine::new([-d, c, c, d, e, f]);
    }
    if stretch == 1.0 || !stretch.is_finite() {
        return transform;
    }
    transform * Affine::scale_non_uniform(stretch.recip(), 1.0)
}
