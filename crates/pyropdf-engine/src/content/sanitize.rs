//! Document sanitization: remove active/hidden content in one transaction.
//!
//! Mirrors `python/pyropdf/_sanitize.py` using the shared bounded
//! content-stream and resource walker (DESIGN.md F5, F6).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use pyropdf_store::budget::{Budget, BudgetVec, LimitCode, try_insert_map, try_insert_set};
use pyropdf_store::memo::Reads;
use pyropdf_store::pages::PageIndex;
use pyropdf_store::refs::copy_for_edit;
use pyropdf_store::value::{Array, Bytes, Dict, Name, Reference, Stream, Value};
use pyropdf_store::version::{Transaction, Version};
use pyropdf_store::{LimitExceeded, Result};

use super::Operations;
use super::page::PageContent;
use super::serialize::{append_chunk, append_operation, check_content_output_size};
use super::walk::{
    Resolved, all_object_numbers, collect_page_appearances, dict_or_stream_dict, page_resources,
    parse_stream_operations, resolve, resolve_ref, write_flate_stream_data,
};

/// Maximum actions followed along a `/Next` chain.
const MAX_ACTION_CHAIN: usize = 256;

/// Text rendering mode 3 neither fills nor strokes (ISO 32000-2 table 104).
const INVISIBLE_TEXT_MODE: i64 = 3;

/// Annotation subtypes removed by `comments=True`.
const COMMENT_SUBTYPES: [&[u8]; 19] = [
    b"Text",
    b"FreeText",
    b"Line",
    b"Square",
    b"Circle",
    b"Polygon",
    b"PolyLine",
    b"Highlight",
    b"Underline",
    b"Squiggly",
    b"StrikeOut",
    b"Caret",
    b"Ink",
    b"Stamp",
    b"FileAttachment",
    b"Sound",
    b"Redact",
    b"Projection",
    b"Popup",
];

/// Options controlling which kinds [`sanitize`] removes.
#[derive(Clone, Copy, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors Document.sanitize keyword flags"
)]
pub struct SanitizeOptions {
    pub javascript: bool,
    pub actions: bool,
    pub attachments: bool,
    pub metadata: bool,
    pub comments: bool,
    pub hidden_text: bool,
    pub max_forms: usize,
}

/// Counts of removed items for each enabled kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SanitizeCounts {
    pub javascript: usize,
    pub actions: usize,
    pub attachments: usize,
    pub metadata: usize,
    pub comments: usize,
    pub hidden_text: usize,
}

/// Removes the chosen kinds of active or hidden content in `transaction`.
///
/// Any refusal (such as `SanitizeActionChain`, `SanitizeForms`,
/// `ContentInputSize`, `MemorySize`, `Deadline`, or `Cancelled`) returns an
/// error so the caller can roll back or drop `transaction`.
pub fn sanitize(
    transaction: &mut Transaction,
    index: &PageIndex,
    options: SanitizeOptions,
    budget: &Budget,
) -> Result<SanitizeCounts> {
    let mut counts = SanitizeCounts::default();
    if options.javascript {
        counts.javascript = remove_actions(transaction, index, true, budget)?;
    }
    if options.actions {
        counts.actions = remove_actions(transaction, index, false, budget)?;
    }
    if options.attachments {
        counts.attachments = remove_attachments(transaction, index, budget)?;
    }
    if options.metadata {
        counts.metadata = remove_metadata(transaction, index, budget)?;
    }
    if options.comments {
        counts.comments = remove_annotations(transaction, index, &COMMENT_SUBTYPES, budget)?;
    }
    if options.hidden_text {
        counts.hidden_text = remove_hidden_text(transaction, index, options.max_forms, budget)?;
    }
    Ok(counts)
}

