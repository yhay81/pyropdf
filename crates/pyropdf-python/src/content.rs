//! Content streams as operations for `python/pyropdf/_operations.py`: a
//! page's content as hayro reads it, and any decoded content, each operation
//! with its bytes (DESIGN.md sections 6 and 14).
//!
//! An operation crosses the boundary as `("o", operator, operands, bytes)`,
//! and an inline image as `("i", entries, data, bytes)`, followed by the
//! bytes after the last operation. Operands are plain values, not handles:
//! `None`, `bool`, `int`, `("f", value, lexeme)` for a real, `("n", bytes)`
//! for a name, `("s", bytes)` for a string, `("a", items)` for an array, and
//! `("d", entries)` for a dictionary, whose entries are `(key, value)`.

use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyList, PyTuple};
use pyo3::{IntoPyObjectExt, intern};
use pyropdf_engine::content::{
    ContentItem, Operations, PageContent, serialize_operations as encode_operations,
};
use pyropdf_store::LimitExceeded;
use pyropdf_store::budget::{Budget, BudgetVec, LimitCode, StreamKind};
use pyropdf_store::memo::Reads;
use pyropdf_store::value::{Array, Bytes, Dict, Name, PdfString, Real, Reference, Value};

use crate::document::_Document;
use crate::errors::{MalformedPdfError, limit_error, store_error};
use crate::objects::input_bytes;

/// The nesting of arrays and dictionaries that the store converts in
/// content, which bounds the conversion of an operand.
const MAX_OPERAND_DEPTH: usize = pyropdf_store::value::MAX_NESTING;

/// The operations of content in the tagged form, and its tail.
type Content<'py> = (Vec<Bound<'py, PyAny>>, Bound<'py, PyBytes>);

/// Tokenizes decoded content with the GIL released. `max_size` bounds the
/// content with `content_input_size`, and `max_operations` the operations
/// with `content_operation_count`; `None` lifts either. When `document` is
/// passed, the parse also obeys the document's budget (`max_memory_size`,
/// `max_duration`, `cancellation`, and any active operation).
#[pyfunction]
#[pyo3(signature = (data, max_operations, max_size, document = None))]
pub fn parse_operations<'py>(
    py: Python<'py>,
    data: &[u8],
    max_operations: Option<u64>,
    max_size: Option<u64>,
    document: Option<&_Document>,
) -> PyResult<Content<'py>> {
    crate::errors::boundary(|| {
        let budget = match document {
            Some(document) => {
                document.document()?;
                document.call_budget(&[
                    (LimitCode::ContentOperationCount, max_operations),
                    (LimitCode::ContentInputSize, max_size),
                ])?
            }
            None => Budget::default()
                .with_limit(LimitCode::ContentOperationCount, max_operations)
                .with_limit(LimitCode::ContentInputSize, max_size)
                .share(),
        };
        budget
            .check(
                LimitCode::ContentInputSize,
                u64::try_from(data.len()).unwrap_or(u64::MAX),
            )
            .map_err(|e| limit_error(&e))?;
        let mut copy = BudgetVec::new(&budget);
        copy.try_reserve_exact(data.len())
            .map_err(|e| limit_error(&e))?;
        copy.try_extend_from_slice(data)
            .map_err(|e| limit_error(&e))?;
        let data = Bytes::new(copy.into_vec());
        let operations = py
            .detach(|| Operations::parse(data, &budget))
            .map_err(|e| store_error(&e))?;
        tagged(py, &operations, &budget)
    })?
}

/// Returns the operations of the content of the page whose object is
/// `number` and `generation`, as hayro reads them, or `None` when the page
/// tree no longer lists it.
#[pyfunction]
pub fn page_operations<'py>(
    py: Python<'py>,
    document: &_Document,
    number: u32,
    generation: u16,
) -> PyResult<Option<Content<'py>>> {
    crate::errors::boundary(|| {
        let (version, index, budget) = crate::pages::index(document)?;
        let Some(at) = index.index_of(Reference::new(number, generation)) else {
            return Ok(None);
        };
        let page = &index.pages()[at];
        let content = py
            .detach(|| PageContent::read(&mut Reads::new(&version, &budget), page))
            .map_err(|e| store_error(&e))?;
        tagged(py, content.operations(), &budget).map(Some)
    })?
}

