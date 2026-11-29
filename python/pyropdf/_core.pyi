# Type stubs for the extension module that crates/pyropdf-python builds.

from collections.abc import Callable, Sequence
from os import PathLike
from typing import Any, Literal, TypeAlias, TypeVar, final

from pyropdf._pixmap import Colorspace

#: The version string of the installed pyropdf package.
__version__: str

class PdfError(Exception): ...
class MalformedPdfError(PdfError): ...
class InternalError(PdfError): ...
class PasswordError(PdfError): ...
class EncryptedDocumentError(PdfError): ...

class LimitError(PdfError):
    @property
    def code(self) -> str: ...

class StaleObjectError(PdfError): ...
class DocumentClosedError(PdfError): ...
class OcrError(PdfError): ...
class LayoutError(PdfError): ...

# Private regression hooks, outside the public Python API.
def _test_panic(document: _Document, site: str, payload: str = "str") -> None: ...
def _test_arm_panic_settler(document: _Document) -> None: ...
def _test_mark_for_panic(document: _Document) -> None: ...

@final
class CancellationToken:
    def __init__(self) -> None: ...
    def cancel(self) -> None: ...
    @property
    def cancelled(self) -> bool: ...

@final
class _OperationBudget:
    def charge(self, code: str, amount: int, /) -> None: ...
    def release(self, code: str, amount: int, /) -> None: ...
    def check(self, code: str, value: int, /) -> None: ...
    def used(self, code: str, /) -> int: ...
    def limit(self, code: str, /) -> int | None: ...
    def poll(self) -> None: ...

@final
class _PageForms:
    def __len__(self) -> int: ...

@final
class _CanvasSourceSnapshot:
    @property
    def held(self) -> bool: ...
    def release(self) -> None: ...

@final
class _Document:
    def _test_panic(self) -> None: ...
    @staticmethod
    def empty(limits: object, version: str = "1.7", /) -> _Document: ...
    @staticmethod
    def open_path(
        path: str,
        limits: object,
        password: bytes | None = None,
        recipient: Callable[[bytes], bytes | None] | None = None,
        /,
    ) -> _Document: ...
    @staticmethod
    def open_buffer(
        data: bytes | bytearray | memoryview,
        limits: object,
        password: bytes | None = None,
        recipient: Callable[[bytes], bytes | None] | None = None,
        /,
    ) -> _Document: ...
    def is_repaired(self) -> bool: ...
    def is_linearized(self) -> bool: ...
    def save_view(self) -> _Document: ...
    def save_path(
        self,
        path: str,
        incremental: bool,
        encryption: object = None,
        prune: bool = False,
        compress: int | None = None,
        decompress: bool = False,
        renew_id: bool = False,
        cross_reference_stream: bool | None = None,
        object_streams: bool = False,
        renumber: bool = False,
        dedupe: bool = False,
        linearize: bool = False,
        hybrid_reference: bool = False,
        ascii: bool = False,  # noqa: A002
        pretty: bool = False,
        stream_filter: str | None = None,
        stream_filters: list[tuple[int, str]] | None = None,
        filter_level: int = 6,
        /,
    ) -> None: ...
    def to_bytes(
        self,
        incremental: bool,
        max_size: int | None,
        encryption: object = None,
        prune: bool = False,
        compress: int | None = None,
        decompress: bool = False,
        renew_id: bool = False,
        cross_reference_stream: bool | None = None,
        object_streams: bool = False,
        renumber: bool = False,
        dedupe: bool = False,
        linearize: bool = False,
        hybrid_reference: bool = False,
        ascii: bool = False,  # noqa: A002
        pretty: bool = False,
        stream_filter: str | None = None,
        stream_filters: list[tuple[int, str]] | None = None,
        filter_level: int = 6,
        /,
    ) -> bytes: ...
    def _objects(self) -> list[tuple[int, int, bytes]]: ...
    def close(self) -> None: ...

@final
class CharColumns:
    def __len__(self) -> int: ...
    def rows(
        self, start: int, stop: int, /
    ) -> list[tuple[str, tuple[float, float, float, float], tuple[float, float], bool, tuple[int, int] | None]]: ...
    def column(self, name: str, start: int, stop: int, /) -> Column: ...
    def arrow_schema(self) -> object: ...
    def arrow_array(self, start: int, stop: int, /) -> tuple[object, object]: ...

@final
class Column:
    def __buffer__(self, flags: int, /) -> memoryview: ...

_StoredColor: TypeAlias = tuple[int, list[float]]
_PathPaint: TypeAlias = tuple[int, tuple[float, float, float, float], int]
_PathStroke: TypeAlias = tuple[_PathPaint, float, int, int, float, list[float], float]
_PathRow: TypeAlias = tuple[
    bytes,
    list[float],
    tuple[float, float, float, float],
    _PathPaint | None,
    bool,
    _PathStroke | None,
    int,
    int,
    int | None,
]

@final
class PathColumns:
    def __len__(self) -> int: ...
    def rows(self, start: int, stop: int, /) -> list[_PathRow]: ...
    def column(self, name: str, start: int, stop: int, /) -> Column: ...
    def contexts(self) -> tuple[list[Any], list[Any], list[Any], list[Any]]: ...
    def patterns(self) -> list[tuple[int, list[float], _StoredColor | None]]: ...
    def stored_colors(self) -> list[_StoredColor]: ...
    def clusters(
        self,
        start: int,
        stop: int,
        x_tolerance: float,
        y_tolerance: float,
        exclude_background: bool,
        max_clusters: int | None,
        /,
    ) -> list[tuple[tuple[float, float, float, float], list[int]]]: ...
    def sample_shading(
        self, pattern: int, operation: _OperationBudget
    ) -> (
        tuple[
            bool,
            list[float],
            list[bool],
            list[list[float]],
            tuple[float, float, float, float] | None,
            list[float] | None,
        ]
        | None
    ): ...
    def inline_image(
        self, index: int, operation: _OperationBudget
    ) -> (
        tuple[
            bool,
            int,
            int,
            bool,
            bytes,
            tuple[int, int, bytes] | None,
            bool,
        ]
        | None
    ): ...
    def tiling_cell(
        self, pattern: int, operation: _OperationBudget
    ) -> tuple[tuple[float, float, float, float], float, float, str | None, list[Any]] | None: ...
    def arrow_schema(self) -> object: ...
    def arrow_array(self, start: int, stop: int, /) -> tuple[object, object]: ...

