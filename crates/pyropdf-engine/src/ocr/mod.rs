//! PP-OCR inference through the pure-Rust RTen runtime, ported from
//! pylopdf's `rust/src/ocr_engine.rs` at
//! 036be111cafe77755db4bb2be17bc70a8f2f9d82.
//!
//! Model data is not embedded. The Python layer locates the independently
//! versioned `pylopdf-ocr-models` package and loads an [`Engine`] with
//! explicit detector, recognizer, and dictionary paths.

mod hybrid;
mod layer;

use std::borrow::Cow;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pyropdf_store::LimitExceeded;
use pyropdf_store::budget::{Budget, BudgetVec, LimitCode};
use rten::{Model, RunOptions, ThreadPool};
use rten_tensor::Layout as _;
use rten_tensor::NdTensor;

pub use self::hybrid::{
    DisplayOcrWord, DisplayRect, HybridPage, MAX_HYBRID_REGIONS, analyze_hybrid_page,
    filter_hybrid_words, plan_hybrid_regions,
};
pub use self::layer::{Layer, LayerWord, layer};

/// The /BaseFont of a pyropdf invisible OCR layer, used when deduplicating repeated recognition.
pub const LAYER_BASE_FONT: &str = "PyroOCR-Gothic";

const DETECTOR_THRESHOLD: f32 = 0.3;
const DETECTOR_BOX_THRESHOLD: f32 = 0.5;
const DETECTOR_UNCLIP_RATIO: f32 = 1.6;
const RECOGNITION_HEIGHT: usize = 48;
const MAX_RECOGNITION_WIDTH: usize = 4096;
const COLUMN_GUTTER: f32 = 1.5;
const MAX_COLUMN_LINE_WIDTH_RATIO: f32 = 0.75;
const MIN_COLUMN_LINES: usize = 2;
const MIN_COLUMN_VERTICAL_OVERLAP: f32 = 0.25;
const MAX_COLUMN_DEPTH: usize = 8;
/// The most inference threads of one engine.
pub const MAX_THREADS: usize = 16;
/// The bytes that one read of a model file adds at most.
const READ_CHUNK: usize = 64 * 1024;

/// One recognized word in raster pixel coordinates: its box, its text, and
/// its confidence.
pub type OcrTuple = (f32, f32, f32, f32, String, f32);

/// Why loading a model set or recognizing a raster failed.
#[derive(Debug)]
pub enum Error {
    /// A model file does not exist.
    NotFound(PathBuf),
    /// The model input passed a limit of the budget.
    Limit(LimitExceeded),
    /// Loading or inference failed, or an option is out of range.
    Failed(String),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(path) => write!(formatter, "no such file: {}", path.display()),
            Self::Limit(refusal) => refusal.fmt(formatter),
            Self::Failed(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

impl From<LimitExceeded> for Error {
    fn from(refusal: LimitExceeded) -> Self {
        Self::Limit(refusal)
    }
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// How the pixels of a raster are laid out: row by row from the top, gray or
/// RGB, each with or without straight alpha, 8 bits per channel.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    /// The width in pixels.
    pub width: usize,
    /// The height in pixels.
    pub height: usize,
    /// Whether each pixel holds one gray byte instead of three color bytes.
    pub gray: bool,
    /// Whether each pixel ends with an alpha byte.
    pub alpha: bool,
}

impl Layout {
    const fn channels(self) -> usize {
        (if self.gray { 1 } else { 3 }) + if self.alpha { 1 } else { 0 }
    }
}

/// How [`Engine::recognize`] reads a raster.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// The side of a detection tile, a multiple of 32 from 256 through 2048.
    pub tile_size: usize,
    /// The overlap of adjacent tiles, from 32 through half of `tile_size`.
    pub overlap: usize,
    /// The confidence below which a word is dropped, from 0 through 1.
    pub min_confidence: f32,
    /// The clockwise turn of the raster before recognition: 0, 90, 180, or
    /// 270 degrees. Boxes are mapped back to the raster as given.
    pub rotation: usize,
}

impl Options {
    fn validate(&self) -> Result<(), Error> {
        let fail = |message: &str| Err(Error::Failed(message.to_owned()));
        if !(256..=2048).contains(&self.tile_size) || !self.tile_size.is_multiple_of(32) {
            return fail("tile_size must be a multiple of 32 from 256 through 2048");
        }
        if self.overlap < 32 || self.overlap > self.tile_size / 2 {
            return fail("overlap must be from 32 through half of tile_size");
        }
        if !(0.0..=1.0).contains(&self.min_confidence) || !self.min_confidence.is_finite() {
            return fail("min_confidence must be a finite number from 0 through 1");
        }
        if !matches!(self.rotation, 0 | 90 | 180 | 270) {
            return fail("rotation must be 0, 90, 180, or 270");
        }
        Ok(())
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "fallible, and sized by a tile of 2048 square at most, the checked raster, or the detections"
)]
fn filled_vec<T: Clone>(length: usize, value: T, label: &str) -> Result<Vec<T>, Error> {
    let mut data = Vec::new();
    data.try_reserve_exact(length)
        .map_err(|error| format!("failed to allocate {label}: {error}"))?;
    data.resize(length, value);
    Ok(data)
}

#[expect(
    clippy::disallowed_methods,
    reason = "fallible, and each caller adds a counted dictionary entry or detection, or a tile of the checked raster"
)]
fn try_push<T>(values: &mut Vec<T>, value: T, label: &str) -> Result<(), Error> {
    if values.len() == values.capacity() {
        values
            .try_reserve(1)
            .map_err(|error| format!("failed to grow {label}: {error}"))?;
    }
    values.push(value);
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "fallible, and each caller's text is charged to ocr_model_size or ocr_text_size"
)]
fn try_push_str(value: &mut String, text: &str, label: &str) -> Result<(), Error> {
    value
        .try_reserve(text.len())
        .map_err(|error| format!("failed to grow {label}: {error}"))?;
    value.push_str(text);
    Ok(())
}