/// Decodes inline image `data` through `filters` (`AHx`/`ASCIIHexDecode`,
/// `A85`/`ASCII85Decode`, `Fl`/`FlateDecode`) under `document`'s decode budget
/// (or default limits when `document` is `None`). Returns `None` when a filter
/// is unsupported or the encoded stream is malformed.
#[pyfunction]
#[pyo3(signature = (filters, data, max_flate_bytes = None, document = None))]
pub fn decode_inline_image<'py>(
    py: Python<'py>,
    filters: Vec<Vec<u8>>,
    data: &[u8],
    max_flate_bytes: Option<usize>,
    document: Option<&_Document>,
) -> PyResult<Option<Bound<'py, PyBytes>>> {
    crate::errors::boundary(|| {
        let budget = match document {
            Some(document) => {
                document.document()?;
                document.call_budget(&[])?
            }
            None => Budget::default().share(),
        };
        let mut names = BudgetVec::new(&budget);
        names
            .try_reserve_exact(filters.len())
            .map_err(|e| limit_error(&e))?;
        for filter in &filters {
            names
                .try_push(filter.as_slice())
                .map_err(|e| limit_error(&e))?;
        }
        let decoded = py
            .detach(|| {
                pyropdf_store::value::decode_inline_filters(
                    names.as_slice(),
                    data,
                    max_flate_bytes,
                    &budget,
                )
            })
            .map_err(|e| store_error(&e))?;
        Ok(decoded.map(|bytes| PyBytes::new(py, &bytes)))
    })?
}

/// Parse a referenced content stream in the calling document's read operation.
#[pyfunction]
pub fn stream_operations<'py>(
    py: Python<'py>,
    document: &_Document,
    number: u32,
    generation: u16,
) -> PyResult<Option<Content<'py>>> {
    crate::errors::boundary(|| {
        let version = document.reading()?;
        let budget = document.budget();
        let operations = py
            .detach(|| -> pyropdf_store::Result<_> {
                let Some(object) = version.get(number, &budget)? else {
                    return Ok(None);
                };
                let Value::Stream(stream) = object.value().as_ref() else {
                    return Ok(None);
                };
                if object.generation() != generation {
                    return Ok(None);
                }
                let data = stream.decoded_as(StreamKind::PageContent, &budget)?;
                Operations::parse(Bytes::new(data), &budget).map(Some)
            })
            .map_err(|e| store_error(&e))?;
        operations
            .as_ref()
            .map(|ops| tagged(py, ops, &budget))
            .transpose()
    })?
}

/// Returns the operations in the tagged form.
#[expect(
    clippy::disallowed_methods,
    reason = "one item per budgeted content operation, and one operand per value parsed under that budget"
)]
fn tagged<'py>(
    py: Python<'py>,
    operations: &Operations,
    budget: &Budget,
) -> PyResult<Content<'py>> {
    budget.poll().map_err(|e| limit_error(&e))?;
    let mut items = Vec::new();
    items.try_reserve_exact(operations.len()).map_err(|error| {
        MalformedPdfError::new_err(format!("cannot hold the content's operations: {error}"))
    })?;
    for (index, operation) in operations.operations().iter().enumerate() {
        if index.is_multiple_of(1024) {
            budget.poll().map_err(|e| limit_error(&e))?;
        }
        let bytes = PyBytes::new(py, operations.bytes(operation));
        let item = match (
            operations.image_data(operation),
            operations.operands(operation),
        ) {
            (Some(data), [Value::Dict(dict)]) => (
                intern!(py, "i"),
                entries(py, dict, 1)?,
                PyBytes::new(py, data),
                bytes,
            )
                .into_bound_py_any(py)?,
            (Some(_), _) => {
                return Err(MalformedPdfError::new_err(
                    "an inline image is read without its dictionary",
                ));
            }
            (None, operands) => {
                let operands = operands
                    .iter()
                    .map(|value| operand(py, value, 0))
                    .collect::<PyResult<Vec<_>>>()?;
                (
                    intern!(py, "o"),
                    PyBytes::new(py, operations.operator(operation)),
                    operands,
                    bytes,
                )
                    .into_bound_py_any(py)?
            }
        };
        items.push(item);
    }
    Ok((items, PyBytes::new(py, operations.tail())))
}