@final
class Pixmap:
    @property
    def width(self) -> int: ...
    @property
    def height(self) -> int: ...
    @property
    def channels(self) -> int: ...
    @property
    def alpha(self) -> bool: ...
    @property
    def colorspace(self) -> Colorspace: ...
    @property
    def stride(self) -> int: ...
    @property
    def resolution(self) -> tuple[int, int]: ...
    def invert(self, rect: tuple[int, int, int, int] | None = None) -> Pixmap: ...
    def gamma(self, value: float) -> Pixmap: ...
    def tint(
        self, black: tuple[int, int, int] = (0, 0, 0), white: tuple[int, int, int] = (255, 255, 255)
    ) -> Pixmap: ...
    def to_gray(self) -> Pixmap: ...
    def to_rgb(self) -> Pixmap: ...
    def with_alpha(self) -> Pixmap: ...
    def without_alpha(self, background: tuple[int, int, int] = (255, 255, 255)) -> Pixmap: ...
    def crop(self, rect: tuple[int, int, int, int]) -> Pixmap: ...
    def scale(self, width: int, height: int) -> Pixmap: ...
    def rotate(self, degrees: int) -> Pixmap: ...
    def flip(self, axis: Literal["horizontal", "vertical"]) -> Pixmap: ...
    def warp(self, quad: Sequence[tuple[float, float]], width: int, height: int) -> Pixmap: ...
    def pixel(self, x: int, y: int) -> tuple[int, ...]: ...
    def with_pixel(self, x: int, y: int, value: Sequence[int]) -> Pixmap: ...
    def fill(self, value: Sequence[int], rect: tuple[int, int, int, int] | None = None) -> Pixmap: ...
    def color_count(self, rect: tuple[int, int, int, int] | None = None) -> int: ...
    def colors(
        self, rect: tuple[int, int, int, int] | None = None, *, max_colors: int | None = 65536
    ) -> dict[tuple[int, ...], int]: ...
    def top_color(self, rect: tuple[int, int, int, int] | None = None) -> tuple[float, tuple[int, ...]] | None: ...
    @staticmethod
    def from_bytes(data: bytes | bytearray | memoryview, *, max_size: int | None = 268435456) -> Pixmap: ...
    @staticmethod
    def open(path: str | PathLike[str], *, max_size: int | None = 268435456) -> Pixmap: ...
    def to_pil(self) -> Any: ...  # noqa: ANN401 - a PIL.Image.Image; Pillow is optional
    def to_bytes(self, format: str = "png", *, quality: int = 95, max_size: int | None = 67108864) -> bytes: ...  # noqa: A002
    def save(self, path: str | PathLike[str], /, *, format: str | None = None, quality: int = 95) -> None: ...  # noqa: A002
    def __buffer__(self, flags: int, /) -> memoryview: ...

def insert_ocr_layer(
    document: _Document,
    number: int,
    generation: int,
    words: list[tuple[float, float, float, float, str]],
    rotation: int,
    /,
) -> bool: ...

class _HybridText:
    def __len__(self) -> int: ...

def hybrid_ocr_page(
    source: _Document | _PageSnapshot,
    page: tuple[int, int],
    bounds: tuple[float, float, float, float],
    plan_regions: bool,
    max_elements: int,
    /,
) -> tuple[list[tuple[float, float, float, float]], _HybridText]: ...
def filter_hybrid_ocr_words(
    document: _Document,
    words: list[tuple[float, float, float, float, str, float]],
    native_boxes: _HybridText,
    rotation: int,
    page_size: tuple[float, float],
    deduplicate_words: bool,
    sort_reading_order: bool,
) -> list[tuple[float, float, float, float, str, float]]: ...

class _Signer:
    @staticmethod
    def from_pem(
        key: bytes, certificates: bytes, password: bytes | None = None, digest_algorithm: str | None = None, /
    ) -> _Signer | tuple[bytes, list[bytes]]: ...
    @staticmethod
    def from_pkcs12(
        data: bytes, password: str, digest_algorithm: str | None = None, /
    ) -> _Signer | tuple[bytes, list[bytes]]: ...
    @staticmethod
    def callback(
        certificates: list[bytes], sign: Callable[[bytes], bytes], digest_algorithm: str | None = None, /
    ) -> _Signer: ...
    @property
    def certificates(self) -> list[bytes]: ...
    @property
    def digest_algorithm(self) -> str: ...
    @property
    def extensions(self) -> tuple[bool, bool]: ...
    @property
    def fixed_digest(self) -> bool: ...

def begin_signing(document: _Document, /) -> None: ...
def sign_document(
    document: _Document,
    signature: int,
    reserve: int,
    signer: _Signer,
    timestamper: Callable[[bytes, str], bytes] | None = None,
    /,
) -> bytes: ...
def timestamp_document(
    document: _Document, signature: int, reserve: int, stamp: Callable[[bytes, str], bytes], digest: str, /
) -> bytes: ...

_Check: TypeAlias = tuple[bytes, str, str, bytes, bytes | None, tuple[str, int] | None]
_SignedData: TypeAlias = tuple[str, bytes | None, int | None, list[bytes], int | None, _Check | None, bytes]

def signature_read(contents: bytes, /) -> tuple[_SignedData, tuple[_SignedData, bytes, int, bool] | None]: ...
def rfc3161_tst_info(contents: bytes, /) -> tuple[bytes, str, bytes, int]: ...
def certificate_read(data: bytes, /) -> tuple[str, bytes, bytes, tuple[int, int], _Check, bytes]: ...
def verify_ecdsa(key: bytes, prehash: bytes, signature: bytes, /) -> bool: ...

class _SignedRanges:
    @property
    def encloses_contents(self) -> bool: ...
    def contents(self, /) -> bytes: ...
    def digest(self, name: str, /) -> bytes | None: ...
    def update_hash(self, update: Callable[[bytes], object], /) -> None: ...
    def message(self, /) -> bytes: ...

class _SignatureFile:
    def revision(self, end: int, /) -> int | None: ...
    def ranges(self, raw: tuple[int, ...], /) -> _SignedRanges: ...
    def object_numbers(self, /) -> list[int]: ...
    def modifications(self, revision: int | None, /) -> str: ...

def document_file(document: _Document, /) -> _SignatureFile | None: ...

class _OcrEngine:
    def __init__(
        self,
        detector_path: str,
        recognizer_path: str,
        dictionary_path: str,
        threads: int,
        max_model_size: int | None,
        /,
    ) -> None: ...
    def recognize_pixmap(
        self,
        pixmap: Pixmap,
        *,
        tile_size: int = 1408,
        overlap: int = 192,
        min_confidence: float = 0.5,
        rotation: int = 0,
        document: _Document | None = None,
    ) -> list[tuple[float, float, float, float, str, float]]: ...