/// Visits every indirect `Dict` and `Stream` in the current transaction
/// version, plus every direct annotation `Dict` in each page's `/Annots`.
fn visit_dictionaries(
    transaction: &mut Transaction,
    index: &PageIndex,
    budget: &Budget,
    mut edit: impl FnMut(&mut Transaction, &Version, Option<u32>, &mut Dict) -> Result<bool>,
) -> Result<()> {
    let initial = transaction.snapshot();
    let numbers = all_object_numbers(&initial, budget)?;
    drop(initial);
    for (idx, &number) in numbers.iter().enumerate() {
        if idx.is_multiple_of(256) {
            budget.poll()?;
        }
        let version = transaction.snapshot();
        let Some(object) = version.get(number, budget)? else {
            continue;
        };
        match &**object.value() {
            Value::Dict(_) => {
                let Value::Dict(mut dict) = copy_for_edit(object.value(), budget)? else {
                    continue;
                };
                if edit(transaction, &version, Some(number), &mut dict)? {
                    transaction.write(number, &Value::Dict(dict), budget)?;
                }
            }
            Value::Stream(_) => {
                let Value::Stream(mut stream) = copy_for_edit(object.value(), budget)? else {
                    continue;
                };
                if edit(transaction, &version, Some(number), stream.dict_mut())? {
                    transaction.write(number, &Value::Stream(stream), budget)?;
                }
            }
            _ => {}
        }
    }

    // Visit direct annotation dictionaries inside each page's `/Annots` array.
    for page in index.pages() {
        budget.poll()?;
        let Some(page_ref) = page.object() else {
            continue;
        };
        let page_version = transaction.snapshot();
        let Some((_, page_val)) =
            resolve_ref(&page_version, Some(&Value::Reference(page_ref)), budget)?
        else {
            continue;
        };
        let Value::Dict(page_dict_ref) = &*page_val else {
            continue;
        };
        let Some(annots_raw) = page_dict_ref.get("Annots") else {
            continue;
        };
        match annots_raw {
            Value::Reference(annots_ref) => {
                let Some((resolved_ref, annots_val)) =
                    resolve_ref(&page_version, Some(&Value::Reference(*annots_ref)), budget)?
                else {
                    continue;
                };
                if !matches!(&*annots_val, Value::Array(_)) {
                    continue;
                }
                let Value::Array(mut annots) = copy_for_edit(&annots_val, budget)? else {
                    continue;
                };
                let mut changed = false;
                for item in annots.iter_mut() {
                    if let Value::Dict(dict) = item {
                        let item_version = transaction.snapshot();
                        changed |= edit(transaction, &item_version, None, dict)?;
                    }
                }
                if changed && let Some(target_ref) = resolved_ref {
                    transaction.write(target_ref.number(), &Value::Array(annots), budget)?;
                }
            }
            Value::Array(_) => {
                let Value::Array(mut annots) = copy_for_edit(annots_raw, budget)? else {
                    continue;
                };
                let mut changed = false;
                for item in annots.iter_mut() {
                    if let Value::Dict(dict) = item {
                        let item_version = transaction.snapshot();
                        changed |= edit(transaction, &item_version, None, dict)?;
                    }
                }
                if changed {
                    let latest_version = transaction.snapshot();
                    let Some((_, latest_page_val)) =
                        resolve_ref(&latest_version, Some(&Value::Reference(page_ref)), budget)?
                    else {
                        continue;
                    };
                    let Value::Dict(mut page_dict) = copy_for_edit(&latest_page_val, budget)?
                    else {
                        continue;
                    };
                    if let Some(slot) = page_dict.get_mut("Annots") {
                        *slot = Value::Array(annots);
                        transaction.write(page_ref.number(), &Value::Dict(page_dict), budget)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn non_action_a(version: &Version, dict: &Dict, budget: &Budget) -> Result<bool> {
    let kind = resolve(version, dict.get("Type"), budget)?;
    if matches!(
        kind.as_ref().map(Resolved::as_value),
        Some(Value::Name(name)) if name.as_bytes() == b"StructElem"
    ) {
        return Ok(true);
    }
    if kind.is_none()
        && dict.entries().iter().any(|(k, _)| k.as_bytes() == b"S")
        && dict.entries().iter().any(|(k, _)| k.as_bytes() == b"P")
        && !dict
            .entries()
            .iter()
            .any(|(k, _)| k.as_bytes() == b"Subtype")
    {
        return Ok(true);
    }
    let subtype = resolve(version, dict.get("Subtype"), budget)?;
    Ok(matches!(
        subtype.as_ref().map(Resolved::as_value),
        Some(Value::Name(name)) if name.as_bytes() == b"Movie"
    ))
}

fn admit_chain_node(
    seen: &mut HashSet<u32>,
    xref: Option<u32>,
    count: usize,
    budget: &Budget,
) -> Result<Option<usize>> {
    if let Some(num) = xref {
        if seen.contains(&num) {
            return Ok(None);
        }
        try_insert_set(seen, num, budget)?;
    }
    let next_count = count + 1;
    let max_u64 = u64::try_from(MAX_ACTION_CHAIN).unwrap_or(u64::MAX);
    budget.check(LimitCode::SanitizeActionChain, next_count as u64)?;
    if next_count > MAX_ACTION_CHAIN {
        return Err(LimitExceeded::over(
            LimitCode::SanitizeActionChain,
            max_u64,
            next_count as u64,
        )
        .into());
    }
    Ok(Some(next_count))
}

fn has_javascript(version: &Version, action: &Value, budget: &Budget) -> Result<bool> {
    let mut pending: BudgetVec<'_, Value> = BudgetVec::new(budget);
    pending.try_push(copy_for_edit(action, budget)?)?;
    let mut seen = HashSet::new();
    let mut count = 0_usize;

    while let Some(item) = pending.pop() {
        budget.poll()?;
        let xref = match &item {
            Value::Reference(r) => Some(r.number()),
            _ => None,
        };
        let resolved = match resolve_ref(version, Some(&item), budget)? {
            Some((_, val)) => val,
            None => continue,
        };
        match &*resolved {
            Value::Array(arr) => {
                let Some(next_count) = admit_chain_node(&mut seen, xref, count, budget)? else {
                    continue;
                };
                count = next_count;
                let max_pending = MAX_ACTION_CHAIN * 2;
                let total = pending.len().saturating_add(arr.len());
                if total > max_pending {
                    return Err(LimitExceeded::over(
                        LimitCode::SanitizeActionChain,
                        u64::try_from(MAX_ACTION_CHAIN).unwrap_or(u64::MAX),
                        u64::try_from(total).unwrap_or(u64::MAX),
                    )
                    .into());
                }
                for elem in arr.iter() {
                    pending.try_push(copy_for_edit(elem, budget)?)?;
                }
            }
            Value::Dict(dict) => {
                let Some(next_count) = admit_chain_node(&mut seen, xref, count, budget)? else {
                    continue;
                };
                count = next_count;
                let s_val = resolve(version, dict.get("S"), budget)?;
                if matches!(
                    s_val.as_ref().map(Resolved::as_value),
                    Some(Value::Name(name)) if name.as_bytes() == b"JavaScript"
                ) {
                    return Ok(true);
                }
                if let Some(next_val) = dict.get("Next") {
                    pending.try_push(copy_for_edit(next_val, budget)?)?;
                }
            }
            _ => {}
        }
    }
    Ok(false)
}

fn is_doomed_action(
    version: &Version,
    action: &Value,
    javascript_only: bool,
    budget: &Budget,
) -> Result<bool> {
    if javascript_only {
        return has_javascript(version, action, budget);
    }
    let Some(resolved) = resolve(version, Some(action), budget)? else {
        return Ok(false);
    };
    Ok(matches!(
        resolved.as_value(),
        Value::Dict(_) | Value::Stream(_)
    ))
}

fn remove_actions(
    transaction: &mut Transaction,
    index: &PageIndex,
    javascript_only: bool,
    budget: &Budget,
) -> Result<usize> {
    let mut removed = 0_usize;
    visit_dictionaries(
        transaction,
        index,
        budget,
        |tx, version, self_number, dict| {
            let mut changed = false;
            let skip_a = non_action_a(version, dict, budget)?;
            let keys: &[&str] = if skip_a {
                &["OpenAction"]
            } else {
                &["A", "OpenAction"]
            };
            for &key in keys {
                if let Some(val) = dict.get(key)
                    && is_doomed_action(version, val, javascript_only, budget)?
                {
                    dict.remove(key);
                    removed += 1;
                    changed = true;
                }
            }

            if let Some(aa_raw) = dict.get("AA").cloned()
                && let Some((maybe_ref, aa_val)) = resolve_ref(version, Some(&aa_raw), budget)?
                && matches!(&*aa_val, Value::Dict(_) | Value::Stream(_))
            {
                let is_self_aa = maybe_ref.is_some_and(|r| Some(r.number()) == self_number);
                let mut doomed_keys: BudgetVec<'_, Name> = BudgetVec::new(budget);
                let mut aa_is_empty = false;
                let aa_dict_opt = if is_self_aa {
                    Some(&*dict)
                } else {
                    dict_or_stream_dict(&aa_val)
                };
                if let Some(aa_dict) = aa_dict_opt {
                    aa_is_empty = aa_dict.is_empty();
                    for (trigger_key, trigger_val) in aa_dict.iter() {
                        if is_doomed_action(version, trigger_val, javascript_only, budget)? {
                            doomed_keys.try_push(trigger_key.clone())?;
                        }
                    }
                }
                if !doomed_keys.is_empty() {
                    removed += doomed_keys.len();
                    match maybe_ref {
                        Some(aa_ref) if Some(aa_ref.number()) == self_number => {
                            for key in doomed_keys.iter() {
                                dict.remove(key.as_bytes());
                            }
                            if dict.is_empty() {
                                dict.remove("AA");
                            }
                            changed = true;
                        }
                        Some(aa_ref) => {
                            let is_empty = match copy_for_edit(&aa_val, budget)? {
                                Value::Dict(mut triggers) => {
                                    for key in doomed_keys.iter() {
                                        triggers.remove(key.as_bytes());
                                    }
                                    let empty = triggers.is_empty();
                                    tx.write(aa_ref.number(), &Value::Dict(triggers), budget)?;
                                    empty
                                }
                                Value::Stream(mut stream) => {
                                    for key in doomed_keys.iter() {
                                        stream.dict_mut().remove(key.as_bytes());
                                    }
                                    let empty = stream.dict().is_empty();
                                    tx.write(aa_ref.number(), &Value::Stream(stream), budget)?;
                                    empty
                                }
                                _ => false,
                            };
                            if is_empty {
                                dict.remove("AA");
                                changed = true;
                            }
                        }
                        None => {
                            if let Some(Value::Dict(triggers)) = dict.get_mut("AA") {
                                for key in doomed_keys.iter() {
                                    triggers.remove(key.as_bytes());
                                }
                                if triggers.is_empty() {
                                    dict.remove("AA");
                                }
                                changed = true;
                            }
                        }
                    }
                } else if aa_is_empty && matches!(&*aa_val, Value::Dict(_)) {
                    dict.remove("AA");
                    changed = true;
                }
            }
            Ok(changed)
        },
    )?;

    // Remove `/Catalog/Names/JavaScript`.
    let version = transaction.snapshot();
    if let Some((Some(catalog_ref), catalog_val)) =
        resolve_ref(&version, version.trailer().get("Root"), budget)?
        && let Value::Dict(mut catalog) = copy_for_edit(&catalog_val, budget)?
        && remove_named_tree_entry(transaction, &version, &mut catalog, "JavaScript", budget)?
    {
        transaction.write(catalog_ref.number(), &Value::Dict(catalog), budget)?;
        removed += 1;
    } else if let Some((Some(catalog_ref), catalog_val)) =
        resolve_ref(&version, version.trailer().get("Root"), budget)?
        && let Value::Dict(catalog) = &*catalog_val
        && let Some((Some(names_ref), names_val)) =
            resolve_ref(&version, catalog.get("Names"), budget)?
        && let Value::Dict(mut names) = copy_for_edit(&names_val, budget)?
        && names.remove("JavaScript").is_some()
    {
        let _ = catalog_ref;
        transaction.write(names_ref.number(), &Value::Dict(names), budget)?;
        removed += 1;
    }
    Ok(removed)
}

/// Removes `key` from a direct `/Names` dictionary inside `catalog`.
/// Indirect `/Names` dictionaries are handled by the caller when this returns `Ok(false)`.
fn remove_named_tree_entry(
    _transaction: &mut Transaction,
    _version: &Version,
    catalog: &mut Dict,
    key: &str,
    _budget: &Budget,
) -> Result<bool> {
    if let Some(Value::Dict(names)) = catalog.get_mut("Names")
        && names.remove(key).is_some()
    {
        return Ok(true);
    }
    Ok(false)
}

fn remove_attachments(
    transaction: &mut Transaction,
    index: &PageIndex,
    budget: &Budget,
) -> Result<usize> {
    let mut removed = 0_usize;
    let version = transaction.snapshot();
    if let Some((Some(catalog_ref), catalog_val)) =
        resolve_ref(&version, version.trailer().get("Root"), budget)?
    {
        let Value::Dict(mut catalog) = copy_for_edit(&catalog_val, budget)? else {
            return Ok(0);
        };
        let mut catalog_changed = false;
        if remove_named_tree_entry(transaction, &version, &mut catalog, "EmbeddedFiles", budget)? {
            removed += 1;
            catalog_changed = true;
        } else if let Some((Some(names_ref), names_val)) =
            resolve_ref(&version, catalog.get("Names"), budget)?
            && let Value::Dict(mut names) = copy_for_edit(&names_val, budget)?
            && names.remove("EmbeddedFiles").is_some()
        {
            if names_ref.number() == catalog_ref.number() {
                catalog.remove("EmbeddedFiles");
                catalog_changed = true;
            } else {
                transaction.write(names_ref.number(), &Value::Dict(names), budget)?;
            }
            removed += 1;
        }
        if catalog.remove("Collection").is_some() {
            removed += 1;
            catalog_changed = true;
        }
        if catalog_changed {
            transaction.write(catalog_ref.number(), &Value::Dict(catalog), budget)?;
        }
    }

    visit_dictionaries(
        transaction,
        index,
        budget,
        |_tx, _version, _self_number, dict| {
            if dict.remove("AF").is_some() {
                removed += 1;
                return Ok(true);
            }
            Ok(false)
        },
    )?;

    Ok(removed + remove_annotations(transaction, index, &[b"FileAttachment"], budget)?)
}

fn remove_metadata(
    transaction: &mut Transaction,
    index: &PageIndex,
    budget: &Budget,
) -> Result<usize> {
    let mut removed = 0_usize;
    let mut trailer = transaction.version().trailer().clone();
    if trailer.remove("Info").is_some() {
        transaction.set_trailer(trailer, budget)?;
        removed += 1;
    }
    visit_dictionaries(
        transaction,
        index,
        budget,
        |_tx, _version, _self_number, dict| {
            let mut changed = false;
            for key in ["Metadata", "PieceInfo"] {
                if dict.remove(key).is_some() {
                    removed += 1;
                    changed = true;
                }
            }
            Ok(changed)
        },
    )?;
    Ok(removed)
}

fn remove_annotations(
    transaction: &mut Transaction,
    index: &PageIndex,
    subtypes: &[&[u8]],
    budget: &Budget,
) -> Result<usize> {
    let mut removed = 0_usize;
    for page in index.pages() {
        budget.poll()?;
        let version = transaction.snapshot();
        let Some(page_ref) = page.object() else {
            continue;
        };
        let Some((_, page_val)) = resolve_ref(&version, Some(&Value::Reference(page_ref)), budget)?
        else {
            continue;
        };
        let Value::Dict(page_dict_ref) = &*page_val else {
            continue;
        };
        let Some(annots_raw) = page_dict_ref.get("Annots") else {
            continue;
        };
        let Some((maybe_annots_ref, annots_val)) = resolve_ref(&version, Some(annots_raw), budget)?
        else {
            continue;
        };
        let Value::Array(annots) = &*annots_val else {
            continue;
        };
        let mut kept: BudgetVec<'_, Value> = BudgetVec::new(budget);
        for item in annots.iter() {
            let drop_item = match resolve(&version, Some(item), budget)? {
                Some(res) => match res.as_dict() {
                    Some(d) => match resolve(&version, d.get("Subtype"), budget)? {
                        Some(sub) => matches!(
                            sub.as_value(),
                            Value::Name(name) if subtypes.contains(&name.as_bytes())
                        ),
                        None => false,
                    },
                    None => false,
                },
                None => false,
            };
            if !drop_item {
                kept.try_push(copy_for_edit(item, budget)?)?;
            }
        }
        if kept.len() == annots.len() {
            continue;
        }
        removed += annots.len() - kept.len();
        if kept.is_empty() {
            let Value::Dict(mut page_dict) = copy_for_edit(&page_val, budget)? else {
                continue;
            };
            page_dict.remove("Annots");
            transaction.write(page_ref.number(), &Value::Dict(page_dict), budget)?;
        } else if let Some(annots_ref) = maybe_annots_ref {
            transaction.write(
                annots_ref.number(),
                &Value::Array(Array::from(kept.into_vec())),
                budget,
            )?;
        } else {
            let Value::Dict(mut page_dict) = copy_for_edit(&page_val, budget)? else {
                continue;
            };
            #[expect(
                clippy::disallowed_methods,
                reason = "replaces only the fixed /Annots key on the page dictionary"
            )]
            page_dict.insert(
                Name::from("Annots"),
                Value::Array(Array::from(kept.into_vec())),
            );
            transaction.write(page_ref.number(), &Value::Dict(page_dict), budget)?;
        }
    }
    Ok(removed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryMode {
    Unseen,
    Single(i64),
    Mixed,
}

impl EntryMode {
    const fn merge(self, mode: Option<i64>) -> Self {
        match (self, mode) {
            (Self::Unseen, Some(m)) => Self::Single(m),
            (Self::Unseen, None) => Self::Mixed,
            (Self::Single(a), Some(b)) if a == b => Self::Single(a),
            _ => Self::Mixed,
        }
    }

    const fn as_option(self) -> Option<i64> {
        match self {
            Self::Single(m) => Some(m),
            Self::Unseen | Self::Mixed => None,
        }
    }
}

enum VisibleItem {
    Original(usize),
    Tw(usize),
    Tc(usize),
    TStar,
}

struct VisibleResult<'b> {
    rewritten: Option<Vec<u8>>,
    removed: usize,
    painted: BudgetVec<'b, (Name, Option<i64>)>,
}

fn visible_operations<'b>(
    ops: &Operations,
    initial_mode: Option<i64>,
    collect_rewrite: bool,
    budget: &'b Budget,
) -> Result<VisibleResult<'b>> {
    let mut mode = initial_mode;
    let mut saved: BudgetVec<'_, Option<i64>> = BudgetVec::new(budget);
    let mut painted: BudgetVec<'_, (Name, Option<i64>)> = BudgetVec::new(budget);
    let mut items: BudgetVec<'_, VisibleItem> = BudgetVec::new(budget);
    let mut removed = 0_usize;

    for (index, op) in ops.operations().iter().enumerate() {
        if index.is_multiple_of(256) {
            budget.poll()?;
        }
        let is_inline = op.image_span().is_some();
        let operator = ops.operator(op);
        let operands = ops.operands(op);

        if !is_inline && operator == b"q" {
            saved.try_push(mode)?;
        } else if !is_inline && operator == b"Q" && !saved.is_empty() {
            mode = saved.pop().flatten();
        } else if !is_inline
            && operator == b"Tr"
            && let Some(Value::Integer(value)) = operands.first()
        {
            mode = Some(*value);
        } else if !is_inline
            && operator == b"Do"
            && let Some(Value::Name(name)) = operands.first()
        {
            painted.try_push((name.clone(), mode))?;
        } else if !is_inline
            && matches!(operator, b"Tj" | b"TJ" | b"'" | b"\"")
            && mode == Some(INVISIBLE_TEXT_MODE)
        {
            removed += 1;
            if collect_rewrite {
                if operator == b"\"" && operands.len() >= 2 {
                    items.try_push(VisibleItem::Tw(index))?;
                    items.try_push(VisibleItem::Tc(index))?;
                }
                if operator == b"'" || operator == b"\"" {
                    items.try_push(VisibleItem::TStar)?;
                }
            }
            continue;
        }

        if collect_rewrite {
            items.try_push(VisibleItem::Original(index))?;
        }
    }

    let rewritten = if collect_rewrite && removed > 0 {
        let mut out: BudgetVec<'_, u8> = BudgetVec::new(budget);
        let mut scratch: BudgetVec<'_, u8> = BudgetVec::new(budget);
        let mut after_image = false;
        for (i, item) in items.iter().enumerate() {
            if i.is_multiple_of(256) {
                budget.poll()?;
            }
            match *item {
                VisibleItem::Original(idx) => {
                    let op = &ops.operations()[idx];
                    append_chunk(&mut out, ops.bytes(op), after_image, budget)?;
                    after_image = op.image_span().is_some();
                }
                VisibleItem::Tw(idx) => {
                    let operands = ops.operands(&ops.operations()[idx]);
                    append_operation(
                        &mut out,
                        &mut scratch,
                        b"Tw",
                        &operands[..1],
                        after_image,
                        budget,
                    )?;
                    after_image = false;
                }
                VisibleItem::Tc(idx) => {
                    let operands = ops.operands(&ops.operations()[idx]);
                    append_operation(
                        &mut out,
                        &mut scratch,
                        b"Tc",
                        &operands[1..2],
                        after_image,
                        budget,
                    )?;
                    after_image = false;
                }
                VisibleItem::TStar => {
                    append_operation(&mut out, &mut scratch, b"T*", &[], after_image, budget)?;
                    after_image = false;
                }
            }
        }
        if !ops.tail().is_empty() {
            append_chunk(&mut out, ops.tail(), after_image, budget)?;
        }
        check_content_output_size(out.len(), budget)?;
        Some(out.into_vec())
    } else {
        None
    };

    Ok(VisibleResult {
        rewritten,
        removed,
        painted,
    })
}

struct FormEntry {
    stream_ref: Reference,
    mode: EntryMode,
    resources: Option<Arc<Value>>,
}

struct FormsWorklist<'a> {
    version: &'a Version,
    budget: &'a Budget,
    max_forms: usize,
    entries: BudgetVec<'a, FormEntry>,
    by_number: HashMap<u32, usize>,
    pending: BudgetVec<'a, usize>,
}

impl<'a> FormsWorklist<'a> {
    fn new(version: &'a Version, max_forms: usize, budget: &'a Budget) -> Self {
        Self {
            version,
            budget,
            max_forms,
            entries: BudgetVec::new(budget),
            by_number: HashMap::new(),
            pending: BudgetVec::new(budget),
        }
    }

    fn enter(
        &mut self,
        form_ref: Reference,
        form_stream: &Stream,
        mode: Option<i64>,
        inherited_resources: Option<Arc<Value>>,
    ) -> Result<()> {
        let idx = if let Some(&idx) = self.by_number.get(&form_ref.number()) {
            idx
        } else {
            let max_u64 = u64::try_from(self.max_forms).unwrap_or(u64::MAX);
            if self.entries.len() >= self.max_forms {
                return Err(LimitExceeded::over(
                    LimitCode::SanitizeForms,
                    max_u64,
                    u64::try_from(self.entries.len() + 1).unwrap_or(u64::MAX),
                )
                .into());
            }
            self.budget
                .check(LimitCode::SanitizeForms, (self.entries.len() + 1) as u64)?;
            self.budget.charge(LimitCode::MemorySize, 256)?;
            let own = resolve_ref(
                self.version,
                form_stream.dict().get("Resources"),
                self.budget,
            )?
            .map(|(_, v)| v)
            .filter(|v| matches!(&**v, Value::Dict(_)));
            let idx = self.entries.len();
            self.entries.try_push(FormEntry {
                stream_ref: form_ref,
                mode: EntryMode::Unseen,
                resources: own.or(inherited_resources),
            })?;
            try_insert_map(&mut self.by_number, form_ref.number(), idx, self.budget)?;
            idx
        };

        let entry = &mut self.entries[idx];
        let merged = entry.mode.merge(mode);
        if merged != entry.mode {
            entry.mode = merged;
            self.pending.try_push(idx)?;
        }
        Ok(())
    }

    fn paint(
        &mut self,
        painted: &[(Name, Option<i64>)],
        resources: Option<&Arc<Value>>,
    ) -> Result<()> {
        let Some(res_val) = resources else {
            return Ok(());
        };
        let Some(res_dict) = dict_or_stream_dict(res_val) else {
            return Ok(());
        };
        let Some(xobj_resolved) = resolve(self.version, res_dict.get("XObject"), self.budget)?
        else {
            return Ok(());
        };
        let Some(xobjects) = xobj_resolved.as_dict() else {
            return Ok(());
        };
        for (name, mode) in painted {
            let Some(form_raw) = xobjects.get(name.as_bytes()) else {
                continue;
            };
            let Some((Some(form_ref), form_val)) =
                resolve_ref(self.version, Some(form_raw), self.budget)?
            else {
                continue;
            };
            let Value::Stream(form_stream) = &*form_val else {
                continue;
            };
            let subtype = resolve(self.version, form_stream.dict().get("Subtype"), self.budget)?;
            if matches!(
                subtype.as_ref().map(Resolved::as_value),
                Some(Value::Name(n)) if n.as_bytes() == b"Form"
            ) {
                self.enter(form_ref, form_stream, *mode, resources.cloned())?;
            }
        }
        Ok(())
    }
}

fn remove_hidden_text(
    transaction: &mut Transaction,
    index: &PageIndex,
    max_forms: usize,
    budget: &Budget,
) -> Result<usize> {
    let mut removed = 0_usize;
    let version = transaction.snapshot();
    let mut forms = FormsWorklist::new(&version, max_forms, budget);
    let mut seen_appearances = HashSet::new();

    for page in index.pages() {
        budget.poll()?;
        let content = PageContent::read(&mut Reads::new(&version, budget), page)?;
        let visible = visible_operations(content.operations(), Some(0), true, budget)?;
        if let Some(bytes) = visible.rewritten
            && let Some(page_ref) = page.object()
            && let Some((_, page_val)) =
                resolve_ref(&version, Some(&Value::Reference(page_ref)), budget)?
            && let Value::Dict(mut page_dict) = copy_for_edit(&page_val, budget)?
        {
            let mut stream = Stream::new(Dict::new(), Bytes::default());
            write_flate_stream_data(&version, &mut stream, &bytes, budget)?;
            let new_ref = transaction.allocate()?;
            transaction.write(new_ref.number(), &Value::Stream(Box::new(stream)), budget)?;
            #[expect(
                clippy::disallowed_methods,
                reason = "inserts only the fixed /Contents key onto the page dictionary"
            )]
            page_dict.insert(Name::from("Contents"), Value::Reference(new_ref));
            transaction.write(page_ref.number(), &Value::Dict(page_dict), budget)?;
            removed += visible.removed;
        }
        let (_, page_res) = page_resources(&version, page, false, budget)?;
        forms.paint(&visible.painted, page_res.as_ref())?;

        let mut ap_refs = BudgetVec::new(budget);
        collect_page_appearances(
            &version,
            page,
            usize::MAX,
            true,
            &mut seen_appearances,
            &mut ap_refs,
            budget,
        )?;
        for &ap_ref in ap_refs.iter() {
            if let Some((_, ap_val)) =
                resolve_ref(&version, Some(&Value::Reference(ap_ref)), budget)?
                && let Value::Stream(ap_stream) = &*ap_val
            {
                forms.enter(ap_ref, ap_stream, Some(0), None)?;
            }
        }
    }

    while let Some(idx) = forms.pending.pop() {
        budget.poll()?;
        let form_ref = forms.entries[idx].stream_ref;
        let entry_mode = forms.entries[idx].mode.as_option();
        let form_res = forms.entries[idx].resources.clone();
        let Some((_, form_val)) = resolve_ref(&version, Some(&Value::Reference(form_ref)), budget)?
        else {
            continue;
        };
        let Value::Stream(form_stream) = &*form_val else {
            continue;
        };
        let ops = parse_stream_operations(&version, form_stream, false, budget)?;
        let visible = visible_operations(&ops, entry_mode, false, budget)?;
        forms.paint(&visible.painted, form_res.as_ref())?;
    }

    for entry in forms.entries.iter() {
        budget.poll()?;
        let form_ref = entry.stream_ref;
        let entry_mode = entry.mode.as_option();
        let Some((_, form_val)) = resolve_ref(&version, Some(&Value::Reference(form_ref)), budget)?
        else {
            continue;
        };
        let Value::Stream(form_stream) = &*form_val else {
            continue;
        };
        let ops = parse_stream_operations(&version, form_stream, false, budget)?;
        let visible = visible_operations(&ops, entry_mode, true, budget)?;
        if let Some(bytes) = visible.rewritten {
            let Value::Stream(mut stream) = copy_for_edit(&form_val, budget)? else {
                continue;
            };
            write_flate_stream_data(&version, &mut stream, &bytes, budget)?;
            transaction.write(form_ref.number(), &Value::Stream(stream), budget)?;
            removed += visible.removed;
        }
    }

    Ok(removed)
}