/// Returns an operand in the tagged form; `depth` counts the arrays and
/// dictionaries around it.
#[expect(
    clippy::disallowed_methods,
    reason = "one item per parsed array element; content input and parsing are budgeted and nesting is checked"
)]
fn operand<'py>(py: Python<'py>, value: &Value, depth: usize) -> PyResult<Bound<'py, PyAny>> {
    match value {
        // hayro-syntax reads no reference in content, and a stream only as
        // an inline image, which `tagged` reads.
        Value::Null | Value::Reference(_) => Ok(py.None().into_bound(py)),
        Value::Boolean(value) => value.into_bound_py_any(py),
        Value::Integer(value) => value.into_bound_py_any(py),
        Value::Real(real) => (
            intern!(py, "f"),
            real.value(),
            real.lexeme().map(|lexeme| PyBytes::new(py, lexeme)),
        )
            .into_bound_py_any(py),
        Value::Name(name) => {
            (intern!(py, "n"), PyBytes::new(py, name.as_bytes())).into_bound_py_any(py)
        }
        Value::String(string) => {
            (intern!(py, "s"), PyBytes::new(py, string.as_bytes())).into_bound_py_any(py)
        }
        Value::Array(array) => {
            check_depth(depth + 1)?;
            let items = array
                .iter()
                .map(|item| operand(py, item, depth + 1))
                .collect::<PyResult<Vec<_>>>()?;
            (intern!(py, "a"), items).into_bound_py_any(py)
        }
        Value::Dict(dict) => {
            (intern!(py, "d"), entries(py, dict, depth + 1)?).into_bound_py_any(py)
        }
        Value::Stream(stream) => {
            (intern!(py, "d"), entries(py, stream.dict(), depth + 1)?).into_bound_py_any(py)
        }
    }
}

/// Returns the entries of a dictionary at `depth` as `(key, value)` pairs.
#[expect(
    clippy::disallowed_methods,
    reason = "one pair per parsed dictionary entry; content input and parsing are budgeted and nesting is checked"
)]
fn entries<'py>(
    py: Python<'py>,
    dict: &Dict,
    depth: usize,
) -> PyResult<Vec<(Bound<'py, PyBytes>, Bound<'py, PyAny>)>> {
    check_depth(depth)?;
    dict.iter()
        .map(|(key, value)| Ok((PyBytes::new(py, key.as_bytes()), operand(py, value, depth)?)))
        .collect()
}

/// Refuses an array or a dictionary deeper than hayro-syntax reads.
fn check_depth(depth: usize) -> PyResult<()> {
    if depth > MAX_OPERAND_DEPTH {
        return Err(MalformedPdfError::new_err(format!(
            "an operand nests arrays and dictionaries deeper than {MAX_OPERAND_DEPTH} levels"
        )));
    }
    Ok(())
}

enum OwnedItem {
    Raw {
        bytes: Vec<u8>,
        is_inline_image: bool,
    },
    Operation {
        operator: Vec<u8>,
        operands: Vec<Value>,
    },
    InlineImage {
        dict: Dict,
        data: Vec<u8>,
    },
}