class _LayoutEngine:
    def __init__(
        self,
        model_path: str,
        threads: int,
        max_model_size: int | None,
        input_size: int = 800,
        /,
    ) -> None: ...
    def detect_pixmap(
        self,
        pixmap: Pixmap,
        *,
        min_confidence: float = 0.5,
        document: _Document | None = None,
    ) -> list[tuple[int, float, float, float, float, float, int | None]]: ...

def render_page(
    document: _Document | _PageSnapshot,
    number: int,
    generation: int,
    matrix: tuple[float, float, float, float],
    fit: tuple[int, int] | None,
    alpha: bool,
    colorspace: str,
    background: tuple[int, int, int, int],
    clip: tuple[float, float, float, float] | None,
    annotations: bool,
    hinting: bool,
    glyph_cache: bool,
    antialias: bool,
    /,
) -> Pixmap: ...
def render_page_svg(
    document: _Document,
    number: int,
    generation: int,
    annotations: bool,
    max_size: int | None,
    text_layer: bool = False,
    /,
) -> str: ...
def render_pages(
    document: _Document,
    pages: list[int] | None,
    matrix: tuple[float, float, float, float],
    fit: tuple[int, int] | None,
    alpha: bool,
    colorspace: str,
    background: tuple[int, int, int, int],
    annotations: bool,
    hinting: bool,
    glyph_cache: bool,
    antialias: bool,
    format: str,  # noqa: A002
    quality: int,
    workers: int,
    max_size: int | None,
    /,
) -> list[bytes]: ...
def web_limits() -> dict[str, Any]: ...
def probe(
    path: str | None,
    data: bytes | bytearray | memoryview | None,
    max_file_size: int | None,
    password: bytes | None = None,
    recipient: Callable[[bytes], bytes | None] | None = None,
    /,
) -> tuple[int, str, bool, bool, dict[str, str]]: ...
def header_version(document: _Document, /) -> str | None: ...

@final
class _PageSnapshot:
    def copy_fonts(
        self, document: _Document, roots: list[tuple[int, int, int]], operation: _OperationBudget, /
    ) -> None: ...
    def __len__(self) -> int: ...
    def page_object(self, at: int, /) -> tuple[int, int]: ...

def snapshot_pages(document: _Document, /) -> _PageSnapshot: ...
def page_count(document: _Document, /) -> int: ...
def page_object(document: _Document, at: int, /) -> tuple[int, int]: ...
def page_index(document: _Document, number: int, generation: int, /) -> int | None: ...
def page_objects(document: _Document, /) -> list[tuple[int, int]]: ...
def page_geometry(document: _Document, number: int, generation: int, /) -> tuple[int, float, float] | None: ...
def page_image(
    document: _Document, number: int, generation: int, ordinal: int, annotations: bool, /
) -> Pixmap | None: ...
def thumbnail_image(document: _Document, number: int, generation: int, /) -> Pixmap | None: ...
def image_stored(document: _Document, root: tuple[int, int], /) -> tuple[str, bytes] | None: ...

class _DeviceCurve:
    def evaluate(self, k: float, /) -> float | None: ...

def device_curve(document: _Document, root: tuple[int, int], path: list[bytes | int], /) -> _DeviceCurve | None: ...
def inline_color_codes(operation: _OperationBudget, data: bytes, pixels: int, /) -> bytes: ...
def recolor_inline_image(
    operation: _OperationBudget,
    data: bytes,
    pixels: int,
    source: str,
    target: str,
    palette: bytes | None,
    black: _DeviceCurve | None,
    removal: _DeviceCurve | None,
    /,
) -> bytes | None: ...
def recolor_samples(
    document: _Document,
    pixmap: Pixmap,
    components: int,
    quality: int | None = None,
    tables: tuple[list[int], list[int]] | None = None,
    /,
) -> bytes: ...
def decode_png(document: _Document, data: bytes, /) -> tuple[int, int, bool, bytes, bytes | None]: ...
def pixmap_png(document: _Document, pixmap: Pixmap, /) -> bytes: ...
def image_samples(document: _Document, data: bytes, jpx: bool, /) -> tuple[int, int, int, bytes, bytes | None]: ...
def encode_jpeg_samples(
    document: _Document, data: bytes, width: int, height: int, components: int, quality: int, adobe: bool, /
) -> bytes: ...
def encode_image_samples(
    document: _Document, form: str, data: bytes, size: tuple[int, int], components: int, limit: int, /
) -> bytes | None: ...
def encode_ccitt_g4(document: _Document, data: bytes, width: int, height: int, limit: int, /) -> bytes | None: ...
def image_placement(
    data: bytes, document: _Document | None = None
) -> tuple[int, int, tuple[float, float] | None, int] | None: ...
def jpeg_frame(data: bytes, document: _Document | None = None) -> tuple[int, int, int, bool]: ...
def jpx_size(data: bytes, document: _Document | None = None) -> tuple[int, int]: ...
def jp2_exif(data: bytes, document: _Document | None = None) -> bytes | None: ...
def encoded_image_size(data: bytes, document: _Document | None = None) -> tuple[int, int] | None: ...
def unpack_image_samples(
    data: bytes,
    width: int,
    height: int,
    components: int,
    bits: int,
    keep: bool = False,
    document: _Document | None = None,
) -> bytes: ...
def pack_image_samples(
    data: bytes,
    width: int,
    bits: int,
    quantize: bool = False,
    document: _Document | None = None,
) -> bytes: ...
def nearest_image_samples(
    data: bytes,
    width: int,
    height: int,
    components: int,
    target_width: int,
    target_height: int,
    document: _Document | None = None,
) -> bytes: ...
def unmatte_image_samples(
    color: bytes,
    alpha: bytes,
    matte: list[float],
    components: int,
    document: _Document | None = None,
) -> bytes: ...
def font_subset_candidates(
    document: _Document, /
) -> list[tuple[tuple[int, int], str, list[tuple[int, int]], list[tuple[int, int]]]]: ...
def used_glyphs(document: _Document, fonts: list[tuple[int, int]], /) -> list[list[int]]: ...

