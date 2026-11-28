//! Page content normalization and unused-resource pruning.
//!
//! Mirrors `python/pyropdf/_clean.py` using the shared bounded content-stream
//! walker and serializer (DESIGN.md F5, F6).

use std::collections::{HashMap, HashSet};
use std::fmt;

use pyropdf_store::budget::{Budget, BudgetVec, LimitCode, try_insert_map, try_insert_set};
use pyropdf_store::memo::Reads;
use pyropdf_store::pages::{Page, PageIndex};
use pyropdf_store::refs::copy_for_edit;
use pyropdf_store::value::{Bytes, Dict, Name, Reference, Stream, Value};
use pyropdf_store::version::{Transaction, Version};
use pyropdf_store::{Error, LimitExceeded};

use super::Operations;
use super::page::PageContent;
use super::serialize::{
    append_chunk, append_clean_operation, check_content_output_size, is_blank_tail,
};
use super::walk::{
    ResourceUsage, collect_page_appearances, page_resources, parse_stream_operations,
    prune_resources, resolve, resolve_ref, write_flate_stream_data,
};

/// Result type for content cleaning.
pub type Result<T, E = CleanError> = std::result::Result<T, E>;

/// Why cleaning refused or failed.
#[derive(Debug)]
pub enum CleanError {
    Store(Error),
    NonBlankTail,
}

impl fmt::Display for CleanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(err) => fmt::Display::fmt(err, f),
            Self::NonBlankTail => f.write_str(
                "the content holds bytes that hayro stops reading at; it is left unchanged",
            ),
        }
    }
}

impl std::error::Error for CleanError {}

impl From<Error> for CleanError {
    fn from(err: Error) -> Self {
        Self::Store(err)
    }
}

impl From<LimitExceeded> for CleanError {
    fn from(refusal: LimitExceeded) -> Self {
        Self::Store(Error::from(refusal))
    }
}

struct CleanedStream {
    bytes: Vec<u8>,
    has_ops: bool,
    usage: ResourceUsage,
}

/// Cleans `ops`, balancing `q`/`Q`, removing empty `q Q` and `BT ET` pairs,
/// and tracking used resource names.
fn clean_operations(ops: &Operations, budget: &Budget) -> Result<CleanedStream> {
    budget.poll()?;
    if !is_blank_tail(ops.tail()) {
        return Err(CleanError::NonBlankTail);
    }
    let mut usage = ResourceUsage::new();
    let mut kept: BudgetVec<'_, usize> = BudgetVec::new(budget);
    let mut depth: usize = 0;

    for (index, op) in ops.operations().iter().enumerate() {
        if index.is_multiple_of(256) {
            budget.poll()?;
        }
        usage.note_operation(ops, op, budget)?;
        if op.image_span().is_some() {
            kept.try_push(index)?;
            continue;
        }
        let operator = ops.operator(op);
        if operator == b"q" {
            depth += 1;
            kept.try_push(index)?;
        } else if operator == b"Q" {
            if depth == 0 {
                continue;
            }
            depth -= 1;
            if let Some(&last_idx) = kept.last() {
                let last_op = &ops.operations()[last_idx];
                if last_op.image_span().is_none() && ops.operator(last_op) == b"q" {
                    kept.pop();
                    continue;
                }
            }
            kept.try_push(index)?;
        } else if operator == b"ET" {
            if let Some(&last_idx) = kept.last() {
                let last_op = &ops.operations()[last_idx];
                if last_op.image_span().is_none() && ops.operator(last_op) == b"BT" {
                    kept.pop();
                    continue;
                }
            }
            kept.try_push(index)?;
        } else {
            kept.try_push(index)?;
        }
    }

    let has_ops = !kept.is_empty() || depth > 0;
    let mut out: BudgetVec<'_, u8> = BudgetVec::new(budget);
    let mut scratch: BudgetVec<'_, u8> = BudgetVec::new(budget);
    let mut after_image = false;

    for (i, &op_idx) in kept.iter().enumerate() {
        if i.is_multiple_of(256) {
            budget.poll()?;
        }
        let op = &ops.operations()[op_idx];
        after_image = append_clean_operation(&mut out, &mut scratch, ops, op, after_image, budget)?;
    }
    for i in 0..depth {
        if i.is_multiple_of(256) {
            budget.poll()?;
        }
        append_chunk(&mut out, b"Q", after_image, budget)?;
        after_image = false;
    }

    check_content_output_size(out.len(), budget)?;
    Ok(CleanedStream {
        bytes: out.into_vec(),
        has_ops,
        usage,
    })
}

