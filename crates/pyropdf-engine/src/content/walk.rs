//! Shared bounded traversal of PDF page resources, annotation appearances,
//! Form XObjects, and content-stream resource usage (DESIGN.md F5, F6).

use std::collections::HashSet;
use std::sync::Arc;

use pyropdf_store::budget::{Budget, BudgetVec, LimitCode, try_insert_set};
use pyropdf_store::pages::{MAX_CHAIN, Page};
use pyropdf_store::refs::copy_for_edit;
use pyropdf_store::value::{Bytes, Dict, Name, Reference, Stream, Value};
use pyropdf_store::version::Version;
use pyropdf_store::{Error, LimitExceeded, Result};

use super::{Operation, Operations};

/// Levels of the page tree that inherited resource lookup climbs.
pub const MAX_TREE_DEPTH: usize = 64;

/// Resource categories referenced by PDF content-stream operators.
pub const RESOURCE_CATEGORIES: [&str; 7] = [
    "Font",
    "XObject",
    "ExtGState",
    "Shading",
    "ColorSpace",
    "Pattern",
    "Properties",
];

/// Color space names that no resource defines, in operators and inline images.
const FIXED_SPACES: [&[u8]; 9] = [
    b"DeviceGray",
    b"DeviceRGB",
    b"DeviceCMYK",
    b"Pattern",
    b"G",
    b"RGB",
    b"CMYK",
    b"I",
    b"Indexed",
];

/// Color spaces that device color operators use by name (ISO 32000-2 8.6.5.6).
const DEFAULT_SPACES: [&[u8]; 3] = [b"DefaultGray", b"DefaultRGB", b"DefaultCMYK"];

/// Follows up to [`MAX_CHAIN`] references, returning `(last_ref, value)` when
/// resolved to a non-null object.
pub fn resolve_ref(
    version: &Version,
    value: Option<&Value>,
    budget: &Budget,
) -> Result<Option<(Option<Reference>, Arc<Value>)>> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        Value::Null => Ok(None),
        &Value::Reference(mut reference) => {
            for _ in 0..MAX_CHAIN {
                let Some(object) = version
                    .get(reference.number(), budget)?
                    .filter(|object| object.generation() == reference.generation())
                else {
                    return Ok(None);
                };
                match &**object.value() {
                    Value::Null => return Ok(None),
                    Value::Reference(next) => reference = *next,
                    _ => return Ok(Some((Some(reference), Arc::clone(object.value())))),
                }
            }
            Err(Error::malformed(
                "a reference chain is longer than 16 references",
            ))
        }
        other => Ok(Some((None, Arc::new(other.clone())))),
    }
}

/// Resolves a borrowed value without cloning when it is already direct.
pub enum Resolved<'a> {
    Borrowed(&'a Value),
    Indirect(Option<Reference>, Arc<Value>),
}

impl Resolved<'_> {
    #[must_use]
    pub fn as_value(&self) -> &Value {
        match self {
            Self::Borrowed(value) => value,
            Self::Indirect(_, value) => value,
        }
    }

    #[must_use]
    pub const fn reference(&self) -> Option<Reference> {
        match self {
            Self::Borrowed(_) => None,
            Self::Indirect(reference, _) => *reference,
        }
    }

    #[must_use]
    pub fn as_dict(&self) -> Option<&Dict> {
        match self.as_value() {
            Value::Dict(dict) => Some(dict),
            Value::Stream(stream) => Some(stream.dict()),
            _ => None,
        }
    }
}

/// Resolves `value` without cloning direct containers.
pub fn resolve<'a>(
    version: &Version,
    value: Option<&'a Value>,
    budget: &Budget,
) -> Result<Option<Resolved<'a>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        Value::Null => Ok(None),
        &Value::Reference(mut reference) => {
            for _ in 0..MAX_CHAIN {
                let Some(object) = version
                    .get(reference.number(), budget)?
                    .filter(|object| object.generation() == reference.generation())
                else {
                    return Ok(None);
                };
                match &**object.value() {
                    Value::Null => return Ok(None),
                    Value::Reference(next) => reference = *next,
                    _ => {
                        return Ok(Some(Resolved::Indirect(
                            Some(reference),
                            Arc::clone(object.value()),
                        )));
                    }
                }
            }
            Err(Error::malformed(
                "a reference chain is longer than 16 references",
            ))
        }
        other => Ok(Some(Resolved::Borrowed(other))),
    }
}

