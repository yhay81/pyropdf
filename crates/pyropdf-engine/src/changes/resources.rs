//! Resolve fonts and colour where the content actually uses them, including
//! invoked Forms and the graphics state inherited at each invocation.
use super::icc::{IccColorSpace, OutputIntentSpace, archival_output_intent};
use super::profiles::{PathReads, entry, font_points_to, named};
use super::programs::Selector;
use super::*;
use crate::content::{Operation, Operations, PageContent};
use pyropdf_store::budget::StreamKind;
use pyropdf_store::memo::Reads;
use pyropdf_store::pages::{Page, PageIndex};
use pyropdf_store::value::{Bytes, Name};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Device {
    Rgb,
    Cmyk,
    Gray,
}

impl Device {
    pub(super) fn covered(self, profile: Option<IccColorSpace>) -> bool {
        match self {
            Self::Rgb => profile == Some(IccColorSpace::Rgb),
            Self::Cmyk => profile == Some(IccColorSpace::Cmyk),
            Self::Gray => profile.is_some(),
        }
    }

    fn default_name(self) -> &'static str {
        match self {
            Self::Rgb => IccColorSpace::Rgb.default_name(),
            Self::Cmyk => IccColorSpace::Cmyk.default_name(),
            Self::Gray => IccColorSpace::Gray.default_name(),
        }
    }
}

// Indirect fonts keep their PDF identity. For a direct font without an
// indirect descriptor use its enclosing resource and the name that selected it.
#[derive(PartialOrd, Ord, PartialEq, Eq)]
pub(super) enum AppearanceFont {
    Indirect(Reference),
    Descriptor(Reference),
    Direct(u32, Name),
}

pub(super) struct FontUse {
    pub(super) font: AppearanceFont,
    pub(super) missing: bool,
    pub(super) shown: bool,
}