fn write_new_flate_stream(
    transaction: &mut Transaction,
    version: &Version,
    data: &[u8],
    budget: &Budget,
) -> Result<Reference> {
    let mut stream = Stream::new(Dict::new(), Bytes::default());
    write_flate_stream_data(version, &mut stream, data, budget)?;
    let reference = transaction.allocate()?;
    transaction.write(reference.number(), &Value::Stream(Box::new(stream)), budget)?;
    Ok(reference)
}

struct AppearanceEdit {
    stream_ref: Reference,
    bytes: Vec<u8>,
    resources: Option<Dict>,
}

fn prepare_appearance_edit(
    version: &Version,
    stream_ref: Reference,
    budget: &Budget,
) -> Result<Option<AppearanceEdit>> {
    let Some((_, val)) = resolve_ref(version, Some(&Value::Reference(stream_ref)), budget)? else {
        return Ok(None);
    };
    let Value::Stream(stream) = &*val else {
        return Ok(None);
    };
    let ops = parse_stream_operations(version, stream, false, budget)?;
    let cleaned = clean_operations(&ops, budget)?;
    let resources = match resolve(version, stream.dict().get("Resources"), budget)? {
        Some(res) => prune_resources(version, res.as_value(), &cleaned.usage, budget)?,
        None => None,
    };
    Ok(Some(AppearanceEdit {
        stream_ref,
        bytes: cleaned.bytes,
        resources,
    }))
}

fn apply_appearance_edit(
    transaction: &mut Transaction,
    version: &Version,
    edit: AppearanceEdit,
    budget: &Budget,
) -> Result<()> {
    budget.poll()?;
    let Some((_, val)) = resolve_ref(version, Some(&Value::Reference(edit.stream_ref)), budget)?
    else {
        return Ok(());
    };
    let Value::Stream(stream_orig) = &*val else {
        return Ok(());
    };
    let Value::Stream(mut stream) = copy_for_edit(&Value::Stream(stream_orig.clone()), budget)?
    else {
        unreachable!("copied Stream stays Stream");
    };
    write_flate_stream_data(version, &mut stream, &edit.bytes, budget)?;
    if let Some(res) = edit.resources {
        #[expect(
            clippy::disallowed_methods,
            reason = "inserts only the fixed /Resources key onto an appearance stream"
        )]
        stream
            .dict_mut()
            .insert(Name::from("Resources"), Value::Dict(res));
    }
    transaction.write(edit.stream_ref.number(), &Value::Stream(stream), budget)?;
    Ok(())
}

/// Cleans `page_ref`'s content and, when `annotations` is true, its appearance
/// streams in `transaction`.
///
/// Returns `Ok(false)` when `page_ref` is no longer in `index`. All reads and
/// cleaning happen before any writes so a refusal leaves `transaction` clean.
pub fn clean_page(
    transaction: &mut Transaction,
    index: &PageIndex,
    page_ref: Reference,
    annotations: bool,
    max_appearances: usize,
    budget: &Budget,
) -> Result<bool> {
    let Some(at) = index.index_of(page_ref) else {
        return Ok(false);
    };
    let page = &index.pages()[at];
    let version = transaction.snapshot();
    let content = PageContent::read(&mut Reads::new(&version, budget), page)?;
    let cleaned_page = clean_operations(content.operations(), budget)?;
    let (_, res_val) = page_resources(&version, page, false, budget)?;
    let pruned_page_res = match res_val.as_deref() {
        Some(res) => prune_resources(&version, res, &cleaned_page.usage, budget)?,
        None => None,
    };

    let mut appearance_edits: BudgetVec<'_, AppearanceEdit> = BudgetVec::new(budget);
    if annotations {
        let mut seen = HashSet::new();
        let mut ap_refs = BudgetVec::new(budget);
        collect_page_appearances(
            &version,
            page,
            max_appearances,
            false,
            &mut seen,
            &mut ap_refs,
            budget,
        )?;
        for &ap_ref in ap_refs.iter() {
            budget.poll()?;
            if let Some(edit) = prepare_appearance_edit(&version, ap_ref, budget)? {
                appearance_edits.try_push(edit)?;
            }
        }
    }

    let update_contents = (page
        .dict()
        .entries()
        .iter()
        .any(|(k, _)| k.as_bytes() == b"Contents")
        || cleaned_page.has_ops)
        .then_some(cleaned_page.bytes);

    if update_contents.is_some() || pruned_page_res.is_some() {
        let Some(Value::Dict(mut page_dict)) =
            resolve_ref(&version, Some(&Value::Reference(page_ref)), budget)?
                .map(|(_, v)| copy_for_edit(&v, budget))
                .transpose()?
        else {
            return Ok(false);
        };
        if let Some(bytes) = update_contents {
            let new_stream = write_new_flate_stream(transaction, &version, &bytes, budget)?;
            #[expect(
                clippy::disallowed_methods,
                reason = "inserts only the fixed /Contents key onto the page dictionary"
            )]
            page_dict.insert(Name::from("Contents"), Value::Reference(new_stream));
        }
        if let Some(res) = pruned_page_res {
            #[expect(
                clippy::disallowed_methods,
                reason = "inserts only the fixed /Resources key onto the page dictionary"
            )]
            page_dict.insert(Name::from("Resources"), Value::Dict(res));
        }
        transaction.write(page_ref.number(), &Value::Dict(page_dict), budget)?;
    }

    for edit in appearance_edits.into_vec() {
        apply_appearance_edit(transaction, &version, edit, budget)?;
    }

    Ok(true)
}

