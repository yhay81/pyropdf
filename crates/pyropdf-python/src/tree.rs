//! PyO3 entry points for canonical name-tree, number-tree, and `/ParentTree`
//! mutations backed by `pyropdf_store::tree`.

use pyo3::IntoPyObjectExt;
use pyo3::exceptions::{PyKeyError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyList};
use pyropdf_store::budget::{Budget, BudgetVec};
use pyropdf_store::refs::{self, copy_for_edit};
use pyropdf_store::tree::{self, CatalogNameTreeInsert, TreeLimits, TreeLocation};
use pyropdf_store::value::{Array, Dict, Name, PdfString, Reference, Value};
use pyropdf_store::version::{NameEdit, NameStep, Transaction, Version};

use crate::document::_Document;
use crate::errors::{MalformedPdfError, limit_error, store_error};
use crate::objects::{self, Root, Step, input_bytes, untagged};

type TreeHit<'py> = (Root, Vec<Bound<'py, PyAny>>, Bound<'py, PyAny>);
type NameTreeEntry<'py> = (
    Bound<'py, PyBytes>,
    Root,
    Vec<Bound<'py, PyAny>>,
    Bound<'py, PyAny>,
);
type NumberTreeEntry<'py> = (i64, Root, Vec<Bound<'py, PyAny>>, Bound<'py, PyAny>);

fn tree_limits(named_resources: bool) -> TreeLimits {
    if named_resources {
        TreeLimits::NAMED_RESOURCES
    } else {
        TreeLimits::STANDARD
    }
}

fn tree_value_at(version: &Version, root: Root, path: &[Step], budget: &Budget) -> PyResult<Value> {
    let root_val = objects::root_value(version, root, path, budget)?;
    if path.is_empty() {
        if !matches!(root_val.as_ref(), Value::Dict(_)) {
            return Err(MalformedPdfError::new_err(
                "the tree root must be a dictionary",
            ));
        }
        if let Some((number, generation)) = root {
            return Ok(Value::Reference(Reference::new(number, generation)));
        }
        return copy_for_edit(&root_val, budget).map_err(|e| store_error(&e));
    }
    let (parent_path, last_step) = path.split_at(path.len() - 1);
    let parent = objects::walk(&root_val, root, parent_path)?;
    let target = objects::child(parent, &last_step[0]).ok_or_else(|| objects::stale(root, path))?;
    match target {
        Value::Dict(_) => copy_for_edit(target, budget).map_err(|e| store_error(&e)),
        Value::Reference(reference) => {
            let Some((_, resolved)) = objects::reference_target(version, *reference, budget)
                .map_err(|e| store_error(&e))?
            else {
                return Err(objects::stale(root, path));
            };
            if !matches!(resolved.as_ref(), Value::Dict(_)) {
                return Err(MalformedPdfError::new_err(
                    "the tree root must be a dictionary",
                ));
            }
            Ok(Value::Reference(*reference))
        }
        _ => Err(MalformedPdfError::new_err(
            "the tree root must be a dictionary",
        )),
    }
}

fn location_handle<'py>(
    py: Python<'py>,
    root: Root,
    path: &[Step],
    loc: TreeLocation,
    array_key: &[u8],
    budget: &Budget,
) -> PyResult<(Root, Vec<Bound<'py, PyAny>>)> {
    let mut handle_path = BudgetVec::new(budget);
    if let Some(arr_ref) = loc.array_ref {
        handle_path
            .try_push(loc.index.into_bound_py_any(py)?)
            .map_err(|e| limit_error(&e))?;
        return Ok((
            Some((arr_ref.number(), arr_ref.generation())),
            handle_path.into_vec(),
        ));
    }
    if let Some(leaf_ref) = loc.node {
        handle_path
            .try_push(PyBytes::new(py, array_key).into_any())
            .map_err(|e| limit_error(&e))?;
        handle_path
            .try_push(loc.index.into_bound_py_any(py)?)
            .map_err(|e| limit_error(&e))?;
        return Ok((
            Some((leaf_ref.number(), leaf_ref.generation())),
            handle_path.into_vec(),
        ));
    }
    for step in path {
        let item = match step {
            Step::Key(bytes) => PyBytes::new(py, bytes).into_any(),
            Step::Index(idx) => idx.into_bound_py_any(py)?,
        };
        handle_path.try_push(item).map_err(|e| limit_error(&e))?;
    }
    handle_path
        .try_push(PyBytes::new(py, array_key).into_any())
        .map_err(|e| limit_error(&e))?;
    handle_path
        .try_push(loc.index.into_bound_py_any(py)?)
        .map_err(|e| limit_error(&e))?;
    Ok((root, handle_path.into_vec()))
}