/// Returns a dictionary's entry as a `Dict` (treating `Stream` as a dict too, matching Python).
#[must_use]
pub fn dict_or_stream_dict(value: &Value) -> Option<&Dict> {
    match value {
        Value::Dict(dict) => Some(dict),
        Value::Stream(stream) => Some(stream.dict()),
        _ => None,
    }
}

/// Returns whether `dict` has `/Subtype` or `/Type` matching `expected` (resolved).
pub fn is_named_entry(
    version: &Version,
    dict: &Dict,
    key: &str,
    expected: &[u8],
    budget: &Budget,
) -> Result<bool> {
    let Some(value) = resolve(version, dict.get(key), budget)? else {
        return Ok(false);
    };
    Ok(matches!(value.as_value(), Value::Name(name) if name.as_bytes() == expected))
}

/// A resolved `/Resources` dictionary together with its identity for memoization.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ScopeId {
    None,
    Indirect(Reference),
    DirectOfPage(Option<Reference>),
    DirectOfStream(Reference),
}

/// Returns the page's own or inherited `/Resources` dictionary and its scope identity.
///
/// Mirrors `_transparency._AnnexQ.page` / `_clean._resources`: climbs `/Parent` up to
/// [`MAX_TREE_DEPTH`] ancestors while checking `object_depth` when `charge_fuel` is true.
pub fn page_resources(
    version: &Version,
    page: &Page,
    charge_fuel: bool,
    budget: &Budget,
) -> Result<(ScopeId, Option<Arc<Value>>)> {
    // Fast path: check own `/Resources` directly on page dict, keeping its Reference if indirect.
    if let Some(raw) = page.dict().get("Resources")
        && let Some((maybe_ref, value)) = resolve_ref(version, Some(raw), budget)?
        && matches!(&*value, Value::Dict(_))
    {
        let scope = match maybe_ref {
            Some(r) => ScopeId::Indirect(r),
            None => ScopeId::DirectOfPage(page.object()),
        };
        return Ok((scope, Some(value)));
    }
    // Walk `/Parent` up to MAX_TREE_DEPTH ancestors looking for a `/Resources` dictionary.
    let mut current: Option<Arc<Value>> = resolve_ref(version, page.dict().get("Parent"), budget)?
        .map(|(_, v)| v)
        .filter(|v| matches!(&**v, Value::Dict(_)));
    let mut depth: u64 = 0;
    while let Some(node) = current {
        depth += 1;
        budget.check(LimitCode::ObjectDepth, depth)?;
        if charge_fuel {
            budget.charge(LimitCode::InterpretationFuel, 1)?;
        }
        if depth > MAX_TREE_DEPTH as u64 {
            return Err(
                LimitExceeded::over(LimitCode::ObjectDepth, MAX_TREE_DEPTH as u64, depth).into(),
            );
        }
        let Value::Dict(dict) = &*node else {
            break;
        };
        if let Some(raw) = dict.get("Resources")
            && let Some((maybe_ref, value)) = resolve_ref(version, Some(raw), budget)?
            && matches!(&*value, Value::Dict(_))
        {
            let scope = match maybe_ref {
                Some(r) => ScopeId::Indirect(r),
                None => ScopeId::DirectOfPage(page.object()),
            };
            return Ok((scope, Some(value)));
        }
        current = resolve_ref(version, dict.get("Parent"), budget)?
            .map(|(_, v)| v)
            .filter(|v| matches!(&**v, Value::Dict(_)));
    }
    Ok((ScopeId::None, None))
}

/// Decodes `stream` in `version` and parses its content operations under `budget`.
///
/// If `charge_ops` is true, also charges `LimitCode::ContentOperationCount` for
/// the parsed operations against the cumulative budget limit.
pub fn parse_stream_operations(
    version: &Version,
    stream: &Stream,
    charge_ops: bool,
    budget: &Budget,
) -> Result<Operations> {
    let data = stream.decoded_in(version, budget)?;
    budget.check(
        LimitCode::ContentInputSize,
        u64::try_from(data.len()).unwrap_or(u64::MAX),
    )?;
    if charge_ops && let Some(cap) = budget.limit(LimitCode::ContentOperationCount) {
        let used = budget.used(LimitCode::ContentOperationCount);
        if used >= cap {
            return Err(LimitExceeded::over(
                LimitCode::ContentOperationCount,
                cap,
                used.saturating_add(1),
            )
            .into());
        }
    }
    let ops = Operations::parse(Bytes::from(data), budget)?;
    if charge_ops {
        budget.charge(
            LimitCode::ContentOperationCount,
            u64::try_from(ops.len()).unwrap_or(u64::MAX),
        )?;
    }
    Ok(ops)
}