enum Inherited<'a> {
    Page(&'a Page),
    Resources(Option<&'a Dict>),
}

#[derive(Clone, Copy)]
struct GraphicsState {
    glyphs: [bool; 256],
    // Fill and stroke begin in DeviceGray even without a colour operator.
    initial_gray: [bool; 2],
    invisible_text: bool,
    font_path: (usize, usize),
    selected_font: Option<usize>,
    program_only: bool,
}

#[derive(Clone, Copy)]
pub(super) enum Use<'a> {
    Colour(Device),
    Descriptor(u32),
    DamagedProgram(&'a programs::Check<'a>),
    MissingProgram(Option<&'a [(AppearanceFont, bool)]>),
    Procedure { owner: u32, name: &'a [u8] },
}

impl Use<'_> {
    fn glyphs(self, path: &mut PathReads<'_>, font: Option<&Value>) -> Result<[bool; 256]> {
        let mut matches = [false; 256];
        let Some(font) = font else { return Ok(matches) };
        let (version, budget) = (path.version, path.budget);
        match self {
            Self::MissingProgram(_) => matches.fill(missing_program(path, font)?),
            Self::Descriptor(number) => {
                matches.fill(font_points_to(version, font, number, budget)?)
            }
            Self::Procedure { owner, name } => {
                let resolved_font = resolved(version, font, budget)?;
                let Some(dict) = resolved_font.as_deref().and_then(value_dict) else {
                    return Ok(matches);
                };
                if !named(dict, "Subtype", b"Type3")
                    || reference_number(dict.get("CharProcs"))
                        .or_else(|| reference_number(Some(font)))
                        != Some(owner)
                {
                    return Ok(matches);
                }
                let encoding = entry(version, dict, "Encoding", budget)?;
                let Some(encoding) = encoding.as_deref().and_then(value_dict) else {
                    return Ok(matches);
                };
                let differences = entry(version, encoding, "Differences", budget)?;
                if let Some(Value::Array(items)) = differences.as_deref() {
                    let mut code = None;
                    for item in items.iter() {
                        budget.poll()?;
                        match item {
                            Value::Integer(n) => code = u8::try_from(*n).ok(),
                            Value::Name(glyph) => {
                                if let Some(index) = code {
                                    matches[usize::from(index)] = glyph.as_bytes() == name;
                                    code = index.checked_add(1);
                                }
                            }
                            _ => code = None,
                        }
                    }
                }
            }
            Self::Colour(_) | Self::DamagedProgram(_) => {}
        }
        Ok(matches)
    }

    // A selection can be replaced, saved by q, or inherited by a Form before
    // any text is shown. Keep its indirect owners out of the reported path
    // until a text-show operation actually uses that graphics state.
    fn select_font(
        self,
        path: &mut PathReads<'_>,
        state: &mut GraphicsState,
        font: Option<&Value>,
        before: usize,
        selector: Selector<'_>,
        form: Option<&Reference>,
    ) -> Result<()> {
        let name = selector.name();
        if let Self::DamagedProgram(check) = self {
            state.selected_font = None;
            if let Some(font) = font
                && let Some(pair) = check.select(path, font, selector)?
            {
                state.selected_font = Some(path.embedded_fonts.len());
                path.embedded_fonts.try_push(pair)?;
            }
            path.owners.truncate(before);
            return Ok(());
        }
        let program = path.owners.len();
        state.glyphs = self.glyphs(path, font)?;
        if let Self::MissingProgram(existing) = self {
            state.selected_font = None;
            state.program_only = false;
            let start = path.font_owners.len();
            if let Some(font) = font.filter(|_| {
                existing.is_none()
                    || (state.glyphs[0] && existing.is_some_and(|fonts| !fonts.is_empty()))
            }) {
                let key = match font {
                    Value::Reference(id) => AppearanceFont::Indirect(*id),
                    Value::Dict(d) if let Some(Value::Reference(id)) = d.get("FontDescriptor") => {
                        AppearanceFont::Descriptor(*id)
                    }
                    _ => {
                        let owner = path.owners[before..program]
                            .last()
                            .copied()
                            .or_else(|| form.map(|r| r.number()))
                            .unwrap_or(0);
                        path.budget
                            .charge(LimitCode::MemorySize, name.as_bytes().len() as u64)?;
                        AppearanceFont::Direct(owner, name.clone())
                    }
                };
                if let Some(existing) = existing {
                    if let Ok(index) = existing.binary_search_by(|(font, _)| font.cmp(&key)) {
                        state.glyphs.fill(!existing[index].1);
                        // This font was already painted in the opened appearance.
                        // Only a change to its embedding can introduce a defect.
                        state.program_only = !matches!(key, AppearanceFont::Direct(..));
                    }
                } else {
                    state.selected_font = Some(path.appearance_fonts.len());
                    path.appearance_fonts.try_push(FontUse {
                        font: key,
                        missing: state.glyphs[0],
                        shown: false,
                    })?;
                }
            }
            if state.glyphs[0] {
                let first = if state.program_only { program } else { before };
                path.font_owners
                    .try_extend_from_slice(&path.owners[first..])?;
            }
            state.font_path = (start, path.font_owners.len());
            path.owners.truncate(before);
        }
        Ok(())
    }

    fn stream(
        self,
        path: &mut PathReads<'_>,
        ops: &Operations,
        resources: Option<&Dict>,
        mut state: GraphicsState,
        stack: &mut BudgetVec<'_, Reference>,
    ) -> Result<bool> {
        let mut saved = BudgetVec::new(path.budget);
        let mut found = false;
        for op in ops.operations() {
            path.budget.charge(LimitCode::InterpretationFuel, 1)?;
            let operands = ops.operands(op);
            let operator = ops.operator(op);
            if let Self::Colour(device) = self {
                let selected = match operator {
                    b"rg" | b"RG" => Some(Device::Rgb),
                    b"k" | b"K" => Some(Device::Cmyk),
                    b"g" | b"G" => Some(Device::Gray),
                    b"cs" | b"CS" => match operands.first() {
                        Some(Value::Name(name)) => match name.as_bytes() {
                            b"DeviceRGB" => Some(Device::Rgb),
                            b"DeviceCMYK" => Some(Device::Cmyk),
                            b"DeviceGray" => Some(Device::Gray),
                            _ => None,
                        },
                        _ => None,
                    },
                    _ => None,
                };
                if selected.is_some() || matches!(operator, b"cs" | b"CS") {
                    state.initial_gray[usize::from(operator[0].is_ascii_uppercase())] = false;
                }
                let gray_paint = device == Device::Gray
                    && match operator {
                        b"f" | b"F" | b"f*" | b"Tj" | b"TJ" | b"'" | b"\"" => state.initial_gray[0],
                        b"S" | b"s" => state.initial_gray[1],
                        b"B" | b"B*" | b"b" | b"b*" => state.initial_gray.contains(&true),
                        _ => false,
                    };
                if selected == Some(device) || gray_paint {
                    let spaces = path.resolve(resources.and_then(|d| d.get("ColorSpace")))?;
                    if spaces
                        .as_deref()
                        .and_then(value_dict)
                        .and_then(|d| d.get(device.default_name()))
                        .is_none()
                    {
                        return Ok(true);
                    }
                }
            }
            match operator {
                b"Do" => {
                    let Some(Value::Name(name)) = operands.first() else {
                        continue;
                    };
                    let before = path.owners.len();
                    let xobjects = path.resolve(resources.and_then(|d| d.get("XObject")))?;
                    let form = xobjects
                        .as_deref()
                        .and_then(value_dict)
                        .and_then(|d| d.get(name.as_bytes()));
                    if self.form(path, form, Inherited::Resources(resources), state, stack)? {
                        if !matches!(self, Self::MissingProgram(_) | Self::DamagedProgram(_)) {
                            return Ok(true);
                        }
                        found = true;
                    } else if matches!(self, Self::MissingProgram(_) | Self::DamagedProgram(_)) {
                        path.owners.truncate(before);
                    }
                }
                b"Tr" if matches!(self, Self::MissingProgram(_) | Self::DamagedProgram(_)) => {
                    if let Some(Value::Integer(mode @ 0..=7)) = operands.first() {
                        state.invisible_text = *mode == 3;
                    }
                }
                b"gs" if matches!(self, Self::MissingProgram(_) | Self::DamagedProgram(_)) => {
                    if let Some(Value::Name(name)) = operands.first() {
                        let before = path.owners.len();
                        let states = path.resolve(resources.and_then(|d| d.get("ExtGState")))?;
                        let graphics = path.resolve(
                            states
                                .as_deref()
                                .and_then(value_dict)
                                .and_then(|d| d.get(name.as_bytes())),
                        )?;
                        let spec = path.resolve(
                            graphics
                                .as_deref()
                                .and_then(value_dict)
                                .and_then(|d| d.get("Font")),
                        )?;
                        if let Some(Value::Array(font)) = spec.as_deref() {
                            self.select_font(
                                path,
                                &mut state,
                                font.get(0),
                                before,
                                Selector::State(name),
                                stack.last(),
                            )?;
                        } else {
                            path.owners.truncate(before);
                        }
                    }
                }
                b"q" => saved.try_push(state)?,
                b"Q" => {
                    if let Some(previous) = saved.pop() {
                        state = previous
                    }
                }
                b"Tf" if !matches!(self, Self::Colour(_)) => {
                    let Some(Value::Name(name)) = operands.first() else {
                        continue;
                    };
                    let before = path.owners.len();
                    let fonts = path.resolve(resources.and_then(|d| d.get("Font")))?;
                    self.select_font(
                        path,
                        &mut state,
                        fonts
                            .as_deref()
                            .and_then(value_dict)
                            .and_then(|d| d.get(name.as_bytes())),
                        before,
                        Selector::Font(name),
                        stack.last(),
                    )?;
                }
                b"Tj" | b"TJ" | b"'" | b"\"" if !matches!(self, Self::Colour(_)) => {
                    if let Self::DamagedProgram(check) = self {
                        // A text-show with an empty string still uses the selected
                        // font for the embedding rule (veraPDF 6.2.11.4.1-1).
                        if !state.invisible_text
                            && let Some(i) = state.selected_font
                        {
                            check.shown(path, i)?;
                        }
                        continue;
                    }
                    if matches!(self, Self::MissingProgram(_)) {
                        if state.invisible_text {
                            continue;
                        }
                        if let Some(index) = state.selected_font {
                            path.appearance_fonts[index].shown = true;
                        }
                        if state.glyphs[0] {
                            let (start, end) = state.font_path;
                            let owners = &path.font_owners[start..end];
                            let target = if state.program_only {
                                &mut path.changed_programs
                            } else {
                                found = true;
                                &mut path.owners
                            };
                            if !target.ends_with(owners) {
                                target.try_extend_from_slice(owners)?;
                            }
                        }
                        continue;
                    }
                    if matches!(self, Self::Descriptor(_)) && state.glyphs[0] {
                        return Ok(true);
                    }
                    let shown = |v: &Value| matches!(v,Value::String(s) if s.as_bytes().iter().any(|b| state.glyphs[usize::from(*b)]));
                    if match operands.last() {
                        Some(Value::Array(items)) => items.iter().any(shown),
                        Some(v) => shown(v),
                        None => false,
                    } {
                        return Ok(true);
                    }
                }
                _ => {}
            }
        }
        Ok(found)
    }

    fn form(
        self,
        path: &mut PathReads<'_>,
        raw: Option<&Value>,
        inherited: Inherited<'_>,
        state: GraphicsState,
        stack: &mut BudgetVec<'_, Reference>,
    ) -> Result<bool> {
        let Some(Value::Reference(id)) = raw else {
            return Ok(false);
        };
        if stack.contains(id) {
            return Ok(false);
        }
        let form = path.resolve(raw)?;
        let Some(Value::Stream(form)) = form.as_deref() else {
            return Ok(false);
        };
        if !named(form.dict(), "Subtype", b"Form") {
            return Ok(false);
        }
        if stack.len() >= MAX_DEPTH {
            return Err(LimitExceeded::over(
                LimitCode::ObjectDepth,
                MAX_DEPTH as u64,
                stack.len() as u64 + 1,
            )
            .into());
        }
        let data = match form.decoded_as(StreamKind::PageContent, path.budget) {
            Ok(data) => data,
            Err(e) if e.limit().is_none() => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let ops = Operations::parse(data.into(), path.budget)?;
        let local = path.resolve(form.dict().get("Resources"))?;
        let fallback;
        let resources = match local.as_deref().and_then(value_dict) {
            Some(resources) => Some(resources),
            None => match inherited {
                Inherited::Resources(resources) => resources,
                Inherited::Page(page) => {
                    fallback = path.resources(page)?;
                    fallback.as_deref().and_then(value_dict)
                }
            },
        };
        stack.try_push(*id)?;
        let found = self.stream(path, &ops, resources, state, stack)?;
        stack.pop();
        Ok(found)
    }

    pub(super) fn page(self, path: &mut PathReads<'_>, page: &Page) -> Result<bool> {
        let mut reads = Reads::new(path.version, path.budget);
        let content = PageContent::read(&mut reads, page)?;
        for part in content.parts() {
            path.owners.try_push(part.stream.number())?
        }
        let resources = path.resources(page)?;
        self.stream(
            path,
            content.operations(),
            resources.as_deref().and_then(value_dict),
            GraphicsState {
                glyphs: [false; 256],
                initial_gray: [true; 2],
                invisible_text: false,
                font_path: (0, 0),
                selected_font: None,
                program_only: false,
            },
            &mut BudgetVec::new(path.budget),
        )
    }

    pub(super) fn in_document(self, version: &Version, budget: &Budget) -> Result<bool> {
        let pages = PageIndex::build(&mut Reads::new(version, budget))?;
        for page in pages.pages() {
            if self.page(&mut PathReads::new(version, budget), page)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Annotations may use one normal Form or a dictionary of named normal Forms.
/// The archival and accessibility font rules apply to each stored normal state.
pub(super) fn missing_appearance_font(
    path: &mut PathReads<'_>,
    annotation: &Dict,
    page: &Page,
    existing: Option<&[(AppearanceFont, bool)]>,
) -> Result<bool> {
    Use::MissingProgram(existing).appearance(path, annotation, page)
}

impl Use<'_> {
    pub(super) fn appearance(
        self,
        path: &mut PathReads<'_>,
        annotation: &Dict,
        page: &Page,
    ) -> Result<bool> {
        let ap = path.resolve(annotation.get("AP"))?;
        let normal = ap.as_deref().and_then(value_dict).and_then(|d| d.get("N"));
        let resolved = path.resolve(normal)?;
        let state = GraphicsState {
            glyphs: [false; 256],
            initial_gray: [true; 2],
            invisible_text: false,
            font_path: (0, 0),
            selected_font: None,
            program_only: false,
        };
        let mut stack = BudgetVec::new(path.budget);
        match resolved.as_deref() {
            Some(Value::Stream(_)) => {
                self.form(path, normal, Inherited::Page(page), state, &mut stack)
            }
            Some(Value::Dict(states)) => {
                let mut found = false;
                for (_, item) in states.iter() {
                    path.budget.poll()?;
                    let previous = path.owners.len();
                    if self.form(path, Some(item), Inherited::Page(page), state, &mut stack)? {
                        found = true;
                    } else {
                        path.owners.truncate(previous);
                    }
                }
                Ok(found)
            }
            _ => Ok(false),
        }
    }
}

fn missing_program(path: &mut PathReads<'_>, font: &Value) -> Result<bool> {
    let value = path.resolve(Some(font))?;
    let Some(font) = value.as_deref().and_then(value_dict) else {
        return Ok(false);
    };
    if named(font, "Subtype", b"Type0") {
        let children = path.resolve(font.get("DescendantFonts"))?;
        let Some(Value::Array(children)) = children.as_deref() else {
            return Ok(false);
        };
        let child = path.resolve(children.get(0))?;
        let Some(child) = child.as_deref().and_then(value_dict) else {
            return Ok(false);
        };
        return missing_descriptor_program(path, child);
    }
    if named(font, "Subtype", b"Type3") {
        return Ok(false);
    }
    missing_descriptor_program(path, font)
}

fn missing_descriptor_program(path: &mut PathReads<'_>, font: &Dict) -> Result<bool> {
    let descriptor = path.resolve(font.get("FontDescriptor"))?;
    let desc = descriptor.as_deref().and_then(value_dict);
    for key in ["FontFile", "FontFile2", "FontFile3"] {
        let file = path.resolve(desc.and_then(|d| d.get(key)))?;
        if matches!(file.as_deref(), Some(Value::Stream(_))) {
            return Ok(false);
        }
    }
    Ok(true)
}

const ARCHIVAL_MAX_DEPTH: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArchivalSpace {
    Independent,
    Device(IccColorSpace),
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupSpace {
    Known(IccColorSpace),
    Unknown,
}

#[derive(Clone, Copy)]
struct ArchivalState {
    fill: ArchivalSpace,
    stroke: ArchivalSpace,
    text_mode: i64,
    type3: bool,
}

fn device_by_name(bytes: &[u8]) -> Option<IccColorSpace> {
    match bytes {
        b"DeviceGray" => Some(IccColorSpace::Gray),
        b"DeviceRGB" => Some(IccColorSpace::Rgb),
        b"DeviceCMYK" => Some(IccColorSpace::Cmyk),
        _ => None,
    }
}

fn category_dict<'a>(
    version: &'a Version,
    resources: Option<&'a Dict>,
    category: &str,
    budget: &Budget,
) -> Result<Option<Resolved<'a>>> {
    let Some(raw) = resources.and_then(|res| res.get(category)) else {
        return Ok(None);
    };
    resolved(version, raw, budget)
}

fn lookup<'a>(
    version: &'a Version,
    resources: Option<&'a Dict>,
    category: &str,
    key: &[u8],
    budget: &Budget,
) -> Result<Option<(Option<Reference>, Resolved<'a>)>> {
    let Some(cat) = category_dict(version, resources, category, budget)? else {
        return Ok(None);
    };
    let Some(dict) = value_dict(&cat) else {
        return Ok(None);
    };
    let Some(raw) = dict.get(key) else {
        return Ok(None);
    };
    let reference = match raw {
        Value::Reference(r) => Some(*r),
        _ => None,
    };
    let Some(val) = resolved(version, raw, budget)? else {
        return Ok(None);
    };
    let owned = match val {
        Resolved::Borrowed(v) => Resolved::Indirect(Arc::new(v.clone())),
        Resolved::Indirect(arc) => Resolved::Indirect(arc),
    };
    Ok(Some((reference, owned)))
}

pub(super) fn named_resolved(
    version: &Version,
    dict: &Dict,
    key: &str,
    expected: &[u8],
    budget: &Budget,
) -> Result<bool> {
    let Some(raw) = dict.get(key) else {
        return Ok(false);
    };
    Ok(matches!(
        resolved(version, raw, budget)?.as_deref(),
        Some(Value::Name(name)) if name.as_bytes() == expected
    ))
}

fn cie_family(version: &Version, space: &Value, budget: &Budget) -> Result<Option<IccColorSpace>> {
    let Value::Array(items) = space else {
        return Ok(None);
    };
    let (Some(raw_family), Some(raw_params)) = (items.get(0), items.get(1)) else {
        return Ok(None);
    };
    let Some(family) = resolved(version, raw_family, budget)? else {
        return Ok(None);
    };
    let Value::Name(family_name) = &*family else {
        return Ok(None);
    };
    let Some(parameters) = resolved(version, raw_params, budget)? else {
        return Ok(None);
    };
    match family_name.as_bytes() {
        b"CalGray" if value_dict(&parameters).is_some() => Ok(Some(IccColorSpace::Gray)),
        b"CalRGB" | b"Lab" if value_dict(&parameters).is_some() => Ok(Some(IccColorSpace::Rgb)),
        b"ICCBased" => {
            let Value::Stream(stream) = &*parameters else {
                return Ok(None);
            };
            let count = stream
                .dict()
                .get("N")
                .map(|v| resolved(version, v, budget))
                .transpose()?
                .flatten();
            Ok(match count.as_deref() {
                Some(Value::Integer(1)) => Some(IccColorSpace::Gray),
                Some(Value::Integer(3)) => Some(IccColorSpace::Rgb),
                Some(Value::Integer(4)) => Some(IccColorSpace::Cmyk),
                _ => None,
            })
        }
        _ => Ok(None),
    }
}

fn resolve_archival_space(
    version: &Version,
    raw_space: Option<&Value>,
    resources: Option<&Dict>,
    budget: &Budget,
) -> Result<ArchivalSpace> {
    let Some(raw) = raw_space else {
        return Ok(ArchivalSpace::Unknown);
    };
    let mut current = resolved(version, raw, budget)?;
    if let Some(Value::Name(name)) = current.as_deref()
        && device_by_name(name.as_bytes()).is_none()
    {
        current =
            lookup(version, resources, "ColorSpace", name.as_bytes(), budget)?.map(|(_, val)| val);
    }
    let Some(space_val) = current.as_deref() else {
        return Ok(ArchivalSpace::Unknown);
    };
    if let Value::Name(name) = space_val
        && let Some(device) = device_by_name(name.as_bytes())
    {
        let default = lookup(
            version,
            resources,
            "ColorSpace",
            device.default_name().as_bytes(),
            budget,
        )?;
        let Some((_, default_val)) = default else {
            return Ok(ArchivalSpace::Device(device));
        };
        return Ok(
            if cie_family(version, &default_val, budget)? == Some(device) {
                ArchivalSpace::Independent
            } else {
                ArchivalSpace::Unknown
            },
        );
    }
    Ok(if cie_family(version, space_val, budget)?.is_some() {
        ArchivalSpace::Independent
    } else {
        ArchivalSpace::Unknown
    })
}

enum HeldResources<'a> {
    Direct(&'a Dict),
    Owned(Arc<Value>),
}

impl HeldResources<'_> {
    fn as_dict(&self) -> Option<&Dict> {
        match self {
            Self::Direct(dict) => Some(dict),
            Self::Owned(value) => value_dict(value),
        }
    }
}

fn page_archival_resources<'a>(
    version: &'a Version,
    page: &'a Page,
    budget: &Budget,
) -> Result<Option<HeldResources<'a>>> {
    if let Some(raw) = page.dict().get("Resources") {
        let res = resolved(version, raw, budget)?;
        if let Some(val) = res
            && value_dict(&val).is_some()
        {
            return Ok(Some(match val {
                Resolved::Borrowed(Value::Dict(d)) => HeldResources::Direct(d),
                Resolved::Borrowed(Value::Stream(s)) => HeldResources::Direct(s.dict()),
                Resolved::Borrowed(_) => return Ok(None),
                Resolved::Indirect(arc) => HeldResources::Owned(arc),
            }));
        }
    }
    let mut parent_raw = page.dict().get("Parent");
    let mut held_node: Option<Arc<Value>> = None;
    let mut depth: usize = 0;
    loop {
        let next = match (parent_raw, &held_node) {
            (Some(raw), None) => resolved(version, raw, budget)?,
            (_, Some(node)) => {
                let Some(raw) = value_dict(node).and_then(|d| d.get("Parent")) else {
                    return Ok(None);
                };
                resolved(version, raw, budget)?
            }
            (None, None) => return Ok(None),
        };
        let Some(node_val) = next else {
            return Ok(None);
        };
        let node_arc = match node_val {
            Resolved::Borrowed(v) => Arc::new(v.clone()),
            Resolved::Indirect(arc) => arc,
        };
        if value_dict(&node_arc).is_none() {
            return Ok(None);
        }
        depth += 1;
        budget.check(LimitCode::ObjectDepth, depth as u64)?;
        if depth > ARCHIVAL_MAX_DEPTH {
            return Err(LimitExceeded::over(
                LimitCode::ObjectDepth,
                ARCHIVAL_MAX_DEPTH as u64,
                depth as u64,
            )
            .into());
        }
        if let Some(raw_res) = value_dict(&node_arc).and_then(|d| d.get("Resources"))
            && let Some(res) = resolved(version, raw_res, budget)?
            && value_dict(&res).is_some()
        {
            let arc = match res {
                Resolved::Borrowed(v) => Arc::new(v.clone()),
                Resolved::Indirect(arc) => arc,
            };
            return Ok(Some(HeldResources::Owned(arc)));
        }
        parent_raw = None;
        held_node = Some(node_arc);
    }
}