fn free_nominated_in_tx(
    document: &_Document,
    transaction: &mut Transaction,
    candidates: &[u32],
    budget: &Budget,
) -> PyResult<()> {
    if candidates.is_empty() {
        return Ok(());
    }
    let store = |e: pyropdf_store::Error| store_error(&e);
    let references = document
        .references
        .in_transaction(transaction, budget)
        .map_err(store)?;
    let freed = refs::nominated_unreferenced(&references, candidates, budget).map_err(store)?;
    for &number in freed.iter() {
        transaction.free(number, budget).map_err(store)?;
    }
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "updates or removes one addressed slot in an existing container"
)]
fn write_parent_slot(
    transaction: &mut Transaction,
    root: Root,
    path: &[Step],
    new_root: Option<Reference>,
    array_key: &str,
    budget: &Budget,
) -> PyResult<()> {
    let (parent_path, last_step) = path.split_at(path.len() - 1);
    let last_step = &last_step[0];
    let mut root_val = copy_for_edit(
        objects::root_value(transaction.version(), root, path, budget)?.as_ref(),
        budget,
    )
    .map_err(|e| store_error(&e))?;
    let parent = objects::walk_mut(&mut root_val, root, parent_path)?;
    match (parent, last_step, new_root) {
        (Value::Dict(dict), Step::Key(k), Some(r)) => {
            dict.insert(Name::new(k.as_slice()), Value::Reference(r));
        }
        (Value::Dict(dict), Step::Key(k), None) => {
            dict.remove(k);
        }
        (Value::Array(arr), Step::Index(idx), Some(r)) => {
            *arr.get_mut(*idx)
                .ok_or_else(|| objects::stale(root, path))? = Value::Reference(r);
        }
        (Value::Array(arr), Step::Index(idx), None) => {
            let mut empty = Dict::new();
            empty.insert(Name::from(array_key), Value::Array(Array::new()));
            *arr.get_mut(*idx)
                .ok_or_else(|| objects::stale(root, path))? = Value::Dict(empty);
        }
        _ => return Err(objects::stale(root, path)),
    }
    let mut scratch = [NameStep::Other; pyropdf_store::value::MAX_NESTING + 1];
    let name_steps =
        objects::step_name_path(&mut scratch, parent_path, Some(last_step.name_step()))?;
    objects::write_root(
        transaction,
        root,
        parent_path,
        root_val,
        NameEdit::Set(name_steps),
        budget,
    )
}

fn decode_name_pairs<'b>(
    entries: &Bound<'_, PyList>,
    version: &Version,
    budget: &'b Budget,
) -> PyResult<BudgetVec<'b, (PdfString, Value)>> {
    let mut pairs = BudgetVec::new(budget);
    pairs
        .try_reserve_exact(entries.len())
        .map_err(|e| limit_error(&e))?;
    for item in entries.iter() {
        let (key, value): (Bound<'_, PyBytes>, Bound<'_, PyAny>) = item.extract()?;
        let key_bytes = input_bytes(&key, budget)?;
        let decoded = untagged(&value, version, 1, budget)?;
        pairs
            .try_push((PdfString::literal(key_bytes), decoded))
            .map_err(|e| limit_error(&e))?;
    }
    Ok(pairs)
}

