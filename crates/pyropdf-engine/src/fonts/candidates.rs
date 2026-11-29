//! Embedded programs and their referring fonts in one immutable store version.

use std::collections::{HashMap, HashSet};

use pyropdf_store::Result;
use pyropdf_store::budget::{Budget, BudgetVec, LimitCode, try_insert_map, try_insert_set};
use pyropdf_store::pages::PageIndex;
use pyropdf_store::value::{Dict, Reference, Value};
use pyropdf_store::version::Version;

use crate::content::walk::{all_object_numbers, dict_or_stream_dict, is_named_entry, resolve};

/// A stream eligible for subsetting, in first referring font order.
pub struct Candidate<'b> {
    pub stream: Reference,
    pub format: &'static str,
    pub descriptors: BudgetVec<'b, Reference>,
    pub fonts: BudgetVec<'b, Reference>,
}

struct Scan<'a> {
    version: &'a Version,
    budget: &'a Budget,
    candidates: BudgetVec<'a, Candidate<'a>>,
    by_stream: HashMap<Reference, usize>,
    descriptors: HashSet<(Reference, Reference)>,
    protected: HashSet<Reference>,
}

impl Scan<'_> {
    /// Examine a referring font. Type0 fonts get their descriptor from their first
    /// dictionary descendant. The original font identity is the glyph collector's key.
    fn font(&mut self, font: &Dict, id: Option<Reference>) -> Result<()> {
        let version = self.version;
        let budget = self.budget;
        if is_named_entry(version, font, "Subtype", b"Type0", budget)?
            && let Some(descendants) = resolve(version, font.get("DescendantFonts"), budget)?
            && let Value::Array(array) = descendants.as_value()
        {
            for child in array.iter() {
                budget.poll()?;
                if let Some(child) = resolve(version, Some(child), budget)?
                    && let Some(dict) = child.as_dict()
                {
                    return self.descriptor(dict, id);
                }
            }
        }
        self.descriptor(font, id)
    }

    fn descriptor(&mut self, font: &Dict, font_id: Option<Reference>) -> Result<()> {
        let Some(descriptor) = resolve(self.version, font.get("FontDescriptor"), self.budget)?
        else {
            return Ok(());
        };
        let Some(dict) = descriptor.as_dict() else {
            return Ok(());
        };
        let owner = font_id.zip(descriptor.reference());
        for key in ["FontFile2", "FontFile3", "FontFile"] {
            let Some(stream) = resolve(self.version, dict.get(key), self.budget)? else {
                continue;
            };
            let (Some(id), Value::Stream(file)) = (stream.reference(), stream.as_value()) else {
                continue;
            };
            let Some((font, descriptor)) = owner else {
                // A protected font may use the same physical stream through a
                // different descriptor, or put it under a different file key.
                try_insert_set(&mut self.protected, id, self.budget)?;
                continue;
            };
            let format = match key {
                "FontFile2" => "sfnt",
                "FontFile" => "type1",
                _ => {
                    let subtype = resolve(self.version, file.dict().get("Subtype"), self.budget)?;
                    match subtype.as_ref().map(|value| value.as_value()) {
                        Some(Value::Name(name)) => match name.as_bytes() {
                            b"OpenType" => "sfnt",
                            b"Type1C" | b"CIDFontType0C" => "cff",
                            _ => continue,
                        },
                        _ => continue,
                    }
                }
            };
            let at = if let Some(&at) = self.by_stream.get(&id) {
                at
            } else {
                let at = self.candidates.len();
                try_insert_map(&mut self.by_stream, id, at, self.budget)?;
                self.candidates.try_push(Candidate {
                    stream: id,
                    format,
                    descriptors: BudgetVec::new(self.budget),
                    fonts: BudgetVec::new(self.budget),
                })?;
                at
            };
            if try_insert_set(&mut self.descriptors, (id, descriptor), self.budget)? {
                self.candidates[at].descriptors.try_push(descriptor)?;
            }
            self.candidates[at].fonts.try_push(font)?;
            break;
        }
        Ok(())
    }

    /// Direct fonts have no interpreter cache key. Walk direct containers
    /// iteratively, including stream dictionaries, but never follow references
    /// into another object: the object table visits that object separately.
    fn object(&mut self, root: &Value, id: Reference) -> Result<()> {
        let mut pending = BudgetVec::new(self.budget);
        pending.try_push((root, Some(id)))?;
        while let Some((value, owner)) = pending.pop() {
            self.budget.poll()?;
            if let Some(dict) = dict_or_stream_dict(value) {
                if is_named_entry(self.version, dict, "Type", b"Font", self.budget)? {
                    let eligible =
                        !is_named_entry(self.version, dict, "Subtype", b"Type3", self.budget)?;
                    self.font(dict, owner.filter(|_| eligible))?;
                }
                for (_, child) in dict.iter() {
                    self.budget.poll()?;
                    if matches!(child, Value::Dict(_) | Value::Array(_) | Value::Stream(_)) {
                        pending.try_push((child, None))?;
                    }
                }
            } else if let Value::Array(array) = value {
                for child in array.iter() {
                    self.budget.poll()?;
                    if matches!(child, Value::Dict(_) | Value::Array(_) | Value::Stream(_)) {
                        pending.try_push((child, None))?;
                    }
                }
            }
        }
        Ok(())
    }

    fn resource_fonts(&mut self, resources: &Dict) -> Result<()> {
        let Some(fonts) = resolve(self.version, resources.get("Font"), self.budget)? else {
            return Ok(());
        };
        if let Some(entries) = fonts.as_dict() {
            for (_, font) in entries.iter() {
                self.budget.poll()?;
                if let Some(font) = resolve(self.version, Some(font), self.budget)?
                    && let Some(dict) = font.as_dict()
                {
                    self.font(dict, None)?;
                }
            }
        }
        Ok(())
    }

    fn form_defaults(&mut self) -> Result<()> {
        let version = self.version;
        let budget = self.budget;
        if let Some(catalog) = resolve(version, version.trailer().get("Root"), budget)?
            && let Some(catalog) = catalog.as_dict()
            && let Some(form) = resolve(version, catalog.get("AcroForm"), budget)?
            && let Some(form) = form.as_dict()
            && let Some(dr) = resolve(version, form.get("DR"), budget)?
            && let Some(dict) = dr.as_dict()
        {
            self.resource_fonts(dict)?;
        }
        Ok(())
    }

    fn appearances(&mut self, pages: &PageIndex) -> Result<()> {
        let version = self.version;
        let budget = self.budget;
        let mut refs = BudgetVec::new(budget);
        for page in pages.pages() {
            budget.poll()?;
            let Some(annots) = resolve(version, page.dict().get("Annots"), budget)? else {
                continue;
            };
            if let Value::Array(array) = annots.as_value() {
                for annotation in array.iter() {
                    budget.poll()?;
                    if let Some(annot) = resolve(version, Some(annotation), budget)?
                        && let Some(ap) = annot.as_dict().and_then(|dict| dict.get("AP"))
                    {
                        appearance_refs(ap, &mut refs)?;
                    }
                }
            }
        }
        let mut states = HashSet::new();
        let mut streams = HashSet::new();
        while let Some(reference) = refs.pop() {
            budget.poll()?;
            let input = Value::Reference(reference);
            let Some(found) = resolve(version, Some(&input), budget)? else {
                continue;
            };
            let Some(id) = found.reference() else {
                continue;
            };
            match found.as_value() {
                Value::Dict(_) if track(&mut states, id, budget)? => {
                    appearance_refs(found.as_value(), &mut refs)?;
                }
                Value::Stream(stream) if track(&mut streams, id, budget)? => {
                    if let Some(resources) =
                        resolve(version, stream.dict().get("Resources"), budget)?
                        && let Some(dict) = resources.as_dict()
                    {
                        self.resource_fonts(dict)?;
                        if let Some(forms) = resolve(version, dict.get("XObject"), budget)?
                            && let Some(forms) = forms.as_dict()
                        {
                            for (_, form) in forms.iter() {
                                appearance_refs(form, &mut refs)?;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Flatten direct appearance-state dictionaries without cloning nested values.
fn appearance_refs(value: &Value, refs: &mut BudgetVec<'_, Reference>) -> Result<()> {
    let mut direct = BudgetVec::new(refs.budget());
    direct.try_push(value)?;
    while let Some(item) = direct.pop() {
        refs.budget().poll()?;
        match item {
            Value::Reference(reference) => refs.try_push(*reference)?,
            Value::Dict(dict) => {
                for (_, child) in dict.iter() {
                    direct.try_push(child)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn track(seen: &mut HashSet<Reference>, id: Reference, budget: &Budget) -> Result<bool> {
    let fresh = try_insert_set(seen, id, budget)?;
    budget.check(LimitCode::FontSubsetAppearances, seen.len() as u64)?;
    Ok(fresh)
}

/// Find eligible embedded programs and their aliases on the current version.
/// A protected use encountered anywhere excludes the entire physical program.
pub fn collect<'b>(
    version: &'b Version,
    pages: &PageIndex,
    budget: &'b Budget,
) -> Result<BudgetVec<'b, Candidate<'b>>> {
    let mut scan = Scan {
        version,
        budget,
        candidates: BudgetVec::new(budget),
        by_stream: HashMap::new(),
        descriptors: HashSet::new(),
        protected: HashSet::new(),
    };
    scan.form_defaults()?;
    scan.appearances(pages)?;
    for &number in all_object_numbers(version, budget)?.iter() {
        budget.poll()?;
        if let Some(object) = version.get(number, budget)? {
            scan.object(object.value(), Reference::new(number, object.generation()))?;
        }
    }
    let mut result = BudgetVec::new(budget);
    for candidate in scan.candidates.into_vec() {
        budget.poll()?;
        if !scan.protected.contains(&candidate.stream) {
            result.try_push(candidate)?;
        }
    }
    Ok(result)
}