impl OwnedItem {
    fn as_ref(&self) -> ContentItem<'_> {
        match self {
            Self::Raw {
                bytes,
                is_inline_image,
            } => ContentItem::Raw {
                bytes,
                is_inline_image: *is_inline_image,
            },
            Self::Operation { operator, operands } => ContentItem::Operation { operator, operands },
            Self::InlineImage { dict, data } => ContentItem::InlineImage { dict, data },
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "each dictionary entry charges enough for its amortized backing capacity before insertion; arrays and bytes use BudgetVec"
)]
fn operand_value(value: &Bound<'_, PyAny>, depth: usize, budget: &Budget) -> PyResult<Value> {
    budget.poll().map_err(|error| limit_error(&error))?;
    if value.is_none() {
        return Ok(Value::Null);
    }
    if let Ok(value) = value.cast::<PyBool>() {
        return Ok(Value::Boolean(value.is_true()));
    }
    let Ok(tuple) = value.cast::<PyTuple>() else {
        return Ok(Value::Integer(value.extract()?));
    };
    let tag: String = tuple.get_item(0)?.extract()?;
    let item = |at: usize| tuple.get_item(at);
    match tag.as_str() {
        "f" => {
            let number: f64 = item(1)?.extract()?;
            let lexeme: Option<Bound<'_, PyBytes>> = item(2)?.extract()?;
            match lexeme {
                Some(lexeme) => Real::from_lexeme(Bytes::from(input_bytes(&lexeme, budget)?))
                    .map(Value::Real)
                    .ok_or_else(|| PyValueError::new_err("a real's lexeme is not a PDF real")),
                None if number.is_finite() => Ok(Value::from(number)),
                None => Err(PyValueError::new_err("a real must be finite")),
            }
        }
        "n" => Ok(Value::Name(Name::new(input_bytes(
            item(1)?.cast::<PyBytes>()?,
            budget,
        )?))),
        "s" => Ok(Value::String(PdfString::literal(input_bytes(
            item(1)?.cast::<PyBytes>()?,
            budget,
        )?))),
        "a" | "d" if depth >= MAX_OPERAND_DEPTH => Err(limit_error(&LimitExceeded::over(
            LimitCode::ObjectValueDepth,
            MAX_OPERAND_DEPTH as u64,
            depth as u64 + 1,
        ))),
        "a" => {
            let items = item(1)?;
            let items = items.cast::<PyList>()?;
            let mut array = BudgetVec::new(budget);
            array
                .try_reserve_exact(items.len())
                .map_err(|error| limit_error(&error))?;
            for element in items.iter() {
                array
                    .try_push(operand_value(&element, depth + 1, budget)?)
                    .map_err(|error| limit_error(&error))?;
            }
            Ok(Value::Array(Array::from(array.into_vec())))
        }
        "d" => {
            let entries = item(1)?;
            let entries = entries.cast::<PyList>()?;
            let mut dict = Dict::new();
            for entry in entries.iter() {
                let (key, element): (Bound<'_, PyBytes>, Bound<'_, PyAny>) = entry.extract()?;
                budget
                    .charge(
                        LimitCode::MemorySize,
                        (4 * size_of::<(Name, Value)>()) as u64,
                    )
                    .map_err(|error| limit_error(&error))?;
                dict.insert(
                    Name::new(input_bytes(&key, budget)?),
                    operand_value(&element, depth + 1, budget)?,
                );
            }
            Ok(Value::Dict(dict))
        }
        _ => Err(PyTypeError::new_err(format!("unknown operand tag {tag:?}"))),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "each dictionary entry charges enough for its amortized backing capacity before insertion; bytes use BudgetVec"
)]
fn dict_entries(entries: &Bound<'_, PyList>, budget: &Budget) -> PyResult<Dict> {
    let mut dict = Dict::new();
    for entry in entries.iter() {
        let (key, element): (Bound<'_, PyBytes>, Bound<'_, PyAny>) = entry.extract()?;
        budget
            .charge(
                LimitCode::MemorySize,
                (4 * size_of::<(Name, Value)>()) as u64,
            )
            .map_err(|error| limit_error(&error))?;
        dict.insert(
            Name::new(input_bytes(&key, budget)?),
            operand_value(&element, 1, budget)?,
        );
    }
    Ok(dict)
}