/// Collects distinct indirect appearance stream references from `page`'s `/Annots`.
///
/// Enforces `max_appearances` via `LimitCode::AnnotationCount`.
pub fn collect_page_appearances(
    version: &Version,
    page: &Page,
    max_appearances: usize,
    all_ap_keys: bool,
    seen: &mut HashSet<u32>,
    out: &mut BudgetVec<'_, Reference>,
    budget: &Budget,
) -> Result<()> {
    let live_page;
    let page_dict = if let Some(page_ref) = page.object() {
        let Some((_, page_val)) = resolve_ref(version, Some(&Value::Reference(page_ref)), budget)?
        else {
            return Ok(());
        };
        live_page = page_val;
        let Some(dict) = dict_or_stream_dict(&live_page) else {
            return Ok(());
        };
        dict
    } else {
        page.dict()
    };
    let Some(annots_resolved) = resolve(version, page_dict.get("Annots"), budget)? else {
        return Ok(());
    };
    let Value::Array(annots) = annots_resolved.as_value() else {
        return Ok(());
    };
    let max_u64 = u64::try_from(max_appearances).unwrap_or(u64::MAX);
    if annots.len() > max_appearances {
        return Err(LimitExceeded::over(
            LimitCode::AnnotationCount,
            max_u64,
            u64::try_from(annots.len()).unwrap_or(u64::MAX),
        )
        .into());
    }
    budget.check(
        LimitCode::AnnotationCount,
        u64::try_from(annots.len()).unwrap_or(u64::MAX),
    )?;
    let mut visited = 0_usize;
    let visit_cap = max_appearances.saturating_mul(4);
    for annot in annots.iter() {
        budget.poll()?;
        let Some(annot_resolved) = resolve(version, Some(annot), budget)? else {
            continue;
        };
        let Some(annot_dict) = annot_resolved.as_dict() else {
            continue;
        };
        let Some(ap_resolved) = resolve(version, annot_dict.get("AP"), budget)? else {
            continue;
        };
        let Some(ap_dict) = ap_resolved.as_dict() else {
            continue;
        };
        if all_ap_keys {
            for (_, entry_val) in ap_dict.iter() {
                collect_ap_entry(
                    version,
                    entry_val,
                    max_appearances,
                    visit_cap,
                    &mut visited,
                    seen,
                    out,
                    budget,
                )?;
            }
        } else {
            for key in ["N", "R", "D"] {
                if let Some(entry_val) = ap_dict.get(key) {
                    collect_ap_entry(
                        version,
                        entry_val,
                        max_appearances,
                        visit_cap,
                        &mut visited,
                        seen,
                        out,
                        budget,
                    )?;
                }
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper sharing appearance traversal state"
)]
fn collect_ap_entry(
    version: &Version,
    entry_val: &Value,
    max_appearances: usize,
    visit_cap: usize,
    visited: &mut usize,
    seen: &mut HashSet<u32>,
    out: &mut BudgetVec<'_, Reference>,
    budget: &Budget,
) -> Result<()> {
    let Some(resolved) = resolve(version, Some(entry_val), budget)? else {
        return Ok(());
    };
    match resolved.as_value() {
        Value::Stream(_) => {
            record_appearance(
                resolved.reference(),
                max_appearances,
                visit_cap,
                visited,
                seen,
                out,
                budget,
            )?;
        }
        Value::Dict(states) => {
            for (_, candidate) in states.iter() {
                budget.poll()?;
                let candidate_resolved = resolve(version, Some(candidate), budget)?;
                let maybe_ref = candidate_resolved
                    .as_ref()
                    .filter(|r| matches!(r.as_value(), Value::Stream(_)))
                    .and_then(Resolved::reference);
                record_appearance(
                    maybe_ref,
                    max_appearances,
                    visit_cap,
                    visited,
                    seen,
                    out,
                    budget,
                )?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn record_appearance(
    stream_ref: Option<Reference>,
    max_appearances: usize,
    visit_cap: usize,
    visited: &mut usize,
    seen: &mut HashSet<u32>,
    out: &mut BudgetVec<'_, Reference>,
    budget: &Budget,
) -> Result<()> {
    budget.poll()?;
    *visited += 1;
    if *visited > visit_cap {
        return Err(LimitExceeded::over(
            LimitCode::AnnotationCount,
            u64::try_from(visit_cap).unwrap_or(u64::MAX),
            u64::try_from(*visited).unwrap_or(u64::MAX),
        )
        .into());
    }
    if let Some(reference) = stream_ref
        && !seen.contains(&reference.number())
    {
        if out.len() >= max_appearances {
            return Err(LimitExceeded::over(
                LimitCode::AnnotationCount,
                u64::try_from(max_appearances).unwrap_or(u64::MAX),
                u64::try_from(out.len() + 1).unwrap_or(u64::MAX),
            )
            .into());
        }
        budget.charge(LimitCode::MemorySize, 128)?;
        try_insert_set(seen, reference.number(), budget)?;
        out.try_push(reference)?;
    }
    Ok(())
}

/// Resource names referenced by a content stream, grouped by category index in
/// [`RESOURCE_CATEGORIES`].
pub struct ResourceUsage {
    categories: [HashSet<Box<[u8]>>; 7],
}

impl ResourceUsage {
    #[must_use]
    pub fn new() -> Self {
        Self {
            categories: std::array::from_fn(|_| HashSet::new()),
        }
    }

    pub fn note_operation(
        &mut self,
        ops: &Operations,
        op: &Operation,
        budget: &Budget,
    ) -> Result<()> {
        let operands = ops.operands(op);
        let (cat_idx, name_val) = if op.image_span().is_some() {
            let Some(Value::Dict(dict)) = operands.first() else {
                return Ok(());
            };
            (4, dict.get("CS").or_else(|| dict.get("ColorSpace")))
        } else {
            let operator = ops.operator(op);
            match operator {
                b"Tf" => (0, operands.first()),
                b"Do" => (1, operands.first()),
                b"gs" => (2, operands.first()),
                b"sh" => (3, operands.first()),
                b"cs" | b"CS" => (4, operands.first()),
                b"scn" | b"SCN" => (5, operands.last()),
                b"BDC" | b"DP" => (6, operands.get(1)),
                _ => return Ok(()),
            }
        };
        let Some(Value::Name(name)) = name_val else {
            return Ok(());
        };
        let bytes = name.as_bytes();
        if cat_idx == 4 && FIXED_SPACES.contains(&bytes) {
            return Ok(());
        }
        if !self.categories[cat_idx].contains(bytes) {
            let mut copy = BudgetVec::new(budget);
            copy.try_extend_from_slice(bytes)?;
            try_insert_set(
                &mut self.categories[cat_idx],
                copy.into_vec().into_boxed_slice(),
                budget,
            )?;
        }
        Ok(())
    }

    #[must_use]
    pub fn contains(&self, cat_idx: usize, name: &[u8]) -> bool {
        self.categories[cat_idx].contains(name)
    }

    pub fn iter_category(&self, cat_idx: usize) -> impl Iterator<Item = &[u8]> {
        self.categories[cat_idx].iter().map(AsRef::as_ref)
    }
}

/// Returns whether a used Form XObject or Type 3 font has no own `/Resources`
/// and therefore borrows from `resources`.
fn borrows_resources(
    version: &Version,
    resources: &Dict,
    usage: &ResourceUsage,
    budget: &Budget,
) -> Result<bool> {
    for (cat_idx, cat_name, subtype) in [
        (1_usize, "XObject", &b"Form"[..]),
        (0_usize, "Font", &b"Type3"[..]),
    ] {
        let Some(entries_resolved) = resolve(version, resources.get(cat_name), budget)? else {
            continue;
        };
        let Some(entries) = entries_resolved.as_dict() else {
            continue;
        };
        for name in usage.iter_category(cat_idx) {
            budget.poll()?;
            let Some(entry_resolved) = resolve(version, entries.get(name), budget)? else {
                continue;
            };
            let Some(entry_dict) = entry_resolved.as_dict() else {
                continue;
            };
            if is_named_entry(version, entry_dict, "Subtype", subtype, budget)?
                && !entry_dict
                    .entries()
                    .iter()
                    .any(|(k, _)| k.as_bytes() == b"Resources")
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Prunes unused resource entries from `resources`, returning `Ok(Some(dict))`
/// when at least one entry is removed, or `Ok(None)` when unchanged or borrowed.
pub fn prune_resources(
    version: &Version,
    resources: &Value,
    usage: &ResourceUsage,
    budget: &Budget,
) -> Result<Option<Dict>> {
    let Some(res_dict) = dict_or_stream_dict(resources) else {
        return Ok(None);
    };
    if borrows_resources(version, res_dict, usage, budget)? {
        return Ok(None);
    }
    let mut pruned = Dict::new();
    let mut changed = false;
    for (key, raw_value) in res_dict.iter() {
        budget.poll()?;
        let Some(cat_idx) = RESOURCE_CATEGORIES
            .iter()
            .position(|&name| name.as_bytes() == key.as_bytes())
        else {
            let copied = copy_for_edit(raw_value, budget)?;
            #[expect(
                clippy::disallowed_methods,
                reason = "bounded by entries of existing resources dictionary"
            )]
            pruned.insert(key.clone(), copied);
            continue;
        };
        let Some(sub_resolved) = resolve(version, Some(raw_value), budget)? else {
            let copied = copy_for_edit(raw_value, budget)?;
            #[expect(
                clippy::disallowed_methods,
                reason = "bounded by entries of existing resources dictionary"
            )]
            pruned.insert(key.clone(), copied);
            continue;
        };
        let Some(sub_dict) = sub_resolved.as_dict() else {
            let copied = copy_for_edit(raw_value, budget)?;
            #[expect(
                clippy::disallowed_methods,
                reason = "bounded by entries of existing resources dictionary"
            )]
            pruned.insert(key.clone(), copied);
            continue;
        };
        let mut kept = Dict::new();
        for (entry_key, entry_val) in sub_dict.iter() {
            let bytes = entry_key.as_bytes();
            let keep =
                usage.contains(cat_idx, bytes) || (cat_idx == 4 && DEFAULT_SPACES.contains(&bytes));
            if keep {
                let copied = copy_for_edit(entry_val, budget)?;
                #[expect(
                    clippy::disallowed_methods,
                    reason = "bounded by entries of existing resource sub-dictionary"
                )]
                kept.insert(entry_key.clone(), copied);
            }
        }
        if kept.len() == sub_dict.len() {
            let copied = copy_for_edit(raw_value, budget)?;
            #[expect(
                clippy::disallowed_methods,
                reason = "bounded by entries of existing resources dictionary"
            )]
            pruned.insert(key.clone(), copied);
            continue;
        }
        changed = true;
        if !kept.is_empty() {
            #[expect(
                clippy::disallowed_methods,
                reason = "bounded by entries of existing resources dictionary"
            )]
            pruned.insert(key.clone(), Value::Dict(kept));
        }
    }
    Ok(changed.then_some(pruned))
}