/// Validates a Name Tree rooted at `(root, path)`.
#[pyfunction]
#[pyo3(signature = (document, root, path, *, named_resources = false))]
pub fn name_tree_validate(
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    named_resources: bool,
) -> PyResult<()> {
    crate::errors::boundary(|| {
        let version = document.reading()?;
        let budget = document.budget();
        let tree_val = tree_value_at(&version, root, &path, &budget)?;
        tree::validate_name_tree(&version, &tree_val, tree_limits(named_resources), &budget)
            .map_err(|e| store_error(&e))
    })?
}

/// Validates a Name Tree and returns its byte-string keys in ascending order.
#[pyfunction]
#[pyo3(signature = (document, root, path, *, named_resources = false))]
pub fn name_tree_keys<'py>(
    py: Python<'py>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    named_resources: bool,
) -> PyResult<Vec<Bound<'py, PyBytes>>> {
    crate::errors::boundary(|| {
        let version = document.reading()?;
        let budget = document.budget();
        let tree_val = tree_value_at(&version, root, &path, &budget)?;
        let entries =
            tree::name_tree_entries(&version, &tree_val, tree_limits(named_resources), &budget)
                .map_err(|e| store_error(&e))?;
        let mut keys = BudgetVec::new(&budget);
        keys.try_reserve_exact(entries.len())
            .map_err(|e| limit_error(&e))?;
        for (key, _, _) in entries.iter() {
            keys.try_push(PyBytes::new(py, key.as_bytes()))
                .map_err(|e| limit_error(&e))?;
        }
        Ok(keys.into_vec())
    })?
}

/// Validates a Name Tree and returns the number of entries.
#[pyfunction]
#[pyo3(signature = (document, root, path, *, named_resources = false))]
pub fn name_tree_len(
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    named_resources: bool,
) -> PyResult<usize> {
    crate::errors::boundary(|| {
        let version = document.reading()?;
        let budget = document.budget();
        let tree_val = tree_value_at(&version, root, &path, &budget)?;
        let entries =
            tree::name_tree_entries(&version, &tree_val, tree_limits(named_resources), &budget)
                .map_err(|e| store_error(&e))?;
        Ok(entries.len())
    })?
}

/// Looks up `key` in the Name Tree at `(root, path)`, returning
/// `Some((handle_root, handle_path, tagged_value))` or `None` when absent.
#[pyfunction]
#[pyo3(signature = (document, root, path, key, *, validate = true, named_resources = false))]
pub fn name_tree_get<'py>(
    py: Python<'py>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    key: &Bound<'_, PyBytes>,
    validate: bool,
    named_resources: bool,
) -> PyResult<Option<TreeHit<'py>>> {
    crate::errors::boundary(|| {
        let version = document.reading()?;
        let budget = document.budget();
        let tree_val = tree_value_at(&version, root, &path, &budget)?;
        let found = tree::name_tree_get(
            &version,
            &tree_val,
            key.as_bytes(),
            validate,
            tree_limits(named_resources),
            &budget,
        )
        .map_err(|e| store_error(&e))?;
        match found {
            None => Ok(None),
            Some((value, loc)) => {
                let (h_root, h_path) = location_handle(py, root, &path, loc, b"Names", &budget)?;
                let tagged = objects::tagged(py, &version, &value, None, &budget)?;
                Ok(Some((h_root, h_path, tagged)))
            }
        }
    })?
}

/// Validates a Name Tree and returns `(key, handle_root, handle_path, tagged_value)`
/// entries in ascending key order.
#[pyfunction]
#[pyo3(signature = (document, root, path, *, named_resources = false))]
pub fn name_tree_entries<'py>(
    py: Python<'py>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    named_resources: bool,
) -> PyResult<Vec<NameTreeEntry<'py>>> {
    crate::errors::boundary(|| {
        let version = document.reading()?;
        let budget = document.budget();
        let tree_val = tree_value_at(&version, root, &path, &budget)?;
        let entries =
            tree::name_tree_entries(&version, &tree_val, tree_limits(named_resources), &budget)
                .map_err(|e| store_error(&e))?;
        let mut out = BudgetVec::new(&budget);
        out.try_reserve_exact(entries.len())
            .map_err(|e| limit_error(&e))?;
        for (key, value, loc) in entries.iter() {
            let (h_root, h_path) = location_handle(py, root, &path, *loc, b"Names", &budget)?;
            let tagged = objects::tagged(py, &version, value, None, &budget)?;
            out.try_push((PyBytes::new(py, key.as_bytes()), h_root, h_path, tagged))
                .map_err(|e| limit_error(&e))?;
        }
        Ok(out.into_vec())
    })?
}