/// Serializes tagged operations and inline images into content-stream bytes
/// with F6 output-size accounting (`content_input_size`) and the GIL released.
#[pyfunction]
#[pyo3(signature = (items, tail, max_size, document = None))]
pub fn serialize_operations<'py>(
    py: Python<'py>,
    items: &Bound<'py, PyList>,
    tail: &Bound<'py, PyBytes>,
    max_size: Option<u64>,
    document: Option<&_Document>,
) -> PyResult<Bound<'py, PyBytes>> {
    crate::errors::boundary(|| {
        let budget = match document {
            Some(document) => {
                document.document()?;
                document.call_budget(&[(LimitCode::ContentInputSize, max_size)])?
            }
            None => Budget::default()
                .with_limit(LimitCode::ContentInputSize, max_size)
                .share(),
        };
        budget
            .check(
                LimitCode::ContentInputSize,
                u64::try_from(tail.as_bytes().len()).unwrap_or(u64::MAX),
            )
            .map_err(|e| limit_error(&e))?;
        let tail_bytes = input_bytes(tail, &budget)?;

        let mut owned = BudgetVec::new(&budget);
        owned
            .try_reserve_exact(items.len())
            .map_err(|e| limit_error(&e))?;

        let mut running_min_size = tail_bytes.len();
        for (idx, item) in items.iter().enumerate() {
            if idx.is_multiple_of(1024) {
                budget.poll().map_err(|e| limit_error(&e))?;
            }
            let tuple = item.cast::<PyTuple>()?;
            let tag: String = tuple.get_item(0)?.extract()?;
            let entry = match tag.as_str() {
                "r" => {
                    let raw: Bound<'_, PyBytes> = tuple.get_item(1)?.extract()?;
                    let is_inline_image: bool = tuple.get_item(2)?.extract()?;
                    running_min_size = running_min_size.saturating_add(raw.as_bytes().len());
                    budget
                        .check(
                            LimitCode::ContentInputSize,
                            u64::try_from(running_min_size).unwrap_or(u64::MAX),
                        )
                        .map_err(|e| limit_error(&e))?;
                    OwnedItem::Raw {
                        bytes: input_bytes(&raw, &budget)?,
                        is_inline_image,
                    }
                }
                "o" => {
                    let op: Bound<'_, PyBytes> = tuple.get_item(1)?.extract()?;
                    let args_any = tuple.get_item(2)?;
                    let args = args_any.cast::<PyList>()?;
                    running_min_size = running_min_size.saturating_add(op.as_bytes().len());
                    budget
                        .check(
                            LimitCode::ContentInputSize,
                            u64::try_from(running_min_size).unwrap_or(u64::MAX),
                        )
                        .map_err(|e| limit_error(&e))?;
                    let mut operands = BudgetVec::new(&budget);
                    operands
                        .try_reserve_exact(args.len())
                        .map_err(|e| limit_error(&e))?;
                    for arg in args.iter() {
                        operands
                            .try_push(operand_value(&arg, 0, &budget)?)
                            .map_err(|e| limit_error(&e))?;
                    }
                    OwnedItem::Operation {
                        operator: input_bytes(&op, &budget)?,
                        operands: operands.into_vec(),
                    }
                }
                "i" => {
                    let dict_any = tuple.get_item(1)?;
                    let dict_list = dict_any.cast::<PyList>()?;
                    let data: Bound<'_, PyBytes> = tuple.get_item(2)?.extract()?;
                    running_min_size = running_min_size
                        .saturating_add(data.as_bytes().len())
                        .saturating_add(9);
                    budget
                        .check(
                            LimitCode::ContentInputSize,
                            u64::try_from(running_min_size).unwrap_or(u64::MAX),
                        )
                        .map_err(|e| limit_error(&e))?;
                    OwnedItem::InlineImage {
                        dict: dict_entries(dict_list, &budget)?,
                        data: input_bytes(&data, &budget)?,
                    }
                }
                _ => {
                    return Err(PyTypeError::new_err(format!(
                        "unknown operation tag {tag:?}"
                    )));
                }
            };
            owned.try_push(entry).map_err(|e| limit_error(&e))?;
        }

        let mut borrowed = BudgetVec::new(&budget);
        borrowed
            .try_reserve_exact(owned.len())
            .map_err(|e| limit_error(&e))?;
        for item in owned.iter() {
            borrowed
                .try_push(item.as_ref())
                .map_err(|e| limit_error(&e))?;
        }

        let bytes = py
            .detach(|| encode_operations(&borrowed, &tail_bytes, &budget))
            .map_err(|e| store_error(&e))?;
        Ok(PyBytes::new(py, &bytes))
    })?
}