/// Collects all in-use indirect object numbers of `version` in ascending order.
pub fn all_object_numbers<'b>(version: &Version, budget: &'b Budget) -> Result<BudgetVec<'b, u32>> {
    let mut numbers = BudgetVec::new(budget);
    version.base().numbers(&mut numbers)?;
    for (number, _) in version.slots() {
        numbers.try_push(number)?;
    }
    numbers.sort_unstable();
    let mut unique = BudgetVec::new(budget);
    let mut last: Option<u32> = None;
    for (idx, &num) in numbers.iter().enumerate() {
        if idx.is_multiple_of(1024) {
            budget.poll()?;
        }
        if last == Some(num) {
            continue;
        }
        last = Some(num);
        if version.generation(num).is_some() {
            unique.try_push(num)?;
        }
    }
    Ok(unique)
}

/// Encodes `data` with `FlateDecode` (preserving any leading `/Crypt` filter)
/// and stores it in `stream`.
pub fn write_flate_stream_data(
    version: &Version,
    stream: &mut Stream,
    data: &[u8],
    budget: &Budget,
) -> Result<()> {
    let mut options = Dict::new();
    #[expect(
        clippy::disallowed_methods,
        reason = "inserts only the fixed /Filter key for FlateDecode"
    )]
    options.insert(Name::from("Filter"), Value::Name(Name::from("FlateDecode")));
    pyropdf_store::value::encode::write_with_lookup(
        stream,
        data,
        options,
        &|r, b| version.filter_object(r, b),
        budget,
    )
}