/// Inserts or replaces `(key, value)` in the Name Tree at `(root, path)` using
/// copy-on-write path replacement, returning the new root `(number, generation)`.
#[pyfunction]
#[pyo3(signature = (document, root, path, key, value, *, named_resources = false))]
pub fn name_tree_insert(
    py: Python<'_>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    key: &Bound<'_, PyBytes>,
    value: &Bound<'_, PyAny>,
    named_resources: bool,
) -> PyResult<(u32, u16)> {
    crate::errors::boundary(|| {
        document.edit(py, |transaction, budget| {
            let key_bytes = input_bytes(key, budget)?;
            let decoded_val = untagged(value, transaction.version(), 1, budget)?;
            let tree_val = tree_value_at(transaction.version(), root, &path, budget)?;
            let res = tree::insert_name_tree_cow(
                transaction,
                &tree_val,
                PdfString::literal(key_bytes),
                decoded_val,
                tree_limits(named_resources),
                budget,
            )
            .map_err(|e| store_error(&e))?;
            let new_root = res.new_root.ok_or_else(|| {
                MalformedPdfError::new_err("name-tree insertion returned no root")
            })?;
            if !path.is_empty() {
                write_parent_slot(transaction, root, &path, Some(new_root), "Names", budget)?;
                free_nominated_in_tx(document, transaction, &res.retired, budget)?;
            }
            Ok((new_root.number(), new_root.generation()))
        })
    })?
}

/// Removes `key` from the Name Tree at `(root, path)` using copy-on-write path
/// replacement. Returns `None` when absent, `Some(Some((num, gen)))` when entries
/// remain, or `Some(None)` when the tree became empty.
#[pyfunction]
#[pyo3(signature = (document, root, path, key, *, named_resources = false))]
pub fn name_tree_remove(
    py: Python<'_>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    key: &Bound<'_, PyBytes>,
    named_resources: bool,
) -> PyResult<Option<Option<(u32, u16)>>> {
    crate::errors::boundary(|| {
        document.edit(py, |transaction, budget| {
            let tree_val = tree_value_at(transaction.version(), root, &path, budget)?;
            let Some(res) = tree::remove_name_tree_cow(
                transaction,
                &tree_val,
                key.as_bytes(),
                tree_limits(named_resources),
                budget,
            )
            .map_err(|e| store_error(&e))?
            else {
                return Ok(None);
            };
            if !path.is_empty() {
                write_parent_slot(transaction, root, &path, res.new_root, "Names", budget)?;
                free_nominated_in_tx(document, transaction, &res.retired, budget)?;
            }
            Ok(Some(res.new_root.map(|r| (r.number(), r.generation()))))
        })
    })?
}

/// Validates a Number Tree rooted at `(root, path)`.
#[pyfunction]
pub fn number_tree_validate(document: &_Document, root: Root, path: Vec<Step>) -> PyResult<()> {
    crate::errors::boundary(|| {
        let version = document.reading()?;
        let budget = document.budget();
        let tree_val = tree_value_at(&version, root, &path, &budget)?;
        tree::validate_number_tree(&version, &tree_val, TreeLimits::STANDARD, &budget)
            .map_err(|e| store_error(&e))
    })?
}