fn rotate_rgba(
    pixels: &[u8],
    width: usize,
    height: usize,
    rotation: usize,
) -> Result<(Vec<u8>, usize, usize), Error> {
    let (rotated_width, rotated_height) = if rotation == 90 || rotation == 270 {
        (height, width)
    } else {
        (width, height)
    };
    let mut rotated = filled_vec(pixels.len(), 0, "rotated OCR raster")?;
    for y in 0..height {
        for x in 0..width {
            let (rotated_x, rotated_y) = match rotation {
                90 => (height - 1 - y, x),
                180 => (width - 1 - x, height - 1 - y),
                270 => (y, width - 1 - x),
                _ => unreachable!("rotation was validated before raster conversion"),
            };
            let source = (y * width + x) * 4;
            let target = (rotated_y * rotated_width + rotated_x) * 4;
            rotated[target..target + 4].copy_from_slice(&pixels[source..source + 4]);
        }
    }
    Ok((rotated, rotated_width, rotated_height))
}

fn restore_result_coordinates(
    results: &mut [OcrTuple],
    width: usize,
    height: usize,
    rotation: usize,
) {
    let width = width as f32;
    let height = height as f32;
    for result in results {
        let (x0, y0, x1, y1) = (result.0, result.1, result.2, result.3);
        let restored = match rotation {
            90 => (y0, height - x1, y1, height - x0),
            180 => (width - x1, height - y1, width - x0, height - y0),
            270 => (width - y1, x0, width - y0, x1),
            _ => unreachable!("rotation was validated before coordinate restoration"),
        };
        result.0 = restored.0.clamp(0.0, width);
        result.1 = restored.1.clamp(0.0, height);
        result.2 = restored.2.clamp(0.0, width);
        result.3 = restored.3.clamp(0.0, height);
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Candidate {
    pub(super) x0: f32,
    pub(super) y0: f32,
    pub(super) x1: f32,
    pub(super) y1: f32,
    pub(super) score: f32,
    pub(super) index: usize,
}

impl Candidate {
    fn width(self) -> f32 {
        self.x1 - self.x0
    }

    fn height(self) -> f32 {
        self.y1 - self.y0
    }

    fn area(self) -> f32 {
        self.width() * self.height()
    }

    fn intersection(self, other: Self) -> f32 {
        let width = (self.x1.min(other.x1) - self.x0.max(other.x0)).max(0.0);
        let height = (self.y1.min(other.y1) - self.y0.max(other.y0)).max(0.0);
        width * height
    }

    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
            score: self.score.max(other.score),
            index: self.index,
        }
    }
}

/// Returns straight-alpha RGBA8 samples for samples in `layout`, in one
/// fallible copy.
#[expect(
    clippy::disallowed_methods,
    reason = "four bytes per pixel of the raster, whose RGBA size ocr_raster_size checks"
)]
fn expand_to_rgba(layout: Layout, data: &[u8]) -> Result<Vec<u8>, Error> {
    let channels = layout.channels();
    let pixels = data.len() / channels;
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(pixels * 4)
        .map_err(|error| format!("failed to expand the OCR raster to RGBA: {error}"))?;
    for pixel in data.chunks_exact(channels) {
        let alpha = if layout.alpha {
            pixel[channels - 1]
        } else {
            u8::MAX
        };
        if layout.gray {
            rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], alpha]);
        } else {
            rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], alpha]);
        }
    }
    Ok(rgba)
}

/// A loaded PP-OCR model set, which recognizes rasters on its own thread
/// pool. Threads may share one engine.
pub struct Engine {
    detector: Model,
    recognizer: Model,
    characters: Vec<String>,
    thread_pool: Arc<ThreadPool>,
}

impl fmt::Debug for Engine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Engine")
            .field("characters", &self.characters.len())
            .finish_non_exhaustive()
    }
}

/// Reads one model file, charging its bytes to `ocr_model_size`.
///
/// A file larger than the rest of the limit is refused before it is read,
/// and the read stops one byte past the limit in case the file grows.
fn read_input(path: &Path, label: &str, budget: &Budget) -> Result<Vec<u8>, Error> {
    let io_error = |error: std::io::Error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Error::NotFound(path.to_path_buf())
        } else {
            Error::Failed(format!(
                "failed to read OCR {label} {}: {error}",
                path.display()
            ))
        }
    };
    let file = File::open(path).map_err(io_error)?;
    let size = file.metadata().map_err(io_error)?.len();
    let remaining = budget.remaining(LimitCode::OcrModelSize);
    if remaining.is_some_and(|remaining| size > remaining) {
        budget
            .charge(LimitCode::OcrModelSize, size)
            .map_err(Error::Limit)?;
    }
    let read_limit = remaining.map_or(u64::MAX, |remaining| remaining.saturating_add(1));
    let mut data = Vec::new();
    #[expect(
        clippy::disallowed_methods,
        reason = "the file's size, capped one byte past the rest of ocr_model_size"
    )]
    data.try_reserve_exact(usize::try_from(size.min(read_limit)).unwrap_or(0))
        .map_err(|error| format!("failed to allocate OCR {label}: {error}"))?;
    let mut reader = file.take(read_limit);
    #[expect(clippy::disallowed_methods, reason = "one buffer of READ_CHUNK bytes")]
    let mut chunk = vec![0; READ_CHUNK];
    loop {
        let read = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(io_error(error)),
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "the read stops one byte past the rest of ocr_model_size, which is charged below"
        )]
        data.try_reserve(read)
            .map_err(|error| format!("failed to grow OCR {label}: {error}"))?;
        #[expect(
            clippy::disallowed_methods,
            reason = "the read stops one byte past the rest of ocr_model_size, which is charged below"
        )]
        data.extend_from_slice(&chunk[..read]);
    }
    budget
        .charge(LimitCode::OcrModelSize, data.len() as u64)
        .map_err(Error::Limit)?;
    Ok(data)
}