class _Font:
    @staticmethod
    def standard(name: str, /) -> _Font: ...
    @staticmethod
    def from_bytes(data: bytes, index: int, /) -> _Font: ...
    @property
    def standard_name(self) -> str | None: ...
    @property
    def postscript_name(self) -> str: ...
    @property
    def name(self) -> str: ...
    @property
    def family(self) -> str: ...
    @property
    def bold(self) -> bool: ...
    @property
    def italic(self) -> bool: ...
    @property
    def serif(self) -> bool: ...
    @property
    def weight(self) -> int: ...
    @property
    def units_per_em(self) -> int: ...
    @property
    def ascender(self) -> float: ...
    @property
    def descender(self) -> float: ...
    @property
    def bbox(self) -> tuple[float, float, float, float]: ...
    @property
    def glyph_count(self) -> int: ...
    @property
    def monospaced(self) -> bool: ...
    @property
    def weight_axis(self) -> tuple[float, float, float] | None: ...
    @property
    def descriptor_metrics(self) -> tuple[float, float]: ...
    @property
    def cff(self) -> bool: ...
    @property
    def outlines(self) -> bool: ...
    def program(self) -> bytes | None: ...
    def at_weight(self, weight: int, max_size: int | None, /) -> _Font: ...
    def shape(
        self, text: str, /, *, operation: _OperationBudget | None = None
    ) -> list[tuple[int, int, int, int, int, int, int, bool, int, int]]: ...
    def colour_glyphs(
        self, glyphs: list[int], size: float, /, *, operation: _OperationBudget | None = None
    ) -> list[tuple[str, float, int | None] | None]: ...
    def bitmap(self, glyph: int, ppem: int, /) -> tuple[bytes, float, float, float, float]: ...
    def glyph_widths(self, glyphs: list[int], /) -> list[float]: ...
    def glyph_v_metrics(
        self, glyphs: list[int], /, *, operation: _OperationBudget | None = None
    ) -> list[tuple[float, float, float]]: ...
    def chars(self) -> str: ...
    def has_glyph(self, codepoint: int, /) -> bool: ...
    def char_widths(self, text: str, size: float, max_text_size: int | None = 1048576, /) -> tuple[float, ...]: ...
    def char_bbox(self, codepoint: int, /) -> tuple[float, float, float, float]: ...
    def text_width(self, text: str, size: float, max_text_size: int | None = 1048576, /) -> float: ...
    def leading(self, size: float, line_height: float | None = None, /) -> float: ...
    def encode(
        self, text: str, max_text_size: int | None = 1048576, /, *, operation: _OperationBudget | None = None
    ) -> bytes: ...
    def layout(
        self,
        text: str,
        width: float,
        height: float,
        size: float,
        line_height: float | None,
        justify: bool,
        max_lines: int | None,
        max_text_size: int | None = 1048576,
        normalize: bool = False,
        /,
        *,
        operation: _OperationBudget | None = None,
    ) -> tuple[list[tuple[str, float, bool]], float, float, float, float]: ...

def mark_font_subset(document: _Document, xref: int, /) -> None: ...
def shape_text_fallback(
    faces: list[_Font],
    text: str,
    /,
    *,
    vertical: bool = False,
    colour_check: int = 1,
    operation: _OperationBudget | None = None,
) -> list[tuple[int, int, int, int, int, int, int, int, bool, int, int]]: ...
def layout_text_fallback(
    faces: list[_Font],
    text: str,
    width: float,
    height: float,
    size: float,
    line_height: float | None,
    justify: bool,
    max_lines: int | None,
    max_text_size: int | None = 1048576,
    normalize: bool = False,
    vertical: bool = False,
    /,
    *,
    operation: _OperationBudget | None = None,
) -> tuple[list[tuple[str, float, bool]], float, float, float, float]: ...
def layout_rich_text(
    faces: list[_Font],
    spans: list[tuple[str, int, list[int], float, bool, bool, int | None]],
    width: float | None,
    height: float,
    base_direction: str,
    align: str,
    line_height: float | None = None,
    max_lines: int | None = None,
    max_text_size: int | None = 1048576,
    /,
    *,
    check_colour: bool = True,
    operation: _OperationBudget | None = None,
) -> tuple[
    str,
    list[
        tuple[
            float,
            float,
            float,
            float,
            bool,
            bool,
            list[
                tuple[
                    int,
                    int,
                    float,
                    float,
                    float,
                    bool,
                    list[tuple[int, int, int, int, int, int, int, int, bool, int, int, float]],
                ]
            ],
        ]
    ],
    list[tuple[int, bool, float, float, float, float]],
    list[tuple[int, float, float, float, float]],
    float,
    float,
]: ...
def type3_codes(
    document: _Document, fonts: list[int], units_per_em: int, names: list[str], /
) -> list[tuple[int, int] | None]: ...
def type3_draw(
    document: _Document,
    fonts: list[int],
    units_per_em: int,
    glyphs: list[tuple[str, float, tuple[float, float, float, float] | None, int | None]],
    drawn: list[tuple[str, str]],
    /,
    *,
    face: _Font | None = None,
    shadings: _Shadings | None = None,
    painted: list[tuple[str, float, int]] = ...,
) -> list[tuple[int, int, str | None]]: ...
def type0_inspect(
    document: _Document,
    root: tuple[int, int] | None,
    path: Sequence[int | bytes],
    /,
    *,
    operation: _OperationBudget | None = None,
) -> tuple[bool, bool, str | None] | None: ...
def type0_decode(
    document: _Document,
    root: tuple[int, int] | None,
    path: Sequence[int | bytes],
    strings: Sequence[bytes],
    /,
    *,
    operation: _OperationBudget | None = None,
) -> tuple[bool, list[list[tuple[bytes, str, float]]]] | None: ...
def type0_encode(
    document: _Document,
    root: tuple[int, int] | None,
    path: Sequence[int | bytes],
    text: str,
    /,
    *,
    operation: _OperationBudget | None = None,
) -> (
    tuple[
        bool,
        list[tuple[bool, bytes, str, float, float]],
        list[tuple[int, float, tuple[float, float, float] | None, str]],
        list[tuple[int, str]],
    ]
    | None
): ...
def type3_inspect(
    document: _Document,
    root: tuple[int, int] | None,
    path: Sequence[int | bytes],
    /,
    *,
    operation: _OperationBudget | None = None,
) -> tuple[list[float], list[bool], list[tuple[int, str]]] | None: ...
def simple_inspect(
    document: _Document,
    root: tuple[int, int] | None,
    path: Sequence[int | bytes],
    /,
    *,
    operation: _OperationBudget | None = None,
) -> tuple[list[float], list[tuple[int, str]]] | None: ...
def parse_tounicode(
    data: bytes,
    glyph_count: int,
    document: _Document | None = None,
) -> list[tuple[int, str]]: ...
def subset_font_program(
    data: bytes,
    format: str,  # noqa: A002
    keep: list[int],
    lengths: tuple[int, int] | None = None,
    document: _Document | None = None,
    /,
) -> tuple[bytes, int, int] | None: ...

