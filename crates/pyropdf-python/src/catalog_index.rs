//! The recording memo and the Python projections of the two tolerant catalog name trees.

use std::sync::Arc;

use pyo3::IntoPyObjectExt;
use pyo3::exceptions::PyIndexError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyList};
use pyropdf_store::budget::{LimitCode, SharedBudget};
use pyropdf_store::memo::Memo;
use pyropdf_store::tree::catalog_index::{
    CatalogIndex, CatalogReadError, CatalogRow, CatalogStep, CatalogTarget, CatalogTree,
};
use pyropdf_store::value::Reference;
use pyropdf_store::version::Version;

use crate::document::{_Document, text_string};
use crate::errors::{LimitError, limit_error, store_error};

pub(crate) type CatalogMemo = Arc<Memo<CatalogTree, CatalogIndex>>;

pub(crate) fn version_and_memo(document: &_Document) -> PyResult<(Arc<Version>, &CatalogMemo)> {
    let (version, parent) = document.reading_parent()?;
    Ok(match parent {
        Some(parent) => (parent, &document.catalog_trees),
        None if document.in_transaction() => (version, &document.draft_catalog_trees),
        None => (version, &document.catalog_trees),
    })
}

#[pyfunction]
#[pyo3(signature = (document, /, *, named_pages))]
pub fn catalog_index(
    py: Python<'_>,
    document: &_Document,
    named_pages: bool,
) -> PyResult<_CatalogIndex> {
    crate::errors::boundary(|| {
        let kind = if named_pages {
            CatalogTree::NamedPages
        } else {
            CatalogTree::Attachments
        };
        let budget = document.budget();
        budget.poll().map_err(|e| limit_error(&e))?;
        let (version, memo) = version_and_memo(document)?;
        let index = py
            .detach(|| {
                memo.get_or_compute(&kind, &version, &budget, |reads| {
                    CatalogIndex::build(reads, kind, text_string)
                })
            })
            .map_err(|e| match e {
                CatalogReadError::Store(error) => store_error(&error),
                CatalogReadError::Depth => LimitError::new_err((
                    "object_depth",
                    format!(
                        "the {} name tree exceeds the 32-level safety limit",
                        kind.key()
                    ),
                )),
                CatalogReadError::Entries => LimitError::new_err((
                    "object_count",
                    format!(
                        "the {} name tree exceeds the 4096-entry safety limit",
                        kind.key()
                    ),
                )),
            })?;
        index.check_budget(&budget).map_err(|e| store_error(&e))?;
        Ok(_CatalogIndex { index, budget })
    })?
}

/// Number of actual walks across both public collection indexes.
#[pyfunction]
pub fn catalog_index_computations(document: &_Document) -> PyResult<u64> {
    crate::errors::boundary(|| {
        document.catalog_trees.stats().computations
            + document.draft_catalog_trees.stats().computations
    })
}

#[pyclass(frozen, module = "pyropdf._core")]
pub struct _CatalogIndex {
    index: Arc<CatalogIndex>,
    budget: SharedBudget,
}

type Pair = (u32, u16);
type FileSlot<'py> = (
    Bound<'py, PyBytes>,
    &'py str,
    Pair,
    Bound<'py, PyList>,
    usize,
);

fn pair(reference: Reference) -> Pair {
    (reference.number(), reference.generation())
}

impl _CatalogIndex {
    fn row(&self, at: usize) -> PyResult<&CatalogRow> {
        self.index
            .rows()
            .get(at)
            .ok_or_else(|| PyIndexError::new_err("catalog index out of range"))
    }
}

#[pymethods]
impl _CatalogIndex {
    fn __len__(&self) -> PyResult<usize> {
        crate::errors::boundary(|| self.index.rows().len())
    }

    fn keys<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        crate::errors::boundary(|| {
            let result = PyList::empty(py);
            for row in self.index.rows() {
                self.budget
                    .charge(
                        LimitCode::MemorySize,
                        (row.name.len() + size_of::<usize>()) as u64,
                    )
                    .map_err(|e| limit_error(&e))?;
                result.append(&row.name)?;
            }
            Ok(result)
        })?
    }

    fn find(&self, name: &[u8]) -> PyResult<Option<usize>> {
        crate::errors::boundary(|| self.index.find(name))
    }

    fn file<'py>(&'py self, py: Python<'py>, at: usize) -> PyResult<FileSlot<'py>> {
        crate::errors::boundary(|| {
            let row = self.row(at)?;
            let CatalogTarget::File(location, slot) = &row.target else {
                return Err(PyIndexError::new_err("expected an attachment"));
            };
            let path = PyList::empty(py);
            for step in &location.path {
                path.append(match step {
                    CatalogStep::Key(key) => PyBytes::new(py, key.as_bytes()).into_any(),
                    CatalogStep::Index(i) => i.into_bound_py_any(py)?,
                })?;
            }
            Ok((
                PyBytes::new(py, &row.key),
                row.name.as_str(),
                pair(location.root),
                path,
                *slot,
            ))
        })?
    }

    fn page(&self, at: usize) -> PyResult<Pair> {
        crate::errors::boundary(|| match self.row(at)?.target {
            CatalogTarget::Page(reference) => Ok(pair(reference)),
            CatalogTarget::File(_, _) => Err(PyIndexError::new_err("expected a named page")),
        })?
    }

    fn page_entry<'py>(
        &'py self,
        py: Python<'py>,
        at: usize,
    ) -> PyResult<(Bound<'py, PyBytes>, &'py str, Pair)> {
        crate::errors::boundary(|| {
            let row = self.row(at)?;
            Ok((
                PyBytes::new(py, &row.key),
                row.name.as_str(),
                self.page(at)?,
            ))
        })?
    }
}