impl Engine {
    /// Loads the detector, recognizer, and dictionary at the paths, with
    /// `threads` inference threads.
    ///
    /// The bytes of the three files count against `ocr_model_size`, and the
    /// lines of the dictionary against `ocr_dictionary_entries`.
    pub fn load(
        detector_path: &Path,
        recognizer_path: &Path,
        dictionary_path: &Path,
        threads: usize,
        budget: &Budget,
    ) -> Result<Self, Error> {
        if !(1..=MAX_THREADS).contains(&threads) {
            return Err(Error::Failed(format!(
                "threads must be from 1 through {MAX_THREADS}"
            )));
        }
        let detector_data = read_input(detector_path, "detector", budget)?;
        let recognizer_data = read_input(recognizer_path, "recognizer", budget)?;
        let dictionary_data = read_input(dictionary_path, "dictionary", budget)?;
        let dictionary = std::str::from_utf8(&dictionary_data).map_err(|error| {
            format!(
                "failed to read OCR dictionary {}: {error}",
                dictionary_path.display()
            )
        })?;
        let mut characters = Vec::new();
        for character in dictionary.lines() {
            budget
                .charge(LimitCode::OcrDictionaryEntries, 1)
                .map_err(Error::Limit)?;
            let mut owned = String::new();
            try_push_str(&mut owned, character, "OCR dictionary entry")?;
            try_push(&mut characters, owned, "OCR dictionary entries")?;
        }
        if characters.is_empty() {
            return Err(Error::Failed(format!(
                "OCR dictionary {} contains no characters",
                dictionary_path.display()
            )));
        }
        let detector = Model::load(detector_data).map_err(|error| {
            format!(
                "failed to load OCR detector {}: {error}",
                detector_path.display()
            )
        })?;
        let recognizer = Model::load(recognizer_data).map_err(|error| {
            format!(
                "failed to load OCR recognizer {}: {error}",
                recognizer_path.display()
            )
        })?;
        Ok(Self {
            detector,
            recognizer,
            characters,
            thread_pool: Arc::new(ThreadPool::with_num_threads(threads)),
        })
    }

    /// Recognizes the words of a raster with pixels in `layout`, in reading
    /// order, with boxes in the raster's pixel coordinates.
    ///
    /// Transparent pixels are read over white. Detection runs on bounded,
    /// overlapping tiles, so a page scan needs no detector tensor of its
    /// whole size.
    pub fn recognize(
        &self,
        pixels: &[u8],
        layout: Layout,
        options: &Options,
        budget: &Budget,
    ) -> Result<Vec<OcrTuple>, Error> {
        options.validate()?;
        budget.poll()?;
        let Layout { width, height, .. } = layout;
        let expected_len = width
            .checked_mul(height)
            .and_then(|value| value.checked_mul(layout.channels()))
            .ok_or_else(|| "OCR raster dimensions overflow".to_owned())?;
        if pixels.len() != expected_len {
            return Err(Error::Failed(format!(
                "OCR raster has {} bytes, expected {expected_len}",
                pixels.len()
            )));
        }
        if width == 0 || height == 0 {
            return Ok(Vec::new());
        }
        let rgba_size = width
            .checked_mul(height)
            .and_then(|size| size.checked_mul(4))
            .ok_or_else(|| LimitExceeded::new(LimitCode::OcrRasterSize))?;
        budget.check(LimitCode::OcrRasterSize, rgba_size as u64)?;
        // Recognition reads RGBA; any other raster is expanded once.
        let pixels = if layout.channels() == 4 {
            Cow::Borrowed(pixels)
        } else {
            Cow::Owned(expand_to_rgba(layout, pixels)?)
        };
        let Options {
            tile_size,
            overlap,
            min_confidence,
            rotation,
        } = *options;
        if rotation == 0 {
            return self.recognize_rgba(
                &pixels,
                width,
                height,
                tile_size,
                overlap,
                min_confidence,
                budget,
            );
        }
        let (rotated, rotated_width, rotated_height) =
            rotate_rgba(&pixels, width, height, rotation)?;
        let mut results = self.recognize_rgba(
            &rotated,
            rotated_width,
            rotated_height,
            tile_size,
            overlap,
            min_confidence,
            budget,
        )?;
        restore_result_coordinates(&mut results, width, height, rotation);
        Ok(results)
    }

