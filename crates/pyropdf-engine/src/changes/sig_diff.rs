//! Post-signature revision diff classification matching pyHanko's default
//! difference policy (`"none"`, `"form filling"`, or `"other"`).

use std::sync::Arc;

use pyropdf_store::budget::{Budget, BudgetVec};
use pyropdf_store::memo::Reads;
use pyropdf_store::pages::PageIndex;
use pyropdf_store::save::FileBase;
use pyropdf_store::value::{Dict, Value};
use pyropdf_store::version::{Document, Version};

use super::resources::named_resolved;
use super::{Result, object, resolved, value_dict};

const MAX_SHAPE_DEPTH: usize = 32;
const MAX_APPEARANCE_OBJECTS: usize = 64;

const LEVELS: [&str; 3] = ["none", "form filling", "other"];
const FILLING_KEYS: &[&[u8]] = &[
    b"V",
    b"AS",
    b"AP",
    b"MK",
    b"Kids",
    b"Fields",
    b"NeedAppearances",
    b"SigFlags",
    b"DR",
    b"DA",
];
const SIGNING_KEYS: &[&[u8]] = &[b"DSS", b"Extensions", b"Legal", b"Perms", b"Version"];
const DSS_KEYS: &[&[u8]] = &[b"Type", b"VRI", b"Certs", b"OCSPs", b"CRLs"];
const TIMESTAMP_KEYS: &[&[u8]] = &[b"Fields", b"SigFlags"];

enum ShapeNode<'a> {
    IndirectContainer(u32),
    Container(super::Resolved<'a>),
    Scalar(Option<super::Resolved<'a>>),
}

fn classify_shape_node<'a>(
    version: &'a Version,
    value: Option<&'a Value>,
    depth: usize,
    budget: &Budget,
) -> Result<ShapeNode<'a>> {
    let Some(value) = value else {
        return Ok(ShapeNode::Scalar(None));
    };
    match value {
        Value::Reference(r) => {
            let target = resolved(version, value, budget)?;
            match target.as_deref() {
                Some(Value::Dict(_) | Value::Array(_) | Value::Stream(_)) => {
                    if depth > 0 {
                        Ok(ShapeNode::IndirectContainer(r.number()))
                    } else {
                        Ok(ShapeNode::Container(target.expect("matched Some")))
                    }
                }
                _ => Ok(ShapeNode::Scalar(target)),
            }
        }
        Value::Dict(_) | Value::Array(_) | Value::Stream(_) => {
            Ok(ShapeNode::Container(super::Resolved::Borrowed(value)))
        }
        _ => Ok(ShapeNode::Scalar(Some(super::Resolved::Borrowed(value)))),
    }
}

fn scalar_eq(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None | Some(Value::Null), None | Some(Value::Null)) => true,
        (Some(Value::Boolean(x)), Some(Value::Boolean(y))) => x == y,
        (Some(Value::Integer(x)), Some(Value::Integer(y))) => x == y,
        (Some(Value::Real(x)), Some(Value::Real(y))) => x.value() == y.value(),
        (Some(Value::Name(x)), Some(Value::Name(y))) => x == y,
        (Some(Value::String(x)), Some(Value::String(y))) => x == y,
        _ => false,
    }
}

