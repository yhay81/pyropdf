//! Page label reads share a version and an F4 memo, including inside open edits.

use pyo3::prelude::*;
use pyropdf_store::Error;
use pyropdf_store::budget::{Budget, BudgetVec, LimitCode};
use pyropdf_store::memo::Memo;
use pyropdf_store::pages::{
    PageIndex, PageTree,
    labels::{LabelIndex, Range},
};
use pyropdf_store::value::Reference;
use pyropdf_store::version::Version;
use std::sync::Arc;

use crate::document::{_Document, text_string};
use crate::errors::{LimitError, limit_error, store_error};

type LabelRow = (i64, Option<char>, String, i64);

fn row(range: &Range) -> LabelRow {
    (range.start, range.style, range.prefix.clone(), range.first)
}

fn rows(labels: &LabelIndex, budget: &Budget) -> PyResult<Vec<LabelRow>> {
    let mut out = BudgetVec::new(budget);
    out.try_reserve_exact(labels.ranges().len())
        .map_err(|e| limit_error(&e))?;
    for range in labels.ranges() {
        out.try_push(row(range)).map_err(|e| limit_error(&e))?;
    }
    Ok(out.into_vec())
}

fn label_error(error: &Error) -> PyErr {
    if let Some(refusal) = error.limit()
        && let Some(max) = refusal.limit()
    {
        let message = match refusal.code() {
            LimitCode::PageLabelTreeDepth => {
                format!("the page label tree is deeper than {max} levels")
            }
            LimitCode::PageLabelTreeEdges => {
                format!("the page label tree has more than {max} kids")
            }
            LimitCode::PageLabelRanges => format!("the page label tree has more than {max} ranges"),
            LimitCode::PageLabelTextSize => {
                format!("the page label tree's text is longer than {max} bytes")
            }
            _ => return store_error(error),
        };
        return LimitError::new_err((refusal.code().as_str(), message));
    }
    store_error(error)
}

struct View<'a> {
    labels: Arc<LabelIndex>,
    version: Arc<Version>,
    pages: &'a Memo<PageTree, PageIndex>,
}

impl<'a> View<'a> {
    fn read(doc: &'a _Document, budget: &Budget) -> PyResult<Self> {
        let (version, parent) = doc.reading_parent()?;
        let (labels, pages, version) = match parent {
            Some(parent) => (&doc.labels, &doc.pages, parent),
            None if doc.in_transaction() => (&doc.draft_labels, &doc.draft_pages, version),
            None => (&doc.labels, &doc.pages, version),
        };
        budget.poll().map_err(|e| limit_error(&e))?;
        let labels = labels
            .get_or_compute(&(), &version, budget, |reads| {
                LabelIndex::read(reads, text_string)
            })
            .map_err(|e| label_error(&e))?;
        Ok(Self {
            labels,
            version,
            pages,
        })
    }

    fn pages(&self, budget: &Budget) -> PyResult<Arc<PageIndex>> {
        PageIndex::memoized(self.pages, &self.version, budget).map_err(|e| store_error(&e))
    }
}

#[pyfunction]
pub fn page_label_ranges(document: &_Document) -> PyResult<Vec<LabelRow>> {
    crate::errors::boundary(|| {
        let budget = document.budget();
        rows(&View::read(document, &budget)?.labels, &budget)
    })?
}

/// None means the page is stale; a live page before the first range has no row.
#[pyfunction]
pub fn page_label_at(
    document: &_Document,
    number: u32,
    generation: u16,
) -> PyResult<Option<(usize, Option<LabelRow>)>> {
    crate::errors::boundary(|| {
        let budget = document.budget();
        let view = View::read(document, &budget)?;
        Ok(view
            .pages(&budget)?
            .index_of(Reference::new(number, generation))
            .map(|at| (at, view.labels.at(at).map(row))))
    })?
}

/// Return ranges and their exclusive page-count bound from the same version.
#[pyfunction]
pub fn page_label_intervals(document: &_Document) -> PyResult<(usize, Vec<LabelRow>)> {
    crate::errors::boundary(|| {
        let budget = document.budget();
        let view = View::read(document, &budget)?;
        if view.labels.ranges().is_empty() {
            return Ok((0, Vec::new()));
        }
        Ok((view.pages(&budget)?.len(), rows(&view.labels, &budget)?))
    })?
}

/// Combined committed and draft label-tree computations, for structural regression tests.
#[pyfunction]
pub fn page_label_walk_count(document: &_Document) -> PyResult<u64> {
    crate::errors::boundary(|| {
        document.labels.stats().computations + document.draft_labels.stats().computations
    })
}