    fn run_options(&self) -> RunOptions {
        RunOptions::default().with_thread_pool(Some(Arc::clone(&self.thread_pool)))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the raster, its size, and the options of one recognition"
    )]
    fn recognize_rgba(
        &self,
        pixels: &[u8],
        width: usize,
        height: usize,
        tile_size: usize,
        overlap: usize,
        min_confidence: f32,
        budget: &Budget,
    ) -> Result<Vec<OcrTuple>, Error> {
        let expected_len = width
            .checked_mul(height)
            .and_then(|value| value.checked_mul(4))
            .ok_or_else(|| "OCR pixmap dimensions overflow".to_owned())?;
        if pixels.len() != expected_len {
            return Err(format!(
                "OCR pixmap has {} bytes, expected {expected_len}",
                pixels.len()
            )
            .into());
        }

        let mut candidates =
            self.detect_tiled(pixels, width, height, tile_size, overlap, budget)?;
        budget.poll()?;
        merge_candidates(&mut candidates)?;
        sort_candidates(&mut candidates)?;

        let mut results = Vec::new();
        #[expect(
            clippy::disallowed_methods,
            reason = "one result per detection, which ocr_detection_count counts"
        )]
        results
            .try_reserve_exact(candidates.len())
            .map_err(|error| format!("failed to allocate OCR results: {error}"))?;
        for candidate in candidates {
            budget.poll()?;
            let (text, confidence) =
                self.recognize_candidate(pixels, width, height, candidate, budget)?;
            if !text.trim().is_empty() && confidence >= min_confidence {
                try_push(
                    &mut results,
                    (
                        candidate.x0,
                        candidate.y0,
                        candidate.x1,
                        candidate.y1,
                        text,
                        confidence,
                    ),
                    "OCR results",
                )?;
            }
        }
        Ok(results)
    }

    fn detect_tiled(
        &self,
        pixels: &[u8],
        width: usize,
        height: usize,
        tile_size: usize,
        overlap: usize,
        budget: &Budget,
    ) -> Result<Vec<Candidate>, Error> {
        let x_starts = tile_starts(width, tile_size, overlap)?;
        let y_starts = tile_starts(height, tile_size, overlap)?;
        let mut candidates = Vec::new();

        for &tile_y in &y_starts {
            for &tile_x in &x_starts {
                budget.poll()?;
                let tile_width = tile_size.min(width - tile_x);
                let tile_height = tile_size.min(height - tile_y);
                let model_width = tile_width.next_multiple_of(32);
                let model_height = tile_height.next_multiple_of(32);
                let input = detector_input(
                    pixels,
                    width,
                    tile_x,
                    tile_y,
                    tile_width,
                    tile_height,
                    model_width,
                    model_height,
                )?;
                let probability: NdTensor<f32, 4> = self
                    .detector
                    .run_one((&input).into(), Some(self.run_options()))
                    .map_err(|error| format!("OCR detector inference failed: {error}"))?
                    .try_into()
                    .map_err(|_| {
                        "OCR detector output must be a four-dimensional f32 tensor".to_owned()
                    })?;
                budget.poll()?;
                let shape = probability.shape();
                if shape[0] != 1 || shape[1] != 1 {
                    return Err(format!(
                        "OCR detector output must have shape [1, 1, height, width], got {shape:?}"
                    )
                    .into());
                }
                let probability_height = shape[2];
                let probability_width = shape[3];
                if probability_height == 0 || probability_width == 0 {
                    return Err("OCR detector returned an empty probability map"
                        .to_owned()
                        .into());
                }

                let scale_x = model_width as f32 / probability_width as f32;
                let scale_y = model_height as f32 / probability_height as f32;
                if probability_width > model_width || probability_height > model_height {
                    return Err(Error::Failed(
                        "OCR detector probability map exceeds its input dimensions".to_owned(),
                    ));
                }
                let mut tile_candidates = connected_candidates(
                    &probability,
                    probability_width,
                    probability_height,
                    budget,
                )?;
                for candidate in &mut tile_candidates {
                    candidate.x0 = (candidate.x0 * scale_x).min(tile_width as f32);
                    candidate.y0 = (candidate.y0 * scale_y).min(tile_height as f32);
                    candidate.x1 = (candidate.x1 * scale_x).min(tile_width as f32);
                    candidate.y1 = (candidate.y1 * scale_y).min(tile_height as f32);
                    candidate.x0 += tile_x as f32;
                    candidate.x1 += tile_x as f32;
                    candidate.y0 += tile_y as f32;
                    candidate.y1 += tile_y as f32;
                }
                for candidate in tile_candidates
                    .into_iter()
                    .filter(|candidate| candidate.width() >= 3.0 && candidate.height() >= 3.0)
                {
                    try_push(&mut candidates, candidate, "OCR detector candidates")?;
                }
            }
        }
        Ok(candidates)
    }

    fn recognize_candidate(
        &self,
        pixels: &[u8],
        image_width: usize,
        image_height: usize,
        candidate: Candidate,
        budget: &Budget,
    ) -> Result<(String, f32), Error> {
        let x0 = candidate.x0.floor().max(0.0) as usize;
        let y0 = candidate.y0.floor().max(0.0) as usize;
        let x1 = candidate.x1.ceil().min(image_width as f32) as usize;
        let y1 = candidate.y1.ceil().min(image_height as f32) as usize;
        if x1 <= x0 || y1 <= y0 {
            return Ok((String::new(), 0.0));
        }

        let crop_width = x1 - x0;
        let crop_height = y1 - y0;
        let recognition_width =
            ((RECOGNITION_HEIGHT as f32 * crop_width as f32 / crop_height as f32).ceil() as usize)
                .clamp(8, MAX_RECOGNITION_WIDTH)
                .next_multiple_of(8)
                .min(MAX_RECOGNITION_WIDTH);
        let input = recognition_input(
            pixels,
            image_width,
            image_height,
            x0,
            y0,
            crop_width,
            crop_height,
            recognition_width,
        )?;
        let output: NdTensor<f32, 3> = self
            .recognizer
            .run_one((&input).into(), Some(self.run_options()))
            .map_err(|error| format!("OCR recognizer inference failed: {error}"))?
            .try_into()
            .map_err(|_| {
                "OCR recognizer output must be a three-dimensional f32 tensor".to_owned()
            })?;
        budget.poll()?;
        let shape = output.shape();
        if shape[0] != 1 {
            return Err(format!(
                "OCR recognizer output must have shape [1, sequence, classes], got {shape:?}"
            )
            .into());
        }
        let expected_classes = self.characters.len() + 2;
        if shape[2] != expected_classes {
            return Err(format!(
                "OCR recognizer produced {} classes but its dictionary requires {expected_classes}",
                shape[2]
            )
            .into());
        }

        let mut previous = usize::MAX;
        let mut text = String::new();
        let mut confidence_sum = 0.0;
        let mut confidence_count = 0usize;
        for step in 0..shape[1] {
            budget.poll()?;
            let mut best_index = 0usize;
            let mut best_value = f32::NEG_INFINITY;
            for class_index in 0..shape[2] {
                let value = output[[0, step, class_index]];
                if value > best_value {
                    best_index = class_index;
                    best_value = value;
                }
            }
            if best_index != 0 && best_index != previous {
                if best_index == self.characters.len() + 1 {
                    budget.charge(LimitCode::OcrTextSize, 1)?;
                    try_push_str(&mut text, " ", "OCR recognized text")?;
                } else if let Some(token) = self.characters.get(best_index - 1) {
                    budget.charge(LimitCode::OcrTextSize, token.len() as u64)?;
                    try_push_str(&mut text, token, "OCR recognized text")?;
                }
                confidence_sum += best_value.clamp(0.0, 1.0);
                confidence_count += 1;
            }
            previous = best_index;
        }
        let confidence = if confidence_count == 0 {
            0.0
        } else {
            confidence_sum / confidence_count as f32
        };
        Ok((text, confidence))
    }
}

