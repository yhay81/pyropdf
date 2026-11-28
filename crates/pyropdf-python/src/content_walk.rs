//! PyO3 entry points for the shared Rust content-stream walker:
//! `uses_transparency`, `clean_contents`, and `Document.sanitize`.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pyropdf_engine::content::clean::{self, CleanError};
use pyropdf_engine::content::sanitize::{self, SanitizeOptions};
use pyropdf_engine::content::transparency::{self, TransparencyError};
use pyropdf_store::pages::PageIndex;
use pyropdf_store::value::Reference;

use crate::document::_Document;
use crate::errors::{PdfError, store_error};

fn transparency_error(error: TransparencyError) -> PyErr {
    match error {
        TransparencyError::Store(error) => store_error(&error),
        TransparencyError::Pdf(message) => PdfError::new_err(message),
    }
}

fn clean_error(error: CleanError) -> PyErr {
    match error {
        CleanError::Store(error) => store_error(&error),
        CleanError::NonBlankTail => PyValueError::new_err(error.to_string()),
    }
}

/// Evaluates ISO 32000-2 Annex Q transparency for page `(number, generation)`
/// in Rust with the GIL released, or returns `None` when the page is stale.
#[pyfunction]
pub fn page_uses_transparency(
    py: Python<'_>,
    document: &_Document,
    number: u32,
    generation: u16,
) -> PyResult<Option<bool>> {
    crate::errors::boundary(|| {
        let (version, index, budget) = crate::pages::index(document)?;
        py.detach(|| {
            transparency::page_uses_transparency(
                &version,
                &index,
                Reference::new(number, generation),
                &budget,
            )
        })
        .map_err(transparency_error)
    })?
}

/// Normalizes page `(number, generation)`'s content and prunes unused
/// resources (and annotation appearances when `annotations` is true) in one
/// transaction. Returns `false` when the page is stale.
#[pyfunction]
pub fn clean_page(
    py: Python<'_>,
    document: &_Document,
    number: u32,
    generation: u16,
    annotations: bool,
    max_appearances: usize,
) -> PyResult<bool> {
    crate::errors::boundary(|| {
        document.edit_named(py, "clean contents", |transaction, budget| {
            let version = transaction.snapshot();
            let index = PageIndex::memoized(&document.draft_pages, &version, budget)
                .map_err(|error| store_error(&error))?;
            clean::clean_page(
                transaction,
                &index,
                Reference::new(number, generation),
                annotations,
                max_appearances,
                budget,
            )
            .map_err(clean_error)
        })
    })?
}

/// Cleans every page's content and annotation appearance streams in one
/// transaction, returning `{old_xref: [new_xref, ...]}` for replaced streams.
#[pyfunction]
pub fn clean_document<'py>(
    py: Python<'py>,
    document: &_Document,
    annotations: bool,
    max_appearances: usize,
) -> PyResult<Bound<'py, PyDict>> {
    crate::errors::boundary(|| {
        let remap = document.edit_named(py, "clean contents", |transaction, budget| {
            let version = transaction.snapshot();
            let index = PageIndex::memoized(&document.draft_pages, &version, budget)
                .map_err(|error| store_error(&error))?;
            clean::clean_document(transaction, &index, annotations, max_appearances, budget)
                .map_err(clean_error)
        })?;
        let out = PyDict::new(py);
        for (old_xref, targets) in remap {
            out.set_item(old_xref, targets)?;
        }
        Ok(out)
    })?
}

/// Removes active or hidden content in one `"sanitize"` transaction and
/// returns the per-kind removal counts for the enabled flags.
#[pyfunction]
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors Document.sanitize keyword flags"
)]
pub fn sanitize_document<'py>(
    py: Python<'py>,
    document: &_Document,
    javascript: bool,
    actions: bool,
    attachments: bool,
    metadata: bool,
    comments: bool,
    hidden_text: bool,
    max_forms: usize,
) -> PyResult<Bound<'py, PyDict>> {
    crate::errors::boundary(|| {
        let options = SanitizeOptions {
            javascript,
            actions,
            attachments,
            metadata,
            comments,
            hidden_text,
            max_forms,
        };
        let counts = document.edit_named(py, "sanitize", |transaction, budget| {
            let version = transaction.snapshot();
            let index = PageIndex::memoized(&document.draft_pages, &version, budget)
                .map_err(|error| store_error(&error))?;
            sanitize::sanitize(transaction, &index, options, budget)
                .map_err(|error| store_error(&error))
        })?;
        let out = PyDict::new(py);
        if javascript {
            out.set_item("javascript", counts.javascript)?;
        }
        if actions {
            out.set_item("actions", counts.actions)?;
        }
        if attachments {
            out.set_item("attachments", counts.attachments)?;
        }
        if metadata {
            out.set_item("metadata", counts.metadata)?;
        }
        if comments {
            out.set_item("comments", counts.comments)?;
        }
        if hidden_text {
            out.set_item("hidden_text", counts.hidden_text)?;
        }
        Ok(out)
    })?
}
