//! Convert a borrowed, memoized layout into the public span characters and
//! the small per-span metadata used by the Python layout builder.

use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyList, PyString, PyTuple};
use pyo3::{IntoPyObjectExt, ffi, intern};
use pyropdf_engine::extract::{BlockTuple, CharTuple};
use pyropdf_store::budget::Budget;

use crate::errors::limit_error;

struct CharFactory {
    char_type: Py<PyAny>,
    rect_type: Py<PyAny>,
    point_type: Py<PyAny>,
    new_object: Py<PyAny>,
    new_tuple: Py<PyAny>,
}

impl CharFactory {
    fn get(py: Python<'_>) -> PyResult<&'static Self> {
        static FACTORY: PyOnceLock<CharFactory> = PyOnceLock::new();
        FACTORY.get_or_try_init(py, || {
            let text = py.import("pyropdf._text")?;
            let geom = py.import("pyropdf._geometry")?;
            let builtins = py.import("builtins")?;
            let object = builtins.getattr("object")?;
            Ok(Self {
                char_type: text.getattr("Char")?.unbind(),
                rect_type: geom.getattr("Rect")?.unbind(),
                point_type: geom.getattr("Point")?.unbind(),
                new_object: object.getattr("__new__")?.unbind(),
                new_tuple: builtins.getattr("tuple")?.getattr("__new__")?.unbind(),
            })
        })
    }

    fn character<'py>(&self, py: Python<'py>, row: &CharTuple) -> PyResult<Bound<'py, PyAny>> {
        let (text, bbox, origin, synthetic, source) = row;
        // Match _text._rect and _point: use the validating constructors if
        // the sum is non-finite, including overflow from finite coordinates.
        let rect = if (bbox.0 + bbox.1 + bbox.2 + bbox.3).is_finite() {
            self.new_tuple
                .bind(py)
                .call1((self.rect_type.bind(py), *bbox))?
        } else {
            self.rect_type.bind(py).call1(*bbox)?
        };
        let point = if (origin.0 + origin.1).is_finite() {
            self.new_tuple
                .bind(py)
                .call1((self.point_type.bind(py), *origin))?
        } else {
            self.point_type.bind(py).call1(*origin)?
        };
        let record = self.new_object.bind(py).call1((self.char_type.bind(py),))?;
        set_char_field(&record, intern!(py, "text"), text)?;
        set_char_field(&record, intern!(py, "bbox"), rect)?;
        set_char_field(&record, intern!(py, "origin"), point)?;
        set_char_field(&record, intern!(py, "is_synthetic"), *synthetic)?;
        set_char_field(&record, intern!(py, "stream"), source.map(|s| s.0))?;
        set_char_field(&record, intern!(py, "operation"), source.map(|s| s.1))?;
        Ok(record)
    }
}

/// Initialize a frozen dataclass through object.__setattr__'s limited-API
/// implementation, without constructing a Python argument tuple for each field.
fn set_char_field<'py>(
    record: &Bound<'py, PyAny>,
    name: &Bound<'py, PyString>,
    value: impl IntoPyObject<'py>,
) -> PyResult<()> {
    let value = value.into_bound_py_any(record.py())?;
    // SAFETY: all three objects are live for this call and the record has not
    // been published. GenericSetAttr uses the public class's slot descriptor.
    if unsafe { ffi::PyObject_GenericSetAttr(record.as_ptr(), name.as_ptr(), value.as_ptr()) } < 0 {
        return Err(PyErr::fetch(record.py()));
    }
    Ok(())
}

/// A fallible item for PyTuple::new so each finished character goes straight
/// into its final slot. The iterator's exact size comes from a bounded span.
struct SpanChar<'a> {
    factory: &'a CharFactory,
    index: usize,
    row: &'a CharTuple,
    budget: &'a Budget,
}

impl<'py> IntoPyObject<'py> for SpanChar<'_> {
    type Target = PyAny;
    type Output = Bound<'py, PyAny>;
    type Error = PyErr;

    fn into_pyobject(self, py: Python<'py>) -> PyResult<Self::Output> {
        if self.index.is_multiple_of(256) {
            self.budget.poll().map_err(|e| limit_error(&e))?;
        }
        self.factory.character(py, self.row)
    }
}

pub(super) fn blocks<'py>(
    py: Python<'py>,
    blocks: &[BlockTuple],
    budget: &Budget,
) -> PyResult<Bound<'py, PyList>> {
    let result = PyList::empty(py);
    for (bbox, lines) in blocks {
        let line_list = PyList::empty(py);
        for (line_box, spans, words, direction, writing_mode, quad) in lines {
            let span_list = PyList::empty(py);
            for (span_box, (text, glyphs), size, origin, font, flags, style, corners) in spans {
                budget.poll().map_err(|e| limit_error(&e))?;
                let chars = if glyphs.is_empty() {
                    PyTuple::empty(py)
                } else {
                    let factory = CharFactory::get(py)?;
                    PyTuple::new(
                        py,
                        glyphs.iter().enumerate().map(|(index, row)| SpanChar {
                            factory,
                            index,
                            row,
                            budget,
                        }),
                    )?
                };
                span_list.append((
                    *span_box,
                    (text, chars),
                    *size,
                    *origin,
                    font,
                    *flags,
                    *style,
                    *corners,
                ))?;
            }
            line_list.append((
                *line_box,
                span_list,
                words.as_slice(),
                *direction,
                *writing_mode,
                *quad,
            ))?;
        }
        result.append((*bbox, line_list))?;
    }
    Ok(result)
}