fn tile_starts(length: usize, tile_size: usize, overlap: usize) -> Result<Vec<usize>, Error> {
    let mut starts = Vec::new();
    try_push(&mut starts, 0, "OCR tile starts")?;
    if length <= tile_size {
        return Ok(starts);
    }
    let step = tile_size - overlap;
    let mut next = step;
    while next + tile_size < length {
        try_push(&mut starts, next, "OCR tile starts")?;
        next += step;
    }
    let final_start = length - tile_size;
    if starts.last().copied() != Some(final_start) {
        try_push(&mut starts, final_start, "OCR tile starts")?;
    }
    Ok(starts)
}

#[allow(
    clippy::too_many_arguments,
    reason = "the raster, and the geometry of the tile and of the model's input"
)]
fn detector_input(
    pixels: &[u8],
    image_width: usize,
    tile_x: usize,
    tile_y: usize,
    tile_width: usize,
    tile_height: usize,
    model_width: usize,
    model_height: usize,
) -> Result<NdTensor<f32, 4>, Error> {
    let plane = model_height
        .checked_mul(model_width)
        .ok_or_else(|| "OCR detector input dimensions overflowed".to_owned())?;
    let input_len = 3usize
        .checked_mul(plane)
        .ok_or_else(|| "OCR detector input dimensions overflowed".to_owned())?;
    let mut data = filled_vec(input_len, 1.0, "OCR detector input")?;
    for y in 0..tile_height {
        for x in 0..tile_width {
            let source_offset = ((tile_y + y) * image_width + tile_x + x) * 4;
            let alpha = pixels[source_offset + 3] as f32 / 255.0;
            for channel in 0..3 {
                let source = pixels[source_offset + channel] as f32;
                let composite = source * alpha + 255.0 * (1.0 - alpha);
                data[channel * plane + y * model_width + x] = composite / 127.5 - 1.0;
            }
        }
    }
    Ok(NdTensor::from_data([1, 3, model_height, model_width], data))
}