class _FontFile:
    def __init__(self, path: str, max_size: int | None, /) -> None: ...

def set_fallback_faces(document: _Document, faces: list[tuple[str, bool, _Font | _FontFile]], /) -> None: ...
def page_boxes(
    document: _Document, number: int, generation: int, /
) -> list[tuple[float, float, float, float]] | None: ...
def set_page_box(
    document: _Document, number: int, generation: int, kind: int, rect: tuple[float, float, float, float], /
) -> bool: ...
def page_space(
    document: _Document, number: int, generation: int, /
) -> tuple[int, tuple[float, float, float, float], float] | None: ...
def canvas_source_page(
    source: _Document | _PageSnapshot,
    number: int,
    generation: int,
    operation: _OperationBudget,
    appearances: bool = False,
    /,
) -> tuple[int, tuple[float, float, float, float], float, float, float, bytes, _CanvasSourceSnapshot] | None: ...
def canvas_page_form(
    forms: _PageForms,
    document: _Document,
    source: _Document,
    number: int,
    generation: int,
    operation: _OperationBudget,
    snapshot: _CanvasSourceSnapshot,
    /,
) -> int | None: ...
def canvas_copy_image(
    document: _Document, source: _Document, number: int, operation: _OperationBudget, /
) -> int | None: ...

class _Shadings:
    def __init__(self) -> None: ...

def canvas_gradient(
    document: _Document,
    shadings: _Shadings,
    start: tuple[float, float],
    end: tuple[float, float],
    radii: tuple[float, float] | None,
    stops: list[tuple[float, float, float, float, float]],
    extend: str,
    area: tuple[float, float, float, float],
    bbox: tuple[float, float, float, float] | None,
    background: tuple[float, float, float, float] | None,
    sampled: bool,
    operation: _OperationBudget,
    /,
    *,
    mask_matrix: tuple[float, float, float, float, float, float] | None = None,
) -> tuple[int, int | None, float]: ...
def canvas_gradient_pattern(
    document: _Document,
    shadings: _Shadings,
    shading: int,
    matrix: tuple[float, float, float, float, float, float],
    operation: _OperationBudget,
    /,
) -> int: ...
def copy_page_resources(
    document: _Document,
    source: _Document,
    number: int,
    generation: int,
    /,
    *,
    operation: _OperationBudget | None = None,
    snapshot: _CanvasSourceSnapshot | None = None,
) -> int | None: ...
def set_page_rotation(document: _Document, number: int, generation: int, rotation: int, /) -> bool: ...
def remove_page_rotation(document: _Document, number: int, generation: int, /) -> bool: ...
def set_pages(document: _Document, pages: list[tuple[int, int]], copies: list[bool] = ..., /) -> None: ...

_Id: TypeAlias = tuple[int, int]
_Annotation: TypeAlias = tuple[
    int,
    _Id,
    str | None,
    tuple[float, float, float, float],
    int,
    list[str | None],
    list[float],
    list[float],
    float | None,
    tuple[float, str, list[float]] | None,
    str | None,
    tuple[_Id | None, tuple[float, float, float, float] | None, bool],
]

def annotation_list(document: _Document, number: int, generation: int, /) -> list[_Annotation] | None: ...
def annotation_read(
    document: _Document, number: int, generation: int, index: int, annotation: _Id, /
) -> _Annotation | None: ...
def annotation_pixmap(
    document: _Document,
    number: int,
    generation: int,
    index: int,
    annotation: _Id,
    matrix: tuple[float, float, float, float],
    alpha: bool,
    colorspace: str,
    background: tuple[int, int, int, int],
    antialias: bool,
    /,
) -> Pixmap | None: ...
def annotation_text(
    document: _Document,
    number: int,
    generation: int,
    index: int,
    annotation: _Id,
    options: _TextOptions,
    max_glyphs: int | None,
    max_size: int | None,
    /,
) -> tuple[str, int] | None: ...
def annotation_attach(document: _Document, number: int, generation: int, annotation: _Id, /) -> bool: ...
def annotation_add(
    document: _Document, number: int, generation: int, spec: dict[str, object], face: bool = False
) -> _Id | None: ...
def annotation_draw_face(
    document: _Document,
    number: int,
    generation: int,
    index: int,
    annotation: _Id,
    face: _Font,
    font: tuple[int, dict[int, str]] | None = None,
    /,
) -> list[tuple[int, str]] | None: ...
def annotation_face(
    document: _Document, number: int, generation: int, index: int, annotation: _Id, /
) -> int | None: ...
def annotation_geometry(
    document: _Document, number: int, generation: int, index: int, annotation: _Id, /
) -> tuple[list[list[tuple[float, float]]] | None, tuple[str, str] | None] | None: ...
def annotation_edit(
    document: _Document,
    number: int,
    generation: int,
    index: int,
    id: _Id,  # noqa: A002
    edit: dict[str, object],
    face: bool = False,
) -> _Id | None: ...
def annotation_popup(
    document: _Document,
    number: int,
    generation: int,
    index: int,
    annotation: _Id,
    area: tuple[float, float, float, float] | None,
    /,
) -> _Id | None: ...
def annotation_open(
    document: _Document, number: int, generation: int, index: int, annotation: _Id, is_open: bool, /
) -> _Id | None: ...
def annotation_reply(
    document: _Document, number: int, generation: int, index: int, annotation: _Id, target: _Id | None, /
) -> _Id | None: ...
def annotation_remove(document: _Document, number: int, generation: int, handles: list[tuple[int, _Id]], /) -> bool: ...

_Target: TypeAlias = tuple[str, int | None, tuple[float, float] | None, float | None, str | None, str | None]
_Link: TypeAlias = tuple[int, _Id, tuple[float, float, float, float], _Target]
_Place: TypeAlias = tuple[int, tuple[float, float] | None, float | None]