/// Validates a Number Tree and returns its integer keys in ascending order.
#[pyfunction]
pub fn number_tree_keys(document: &_Document, root: Root, path: Vec<Step>) -> PyResult<Vec<i64>> {
    crate::errors::boundary(|| {
        let version = document.reading()?;
        let budget = document.budget();
        let tree_val = tree_value_at(&version, root, &path, &budget)?;
        let entries = tree::number_tree_entries(&version, &tree_val, TreeLimits::STANDARD, &budget)
            .map_err(|e| store_error(&e))?;
        let mut keys = BudgetVec::new(&budget);
        keys.try_reserve_exact(entries.len())
            .map_err(|e| limit_error(&e))?;
        for (key, _, _) in entries.iter() {
            keys.try_push(*key).map_err(|e| limit_error(&e))?;
        }
        Ok(keys.into_vec())
    })?
}

/// Validates a Number Tree and returns the number of entries.
#[pyfunction]
pub fn number_tree_len(document: &_Document, root: Root, path: Vec<Step>) -> PyResult<usize> {
    crate::errors::boundary(|| {
        let version = document.reading()?;
        let budget = document.budget();
        let tree_val = tree_value_at(&version, root, &path, &budget)?;
        let entries = tree::number_tree_entries(&version, &tree_val, TreeLimits::STANDARD, &budget)
            .map_err(|e| store_error(&e))?;
        Ok(entries.len())
    })?
}

/// Looks up `key` in the Number Tree at `(root, path)`, returning
/// `Some((handle_root, handle_path, tagged_value))` or `None` when absent.
#[pyfunction]
#[pyo3(signature = (document, root, path, key, *, validate = true))]
pub fn number_tree_get<'py>(
    py: Python<'py>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    key: i64,
    validate: bool,
) -> PyResult<Option<TreeHit<'py>>> {
    crate::errors::boundary(|| {
        let version = document.reading()?;
        let budget = document.budget();
        let tree_val = tree_value_at(&version, root, &path, &budget)?;
        let found = tree::number_tree_get(
            &version,
            &tree_val,
            key,
            validate,
            TreeLimits::STANDARD,
            &budget,
        )
        .map_err(|e| store_error(&e))?;
        match found {
            None => Ok(None),
            Some((value, loc)) => {
                let (h_root, h_path) = location_handle(py, root, &path, loc, b"Nums", &budget)?;
                let tagged = objects::tagged(py, &version, &value, None, &budget)?;
                Ok(Some((h_root, h_path, tagged)))
            }
        }
    })?
}

/// Validates a Number Tree and returns `(key, handle_root, handle_path, tagged_value)`
/// entries in ascending key order.
#[pyfunction]
pub fn number_tree_entries<'py>(
    py: Python<'py>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
) -> PyResult<Vec<NumberTreeEntry<'py>>> {
    crate::errors::boundary(|| {
        let version = document.reading()?;
        let budget = document.budget();
        let tree_val = tree_value_at(&version, root, &path, &budget)?;
        let entries = tree::number_tree_entries(&version, &tree_val, TreeLimits::STANDARD, &budget)
            .map_err(|e| store_error(&e))?;
        let mut out = BudgetVec::new(&budget);
        out.try_reserve_exact(entries.len())
            .map_err(|e| limit_error(&e))?;
        for (key, value, loc) in entries.iter() {
            let (h_root, h_path) = location_handle(py, root, &path, *loc, b"Nums", &budget)?;
            let tagged = objects::tagged(py, &version, value, None, &budget)?;
            out.try_push((*key, h_root, h_path, tagged))
                .map_err(|e| limit_error(&e))?;
        }
        Ok(out.into_vec())
    })?
}

/// Inserts or replaces `(key, value)` in the Number Tree at `(root, path)`
/// using copy-on-write path replacement, returning the new root `(number, generation)`.
#[pyfunction]
pub fn number_tree_insert(
    py: Python<'_>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    key: i64,
    value: &Bound<'_, PyAny>,
) -> PyResult<(u32, u16)> {
    crate::errors::boundary(|| {
        document.edit(py, |transaction, budget| {
            let decoded_val = untagged(value, transaction.version(), 1, budget)?;
            let tree_val = tree_value_at(transaction.version(), root, &path, budget)?;
            let res = tree::insert_number_tree_cow(
                transaction,
                &tree_val,
                key,
                decoded_val,
                TreeLimits::STANDARD,
                budget,
            )
            .map_err(|e| store_error(&e))?;
            let new_root = res.new_root.ok_or_else(|| {
                MalformedPdfError::new_err("number-tree insertion returned no root")
            })?;
            if !path.is_empty() {
                write_parent_slot(transaction, root, &path, Some(new_root), "Nums", budget)?;
                free_nominated_in_tx(document, transaction, &res.retired, budget)?;
            }
            Ok((new_root.number(), new_root.generation()))
        })
    })?
}

