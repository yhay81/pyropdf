//! ISO 32000-2 Annex Q transparency detection on the current store version.
//!
//! Mirrors `python/pyropdf/_transparency.py` using the shared bounded
//! content-stream and resource walker (DESIGN.md F5, F6).

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use pyropdf_store::budget::{Budget, BudgetVec, LimitCode, try_insert_set};
use pyropdf_store::memo::Reads;
use pyropdf_store::pages::{Page, PageIndex};
use pyropdf_store::value::{Dict, Reference, Stream, Value};
use pyropdf_store::version::Version;
use pyropdf_store::{Error, LimitExceeded};

use super::Operations;
use super::page::PageContent;
use super::walk::{
    ScopeId, dict_or_stream_dict, page_resources, parse_stream_operations, resolve, resolve_ref,
};

/// Maximum nesting depth of Form XObjects / Patterns / Type 3 CharProcs.
const MAX_DEPTH: usize = 32;

/// Result type for Annex Q transparency analysis.
pub type Result<T, E = TransparencyError> = std::result::Result<T, E>;

/// Why transparency inspection failed or refused.
#[derive(Debug)]
pub enum TransparencyError {
    Store(Error),
    Pdf(String),
}

impl fmt::Display for TransparencyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(err) => fmt::Display::fmt(err, f),
            Self::Pdf(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for TransparencyError {}

impl From<Error> for TransparencyError {
    fn from(err: Error) -> Self {
        Self::Store(err)
    }
}

impl From<LimitExceeded> for TransparencyError {
    fn from(refusal: LimitExceeded) -> Self {
        Self::Store(Error::from(refusal))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TargetId {
    Indirect(Reference),
    Direct {
        scope: ScopeId,
        category: u8,
        name: Box<[u8]>,
    },
}

#[derive(Clone, Debug)]
struct ResourceTarget {
    id: TargetId,
    value: Arc<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct StateKey {
    fill: bool,
    stroke: bool,
    blend: bool,
    mask: bool,
    fill_pattern: Option<TargetId>,
    stroke_pattern: Option<TargetId>,
    font: Option<TargetId>,
    text_mode: i64,
}

#[derive(Clone, Debug, Default)]
struct State {
    fill: bool,
    stroke: bool,
    blend: bool,
    mask: bool,
    fill_pattern: Option<ResourceTarget>,
    stroke_pattern: Option<ResourceTarget>,
    font: Option<ResourceTarget>,
    text_mode: i64,
}

impl State {
    fn key(&self) -> StateKey {
        StateKey {
            fill: self.fill,
            stroke: self.stroke,
            blend: self.blend,
            mask: self.mask,
            fill_pattern: self.fill_pattern.as_ref().map(|t| t.id.clone()),
            stroke_pattern: self.stroke_pattern.as_ref().map(|t| t.id.clone()),
            font: self.font.as_ref().map(|t| t.id.clone()),
            text_mode: self.text_mode,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct DoneKey {
    stream: Reference,
    scope: ScopeId,
    state: StateKey,
}

struct StackChargeGuard<'b> {
    budget: &'b Budget,
    count: usize,
}

impl Drop for StackChargeGuard<'_> {
    fn drop(&mut self) {
        if self.count > 0 {
            self.budget.release(
                LimitCode::MemorySize,
                (self.count as u64).saturating_mul(256),
            );
        }
    }
}

/// Evaluates whether `page_ref` uses transparent imaging under ISO 32000-2 Annex Q.
///
/// Returns `Ok(None)` when `page_ref` is no longer in `index`.
pub fn page_uses_transparency(
    version: &Version,
    index: &PageIndex,
    page_ref: Reference,
    budget: &Budget,
) -> Result<Option<bool>> {
    let Some(at) = index.index_of(page_ref) else {
        return Ok(None);
    };
    let page = &index.pages()[at];
    let mut walker = AnnexQ {
        version,
        budget,
        active: BudgetVec::new(budget),
        done: HashSet::new(),
    };
    walker.page(page).map(Some)
}

struct AnnexQ<'a> {
    version: &'a Version,
    budget: &'a Budget,
    active: BudgetVec<'a, Reference>,
    done: HashSet<DoneKey>,
}

impl<'a> AnnexQ<'a> {
    fn page(&mut self, page: &Page) -> Result<bool> {
        let (scope, resources) = page_resources(self.version, page, true, self.budget)?;
        let content = PageContent::read(&mut Reads::new(self.version, self.budget), page)?;
        if self.operations(
            content.operations(),
            &scope,
            resources.as_deref(),
            State::default(),
        )? {
            return Ok(true);
        }
        let Some(annots_resolved) = resolve(self.version, page.dict().get("Annots"), self.budget)?
        else {
            return Ok(false);
        };
        if let Value::Array(annotations) = annots_resolved.as_value() {
            for annotation in annotations.iter() {
                self.budget.charge(LimitCode::InterpretationFuel, 1)?;
                let Some(annot_resolved) = resolve(self.version, Some(annotation), self.budget)?
                else {
                    continue;
                };
                if let Some(annot_dict) = annot_resolved.as_dict()
                    && self.annotation(annot_dict, &scope, resources.as_deref())?
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn annotation(
        &mut self,
        annotation: &Dict,
        scope: &ScopeId,
        resources: Option<&Value>,
    ) -> Result<bool> {
        if self.blending_entry(annotation.get("BM"))? {
            return Ok(true);
        }
        let Some(ap_resolved) = resolve(self.version, annotation.get("AP"), self.budget)? else {
            return Ok(false);
        };
        let Some(ap_dict) = ap_resolved.as_dict() else {
            return Ok(false);
        };
        for key in ["N", "R", "D"] {
            let Some(entry_val) = ap_dict.get(key) else {
                continue;
            };
            let Some((maybe_ref, entry_resolved)) =
                resolve_ref(self.version, Some(entry_val), self.budget)?
            else {
                continue;
            };
            match &*entry_resolved {
                Value::Stream(stream) => {
                    if let Some(stream_ref) = maybe_ref
                        && self.stream(stream_ref, stream, scope, resources, &State::default())?
                    {
                        return Ok(true);
                    }
                }
                Value::Dict(states) => {
                    for (_, state_val) in states.iter() {
                        self.budget.charge(LimitCode::InterpretationFuel, 1)?;
                        let Some((state_ref, state_resolved)) =
                            resolve_ref(self.version, Some(state_val), self.budget)?
                        else {
                            continue;
                        };
                        if let (Some(stream_ref), Value::Stream(stream)) =
                            (state_ref, &*state_resolved)
                            && self.stream(
                                stream_ref,
                                stream,
                                scope,
                                resources,
                                &State::default(),
                            )?
                        {
                            return Ok(true);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(false)
    }

    fn named(
        &self,
        scope: &ScopeId,
        resources: Option<&Value>,
        category: &str,
        category_tag: u8,
        name_val: &Value,
    ) -> Result<Option<ResourceTarget>> {
        let Value::Name(name) = name_val else {
            return Ok(None);
        };
        let Some(res_dict) = resources.and_then(dict_or_stream_dict) else {
            return Ok(None);
        };
        let Some(table_resolved) = resolve(self.version, res_dict.get(category), self.budget)?
        else {
            return Ok(None);
        };
        let Some(table) = table_resolved.as_dict() else {
            return Ok(None);
        };
        let Some(candidate_raw) = table.get(name.as_bytes()) else {
            return Ok(None);
        };
        let Some((maybe_ref, candidate)) =
            resolve_ref(self.version, Some(candidate_raw), self.budget)?
        else {
            return Ok(None);
        };
        if !matches!(&*candidate, Value::Dict(_) | Value::Stream(_)) {
            return Ok(None);
        }
        let id = match maybe_ref {
            Some(r) => TargetId::Indirect(r),
            None => {
                let mut name_copy = BudgetVec::new(self.budget);
                name_copy.try_extend_from_slice(name.as_bytes())?;
                TargetId::Direct {
                    scope: scope.clone(),
                    category: category_tag,
                    name: name_copy.into_vec().into_boxed_slice(),
                }
            }
        };
        Ok(Some(ResourceTarget {
            id,
            value: candidate,
        }))
    }

    fn blending_entry(&self, raw: Option<&Value>) -> Result<bool> {
        let Some(resolved) = resolve(self.version, raw, self.budget)? else {
            return Ok(false);
        };
        match resolved.as_value() {
            Value::Array(items) => {
                if items.len() != 1 {
                    return Ok(true);
                }
                let first = resolve(self.version, items.get(0), self.budget)?;
                Ok(!matches!(
                    first.as_ref().map(super::walk::Resolved::as_value),
                    Some(Value::Name(name)) if name.as_bytes() == b"Normal"
                ))
            }
            Value::Name(name) => Ok(name.as_bytes() != b"Normal"),
            _ => Ok(false),
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "PDF transparency alpha comparison uses f64"
    )]
    fn as_number(value: &Value) -> Option<f64> {
        match value {
            Value::Integer(n) => Some(*n as f64),
            Value::Real(r) => Some(r.value()),
            _ => None,
        }
    }

    fn apply_graphics(&self, state: &State, node: Option<&ResourceTarget>) -> Result<State> {
        let Some(target) = node else {
            return Ok(state.clone());
        };
        let Some(dict) = dict_or_stream_dict(&target.value) else {
            return Ok(state.clone());
        };
        let mut next = state.clone();
        if let Some(ca_val) = resolve(self.version, dict.get("ca"), self.budget)?
            && let Some(alpha) = Self::as_number(ca_val.as_value())
        {
            next.fill = alpha < 1.0;
        }
        if let Some(ca_val) = resolve(self.version, dict.get("CA"), self.budget)?
            && let Some(alpha) = Self::as_number(ca_val.as_value())
        {
            next.stroke = alpha < 1.0;
        }
        if dict.entries().iter().any(|(k, _)| k.as_bytes() == b"BM") {
            next.blend = self.blending_entry(dict.get("BM"))?;
        }
        if dict.entries().iter().any(|(k, _)| k.as_bytes() == b"SMask") {
            let smask = resolve(self.version, dict.get("SMask"), self.budget)?;
            next.mask = matches!(
                smask.as_ref().map(super::walk::Resolved::as_value),
                Some(Value::Dict(_))
            );
        }
        if let Some(font_arr_resolved) = resolve(self.version, dict.get("Font"), self.budget)?
            && let Value::Array(arr) = font_arr_resolved.as_value()
            && let Some(first_raw) = arr.get(0)
            && let Some((maybe_ref, first_val)) =
                resolve_ref(self.version, Some(first_raw), self.budget)?
            && matches!(&*first_val, Value::Dict(_) | Value::Stream(_))
        {
            let id = match maybe_ref {
                Some(r) => TargetId::Indirect(r),
                None => {
                    // Direct font inside ExtGState: key by ExtGState TargetId + category 10.
                    let mut name_copy = BudgetVec::new(self.budget);
                    match &target.id {
                        TargetId::Indirect(r) => {
                            name_copy.try_extend_from_slice(&r.number().to_be_bytes())?;
                        }
                        TargetId::Direct { name, .. } => {
                            name_copy.try_extend_from_slice(name)?;
                        }
                    }
                    TargetId::Direct {
                        scope: ScopeId::None,
                        category: 10,
                        name: name_copy.into_vec().into_boxed_slice(),
                    }
                }
            };
            next.font = Some(ResourceTarget {
                id,
                value: first_val,
            });
        }
        Ok(next)
    }

    fn select(
        &self,
        state: &State,
        operator: &[u8],
        operands: &[Value],
        scope: &ScopeId,
        resources: Option<&Value>,
    ) -> Result<State> {
        let is_selector = matches!(
            operator,
            b"g" | b"rg"
                | b"k"
                | b"cs"
                | b"sc"
                | b"scn"
                | b"G"
                | b"RG"
                | b"K"
                | b"CS"
                | b"SC"
                | b"SCN"
        );
        if is_selector {
            let is_scn = operator == b"scn" || operator == b"SCN";
            let pattern = if is_scn && let Some(last) = operands.last() {
                self.named(scope, resources, "Pattern", 5, last)?
            } else {
                None
            };
            let mut next = state.clone();
            if operator[0].is_ascii_uppercase() {
                next.stroke_pattern = pattern;
            } else {
                next.fill_pattern = pattern;
            }
            return Ok(next);
        }
        if operator == b"Tf"
            && let Some(first) = operands.first()
        {
            let mut next = state.clone();
            next.font = self.named(scope, resources, "Font", 0, first)?;
            return Ok(next);
        }
        if operator == b"Tr"
            && let Some(Value::Integer(mode)) = operands.first()
        {
            let mut next = state.clone();
            next.text_mode = *mode;
            return Ok(next);
        }
        if operator == b"gs"
            && let Some(first) = operands.first()
        {
            let gs = self.named(scope, resources, "ExtGState", 2, first)?;
            return self.apply_graphics(state, gs.as_ref());
        }
        Ok(state.clone())
    }

    fn stream(
        &mut self,
        target_ref: Reference,
        stream: &Stream,
        caller_scope: &ScopeId,
        caller_resources: Option<&Value>,
        state: &State,
    ) -> Result<bool> {
        if let Some(group_resolved) =
            resolve(self.version, stream.dict().get("Group"), self.budget)?
            && let Some(group_dict) = group_resolved.as_dict()
            && let Some(s_resolved) = resolve(self.version, group_dict.get("S"), self.budget)?
            && matches!(s_resolved.as_value(), Value::Name(n) if n.as_bytes() == b"Transparency")
        {
            return Ok(true);
        }
        if let Some(sub_resolved) =
            resolve(self.version, stream.dict().get("Subtype"), self.budget)?
            && matches!(sub_resolved.as_value(), Value::Name(n) if n.as_bytes() == b"Image")
        {
            let smask = resolve(self.version, stream.dict().get("SMask"), self.budget)?;
            let has_smask = matches!(
                smask.as_ref().map(super::walk::Resolved::as_value),
                Some(Value::Stream(_))
            );
            let smask_in_data =
                resolve(self.version, stream.dict().get("SMaskInData"), self.budget)?;
            let has_in_data = matches!(
                smask_in_data.as_ref().map(super::walk::Resolved::as_value),
                Some(Value::Integer(1 | 2))
            );
            return Ok(has_smask || has_in_data);
        }

        let own = stream
            .dict()
            .get("Resources")
            .map(|v| resolve_ref(self.version, Some(v), self.budget))
            .transpose()?
            .flatten();
        let (env_scope, env_arc);
        let env_resources: Option<&Value> = match own {
            Some((maybe_ref, val)) if matches!(&*val, Value::Dict(_)) => {
                env_scope = match maybe_ref {
                    Some(r) => ScopeId::Indirect(r),
                    None => ScopeId::DirectOfStream(target_ref),
                };
                env_arc = Some(val);
                env_arc.as_deref()
            }
            _ => {
                env_scope = caller_scope.clone();
                caller_resources
            }
        };

        let key = DoneKey {
            stream: target_ref,
            scope: env_scope.clone(),
            state: state.key(),
        };
        if self.done.contains(&key) {
            return Ok(false);
        }
        if self.active.contains(&target_ref) {
            return Err(TransparencyError::Pdf(
                "cycle in page transparency resources".to_owned(),
            ));
        }
        if self.active.len() >= MAX_DEPTH {
            return Err(LimitExceeded::over(
                LimitCode::ObjectDepth,
                MAX_DEPTH as u64,
                self.active.len() as u64 + 1,
            )
            .into());
        }
        self.budget
            .check(LimitCode::ObjectDepth, self.active.len() as u64 + 1)?;
        self.budget.charge(LimitCode::MemorySize, 512)?;
        self.active.try_push(target_ref)?;
        let result = (|| {
            let ops = parse_stream_operations(self.version, stream, true, self.budget)?;
            let found = self.operations(&ops, &env_scope, env_resources, state.clone())?;
            try_insert_set(&mut self.done, key, self.budget)?;
            Ok(found)
        })();
        self.active.pop();
        result
    }

    fn pattern(
        &mut self,
        pattern: Option<&ResourceTarget>,
        scope: &ScopeId,
        resources: Option<&Value>,
        state: &State,
    ) -> Result<bool> {
        let Some(target) = pattern else {
            return Ok(false);
        };
        match &*target.value {
            Value::Stream(stream) => {
                let stream_ref = match target.id {
                    TargetId::Indirect(r) => r,
                    TargetId::Direct { .. } => return Ok(false),
                };
                let mut inner_state = state.clone();
                inner_state.fill_pattern = None;
                inner_state.stroke_pattern = None;
                self.stream(stream_ref, stream, scope, resources, &inner_state)
            }
            Value::Dict(dict) => {
                let Some(params_raw) = dict.get("ExtGState") else {
                    return Ok(false);
                };
                let Some((maybe_ref, params_val)) =
                    resolve_ref(self.version, Some(params_raw), self.budget)?
                else {
                    return Ok(false);
                };
                if !matches!(&*params_val, Value::Dict(_) | Value::Stream(_)) {
                    return Ok(false);
                }
                let gs_target = ResourceTarget {
                    id: maybe_ref.map_or(
                        TargetId::Direct {
                            scope: scope.clone(),
                            category: 11,
                            name: Box::default(),
                        },
                        TargetId::Indirect,
                    ),
                    value: params_val,
                };
                let shading = self.apply_graphics(state, Some(&gs_target))?;
                Ok(shading.fill || shading.blend || shading.mask)
            }
            _ => Ok(false),
        }
    }

    fn type3(
        &mut self,
        font: Option<&ResourceTarget>,
        scope: &ScopeId,
        resources: Option<&Value>,
        state: &State,
    ) -> Result<bool> {
        let Some(target) = font else {
            return Ok(false);
        };
        let Some(dict) = dict_or_stream_dict(&target.value) else {
            return Ok(false);
        };
        let Some(sub_resolved) = resolve(self.version, dict.get("Subtype"), self.budget)? else {
            return Ok(false);
        };
        if !matches!(sub_resolved.as_value(), Value::Name(n) if n.as_bytes() == b"Type3") {
            return Ok(false);
        }
        let Some(charprocs_resolved) = resolve(self.version, dict.get("CharProcs"), self.budget)?
        else {
            return Ok(false);
        };
        let Some(charprocs) = charprocs_resolved.as_dict() else {
            return Ok(false);
        };
        let own = dict
            .get("Resources")
            .map(|v| resolve_ref(self.version, Some(v), self.budget))
            .transpose()?
            .flatten();
        let (eff_scope, eff_arc);
        let eff_resources = match own {
            Some((maybe_ref, val)) if matches!(&*val, Value::Dict(_)) => {
                eff_scope =
                    maybe_ref.map_or_else(|| ScopeId::DirectOfPage(None), ScopeId::Indirect);
                eff_arc = Some(val);
                eff_arc.as_deref()
            }
            _ => {
                eff_scope = scope.clone();
                resources
            }
        };
        for (_, proc_raw) in charprocs.iter() {
            self.budget.charge(LimitCode::InterpretationFuel, 1)?;
            let Some((maybe_ref, proc_val)) =
                resolve_ref(self.version, Some(proc_raw), self.budget)?
            else {
                continue;
            };
            if let (Some(stream_ref), Value::Stream(stream)) = (maybe_ref, &*proc_val)
                && self.stream(stream_ref, stream, &eff_scope, eff_resources, state)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn paint(
        &mut self,
        ops: &Operations,
        op: &super::Operation,
        scope: &ScopeId,
        resources: Option<&Value>,
        state: &State,
    ) -> Result<bool> {
        let operator = ops.operator(op);
        let operands = ops.operands(op);
        let is_inline = op.image_span().is_some();
        let text = !is_inline && matches!(operator, b"Tj" | b"TJ" | b"'" | b"\"");
        let fill = (!is_inline
            && matches!(operator, b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*"))
            || (text && matches!(state.text_mode, 0 | 2 | 4 | 6));
        let stroke = (!is_inline && matches!(operator, b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*"))
            || (text && matches!(state.text_mode, 1 | 2 | 5 | 6));
        let composite = is_inline || matches!(operator, b"sh" | b"Do");
        if !(fill || stroke || composite) {
            return Ok(false);
        }
        if state.mask
            || state.blend
            || ((fill || composite) && state.fill)
            || (stroke && state.stroke)
        {
            return Ok(true);
        }
        if (fill && self.pattern(state.fill_pattern.as_ref(), scope, resources, state)?)
            || (stroke && self.pattern(state.stroke_pattern.as_ref(), scope, resources, state)?)
        {
            return Ok(true);
        }
        if text {
            return self.type3(state.font.as_ref(), scope, resources, state);
        }
        if is_inline {
            if let Some(Value::Dict(dict)) = operands.first() {
                return Ok(matches!(
                    dict.get("SMaskInData"),
                    Some(Value::Integer(1 | 2))
                ));
            }
            return Ok(false);
        }
        if operator == b"Do"
            && let Some(first) = operands.first()
            && let Some(target) = self.named(scope, resources, "XObject", 1, first)?
            && let (TargetId::Indirect(stream_ref), Value::Stream(stream)) =
                (target.id, &*target.value)
        {
            return self.stream(stream_ref, stream, scope, resources, state);
        }
        Ok(false)
    }

    fn operations(
        &mut self,
        ops: &Operations,
        scope: &ScopeId,
        resources: Option<&Value>,
        mut state: State,
    ) -> Result<bool> {
        let mut stack: BudgetVec<'_, State> = BudgetVec::new(self.budget);
        let mut guard = StackChargeGuard {
            budget: self.budget,
            count: 0,
        };
        for op in ops.operations() {
            self.budget.charge(LimitCode::InterpretationFuel, 1)?;
            if self.paint(ops, op, scope, resources, &state)? {
                return Ok(true);
            }
            if op.image_span().is_some() {
                continue;
            }
            let operator = ops.operator(op);
            if operator == b"q" {
                self.budget.charge(LimitCode::MemorySize, 256)?;
                guard.count += 1;
                stack.try_push(state.clone())?;
            } else if operator == b"Q" {
                if let Some(previous) = stack.pop() {
                    state = previous;
                    guard.count -= 1;
                    self.budget.release(LimitCode::MemorySize, 256);
                }
            } else {
                state = self.select(&state, operator, ops.operands(op), scope, resources)?;
            }
        }
        Ok(false)
    }
}