struct PageEdit {
    page_ref: Option<Reference>,
    update_contents: Option<Vec<u8>>,
    resources: Option<Dict>,
}

fn page_content_xrefs(
    version: &Version,
    page: &Page,
    budget: &Budget,
    out: &mut BudgetVec<'_, u32>,
) -> Result<()> {
    let Some(contents_resolved) = resolve(version, page.dict().get("Contents"), budget)? else {
        return Ok(());
    };
    match contents_resolved.as_value() {
        Value::Stream(_) => {
            if let Some(r) = contents_resolved.reference() {
                out.try_push(r.number())?;
            }
        }
        Value::Array(items) => {
            for item in items.iter() {
                if let Value::Reference(r) = item
                    && let Some((_, val)) =
                        resolve_ref(version, Some(&Value::Reference(*r)), budget)?
                    && matches!(&*val, Value::Stream(_))
                {
                    out.try_push(r.number())?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Returns `(stream_ref, collapse_array)` when `page`'s `/Contents` is a single
/// unshared inline-cleanable stream without an external `/F` file entry.
fn inline_cleanable_stream(
    version: &Version,
    page: &Page,
    unshared_xrefs: &HashSet<u32>,
    budget: &Budget,
) -> Result<Option<(Reference, bool)>> {
    let Some(contents_resolved) = resolve(version, page.dict().get("Contents"), budget)? else {
        return Ok(None);
    };
    let (stream_ref, stream_val, collapse_array) = match contents_resolved.as_value() {
        Value::Stream(_) => {
            let Some(r) = contents_resolved.reference() else {
                return Ok(None);
            };
            let Some((_, val)) = resolve_ref(version, Some(&Value::Reference(r)), budget)? else {
                return Ok(None);
            };
            (r, val, false)
        }
        Value::Array(items) if items.len() == 1 => {
            let Some(Value::Reference(r)) = items.get(0) else {
                return Ok(None);
            };
            let Some((_, val)) = resolve_ref(version, Some(&Value::Reference(*r)), budget)? else {
                return Ok(None);
            };
            if !matches!(&*val, Value::Stream(_)) {
                return Ok(None);
            }
            (*r, val, true)
        }
        _ => return Ok(None),
    };
    if !unshared_xrefs.contains(&stream_ref.number()) {
        return Ok(None);
    }
    let Value::Stream(stream) = &*stream_val else {
        return Ok(None);
    };
    if stream
        .dict()
        .entries()
        .iter()
        .any(|(k, _)| k.as_bytes() == b"F")
    {
        return Ok(None);
    }
    Ok(Some((stream_ref, collapse_array)))
}

/// Cleans every page's content and (when `annotations` is true) appearance
/// streams in `transaction`.
///
/// Unshared single-stream page contents are rewritten in place so their object
/// numbers remain intact; multi-stream or shared contents are replaced with a
/// new stream and mapped in the returned `Vec<(old_xref, Vec<new_xref>)>`.
pub fn clean_document(
    transaction: &mut Transaction,
    index: &PageIndex,
    annotations: bool,
    max_appearances: usize,
    budget: &Budget,
) -> Result<Vec<(u32, Vec<u32>)>> {
    let version = transaction.snapshot();
    let mut page_edits: BudgetVec<'_, PageEdit> = BudgetVec::new(budget);
    let mut seen_appearances = HashSet::new();
    let mut appearance_edits: BudgetVec<'_, AppearanceEdit> = BudgetVec::new(budget);

    for page in index.pages() {
        budget.poll()?;
        let content = PageContent::read(&mut Reads::new(&version, budget), page)?;
        let cleaned_page = clean_operations(content.operations(), budget)?;
        let (_, res_val) = page_resources(&version, page, false, budget)?;
        let pruned_page_res = match res_val.as_deref() {
            Some(res) => prune_resources(&version, res, &cleaned_page.usage, budget)?,
            None => None,
        };
        let update_contents = (page
            .dict()
            .entries()
            .iter()
            .any(|(k, _)| k.as_bytes() == b"Contents")
            || cleaned_page.has_ops)
            .then_some(cleaned_page.bytes);
        if update_contents.is_some() || pruned_page_res.is_some() {
            page_edits.try_push(PageEdit {
                page_ref: page.object(),
                update_contents,
                resources: pruned_page_res,
            })?;
        }
        if annotations {
            let mut ap_refs = BudgetVec::new(budget);
            collect_page_appearances(
                &version,
                page,
                max_appearances,
                false,
                &mut seen_appearances,
                &mut ap_refs,
                budget,
            )?;
            for &ap_ref in ap_refs.iter() {
                budget.poll()?;
                if let Some(edit) = prepare_appearance_edit(&version, ap_ref, budget)? {
                    appearance_edits.try_push(edit)?;
                }
            }
        }
    }

    if page_edits.is_empty() && appearance_edits.is_empty() {
        return Ok(Vec::new());
    }

    let mut content_counts: HashMap<u32, usize> = HashMap::new();
    let mut xrefs = BudgetVec::new(budget);
    for page in index.pages() {
        budget.poll()?;
        xrefs.clear();
        page_content_xrefs(&version, page, budget, &mut xrefs)?;
        for &xref in xrefs.iter() {
            let next = content_counts.get(&xref).copied().unwrap_or(0) + 1;
            try_insert_map(&mut content_counts, xref, next, budget)?;
        }
    }
    let mut unshared_xrefs = HashSet::new();
    for (&xref, &count) in &content_counts {
        if count == 1 && !seen_appearances.contains(&xref) {
            try_insert_set(&mut unshared_xrefs, xref, budget)?;
        }
    }

    let mut remap: HashMap<u32, Vec<u32>> = HashMap::new();
    for edit in page_edits.into_vec() {
        budget.poll()?;
        // Find matching page in `index` by object ref (or sequentially if direct).
        let page = match edit.page_ref {
            Some(r) => index.index_of(r).map(|at| &index.pages()[at]),
            None => None,
        };
        let mut new_contents_ref: Option<Reference> = None;
        if let Some(bytes) = edit.update_contents {
            if let Some(p) = page
                && let Some((stream_ref, collapse_array)) =
                    inline_cleanable_stream(&version, p, &unshared_xrefs, budget)?
            {
                if let Some((_, val)) =
                    resolve_ref(&version, Some(&Value::Reference(stream_ref)), budget)?
                    && let Value::Stream(orig) = &*val
                {
                    let Value::Stream(mut stream) =
                        copy_for_edit(&Value::Stream(orig.clone()), budget)?
                    else {
                        unreachable!("copied Stream stays Stream");
                    };
                    write_flate_stream_data(&version, &mut stream, &bytes, budget)?;
                    stream.dict_mut().remove("DL");
                    transaction.write(stream_ref.number(), &Value::Stream(stream), budget)?;
                    if collapse_array {
                        new_contents_ref = Some(stream_ref);
                    }
                }
            } else {
                let mut old_xrefs = BudgetVec::new(budget);
                if let Some(p) = page {
                    page_content_xrefs(&version, p, budget, &mut old_xrefs)?;
                }
                let created = write_new_flate_stream(transaction, &version, &bytes, budget)?;
                new_contents_ref = Some(created);
                for &old_xref in old_xrefs.iter() {
                    if let Some(list) = remap.get_mut(&old_xref) {
                        if !list.contains(&created.number()) {
                            budget.charge(LimitCode::MemorySize, 8)?;
                            #[expect(
                                clippy::disallowed_methods,
                                reason = "remap entry bounded by total page count"
                            )]
                            list.push(created.number());
                        }
                    } else {
                        let mut targets = BudgetVec::new(budget);
                        targets.try_push(created.number())?;
                        try_insert_map(&mut remap, old_xref, targets.into_vec(), budget)?;
                    }
                }
            }
        }
        if (new_contents_ref.is_some() || edit.resources.is_some())
            && let Some(page_ref) = edit.page_ref
            && let Some((_, val)) =
                resolve_ref(&version, Some(&Value::Reference(page_ref)), budget)?
        {
            let Value::Dict(mut page_dict) = copy_for_edit(&val, budget)? else {
                continue;
            };
            if let Some(contents_ref) = new_contents_ref {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inserts only the fixed /Contents key onto the page dictionary"
                )]
                page_dict.insert(Name::from("Contents"), Value::Reference(contents_ref));
            }
            if let Some(res) = edit.resources {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inserts only the fixed /Resources key onto the page dictionary"
                )]
                page_dict.insert(Name::from("Resources"), Value::Dict(res));
            }
            transaction.write(page_ref.number(), &Value::Dict(page_dict), budget)?;
        }
    }

    for edit in appearance_edits.into_vec() {
        apply_appearance_edit(transaction, &version, edit, budget)?;
    }

    let mut out = BudgetVec::new(budget);
    out.try_reserve_exact(remap.len())?;
    for (k, v) in remap {
        out.try_push((k, v))?;
    }
    Ok(out.into_vec())
}