/// Removes `key` from the Number Tree at `(root, path)` using copy-on-write
/// path replacement.
#[pyfunction]
pub fn number_tree_remove(
    py: Python<'_>,
    document: &_Document,
    root: Root,
    path: Vec<Step>,
    key: i64,
) -> PyResult<Option<Option<(u32, u16)>>> {
    crate::errors::boundary(|| {
        document.edit(py, |transaction, budget| {
            let tree_val = tree_value_at(transaction.version(), root, &path, budget)?;
            let Some(res) = tree::remove_number_tree_cow(
                transaction,
                &tree_val,
                key,
                TreeLimits::STANDARD,
                budget,
            )
            .map_err(|e| store_error(&e))?
            else {
                return Ok(None);
            };
            if !path.is_empty() {
                write_parent_slot(transaction, root, &path, res.new_root, "Nums", budget)?;
                free_nominated_in_tx(document, transaction, &res.retired, budget)?;
            }
            Ok(Some(res.new_root.map(|r| (r.number(), r.generation()))))
        })
    })?
}

/// Inserts or replaces `(key, value)` in `Catalog["Names"][kind]` atomically.
#[pyfunction]
pub fn catalog_name_tree_insert(
    py: Python<'_>,
    document: &_Document,
    kind: &str,
    key: &Bound<'_, PyBytes>,
    value: &Bound<'_, PyAny>,
    allow_new: bool,
) -> PyResult<()> {
    crate::errors::boundary(|| {
        document.edit(py, |transaction, budget| {
            let key_bytes = input_bytes(key, budget)?;
            let decoded_val = untagged(value, transaction.version(), 1, budget)?;
            match tree::catalog_name_tree_insert(
                &document.references,
                transaction,
                kind,
                PdfString::literal(key_bytes),
                decoded_val,
                allow_new,
                budget,
            )
            .map_err(|e| store_error(&e))?
            {
                CatalogNameTreeInsert::Written => Ok(()),
                CatalogNameTreeInsert::RefusedNew => Err(PyValueError::new_err(format!(
                    "new {kind} resource entries are deprecated in PDF 2.0"
                ))),
            }
        })
    })?
}

/// Removes `key` from `Catalog["Names"][kind]` atomically, raising `KeyError`
/// when `key` is absent.
#[pyfunction]
pub fn catalog_name_tree_remove(
    py: Python<'_>,
    document: &_Document,
    kind: &str,
    key: &Bound<'_, PyBytes>,
) -> PyResult<()> {
    crate::errors::boundary(|| {
        document.edit(py, |transaction, budget| {
            let removed = tree::catalog_name_tree_remove(
                &document.references,
                transaction,
                kind,
                key.as_bytes(),
                budget,
            )
            .map_err(|e| store_error(&e))?;
            if !removed {
                return Err(PyKeyError::new_err(key.clone().unbind()));
            }
            Ok(())
        })
    })?
}

/// Appends one `owners` entry onto `Catalog["StructTreeRoot"]["ParentTree"]`,
/// updates `/ParentTreeNextKey`, and returns the assigned integer key.
#[pyfunction]
pub fn parent_tree_append(
    py: Python<'_>,
    document: &_Document,
    owners: &Bound<'_, PyAny>,
) -> PyResult<i64> {
    crate::errors::boundary(|| {
        document.edit(py, |transaction, budget| {
            let decoded = untagged(owners, transaction.version(), 1, budget)?;
            tree::append_parent_tree_entry(transaction, decoded, budget)
                .map_err(|e| store_error(&e))
        })
    })?
}