fn connected_candidates(
    probability: &NdTensor<f32, 4>,
    width: usize,
    height: usize,
    budget: &Budget,
) -> Result<Vec<Candidate>, Error> {
    let map_len = width
        .checked_mul(height)
        .ok_or_else(|| "OCR detector probability map dimensions overflowed".to_owned())?;
    let mut mask = BudgetVec::new(budget);
    mask.try_reserve_exact(map_len)?;
    mask.try_extend(std::iter::repeat_n(false, map_len))?;
    for y in 0..height {
        budget.poll()?;
        for x in 0..width {
            mask[y * width + x] = probability[[0, 0, y, x]] > DETECTOR_THRESHOLD;
        }
    }
    let mut dilated = BudgetVec::new(budget);
    dilated.try_reserve_exact(map_len)?;
    dilated.try_extend(std::iter::repeat_n(false, map_len))?;
    for y in 0..height {
        budget.poll()?;
        for x in 0..width {
            let x0 = x.saturating_sub(1);
            let y0 = y.saturating_sub(1);
            let x1 = (x + 1).min(width - 1);
            let y1 = (y + 1).min(height - 1);
            dilated[y * width + x] =
                (y0..=y1).any(|near_y| (x0..=x1).any(|near_x| mask[near_y * width + near_x]));
        }
    }

    let mut seen = BudgetVec::new(budget);
    seen.try_reserve_exact(map_len)?;
    seen.try_extend(std::iter::repeat_n(false, map_len))?;
    let mut stack = BudgetVec::new(budget);
    let mut candidates = Vec::new();
    for start_y in 0..height {
        budget.poll()?;
        for start_x in 0..width {
            let start = start_y * width + start_x;
            if !dilated[start] || seen[start] {
                continue;
            }
            seen[start] = true;
            stack.try_push((start_x, start_y))?;
            let (mut x0, mut y0, mut x1, mut y1) = (start_x, start_y, start_x, start_y);
            let mut probability_sum = 0.0;
            let mut probability_count = 0usize;
            while let Some((x, y)) = stack.pop() {
                budget.poll()?;
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
                let value = probability[[0, 0, y, x]];
                if value > DETECTOR_THRESHOLD {
                    probability_sum += value;
                    probability_count += 1;
                }
                let mut visit = |next_x: usize, next_y: usize| -> Result<(), Error> {
                    let index = next_y * width + next_x;
                    if dilated[index] && !seen[index] {
                        seen[index] = true;
                        stack.try_push((next_x, next_y))?;
                    }
                    Ok(())
                };
                if x > 0 {
                    visit(x - 1, y)?;
                }
                if x + 1 < width {
                    visit(x + 1, y)?;
                }
                if y > 0 {
                    visit(x, y - 1)?;
                }
                if y + 1 < height {
                    visit(x, y + 1)?;
                }
            }
            if probability_count < 6 {
                continue;
            }
            let score = probability_sum / probability_count as f32;
            if score < DETECTOR_BOX_THRESHOLD {
                continue;
            }
            let component_width = (x1 - x0 + 1) as f32;
            let component_height = (y1 - y0 + 1) as f32;
            let perimeter = 2.0 * (component_width + component_height);
            let padding =
                (component_width * component_height * DETECTOR_UNCLIP_RATIO / perimeter).max(1.0);
            budget.charge(LimitCode::OcrDetectionCount, 1)?;
            try_push(
                &mut candidates,
                Candidate {
                    x0: (x0 as f32 - padding).max(0.0),
                    y0: (y0 as f32 - padding).max(0.0),
                    x1: (x1 as f32 + 1.0 + padding).min(width as f32),
                    y1: (y1 as f32 + 1.0 + padding).min(height as f32),
                    score,
                    index: 0,
                },
                "OCR detector candidates",
            )?;
        }
    }
    Ok(candidates)
}

fn merge_candidates(candidates: &mut Vec<Candidate>) -> Result<(), Error> {
    fn root(parents: &mut [usize], mut index: usize) -> usize {
        let mut result = index;
        while parents[result] != result {
            result = parents[result];
        }
        while parents[index] != index {
            let next = parents[index];
            parents[index] = result;
            index = next;
        }
        result
    }

    let mut parents = Vec::new();
    #[expect(
        clippy::disallowed_methods,
        reason = "one parent per detection, which ocr_detection_count counts"
    )]
    {
        parents
            .try_reserve_exact(candidates.len())
            .map_err(|error| format!("failed to allocate OCR candidate merge parents: {error}"))?;
        parents.extend(0..candidates.len());
    }
    for index in 0..candidates.len() {
        for other_index in index + 1..candidates.len() {
            let left = candidates[index];
            let right = candidates[other_index];
            let intersection = left.intersection(right);
            let overlap_ratio = intersection / left.area().min(right.area()).max(1.0);
            let vertical_overlap = (left.y1.min(right.y1) - left.y0.max(right.y0)).max(0.0)
                / left.height().min(right.height()).max(1.0);
            let height_ratio =
                left.height().max(right.height()) / left.height().min(right.height()).max(1.0);
            if overlap_ratio >= 0.35
                || (intersection > 0.0 && vertical_overlap >= 0.65 && height_ratio <= 2.5)
            {
                let left_root = root(&mut parents, index);
                let right_root = root(&mut parents, other_index);
                if left_root != right_root {
                    parents[right_root] = left_root;
                }
            }
        }
    }

    let mut groups = filled_vec(candidates.len(), None, "OCR candidate merge groups")?;
    for (index, candidate) in candidates.iter().copied().enumerate() {
        let group = root(&mut parents, index);
        groups[group] = Some(
            groups[group]
                .map(|existing: Candidate| existing.union(candidate))
                .unwrap_or(candidate),
        );
    }
    candidates.clear();
    for candidate in groups.into_iter().flatten() {
        try_push(candidates, candidate, "merged OCR candidates")?;
    }
    Ok(())
}

fn sort_top_to_bottom(candidates: &mut Vec<Candidate>) -> Result<(), Error> {
    candidates.sort_unstable_by(|left, right| {
        ((left.y0 + left.y1) * 0.5)
            .total_cmp(&((right.y0 + right.y1) * 0.5))
            .then_with(|| left.x0.total_cmp(&right.x0))
            .then_with(|| left.y0.total_cmp(&right.y0))
            .then_with(|| left.x1.total_cmp(&right.x1))
            .then_with(|| left.y1.total_cmp(&right.y1))
            .then_with(|| left.score.total_cmp(&right.score))
    });
    let mut rows: Vec<Vec<Candidate>> = Vec::new();
    for candidate in candidates.drain(..) {
        let same_row = rows
            .last()
            .and_then(|row| row.first())
            .is_some_and(|anchor| {
                let tolerance = anchor.height().min(candidate.height()).max(1.0) * 0.5;
                (anchor.y0 - candidate.y0).abs() <= tolerance
            });
        if same_row {
            try_push(
                rows.last_mut()
                    .expect("a matching row was found immediately before"),
                candidate,
                "OCR row candidates",
            )?;
        } else {
            let mut row = Vec::new();
            try_push(&mut row, candidate, "OCR row candidates")?;
            try_push(&mut rows, row, "OCR candidate rows")?;
        }
    }
    for row in &mut rows {
        row.sort_unstable_by(|left, right| {
            left.x0
                .total_cmp(&right.x0)
                .then_with(|| left.y0.total_cmp(&right.y0))
                .then_with(|| left.x1.total_cmp(&right.x1))
                .then_with(|| left.y1.total_cmp(&right.y1))
                .then_with(|| left.score.total_cmp(&right.score))
        });
    }
    for row in rows {
        for candidate in row {
            try_push(candidates, candidate, "row-ordered OCR candidates")?;
        }
    }
    Ok(())
}