def link_list(document: _Document, number: int, generation: int, /) -> list[_Link] | None: ...
def link_read(document: _Document, number: int, generation: int, index: int, annotation: _Id, /) -> _Link | None: ...
def link_add(
    document: _Document, number: int, generation: int, area: tuple[float, float, float, float], target: _Target, /
) -> _Id | None: ...
def link_edit(
    document: _Document,
    number: int,
    generation: int,
    index: int,
    annotation: _Id,
    area: tuple[float, float, float, float] | None,
    target: _Target | None,
    /,
) -> _Id | None: ...
def named_destinations(document: _Document, /) -> list[tuple[str, _Place | None]]: ...

_Rgb: TypeAlias = tuple[float, float, float]
_OutlineItem: TypeAlias = tuple[int, str, _Target, _Rgb | None, int, int, bool]
_OutlineEntry: TypeAlias = tuple[_Id, int, str, _Target, _Rgb | None, int, int]

_Widget: TypeAlias = tuple[int, _Id, _Id | None, tuple[float, float, float, float], int, list[str], str | None]
_WidgetStyle: TypeAlias = tuple[
    tuple[list[float], list[float], str | None, int],
    tuple[float, str, list[float]] | None,
    tuple[str, float, tuple[float, float, float], str | None] | None,
]

def form_fields(document: _Document, /) -> list[tuple[str, _Id]]: ...
def form_field(document: _Document, name: str, /) -> _Id | None: ...
def form_field_read(document: _Document, id: _Id, /) -> tuple[str, str, int, str | None]: ...  # noqa: A002
def form_field_fill(document: _Document, id: _Id, value: str | bool, draw: bool = True, /) -> None: ...  # noqa: A002
def form_field_draw_face(
    document: _Document,
    id: _Id,  # noqa: A002
    face: _Font,
    font: tuple[int, dict[int, str]] | None = None,
    /,
) -> list[tuple[int, str]]: ...
def form_field_choices(document: _Document, id: _Id, /) -> list[tuple[str, str]]: ...  # noqa: A002
def form_field_details(document: _Document, id: _Id, /) -> tuple[str | None, int | None, str | None]: ...  # noqa: A002
def form_field_edit(document: _Document, id: _Id, edit: dict[str, object], /) -> None: ...  # noqa: A002
def flatten(document: _Document, page: _Id | None, annotations: bool, widgets: bool, /) -> bool: ...
def form_field_remove(document: _Document, field: _Id, /) -> None: ...
def form_field_widgets(document: _Document, id: _Id, /) -> list[tuple[_Id, _Id, int]]: ...  # noqa: A002
def form_repair_radio_groups(document: _Document, /) -> int: ...
def form_set_need_appearances(document: _Document, value: bool, /) -> None: ...
def form_walk_counts(document: _Document, /) -> tuple[int, int]: ...
def widget_add(
    document: _Document, number: int, generation: int, spec: dict[str, object], /
) -> tuple[_Id, int] | None: ...
def widget_edit(
    document: _Document, number: int, generation: int, index: int, widget: _Id, edit: dict[str, object], /
) -> _Id | None: ...
def widget_list(document: _Document, number: int, generation: int, /) -> list[_Widget] | None: ...
def widget_read(document: _Document, number: int, generation: int, index: int, widget: _Id, /) -> _Widget | None: ...
def widget_remove(document: _Document, number: int, generation: int, handles: list[tuple[int, _Id]], /) -> bool: ...
def widget_style(
    document: _Document, number: int, generation: int, index: int, widget: _Id, /
) -> _WidgetStyle | None: ...
def outline_children(document: _Document, parent: _Id | None = None, /) -> list[_Id]: ...
def outline_item(document: _Document, id: _Id, /) -> _OutlineItem: ...  # noqa: A002
def outline_entries(document: _Document, /) -> list[_OutlineEntry]: ...
def outline_walk_counts(document: _Document, /) -> tuple[int, int]: ...
def outline_write(document: _Document, specs: list[tuple[int, str, _Target, _Rgb | None, int, bool]], /) -> None: ...
def outline_set_title(document: _Document, id: _Id, title: str, /) -> None: ...  # noqa: A002
def outline_set_target(document: _Document, id: _Id, target: _Target, /) -> None: ...  # noqa: A002
def outline_set_style(
    document: _Document,
    id: _Id,  # noqa: A002
    color: _Rgb | None,
    flags: int | None = None,
    flag: tuple[int, bool] | None = None,
    /,
) -> None: ...
def outline_set_open(document: _Document, id: _Id, open: bool, /) -> None: ...  # noqa: A002
def import_pages(
    document: _Document, source: _Document, pages: list[tuple[int, int]], at: int, /
) -> tuple[int, int, int, bool] | None: ...
def import_pages_with_source(
    document: _Document, source: _Document, pages: list[tuple[int, int]], at: int, /
) -> tuple[tuple[int, int, int, bool], _Document] | None: ...
def new_page(document: _Document, at: int, width: float, height: float, /) -> tuple[int, int]: ...

_Root: TypeAlias = tuple[int, int] | None
_Step: TypeAlias = int | bytes

@final
class _CatalogIndex:
    def __len__(self) -> int: ...
    def keys(self) -> list[str]: ...
    def find(self, name: bytes, /) -> int | None: ...
    def file(self, at: int, /) -> tuple[bytes, str, tuple[int, int], list[bytes | int], int]: ...
    def page(self, at: int, /) -> tuple[int, int]: ...
    def page_entry(self, at: int, /) -> tuple[bytes, str, tuple[int, int]]: ...

def catalog_index(document: _Document, /, *, named_pages: bool) -> _CatalogIndex: ...
def catalog_index_computations(document: _Document, /) -> int: ...
def attachment_reader(document: _Document, /) -> _Document: ...
def object_entry_identity(
    document: _Document, root: _Root, path: list[_Step], index: int, /
) -> int | tuple[int, int]: ...
def object_lookup(document: _Document, number: int, /) -> tuple[int, object] | None: ...
def object_numbers(document: _Document, /) -> list[int]: ...
def object_get(
    document: _Document, root: _Root, path: list[_Step], step: _Step, /, *, direct_only: bool = False
) -> object: ...
def object_contains_key(document: _Document, root: _Root, path: list[_Step], key: bytes, /) -> bool: ...
def object_keys(document: _Document, root: _Root, path: list[_Step], /) -> list[bytes]: ...
def object_len(document: _Document, root: _Root, path: list[_Step], /) -> int: ...
def object_set(document: _Document, root: _Root, path: list[_Step], step: _Step, value: object, /) -> None: ...
def object_delete(document: _Document, root: _Root, path: list[_Step], step: _Step, /) -> None: ...
def object_free_nominated(document: _Document, candidates: list[int], /) -> list[int]: ...
def object_free_unreferenced(document: _Document, candidates: list[int], /) -> list[int]: ...
def object_insert(document: _Document, root: _Root, path: list[_Step], index: int, value: object, /) -> None: ...
def object_replace(document: _Document, number: int, value: object, /) -> None: ...
def object_add(document: _Document, value: object, /) -> tuple[int, int]: ...
def object_reference_xobjects(document: _Document, root: tuple[int, int], page: bool, /) -> list[bytes]: ...
def object_add_stream(document: _Document, dictionary: object, data: bytes, options: object, /) -> tuple[int, int]: ...
def parent_tree_append(document: _Document, owners: object, /) -> int: ...