struct ArchivalScreen<'a> {
    version: &'a Version,
    budget: &'a Budget,
    part4: bool,
    unsolved: bool,
    active: BudgetVec<'a, Reference>,
}

impl ArchivalScreen<'_> {
    fn used(
        &mut self,
        space: ArchivalSpace,
        intent: Option<OutputIntentSpace>,
        group: Option<GroupSpace>,
    ) -> Option<&'static str> {
        let intent_space = match intent {
            Some(OutputIntentSpace::Known(s)) => Some(s),
            _ => None,
        };
        match space {
            ArchivalSpace::Independent => return None,
            ArchivalSpace::Device(dev) if intent_space == Some(dev) => return None,
            ArchivalSpace::Device(IccColorSpace::Gray) if intent_space.is_some() => return None,
            _ => {}
        }
        let alternate = self.part4
            && matches!(
                space,
                ArchivalSpace::Device(IccColorSpace::Rgb | IccColorSpace::Cmyk)
            );
        if alternate
            && let Some(GroupSpace::Known(g)) = group
            && ArchivalSpace::Device(g) == space
        {
            return None;
        }
        if space == ArchivalSpace::Unknown
            || intent == Some(OutputIntentSpace::Unknown)
            || (alternate && group == Some(GroupSpace::Unknown))
        {
            self.unsolved = true;
            return None;
        }
        match space {
            ArchivalSpace::Device(dev) => Some(dev.label()),
            ArchivalSpace::Independent | ArchivalSpace::Unknown => None,
        }
    }

    fn group(
        &mut self,
        owner: &Dict,
        resources: Option<&Dict>,
        inherited: Option<GroupSpace>,
        intent: Option<OutputIntentSpace>,
    ) -> Result<(Option<GroupSpace>, Option<&'static str>)> {
        let Some(raw_group) = owner.get("Group") else {
            return Ok((inherited, None));
        };
        let group_val = resolved(self.version, raw_group, self.budget)?;
        let Some(data) = group_val.as_deref().and_then(value_dict) else {
            return Ok((inherited, None));
        };
        if !named_resolved(self.version, data, "S", b"Transparency", self.budget)? {
            return Ok((inherited, None));
        }
        let Some(raw_cs) = data.get("CS") else {
            return Ok((inherited, None));
        };
        let mut space = resolved(self.version, raw_cs, self.budget)?;
        if let Some(Value::Name(name)) = space.as_deref()
            && device_by_name(name.as_bytes()).is_none()
        {
            space = lookup(
                self.version,
                resources,
                "ColorSpace",
                name.as_bytes(),
                self.budget,
            )?
            .map(|(_, v)| v);
        }
        match space.as_deref() {
            Some(Value::Name(name)) if device_by_name(name.as_bytes()).is_some() => {
                let resolved_space =
                    resolve_archival_space(self.version, space.as_deref(), resources, self.budget)?;
                Ok((None, self.used(resolved_space, intent, inherited)))
            }
            Some(Value::Array(items)) => {
                let Some(raw_first) = items.get(0) else {
                    return Ok((Some(GroupSpace::Unknown), None));
                };
                let first = resolved(self.version, raw_first, self.budget)?;
                if matches!(
                    first.as_deref(),
                    Some(Value::Name(n)) if matches!(n.as_bytes(), b"CalRGB" | b"ICCBased")
                ) {
                    let blend =
                        cie_family(self.version, space.as_deref().expect("array"), self.budget)?
                            .map_or(GroupSpace::Unknown, GroupSpace::Known);
                    Ok((Some(blend), None))
                } else {
                    Ok((Some(GroupSpace::Unknown), None))
                }
            }
            _ => Ok((Some(GroupSpace::Unknown), None)),
        }
    }

    fn xobject(
        &mut self,
        found: Option<(Option<Reference>, Resolved<'_>)>,
        resources: Option<&Dict>,
        state: ArchivalState,
        intent: Option<OutputIntentSpace>,
        group: Option<GroupSpace>,
    ) -> Result<Option<&'static str>> {
        let Some((reference, item)) = found else {
            self.unsolved = true;
            return Ok(None);
        };
        let Value::Stream(stream) = &*item else {
            self.unsolved = true;
            return Ok(None);
        };
        let dict = stream.dict();
        if named_resolved(self.version, dict, "Subtype", b"Image", self.budget)? {
            let is_mask = dict
                .get("ImageMask")
                .map(|v| resolved(self.version, v, self.budget))
                .transpose()?
                .flatten()
                .as_deref()
                == Some(&Value::Boolean(true));
            let space = if is_mask {
                state.fill
            } else {
                resolve_archival_space(
                    self.version,
                    dict.get("ColorSpace"),
                    resources,
                    self.budget,
                )?
            };
            return Ok(self.used(space, intent, group));
        }
        if !named_resolved(self.version, dict, "Subtype", b"Form", self.budget)?
            || reference.is_some_and(|r| self.active.contains(&r))
        {
            self.unsolved = true;
            return Ok(None);
        }
        let depth = self.active.len() + 1;
        self.budget.check(LimitCode::ObjectDepth, depth as u64)?;
        if depth > ARCHIVAL_MAX_DEPTH {
            return Err(LimitExceeded::over(
                LimitCode::ObjectDepth,
                ARCHIVAL_MAX_DEPTH as u64,
                depth as u64,
            )
            .into());
        }
        let Some(reference) = reference else {
            self.unsolved = true;
            return Ok(None);
        };
        self.active.try_push(reference)?;
        let result = self.form_body(stream, resources, state, intent, group);
        self.active.pop();
        result
    }

    fn form_body(
        &mut self,
        stream: &pyropdf_store::value::Stream,
        resources: Option<&Dict>,
        state: ArchivalState,
        intent: Option<OutputIntentSpace>,
        group: Option<GroupSpace>,
    ) -> Result<Option<&'static str>> {
        let data = match stream.decoded(self.budget) {
            Ok(data) => data,
            Err(error) if error.limit().is_none() => {
                self.unsolved = true;
                return Ok(None);
            }
            Err(error) => return Err(Error::Store(error)),
        };
        self.budget
            .charge(LimitCode::ContentInputSize, data.len() as u64)?;
        let ops = match Operations::parse(Bytes::from(data), self.budget) {
            Ok(ops) => ops,
            Err(error) if error.limit().is_none() => {
                self.unsolved = true;
                return Ok(None);
            }
            Err(error) => return Err(Error::Store(error)),
        };
        self.budget
            .charge(LimitCode::ContentOperationCount, ops.len() as u64)?;
        let own = stream
            .dict()
            .get("Resources")
            .map(|v| resolved(self.version, v, self.budget))
            .transpose()?
            .flatten();
        let own_dict = own.as_deref().and_then(value_dict);
        let local = own_dict.or(resources);
        let (blending, device) = self.group(stream.dict(), local, group, intent)?;
        if device.is_some() {
            return Ok(device);
        }
        self.operations(&ops, local, state, intent, blending)
    }

    fn paint(
        &mut self,
        ops: &Operations,
        op: &Operation,
        resources: Option<&Dict>,
        state: ArchivalState,
        intent: Option<OutputIntentSpace>,
        group: Option<GroupSpace>,
    ) -> Result<Option<&'static str>> {
        let operands = ops.operands(op);
        if op.image_span().is_some() {
            let Some(Value::Dict(fields)) = operands.first() else {
                self.unsolved = true;
                return Ok(None);
            };
            let is_mask = fields
                .get("IM")
                .or_else(|| fields.get("ImageMask"))
                .is_some_and(|v| v == &Value::Boolean(true));
            let color = if is_mask {
                state.fill
            } else {
                let raw_cs = fields.get("CS").or_else(|| fields.get("ColorSpace"));
                let mapped;
                let effective_cs = match raw_cs {
                    Some(Value::Name(name)) => {
                        let expanded = match name.as_bytes() {
                            b"G" => Some(b"DeviceGray".as_slice()),
                            b"RGB" => Some(b"DeviceRGB".as_slice()),
                            b"CMYK" => Some(b"DeviceCMYK".as_slice()),
                            _ => None,
                        };
                        if let Some(full) = expanded {
                            mapped = Value::Name(Name::new(full));
                            Some(&mapped)
                        } else {
                            raw_cs
                        }
                    }
                    other => other,
                };
                resolve_archival_space(self.version, effective_cs, resources, self.budget)?
            };
            return Ok(self.used(color, intent, group));
        }

        let command = ops.operator(op);
        if command == b"gs"
            && let Some(Value::Name(name)) = operands.first()
            && let Some((_, ext)) = lookup(
                self.version,
                resources,
                "ExtGState",
                name.as_bytes(),
                self.budget,
            )?
            && let Some(ext_dict) = value_dict(&ext)
            && let Some(raw_smask) = ext_dict.get("SMask")
            && resolved(self.version, raw_smask, self.budget)?
                .as_deref()
                .and_then(value_dict)
                .is_some()
        {
            self.unsolved = true;
        }
        if command == b"Do"
            && let Some(first) = operands.first()
        {
            let entry = match first {
                Value::Name(name) => lookup(
                    self.version,
                    resources,
                    "XObject",
                    name.as_bytes(),
                    self.budget,
                )?,
                _ => None,
            };
            return self.xobject(entry, resources, state, intent, group);
        }
        if command == b"sh"
            && let Some(first) = operands.first()
        {
            let shading = match first {
                Value::Name(name) => lookup(
                    self.version,
                    resources,
                    "Shading",
                    name.as_bytes(),
                    self.budget,
                )?,
                _ => None,
            };
            let color = match shading.as_ref().and_then(|(_, v)| value_dict(v)) {
                Some(dict) => resolve_archival_space(
                    self.version,
                    dict.get("ColorSpace"),
                    resources,
                    self.budget,
                )?,
                None => ArchivalSpace::Unknown,
            };
            return Ok(self.used(color, intent, group));
        }

        let text = matches!(command, b"Tj" | b"TJ" | b"'" | b"\"");
        if text && state.type3 {
            self.unsolved = true;
            return Ok(None);
        }
        let fill = matches!(command, b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*")
            || (text && matches!(state.text_mode, 0 | 2 | 4 | 6));
        let stroke = matches!(command, b"s" | b"S" | b"B" | b"B*" | b"b" | b"b*")
            || (text && matches!(state.text_mode, 1 | 2 | 5 | 6));
        if fill && let Some(device) = self.used(state.fill, intent, group) {
            return Ok(Some(device));
        }
        if stroke && let Some(device) = self.used(state.stroke, intent, group) {
            return Ok(Some(device));
        }
        Ok(None)
    }

    fn select(
        &self,
        command: &[u8],
        operands: &[Value],
        resources: Option<&Dict>,
        state: &mut ArchivalState,
    ) -> Result<Option<ArchivalSpace>> {
        let explicit_device = match command {
            b"g" | b"G" => Some(b"DeviceGray".as_slice()),
            b"rg" | b"RG" => Some(b"DeviceRGB".as_slice()),
            b"k" | b"K" => Some(b"DeviceCMYK".as_slice()),
            _ => None,
        };
        if explicit_device.is_some() || (matches!(command, b"cs" | b"CS") && !operands.is_empty()) {
            let named_device;
            let selection = match explicit_device {
                Some(name) => {
                    named_device = Value::Name(Name::new(name));
                    Some(&named_device)
                }
                None => operands.first(),
            };
            let color = resolve_archival_space(self.version, selection, resources, self.budget)?;
            if command.first().is_some_and(u8::is_ascii_uppercase) {
                state.stroke = color;
            } else {
                state.fill = color;
            }
            return Ok(Some(color));
        }
        if command == b"Tr"
            && let Some(Value::Integer(mode)) = operands.first()
        {
            state.text_mode = *mode;
        } else if command == b"Tf"
            && let Some(Value::Name(name)) = operands.first()
        {
            let font = lookup(
                self.version,
                resources,
                "Font",
                name.as_bytes(),
                self.budget,
            )?;
            state.type3 = match font.as_ref().and_then(|(_, v)| value_dict(v)) {
                Some(dict) => named_resolved(self.version, dict, "Subtype", b"Type3", self.budget)?,
                None => false,
            };
        } else if command == b"gs"
            && let Some(Value::Name(name)) = operands.first()
            && let Some((_, gs)) = lookup(
                self.version,
                resources,
                "ExtGState",
                name.as_bytes(),
                self.budget,
            )?
            && let Some(gs_dict) = value_dict(&gs)
            && let Some(raw_font) = gs_dict.get("Font")
            && let Some(Value::Array(entries)) =
                resolved(self.version, raw_font, self.budget)?.as_deref()
            && let Some(first) = entries.get(0)
            && let Some(font) = resolved(self.version, first, self.budget)?
            && let Some(font_dict) = value_dict(&font)
        {
            state.type3 =
                named_resolved(self.version, font_dict, "Subtype", b"Type3", self.budget)?;
        }
        Ok(None)
    }

    fn operations(
        &mut self,
        ops: &Operations,
        resources: Option<&Dict>,
        mut state: ArchivalState,
        intent: Option<OutputIntentSpace>,
        group: Option<GroupSpace>,
    ) -> Result<Option<&'static str>> {
        let mut stack = BudgetVec::new(self.budget);
        for op in ops.operations() {
            self.budget.charge(LimitCode::InterpretationFuel, 1)?;
            if let Some(device) = self.paint(ops, op, resources, state, intent, group)? {
                return Ok(Some(device));
            }
            if op.image_span().is_some() {
                continue;
            }
            let command = ops.operator(op);
            if command == b"q" {
                stack.try_push(state)?;
            } else if command == b"Q" {
                if let Some(previous) = stack.pop() {
                    state = previous;
                }
            } else if let Some(color) =
                self.select(command, ops.operands(op), resources, &mut state)?
                && let Some(device) = self.used(color, intent, group)
            {
                return Ok(Some(device));
            }
        }
        Ok(None)
    }

    fn document(&mut self) -> Result<Option<&'static str>> {
        let cat = catalog(self.version, self.budget)?;
        let global_intent = archival_output_intent(
            self.version,
            cat.as_deref().and_then(value_dict),
            None,
            self.budget,
            true,
        )?;
        let mut reads = Reads::new(self.version, self.budget);
        let pages = PageIndex::build(&mut reads)?;
        for page in pages.pages() {
            self.budget.charge(LimitCode::InterpretationFuel, 1)?;
            let held = page_archival_resources(self.version, page, self.budget)?;
            let local = held.as_ref().and_then(HeldResources::as_dict);
            let gray = Value::Name(Name::new(b"DeviceGray".as_slice()));
            let initial = resolve_archival_space(self.version, Some(&gray), local, self.budget)?;
            let page_intent = if self.part4 {
                archival_output_intent(self.version, Some(page.dict()), None, self.budget, true)?
            } else {
                None
            };
            let intent = page_intent.or(global_intent);
            let (group, device) = self.group(page.dict(), local, None, intent)?;
            if device.is_some() {
                return Ok(device);
            }
            let content = match PageContent::read(&mut reads, page) {
                Ok(content) => content,
                Err(error) if error.limit().is_none() => {
                    self.unsolved = true;
                    continue;
                }
                Err(error) => return Err(Error::Store(error)),
            };
            if let Some(device) = self.operations(
                content.operations(),
                local,
                ArchivalState {
                    fill: initial,
                    stroke: initial,
                    text_mode: 0,
                    type3: false,
                },
                intent,
                group,
            )? {
                return Ok(Some(device));
            }
            if let Some(raw_annots) = page.dict().get("Annots") {
                let annots = resolved(self.version, raw_annots, self.budget)?;
                let non_empty = match annots.as_deref() {
                    None | Some(Value::Null) => false,
                    Some(Value::Array(items)) => !items.is_empty(),
                    Some(Value::Dict(dict)) => !dict.is_empty(),
                    Some(Value::String(s)) => !s.as_bytes().is_empty(),
                    Some(Value::Boolean(b)) => *b,
                    Some(Value::Integer(i)) => *i != 0,
                    Some(Value::Real(r)) => r.value() != 0.0,
                    _ => true,
                };
                if non_empty {
                    self.unsolved = true;
                }
            }
        }
        Ok(None)
    }
}

/// Screens a document for used uncalibrated device colour spaces under PDF/A
/// rules. Returns `(device_label, unsolved)`.
pub fn archival_colour(
    version: &Version,
    claim: &str,
    budget: &Budget,
) -> Result<(Option<&'static str>, bool)> {
    let mut screen = ArchivalScreen {
        version,
        budget,
        part4: claim.starts_with("PDF/A-4"),
        unsolved: false,
        active: BudgetVec::new(budget),
    };
    let device = screen.document()?;
    Ok((device, screen.unsolved))
}