fn typical_candidate_height(candidates: &[Candidate]) -> Result<f32, Error> {
    let mut heights = Vec::new();
    for candidate in candidates {
        let height = candidate.height();
        if height.is_finite() && height > 0.0 {
            try_push(&mut heights, height, "OCR candidate height samples")?;
        }
    }
    if heights.is_empty() {
        return Ok(12.0);
    }
    heights.sort_unstable_by(f32::total_cmp);
    Ok(heights[heights.len() / 2])
}

fn candidate_column_boundary(candidates: &[Candidate]) -> Result<Option<f32>, Error> {
    if candidates.len() < MIN_COLUMN_LINES * 2 {
        return Ok(None);
    }
    let Some(region_x0) = candidates
        .iter()
        .map(|candidate| candidate.x0)
        .reduce(f32::min)
    else {
        return Ok(None);
    };
    let Some(region_x1) = candidates
        .iter()
        .map(|candidate| candidate.x1)
        .reduce(f32::max)
    else {
        return Ok(None);
    };
    let region_width = region_x1 - region_x0;
    if !region_width.is_finite() || region_width <= 0.0 {
        return Ok(None);
    }

    let mut intervals = Vec::new();
    for candidate in candidates {
        if candidate.width() <= region_width * MAX_COLUMN_LINE_WIDTH_RATIO {
            try_push(
                &mut intervals,
                (candidate.x0, candidate.x1),
                "OCR gutter intervals",
            )?;
        }
    }
    intervals.sort_unstable_by(|left, right| {
        left.0
            .total_cmp(&right.0)
            .then_with(|| left.1.total_cmp(&right.1))
    });
    let Some(first) = intervals.first().copied() else {
        return Ok(None);
    };
    let mut merged = Vec::new();
    try_push(&mut merged, first, "merged OCR gutter intervals")?;
    for (x0, x1) in intervals.into_iter().skip(1) {
        let last = merged
            .last_mut()
            .expect("the first interval was inserted immediately before");
        if x0 <= last.1 {
            last.1 = last.1.max(x1);
        } else {
            try_push(&mut merged, (x0, x1), "merged OCR gutter intervals")?;
        }
    }

    let minimum_gap = (typical_candidate_height(candidates)? * COLUMN_GUTTER).max(12.0);
    Ok(merged
        .windows(2)
        .filter_map(|pair| {
            let gap = pair[1].0 - pair[0].1;
            (gap >= minimum_gap).then_some((gap, (pair[0].1 + pair[1].0) * 0.5))
        })
        .max_by(|left, right| left.0.total_cmp(&right.0))
        .map(|(_, boundary)| boundary))
}

fn candidate_side_extent(
    candidates: &[Candidate],
    boundary: f32,
    left_side: bool,
) -> Option<(f32, f32, usize)> {
    let mut y0 = f32::INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    let mut count = 0usize;
    for candidate in candidates {
        let belongs = if left_side {
            candidate.x1 <= boundary
        } else {
            candidate.x0 >= boundary
        };
        if belongs {
            y0 = y0.min(candidate.y0);
            y1 = y1.max(candidate.y1);
            count += 1;
        }
    }
    (count > 0).then_some((y0, y1, count))
}

fn valid_candidate_column_split(candidates: &[Candidate], boundary: f32) -> bool {
    let Some((left_y0, left_y1, left_count)) = candidate_side_extent(candidates, boundary, true)
    else {
        return false;
    };
    let Some((right_y0, right_y1, right_count)) =
        candidate_side_extent(candidates, boundary, false)
    else {
        return false;
    };
    if left_count < MIN_COLUMN_LINES || right_count < MIN_COLUMN_LINES {
        return false;
    }
    let overlap = left_y1.min(right_y1) - left_y0.max(right_y0);
    let shorter_height = (left_y1 - left_y0).min(right_y1 - right_y0);
    overlap > 0.0 && shorter_height > 0.0 && overlap / shorter_height >= MIN_COLUMN_VERTICAL_OVERLAP
}

fn order_candidate_columns(
    candidates: Vec<Candidate>,
    depth: usize,
) -> Result<Vec<Candidate>, Error> {
    if depth >= MAX_COLUMN_DEPTH {
        return Ok(candidates);
    }
    let Some(boundary) = candidate_column_boundary(&candidates)? else {
        return Ok(candidates);
    };
    if !valid_candidate_column_split(&candidates, boundary) {
        return Ok(candidates);
    }

    let mut first_center = f32::INFINITY;
    let mut last_center = f32::NEG_INFINITY;
    let mut has_side_candidate = false;
    for candidate in &candidates {
        if candidate.x1 <= boundary || candidate.x0 >= boundary {
            let center = (candidate.y0 + candidate.y1) * 0.5;
            first_center = first_center.min(center);
            last_center = last_center.max(center);
            has_side_candidate = true;
        }
    }
    if !has_side_candidate {
        return Ok(candidates);
    }
    if candidates.iter().any(|candidate| {
        let center = (candidate.y0 + candidate.y1) * 0.5;
        candidate.x0 < boundary
            && candidate.x1 > boundary
            && center > first_center
            && center < last_center
    }) {
        return Ok(candidates);
    }

    let mut top = Vec::new();
    let mut left = Vec::new();
    let mut right = Vec::new();
    let mut bottom = Vec::new();
    for candidate in candidates {
        if candidate.x1 <= boundary {
            try_push(&mut left, candidate, "left-column OCR candidates")?;
        } else if candidate.x0 >= boundary {
            try_push(&mut right, candidate, "right-column OCR candidates")?;
        } else if (candidate.y0 + candidate.y1) * 0.5 <= first_center {
            try_push(&mut top, candidate, "OCR candidates above columns")?;
        } else {
            try_push(&mut bottom, candidate, "OCR candidates below columns")?;
        }
    }

    for candidate in order_candidate_columns(left, depth + 1)? {
        try_push(&mut top, candidate, "ordered OCR candidates")?;
    }
    for candidate in order_candidate_columns(right, depth + 1)? {
        try_push(&mut top, candidate, "ordered OCR candidates")?;
    }
    for candidate in bottom {
        try_push(&mut top, candidate, "ordered OCR candidates")?;
    }
    Ok(top)
}