_LabelRow: TypeAlias = tuple[int, str | None, str, int]

def page_label_ranges(document: _Document, /) -> list[_LabelRow]: ...
def page_label_at(document: _Document, number: int, generation: int, /) -> tuple[int, _LabelRow | None] | None: ...
def page_label_intervals(document: _Document, /) -> tuple[int, list[_LabelRow]]: ...
def page_label_walk_count(document: _Document, /) -> int: ...
def page_labels_write(document: _Document, entries: list[tuple[int, object]], /) -> None: ...
def embedded_files_insert(
    document: _Document, key: bytes, value: object, fallback: list[tuple[bytes, object]], /
) -> None: ...
def embedded_files_remove(
    document: _Document,
    keys: list[bytes],
    fallback: list[tuple[bytes, object]],
    candidates: list[int],
    /,
) -> None: ...
def name_tree_validate(
    document: _Document, root: _Root, path: list[_Step], /, *, named_resources: bool = False
) -> None: ...
def name_tree_keys(
    document: _Document, root: _Root, path: list[_Step], /, *, named_resources: bool = False
) -> list[bytes]: ...
def name_tree_len(document: _Document, root: _Root, path: list[_Step], /, *, named_resources: bool = False) -> int: ...
def name_tree_get(
    document: _Document,
    root: _Root,
    path: list[_Step],
    key: bytes,
    /,
    *,
    validate: bool = True,
    named_resources: bool = False,
) -> tuple[_Root, list[_Step], Any] | None: ...
def name_tree_entries(
    document: _Document, root: _Root, path: list[_Step], /, *, named_resources: bool = False
) -> list[tuple[bytes, _Root, list[_Step], Any]]: ...
def name_tree_insert(
    document: _Document,
    root: _Root,
    path: list[_Step],
    key: bytes,
    value: object,
    /,
    *,
    named_resources: bool = False,
) -> tuple[int, int]: ...
def name_tree_remove(
    document: _Document,
    root: _Root,
    path: list[_Step],
    key: bytes,
    /,
    *,
    named_resources: bool = False,
) -> tuple[int, int] | None: ...
def number_tree_validate(document: _Document, root: _Root, path: list[_Step], /) -> None: ...
def number_tree_keys(document: _Document, root: _Root, path: list[_Step], /) -> list[int]: ...
def number_tree_len(document: _Document, root: _Root, path: list[_Step], /) -> int: ...
def number_tree_get(
    document: _Document, root: _Root, path: list[_Step], key: int, /, *, validate: bool = True
) -> tuple[_Root, list[_Step], Any] | None: ...
def number_tree_entries(
    document: _Document, root: _Root, path: list[_Step], /
) -> list[tuple[int, _Root, list[_Step], Any]]: ...
def number_tree_insert(
    document: _Document, root: _Root, path: list[_Step], key: int, value: object, /
) -> tuple[int, int]: ...
def number_tree_remove(document: _Document, root: _Root, path: list[_Step], key: int, /) -> tuple[int, int] | None: ...
def catalog_name_tree_insert(document: _Document, kind: str, key: bytes, value: object, allow_new: bool, /) -> None: ...
def catalog_name_tree_remove(document: _Document, kind: str, key: bytes, /) -> None: ...
def stream_read(document: _Document, root: tuple[int, int], decode: bool, max_size: int | None, /) -> bytes: ...
def stream_write(document: _Document, root: tuple[int, int], data: bytes, options: object, /) -> None: ...
def decode_text_string(data: bytes, /) -> str: ...

class _ParsedOperations:
    def __len__(self) -> int: ...
    def row(self, index: int, /) -> tuple[Any, ...]: ...
    def tail(self) -> bytes: ...
    def serialize(
        self, selection: tuple[int, int, int], include_tail: bool, max_size: int | None, document: _Document | None, /
    ) -> bytes: ...

def parse_operations(
    data: bytes, max_operations: int | None, max_size: int | None, document: _Document | None = None, /
) -> _ParsedOperations: ...
def serialize_operations(
    items: list[Any], tail: bytes, max_size: int | None, document: _Document | None = None, /
) -> bytes: ...
def decode_inline_image(
    filters: Sequence[bytes],
    data: bytes,
    max_flate_bytes: int | None = None,
    document: _Document | None = None,
) -> bytes | None: ...
def page_operations(document: _Document, number: int, generation: int, /) -> _ParsedOperations | None: ...
def page_uses_transparency(document: _Document, number: int, generation: int, /) -> bool | None: ...
def clean_page(
    document: _Document, number: int, generation: int, annotations: bool, max_appearances: int, /
) -> bool: ...
def clean_document(document: _Document, annotations: bool, max_appearances: int, /) -> dict[int, list[int]]: ...
def sanitize_document(
    document: _Document,
    javascript: bool,
    actions: bool,
    attachments: bool,
    metadata: bool,
    comments: bool,
    hidden_text: bool,
    max_forms: int,
    /,
) -> dict[str, int]: ...
def page_content(
    document: _Document | _PageSnapshot,
    number: int,
    generation: int,
    kinds: tuple[bool, bool, bool],
    annotations: bool,
    clip: tuple[float, float, float, float] | None,
    max_elements: int | None,
    /,
) -> tuple[list[Any], list[Any], list[Any], list[Any], list[Any], list[Any], PathColumns]: ...
def page_paths(
    document: _Document,
    number: int,
    generation: int,
    annotations: bool,
    clip: tuple[float, float, float, float] | None,
    max_elements: int | None,
    /,
) -> PathColumns: ...
def cluster_path_boxes(
    boxes: list[tuple[float, float, float, float, bool, bool, float]],
    x_tolerance: float,
    y_tolerance: float,
    exclude_background: bool,
    max_clusters: int | None,
    /,
) -> list[tuple[tuple[float, float, float, float], list[int]]]: ...