fn dict_shape_eq(
    before: &Version,
    a: &Dict,
    after: &Version,
    b: &Dict,
    depth: usize,
    budget: &Budget,
) -> Result<bool> {
    if a.len() != b.len() {
        return Ok(false);
    }
    for (key, val_a) in a.iter() {
        budget.poll()?;
        let Some(val_b) = b.get(key.as_bytes()) else {
            return Ok(false);
        };
        if !shape_eq(before, Some(val_a), after, Some(val_b), depth, budget)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn shape_eq(
    before: &Version,
    a: Option<&Value>,
    after: &Version,
    b: Option<&Value>,
    depth: usize,
    budget: &Budget,
) -> Result<bool> {
    budget.poll()?;
    let node_a = classify_shape_node(before, a, depth, budget)?;
    let node_b = classify_shape_node(after, b, depth, budget)?;
    match (node_a, node_b) {
        (ShapeNode::IndirectContainer(x), ShapeNode::IndirectContainer(y)) => Ok(x == y),
        (ShapeNode::Scalar(x), ShapeNode::Scalar(y)) => Ok(scalar_eq(x.as_deref(), y.as_deref())),
        (ShapeNode::Container(x), ShapeNode::Container(y)) => {
            if depth > MAX_SHAPE_DEPTH {
                return Ok(true);
            }
            match (&*x, &*y) {
                (Value::Array(arr_a), Value::Array(arr_b)) => {
                    if arr_a.len() != arr_b.len() {
                        return Ok(false);
                    }
                    for (item_a, item_b) in arr_a.iter().zip(arr_b.iter()) {
                        if !shape_eq(before, Some(item_a), after, Some(item_b), depth + 1, budget)?
                        {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                }
                (Value::Dict(dict_a), Value::Dict(dict_b)) => {
                    dict_shape_eq(before, dict_a, after, dict_b, depth + 1, budget)
                }
                (Value::Stream(stream_a), Value::Stream(stream_b)) => {
                    if stream_a.data() != stream_b.data() {
                        return Ok(false);
                    }
                    dict_shape_eq(
                        before,
                        stream_a.dict(),
                        after,
                        stream_b.dict(),
                        depth + 1,
                        budget,
                    )
                }
                _ => Ok(false),
            }
        }
        _ => Ok(false),
    }
}

fn appearance_objects<'b>(after: &Version, budget: &'b Budget) -> Result<BudgetVec<'b, u32>> {
    let mut out = BudgetVec::new(budget);
    let mut reads = Reads::new(after, budget);
    let pages = match PageIndex::build(&mut reads) {
        Ok(pages) => pages,
        Err(error) if error.limit().is_some() => return Err(error.into()),
        Err(_) => return Ok(out),
    };
    for page in pages.pages() {
        budget.poll()?;
        let Some(raw_annots) = page.dict().get("Annots") else {
            continue;
        };
        let annots = resolved(after, raw_annots, budget)?;
        let Some(Value::Array(items)) = annots.as_deref() else {
            continue;
        };
        for raw_annot in items.iter() {
            budget.poll()?;
            let annot = resolved(after, raw_annot, budget)?;
            let Some(annot_dict) = annot.as_deref().and_then(value_dict) else {
                continue;
            };
            let Some(raw_ap) = annot_dict.get("AP") else {
                continue;
            };
            let ap = resolved(after, raw_ap, budget)?;
            let Some(ap_dict) = ap.as_deref().and_then(value_dict) else {
                continue;
            };
            for (_, raw_state) in ap_dict.iter() {
                budget.poll()?;
                let state_val = resolved(after, raw_state, budget)?;
                match state_val.as_deref() {
                    Some(Value::Dict(state_dict)) => {
                        for (_, entry) in state_dict.iter().take(MAX_APPEARANCE_OBJECTS) {
                            budget.poll()?;
                            if let Value::Reference(r) = entry
                                && matches!(
                                    resolved(after, entry, budget)?.as_deref(),
                                    Some(Value::Stream(_))
                                )
                            {
                                out.try_push(r.number())?;
                            }
                        }
                    }
                    Some(Value::Stream(_)) => {
                        if let Value::Reference(r) = raw_state {
                            out.try_push(r.number())?;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    out.as_mut_slice().sort_unstable();
    Ok(out)
}

fn is_zero(version: &Version, value: &Value, budget: &Budget) -> Result<bool> {
    let resolved_val = resolved(version, value, budget)?;
    Ok(match resolved_val.as_deref() {
        Some(Value::Integer(n)) => *n == 0,
        Some(Value::Real(r)) => r.value() == 0.0,
        _ => false,
    })
}

fn is_timestamp_sig_dict(version: &Version, dict: &Dict, budget: &Budget) -> Result<bool> {
    Ok(
        named_resolved(version, dict, "Type", b"DocTimeStamp", budget)?
            || named_resolved(version, dict, "SubFilter", b"ETSI.RFC3161", budget)?,
    )
}

fn is_invisible_timestamp_widget(version: &Version, item: &Value, budget: &Budget) -> Result<bool> {
    let Value::Dict(dict) = item else {
        return Ok(false);
    };
    if !named_resolved(version, dict, "Subtype", b"Widget", budget)?
        || !named_resolved(version, dict, "FT", b"Sig", budget)?
        || dict.get("AP").is_some()
    {
        return Ok(false);
    }
    let Some(raw_rect) = dict.get("Rect") else {
        return Ok(false);
    };
    let rect = resolved(version, raw_rect, budget)?;
    let Some(Value::Array(coords)) = rect.as_deref() else {
        return Ok(false);
    };
    if coords.len() != 4 {
        return Ok(false);
    }
    for coord in coords.iter() {
        if !is_zero(version, coord, budget)? {
            return Ok(false);
        }
    }
    let Some(raw_v) = dict.get("V") else {
        return Ok(false);
    };
    let val = resolved(version, raw_v, budget)?;
    let Some(sig_dict) = val.as_deref().and_then(value_dict) else {
        return Ok(false);
    };
    is_timestamp_sig_dict(version, sig_dict, budget)
}

fn fields_only_added_invisible_timestamps(
    before: &Version,
    after: &Version,
    old_fields: Option<&Value>,
    new_fields: Option<&Value>,
    budget: &Budget,
) -> Result<bool> {
    let old_resolved = old_fields
        .map(|v| resolved(before, v, budget))
        .transpose()?
        .flatten();
    let new_resolved = new_fields
        .map(|v| resolved(after, v, budget))
        .transpose()?
        .flatten();
    let old_items = match old_resolved.as_deref() {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(arr)) => arr.as_slice(),
        _ => return Ok(false),
    };
    let new_items = match new_resolved.as_deref() {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(arr)) => arr.as_slice(),
        _ => return Ok(false),
    };
    let mut old_refs = BudgetVec::new(budget);
    for item in old_items {
        budget.poll()?;
        let target = resolved(before, item, budget)?;
        if target.as_deref().and_then(value_dict).is_none() {
            return Ok(false);
        }
        let id = match item {
            Value::Reference(r) => Some(r.number()),
            _ => None,
        };
        old_refs.try_push(id)?;
    }
    let mut kept = BudgetVec::new(budget);
    for item in new_items {
        budget.poll()?;
        let target = resolved(after, item, budget)?;
        if target.as_deref().and_then(value_dict).is_none() {
            continue;
        }
        let id = match item {
            Value::Reference(r) => Some(r.number()),
            _ => None,
        };
        kept.try_push(id)?;
    }
    for id in old_refs.as_slice() {
        if !kept.as_slice().contains(id) {
            return Ok(false);
        }
    }
    for item in new_items {
        budget.poll()?;
        let target = resolved(after, item, budget)?;
        let Some(target_val) = target.as_deref() else {
            continue;
        };
        if value_dict(target_val).is_none() {
            continue;
        }
        let id = match item {
            Value::Reference(r) => Some(r.number()),
            _ => None,
        };
        if !old_refs.as_slice().contains(&id)
            && !is_invisible_timestamp_widget(after, target_val, budget)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn annotations_level(
    before: &Version,
    after: &Version,
    old_annots: Option<&Value>,
    new_annots: Option<&Value>,
    budget: &Budget,
) -> Result<usize> {
    let old_resolved = old_annots
        .map(|v| resolved(before, v, budget))
        .transpose()?
        .flatten();
    let new_resolved = new_annots
        .map(|v| resolved(after, v, budget))
        .transpose()?
        .flatten();
    let old_items = match old_resolved.as_deref() {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(arr)) => arr.as_slice(),
        _ => return Ok(2),
    };
    let new_items = match new_resolved.as_deref() {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(arr)) => arr.as_slice(),
        _ => return Ok(2),
    };
    let mut old_refs = BudgetVec::new(budget);
    for item in old_items {
        budget.poll()?;
        let target = resolved(before, item, budget)?;
        if target.as_deref().and_then(value_dict).is_none() {
            return Ok(2);
        }
        let id = match item {
            Value::Reference(r) => Some(r.number()),
            _ => None,
        };
        old_refs.try_push(id)?;
    }
    let mut kept = BudgetVec::new(budget);
    for item in new_items {
        budget.poll()?;
        let target = resolved(after, item, budget)?;
        if target.as_deref().and_then(value_dict).is_none() {
            continue;
        }
        let id = match item {
            Value::Reference(r) => Some(r.number()),
            _ => None,
        };
        kept.try_push(id)?;
    }
    for id in old_refs.as_slice() {
        if !kept.as_slice().contains(id) {
            return Ok(2);
        }
    }
    let mut all_timestamp_widgets = true;
    let mut all_widgets = true;
    for item in new_items {
        budget.poll()?;
        let target = resolved(after, item, budget)?;
        let Some(target_val) = target.as_deref() else {
            continue;
        };
        let Some(dict) = value_dict(target_val) else {
            continue;
        };
        let id = match item {
            Value::Reference(r) => Some(r.number()),
            _ => None,
        };
        if old_refs.as_slice().contains(&id) {
            continue;
        }
        if !is_invisible_timestamp_widget(after, target_val, budget)? {
            all_timestamp_widgets = false;
        }
        if !named_resolved(after, dict, "Subtype", b"Widget", budget)? {
            all_widgets = false;
        }
    }
    if all_timestamp_widgets {
        Ok(0)
    } else if all_widgets {
        Ok(1)
    } else {
        Ok(2)
    }
}

fn changed_keys_subset<'a, 'b>(
    before: &Version,
    after: &Version,
    old: &'a Dict,
    new: &'a Dict,
    budget: &'b Budget,
) -> Result<BudgetVec<'b, &'a [u8]>> {
    let mut changed = BudgetVec::new(budget);
    for (key, old_val) in old.iter() {
        let key_bytes = key.as_bytes();
        if !shape_eq(before, Some(old_val), after, new.get(key_bytes), 1, budget)? {
            changed.try_push(key_bytes)?;
        }
    }
    for (key, new_val) in new.iter() {
        let key_bytes = key.as_bytes();
        if old.get(key_bytes).is_none() && !shape_eq(before, None, after, Some(new_val), 1, budget)?
        {
            changed.try_push(key_bytes)?;
        }
    }
    Ok(changed)
}

fn all_in(keys: &[&[u8]], allowed: &[&[u8]]) -> bool {
    keys.iter().all(|key| allowed.contains(key))
}

fn acroform_level(
    before: &Version,
    after: &Version,
    old_raw: Option<&Value>,
    new_raw: Option<&Value>,
    budget: &Budget,
) -> Result<usize> {
    let new_resolved = new_raw
        .map(|v| resolved(after, v, budget))
        .transpose()?
        .flatten();
    let Some(new_dict) = new_resolved.as_deref().and_then(value_dict) else {
        return Ok(2);
    };
    let old_resolved = old_raw
        .map(|v| resolved(before, v, budget))
        .transpose()?
        .flatten();
    let mut new_only_keys = BudgetVec::new(budget);
    let (changed, old_fields): (&[&[u8]], Option<&Value>) = match old_resolved.as_deref() {
        None | Some(Value::Null) => {
            for (k, _) in new_dict.iter() {
                budget.poll()?;
                new_only_keys.try_push(k.as_bytes())?;
            }
            (new_only_keys.as_slice(), None)
        }
        Some(old_val) => {
            let Some(old_dict) = value_dict(old_val) else {
                return Ok(2);
            };
            new_only_keys = changed_keys_subset(before, after, old_dict, new_dict, budget)?;
            (new_only_keys.as_slice(), old_dict.get("Fields"))
        }
    };
    if all_in(changed, TIMESTAMP_KEYS)
        && fields_only_added_invisible_timestamps(
            before,
            after,
            old_fields,
            new_dict.get("Fields"),
            budget,
        )?
    {
        return Ok(0);
    }
    Ok(if all_in(changed, FILLING_KEYS) { 1 } else { 2 })
}

fn changed_dict_level(
    before: &Version,
    after: &Version,
    kind: Option<&[u8]>,
    old: &Dict,
    new: &Dict,
    changed: &[&[u8]],
    budget: &Budget,
) -> Result<usize> {
    if kind == Some(b"Catalog") {
        let mut rest_is_empty = true;
        let mut rest_only_acroform = true;
        for &key in changed {
            if !SIGNING_KEYS.contains(&key) {
                rest_is_empty = false;
                if key != b"AcroForm" {
                    rest_only_acroform = false;
                    break;
                }
            }
        }
        if rest_is_empty {
            return Ok(0);
        }
        return if rest_only_acroform {
            acroform_level(
                before,
                after,
                old.get("AcroForm"),
                new.get("AcroForm"),
                budget,
            )
        } else {
            Ok(2)
        };
    }
    if kind == Some(b"DSS") {
        return Ok(if all_in(changed, DSS_KEYS) { 0 } else { 2 });
    }
    if kind == Some(b"Page") {
        return if all_in(changed, &[b"Annots"]) {
            annotations_level(before, after, old.get("Annots"), new.get("Annots"), budget)
        } else {
            Ok(2)
        };
    }
    if all_in(changed, TIMESTAMP_KEYS)
        && fields_only_added_invisible_timestamps(
            before,
            after,
            old.get("Fields"),
            new.get("Fields"),
            budget,
        )?
    {
        return Ok(0);
    }
    Ok(if all_in(changed, FILLING_KEYS) { 1 } else { 2 })
}

fn object_level(
    before: &Version,
    after: &Version,
    old: Option<&Value>,
    new: &Value,
    appearance: bool,
    budget: &Budget,
) -> Result<usize> {
    let new_dict = value_dict(new);
    let kind = match new_dict.and_then(|d| d.get("Type")) {
        Some(raw) => resolved(after, raw, budget)?,
        None => None,
    };
    let kind_name = match kind.as_deref() {
        Some(Value::Name(n)) => Some(n.as_bytes()),
        _ => None,
    };
    let subtype = match new_dict.and_then(|d| d.get("Subtype")) {
        Some(raw) => resolved(after, raw, budget)?,
        None => None,
    };
    let subtype_name = match subtype.as_deref() {
        Some(Value::Name(n)) => Some(n.as_bytes()),
        _ => None,
    };
    let has_subtype = subtype
        .as_deref()
        .is_some_and(|v| !matches!(v, Value::Null));
    let annotation = matches!(new, Value::Dict(d) if d.get("Rect").is_some()) && has_subtype;
    if annotation && subtype_name != Some(b"Widget") {
        return Ok(2);
    }
    let Some(old) = old else {
        if is_invisible_timestamp_widget(after, new, budget)? {
            return Ok(0);
        }
        let filling = annotation
            || new_dict.is_some_and(|d| d.get("FT").is_some() || kind_name == Some(b"Sig"));
        return Ok(usize::from(filling));
    };
    let (Some(old_dict), Some(new_dict)) = (value_dict(old), new_dict) else {
        return Ok(2);
    };
    if matches!(new, Value::Stream(_)) {
        return Ok(if appearance && subtype_name == Some(b"Form") {
            1
        } else {
            2
        });
    }
    let changed = changed_keys_subset(before, after, old_dict, new_dict, budget)?;
    changed_dict_level(
        before,
        after,
        kind_name,
        old_dict,
        new_dict,
        changed.as_slice(),
        budget,
    )
}

/// Classifies modifications made in revisions after `revision` of the opened
/// file using pyHanko's default modification levels (`"none"`,
/// `"form filling"`, or `"other"`).
pub fn classify_signature_modifications(
    opened: &Version,
    revision: usize,
    budget: &Budget,
) -> Result<&'static str> {
    let Some(index) = opened.base().file() else {
        return Ok("none");
    };
    if index.is_repaired() {
        return Ok("none");
    }
    let Some(later_revisions) = index.revisions().get(revision + 1..) else {
        return Ok("none");
    };
    let mut written = BudgetVec::new(budget);
    for rev in later_revisions {
        for section in rev.sections() {
            for &(number, _) in section.listings() {
                budget.poll()?;
                written.try_push(number)?;
            }
        }
    }
    if written.is_empty() {
        return Ok("none");
    }
    written.as_mut_slice().sort_unstable();
    let Some(before_base) = FileBase::open_revision(index, revision, budget)? else {
        return Ok("none");
    };
    let before_doc = Document::new(Arc::new(before_base), Some(0));
    let before = before_doc.current();
    let after = opened;
    let appearances = appearance_objects(after, budget)?;
    let mut level = 0_usize;
    let mut last_seen: Option<u32> = None;
    for &number in written.as_slice() {
        if last_seen == Some(number) {
            continue;
        }
        last_seen = Some(number);
        budget.poll()?;
        let old = object(&before, number, budget)?;
        let new = object(after, number, budget)?;
        let Some(new_val) = new.as_deref() else {
            if old.is_some() {
                return Ok("other");
            }
            continue;
        };
        if let Some(old_val) = old.as_deref()
            && shape_eq(&before, Some(old_val), after, Some(new_val), 0, budget)?
        {
            continue;
        }
        let is_appearance = appearances.binary_search(&number).is_ok();
        level = level.max(object_level(
            &before,
            after,
            old.as_deref(),
            new_val,
            is_appearance,
            budget,
        )?);
        if level == LEVELS.len() - 1 {
            break;
        }
    }
    Ok(LEVELS[level])
}

#[cfg(test)]
mod tests {
    use pyropdf_store::index::Index;
    use pyropdf_store::value::{Array, Bytes, Name, PdfString};

    use super::*;

    fn incremental_pdf(base_objects: &[(u32, &str)], updates: &[&[(u32, &str)]]) -> Document {
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut all_offsets = std::collections::BTreeMap::new();
        let write_rev = |out: &mut Vec<u8>,
                         all_offsets: &mut std::collections::BTreeMap<u32, usize>,
                         objs: &[(u32, &str)],
                         prev: Option<usize>|
         -> usize {
            let mut rev_offsets = std::collections::BTreeMap::new();
            for &(num, body) in objs {
                let off = out.len();
                rev_offsets.insert(num, off);
                all_offsets.insert(num, off);
                out.extend_from_slice(format!("{num} 0 obj\n{body}\nendobj\n").as_bytes());
            }
            let size = all_offsets.keys().next_back().map_or(1, |m| m + 1);
            let xref = out.len();
            if prev.is_none() {
                out.extend_from_slice(format!("xref\n0 {size}\n0000000000 65535 f \n").as_bytes());
                for num in 1..size {
                    let off = rev_offsets.get(&num).copied().unwrap_or(0);
                    let flag = if rev_offsets.contains_key(&num) {
                        'n'
                    } else {
                        'f'
                    };
                    out.extend_from_slice(format!("{off:010} 00000 {flag} \n").as_bytes());
                }
            } else {
                out.extend_from_slice(b"xref\n");
                for (&num, &off) in &rev_offsets {
                    out.extend_from_slice(format!("{num} 1\n{off:010} 00000 n \n").as_bytes());
                }
            }
            let prev_entry = prev.map_or_else(String::new, |p| format!(" /Prev {p}"));
            out.extend_from_slice(
                format!("trailer\n<< /Size {size} /Root 1 0 R{prev_entry} >>\nstartxref\n{xref}\n%%EOF\n")
                    .as_bytes(),
            );
            xref
        };

        let mut prev = Some(write_rev(&mut out, &mut all_offsets, base_objects, None));
        for rev in updates {
            prev = Some(write_rev(&mut out, &mut all_offsets, rev, prev));
        }

        let budget = Budget::default();
        let index = Index::open(Bytes::new(out), &budget).unwrap();
        Document::new(Arc::new(FileBase::new(index, &budget).unwrap()), None)
    }

    #[test]
    fn classifies_dss_timestamp_form_filling_and_other_revisions() {
        let base = [
            (
                1,
                "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] /SigFlags 1 >> >>",
            ),
            (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>"),
            (
                3,
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Annots [4 0 R] >>",
            ),
            (
                4,
                "<< /Type /Annot /Subtype /Widget /FT /Tx /T (Name) /Rect [0 0 10 10] >>",
            ),
        ];

        // Revision 1 adds DSS + invisible DocTimeStamp widget -> "none".
        let dss_doc = incremental_pdf(
            &base,
            &[&[
                (
                    1,
                    "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R 6 0 R] /SigFlags 3 >> /DSS 5 0 R >>",
                ),
                (
                    3,
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Annots [4 0 R 6 0 R] >>",
                ),
                (5, "<< /Type /DSS /Certs [] >>"),
                (
                    6,
                    "<< /Type /Annot /Subtype /Widget /FT /Sig /Rect [0 0 0 0] /V 7 0 R >>",
                ),
                (7, "<< /Type /DocTimeStamp /SubFilter /ETSI.RFC3161 >>"),
            ]],
        );
        let budget = Budget::default();
        assert_eq!(
            classify_signature_modifications(&dss_doc.current(), 0, &budget).unwrap(),
            "none"
        );

        // Revision 1 fills field 4 -> "form filling".
        let fill_doc = incremental_pdf(
            &base,
            &[&[
                (
                    4,
                    "<< /Type /Annot /Subtype /Widget /FT /Tx /T (Name) /Rect [0 0 10 10] /V (Ada) /AP << /N 5 0 R >> >>",
                ),
                (
                    5,
                    "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Length 0 >>\nstream\n\nendstream",
                ),
            ]],
        );
        assert_eq!(
            classify_signature_modifications(&fill_doc.current(), 0, &budget).unwrap(),
            "form filling"
        );

        // Revision 1 rotates page 3 -> "other".
        let other_doc = incremental_pdf(
            &base,
            &[&[(
                3,
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Annots [4 0 R] /Rotate 90 >>",
            )]],
        );
        assert_eq!(
            classify_signature_modifications(&other_doc.current(), 0, &budget).unwrap(),
            "other"
        );
    }

    #[test]
    fn shape_eq_handles_deep_containers_and_distinguishes_numeric_types() {
        let doc = incremental_pdf(
            &[
                (1, "<< /Type /Catalog /Pages 2 0 R >>"),
                (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>"),
                (3, "<< /Type /Page /Parent 2 0 R >>"),
            ],
            &[],
        );
        let version = doc.current();
        let budget = Budget::default();

        let mut deep_a = Value::Integer(1);
        let mut deep_b = Value::Integer(2);
        for _ in 0..=(MAX_SHAPE_DEPTH + 1) {
            let mut arr_a = Array::new();
            arr_a.push(deep_a);
            deep_a = Value::Array(arr_a);

            let mut arr_b = Array::new();
            arr_b.push(deep_b);
            deep_b = Value::Array(arr_b);
        }
        // Beyond MAX_SHAPE_DEPTH (32), containers compare equal without overflowing.
        assert!(shape_eq(&version, Some(&deep_a), &version, Some(&deep_b), 0, &budget).unwrap());
        // Distinct scalar types never collide (`Integer(1)` vs `Real(1.0)` vs `Boolean(true)`).
        assert!(
            !shape_eq(
                &version,
                Some(&Value::Integer(1)),
                &version,
                Some(&Value::from(1.0)),
                0,
                &budget
            )
            .unwrap()
        );
        assert!(
            !shape_eq(
                &version,
                Some(&Value::String(PdfString::literal(b"A".to_vec()))),
                &version,
                Some(&Value::Name(Name::new(b"A".as_slice()))),
                0,
                &budget
            )
            .unwrap()
        );
    }
}