pub(super) fn sort_candidates(candidates: &mut Vec<Candidate>) -> Result<(), Error> {
    sort_top_to_bottom(candidates)?;
    *candidates = order_candidate_columns(std::mem::take(candidates), 0)?;
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "the raster, and the geometry of the crop and of the model's input"
)]
fn recognition_input(
    pixels: &[u8],
    image_width: usize,
    image_height: usize,
    crop_x: usize,
    crop_y: usize,
    crop_width: usize,
    crop_height: usize,
    output_width: usize,
) -> Result<NdTensor<f32, 4>, Error> {
    let plane = RECOGNITION_HEIGHT
        .checked_mul(output_width)
        .ok_or_else(|| "OCR recognizer input dimensions overflowed".to_owned())?;
    let input_len = 3usize
        .checked_mul(plane)
        .ok_or_else(|| "OCR recognizer input dimensions overflowed".to_owned())?;
    let mut data = filled_vec(input_len, 0.0, "OCR recognizer input")?;
    for output_y in 0..RECOGNITION_HEIGHT {
        let source_y = ((output_y as f32 + 0.5) * crop_height as f32 / RECOGNITION_HEIGHT as f32
            - 0.5)
            .clamp(0.0, (crop_height - 1) as f32);
        let y0 = source_y.floor() as usize;
        let y1 = (y0 + 1).min(crop_height - 1);
        let y_weight = source_y - y0 as f32;
        for output_x in 0..output_width {
            let source_x = ((output_x as f32 + 0.5) * crop_width as f32 / output_width as f32
                - 0.5)
                .clamp(0.0, (crop_width - 1) as f32);
            let x0 = source_x.floor() as usize;
            let x1 = (x0 + 1).min(crop_width - 1);
            let x_weight = source_x - x0 as f32;
            for channel in 0..3 {
                let sample = |x: usize, y: usize| {
                    let image_x = (crop_x + x).min(image_width - 1);
                    let image_y = (crop_y + y).min(image_height - 1);
                    let offset = (image_y * image_width + image_x) * 4;
                    let alpha = pixels[offset + 3] as f32 / 255.0;
                    pixels[offset + channel] as f32 * alpha + 255.0 * (1.0 - alpha)
                };
                let top = sample(x0, y0) * (1.0 - x_weight) + sample(x1, y0) * x_weight;
                let bottom = sample(x0, y1) * (1.0 - x_weight) + sample(x1, y1) * x_weight;
                let value = top * (1.0 - y_weight) + bottom * y_weight;
                data[channel * plane + output_y * output_width + output_x] = value / 127.5 - 1.0;
            }
        }
    }
    Ok(NdTensor::from_data(
        [1, 3, RECOGNITION_HEIGHT, output_width],
        data,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn code(error: Error) -> LimitCode {
        match error {
            Error::Limit(refusal) => refusal.code(),
            other => panic!("expected budget refusal, got {other}"),
        }
    }

    #[test]
    fn detection_limit_is_cumulative_and_allows_empty_tiles_at_the_boundary() {
        let budget = Budget::default().with_limit(LimitCode::OcrDetectionCount, Some(1));
        let text = NdTensor::from_data([1, 1, 8, 8], vec![1.0; 64]);
        let blank = NdTensor::from_data([1, 1, 8, 8], vec![0.0; 64]);
        assert_eq!(connected_candidates(&text, 8, 8, &budget).unwrap().len(), 1);
        assert!(
            connected_candidates(&blank, 8, 8, &budget)
                .unwrap()
                .is_empty()
        );
        let error = connected_candidates(&text, 8, 8, &budget).unwrap_err();
        assert_eq!(code(error), LimitCode::OcrDetectionCount);
        assert_eq!(budget.used(LimitCode::MemorySize), 0);
    }

    #[test]
    fn detection_refuses_scratch_memory_before_allocating_it() {
        let budget = Budget::default().with_limit(LimitCode::MemorySize, Some(1));
        let map = NdTensor::from_data([1, 1, 8, 8], vec![0.0; 64]);
        let error = connected_candidates(&map, 8, 8, &budget).unwrap_err();
        assert_eq!(code(error), LimitCode::MemorySize);
        assert_eq!(budget.used(LimitCode::MemorySize), 0);
    }

    #[test]
    fn detection_observes_an_expired_deadline() {
        let budget = Budget::default().with_timeout(Duration::ZERO);
        let map = NdTensor::from_data([1, 1, 8, 8], vec![0.0; 64]);
        let error = connected_candidates(&map, 8, 8, &budget).unwrap_err();
        assert_eq!(code(error), LimitCode::Deadline);
    }
}