_Box: TypeAlias = tuple[float, float, float, float]
_CoreTable: TypeAlias = tuple[
    _Box,
    int,
    int,
    list[tuple[_Box, str] | None],
    list[int],
    tuple[float, float | None, float | None, float | None],
    int,
]
_TableOptions: TypeAlias = tuple[bool, _Box | None, list[float], list[float], float, float, float, int, int]
_TextOptions: TypeAlias = tuple[
    tuple[float, float, float, float] | None, bool, int, bool, bool, bool, bool, bool, bool, int
]

def page_text(
    document: _Document,
    number: int,
    generation: int,
    options: _TextOptions,
    max_glyphs: int | None,
    max_size: int | None,
    /,
) -> tuple[str, int]: ...
def document_text(
    document: _Document,
    pages: list[int] | None,
    options: _TextOptions,
    max_glyphs: int | None,
    max_size: int | None,
    /,
) -> tuple[str, int]: ...
def page_result_counts(document: _Document, /) -> tuple[int, int]: ...
def preflight_counts(document: _Document, /) -> tuple[int, int]: ...
def page_layout(
    document: _Document | _PageSnapshot,
    number: int,
    generation: int,
    options: _TextOptions,
    chars: bool,
    max_glyphs: int | None,
    max_size: int | None,
    record_chars: bool = False,
    /,
) -> tuple[float, float, list[Any], int, CharColumns | None]: ...
def page_words(
    document: _Document | _PageSnapshot,
    number: int,
    generation: int,
    options: _TextOptions,
    max_glyphs: int | None,
    max_size: int | None,
    /,
) -> tuple[list[Any], int]: ...
def page_chars(
    document: _Document,
    number: int,
    generation: int,
    options: _TextOptions,
    max_glyphs: int | None,
    max_size: int | None,
    /,
) -> tuple[CharColumns, int]: ...
def page_search(
    document: _Document,
    number: int,
    generation: int,
    needle: str,
    quads: bool,
    options: _TextOptions,
    max_hits: int | None,
    max_glyphs: int | None,
    max_size: int | None,
    /,
) -> tuple[list[Any], int]: ...
def page_selection(
    document: _Document,
    number: int,
    generation: int,
    start: tuple[float, float],
    end: tuple[float, float],
    options: _TextOptions,
    max_glyphs: int | None,
    max_size: int | None,
    /,
) -> tuple[str, int]: ...
def page_tables(
    document: _Document | _PageSnapshot,
    number: int,
    generation: int,
    options: _TableOptions,
    max_glyphs: int | None,
    max_size: int | None,
    /,
) -> tuple[list[_CoreTable], int]: ...
def begin_transaction(document: _Document, name: str, /) -> None: ...
def begin_canvas(document: _Document, /) -> _OperationBudget: ...

_ReadResult = TypeVar("_ReadResult")

def read_operation(document: _Document, callback: Callable[[_OperationBudget], _ReadResult], /) -> _ReadResult: ...
def begin_operation(document: _Document, name: str, /) -> _OperationBudget: ...
def abort_canvas(document: _Document, operation: _OperationBudget, /) -> None: ...
def end_transaction(document: _Document, commit: bool, /) -> None: ...
def changes(
    document: _Document, incremental: bool, /
) -> tuple[
    list[tuple[str, int, str, list[int]]],
    list[tuple[str, int, str, list[int]]],
    list[tuple[str, int, str, str, int, str | None, bool | None, str]],
]: ...
def document_revisions(document: _Document, /) -> list[tuple[int | None, list[int], list[int], list[int]]]: ...
def open_revision(document: _Document, index: int, limits: object, /) -> _Document: ...
def structural_check(
    document: _Document, /
) -> tuple[
    list[
        tuple[int | None, str, str, str, Literal["type", "required", "version", "indirect", "value", "invariant"], str]
    ],
    bool,
    int,
    int,
    str,
]: ...
def archival_colour(document: _Document, claim: str, /) -> tuple[str | None, bool]: ...
def icc_problem(document: _Document, root: tuple[int, int], /) -> tuple[str, str] | None: ...
def xmp_profiles(
    document: _Document, packet: bytes, /
) -> tuple[str | None, str | None, str | None, str | None, str | None]: ...
def history_state(document: _Document, /) -> tuple[list[str], int, int | None, int]: ...
def history_undo(document: _Document, /) -> None: ...
def history_redo(document: _Document, /) -> None: ...
def set_history_limit(document: _Document, limit: int | None, /) -> None: ...
def history_save(document: _Document, /) -> bytes: ...
def history_restore(document: _Document, data: bytes, /) -> None: ...
def history_clear(document: _Document, /) -> None: ...

# One type of a key: kind, linked object types, default, possible values.
_SchemaType: TypeAlias = tuple[str, list[str], str | None, list[str]]
# One key: name, inheritable, required (TRUE, FALSE, or a predicate), types.
_SchemaKey: TypeAlias = tuple[str, bool, str, list[_SchemaType]]

def schema_created(document: _Document, root: tuple[int, int], descriptor: str, /) -> None: ...
def schema_change(document: _Document, root: tuple[int, int], descriptor: str, value: object | None, /) -> None: ...
def schema_entry(
    document: _Document, root: _Root, path: list[_Step], step: _Step, descriptor: str, key: str, /
) -> tuple[str, str | None, str | None, object, tuple[int, int] | None, str | None]: ...
def schema_leaf(
    document: _Document, root: _Root, path: list[_Step], descriptor: str, key: str, needle: bytes | int, /
) -> tuple[str | None, object, _Root, bool, int] | None: ...
def schema_names() -> list[str]: ...
def schema_object(name: str, /) -> list[_SchemaKey] | None: ...
def decrypt_legacy_cms(key: bytes, ciphertext: bytes, rc2_parameters: tuple[int, bytes] | None = None) -> bytes: ...
def verify_integrity(
    document: _Document, /
) -> tuple[Literal["absent", "locked", "valid", "invalid"], Literal["standalone", "attached"] | None, str | None]: ...
def security_state(document: _Document, /) -> tuple[bool, bool, str | None, int | None, str | None]: ...
def unlock(
    document: _Document,
    password: bytes | None = None,
    recipient: Callable[[bytes], bytes | None] | None = None,
) -> str: ...
def _copy_windows_dacl(source: PathLike[str] | str, destination: PathLike[str] | str, /) -> None: ...
def _stale_appearances(document: _Document, /) -> list[int]: ...