/// Replaces `Catalog["PageLabels"]` with `entries` (`(start, dict)` pairs),
/// removing `/PageLabels` when `entries` is empty and freeing unreferenced
/// retired `/Kids` nodes.
#[pyfunction]
pub fn page_labels_write(
    py: Python<'_>,
    document: &_Document,
    entries: &Bound<'_, PyList>,
) -> PyResult<()> {
    crate::errors::boundary(|| {
        document.edit(py, |transaction, budget| {
            let mut pairs = BudgetVec::new(budget);
            pairs
                .try_reserve_exact(entries.len())
                .map_err(|e| limit_error(&e))?;
            for item in entries.iter() {
                let (start, dict): (i64, Bound<'_, PyAny>) = item.extract()?;
                let decoded = untagged(&dict, transaction.version(), 1, budget)?;
                pairs
                    .try_push((start, decoded))
                    .map_err(|e| limit_error(&e))?;
            }
            tree::replace_catalog_number_tree(
                &document.references,
                transaction,
                "PageLabels",
                pairs,
                budget,
            )
            .map_err(|e| store_error(&e))
        })
    })?
}

/// Inserts or replaces `(key, value)` in `Catalog["Names"]["EmbeddedFiles"]`,
/// falling back to a full canonical rebuild from `fallback` when the existing
/// tree is non-canonical, and freeing unreferenced retired `/Kids` nodes.
#[pyfunction]
pub fn embedded_files_insert(
    py: Python<'_>,
    document: &_Document,
    key: &Bound<'_, PyBytes>,
    value: &Bound<'_, PyAny>,
    fallback: &Bound<'_, PyList>,
) -> PyResult<()> {
    crate::errors::boundary(|| {
        document.edit(py, |transaction, budget| {
            let key_bytes = input_bytes(key, budget)?;
            let decoded_val = untagged(value, transaction.version(), 1, budget)?;
            let fallback_pairs = decode_name_pairs(fallback, transaction.version(), budget)?;
            tree::insert_catalog_embedded_files(
                &document.references,
                transaction,
                PdfString::literal(key_bytes),
                decoded_val,
                fallback_pairs,
                budget,
            )
            .map_err(|e| store_error(&e))
        })
    })?
}

/// Removes `keys` from `Catalog["Names"]["EmbeddedFiles"]`, falling back to a
/// canonical rebuild from `fallback` when the existing tree is non-canonical,
/// and frees unreferenced retired `/Kids` nodes alongside `candidates`.
#[pyfunction]
pub fn embedded_files_remove(
    py: Python<'_>,
    document: &_Document,
    keys: &Bound<'_, PyList>,
    fallback: &Bound<'_, PyList>,
    candidates: &Bound<'_, PyList>,
) -> PyResult<()> {
    crate::errors::boundary(|| {
        document.edit(py, |transaction, budget| {
            let mut key_vec = BudgetVec::new(budget);
            key_vec
                .try_reserve_exact(keys.len())
                .map_err(|e| limit_error(&e))?;
            for item in keys.iter() {
                let raw: Bound<'_, PyBytes> = item.extract()?;
                key_vec
                    .try_push(PdfString::literal(input_bytes(&raw, budget)?))
                    .map_err(|e| limit_error(&e))?;
            }
            let fallback_pairs = decode_name_pairs(fallback, transaction.version(), budget)?;
            let mut candidate_vec = BudgetVec::new(budget);
            candidate_vec
                .try_reserve_exact(candidates.len())
                .map_err(|e| limit_error(&e))?;
            for item in candidates.iter() {
                let number: u32 = item.extract()?;
                candidate_vec
                    .try_push(number)
                    .map_err(|e| limit_error(&e))?;
            }
            tree::remove_catalog_embedded_files(
                &document.references,
                transaction,
                &key_vec,
                fallback_pairs,
                &candidate_vec,
                budget,
            )
            .map_err(|e| store_error(&e))
        })
    })?
}
