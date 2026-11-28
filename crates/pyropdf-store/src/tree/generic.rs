//! Shared bounded Name Tree and Number Tree traversal, validation, lookup,
//! and copy-on-write path mutation primitives (ISO 32000-2 7.9.6 and 7.9.7).

use std::cmp::Ordering;

use crate::budget::{Budget, BudgetVec, LimitCode};
use crate::refs::{copy_dict_for_edit, copy_for_edit};
use crate::value::{Array, Dict, Name, PdfString, Reference, Value};
use crate::version::table::Table;
use crate::version::{Transaction, Version};
use crate::{Error, LimitExceeded, Result};

use super::{
    MAX_LEAF_PAIRS, MAX_TREE_DEPTH, MAX_TREE_NODES, build_hierarchy, editable, insert_limits,
    located_in, resolve_in,
};

/// Budget limits and limit-code mapping for a name-tree or number-tree walk.
#[derive(Clone, Copy, Debug)]
pub struct TreeLimits {
    /// Maximum node depth (root is depth `1`).
    pub max_depth: usize,
    /// Maximum total visited nodes or entries.
    pub max_nodes: usize,
    /// Optional limit code checked against visited nodes and leaf entries.
    pub count_code: Option<LimitCode>,
    /// Optional limit code charged for `/Kids` fanout edges.
    pub edge_code: Option<LimitCode>,
    /// Optional limit code checked against node depth (`1` at root).
    pub depth_code: Option<LimitCode>,
    /// Optional limit code charged for name-tree key byte lengths.
    pub text_size_code: Option<LimitCode>,
}

impl TreeLimits {
    /// Default structural bounds (`MAX_TREE_DEPTH = 64`, `MAX_TREE_NODES = 1 << 20`,
    /// `StructureTreeCount`).
    pub const STANDARD: Self = Self {
        max_depth: MAX_TREE_DEPTH,
        max_nodes: MAX_TREE_NODES,
        count_code: Some(LimitCode::StructureTreeCount),
        edge_code: None,
        depth_code: None,
        text_size_code: None,
    };

    /// Catalog named-resource bounds matching `Document.named_resources` and
    /// `NamedDestinations` (`NamedDestination*` codes).
    pub const NAMED_RESOURCES: Self = Self {
        max_depth: MAX_TREE_DEPTH,
        max_nodes: MAX_TREE_NODES,
        count_code: Some(LimitCode::NamedDestinationCount),
        edge_code: Some(LimitCode::NamedDestinationEdgeCount),
        depth_code: Some(LimitCode::NamedDestinationDepth),
        text_size_code: Some(LimitCode::NamedDestinationTextSize),
    };
}

impl Default for TreeLimits {
    fn default() -> Self {
        Self::STANDARD
    }
}

/// Physical container location of a resolved leaf entry value so Python
/// callers can build direct container handles without walking the tree again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeLocation {
    /// Indirect object holding the leaf dictionary, or `None` when the leaf is
    /// the direct root dictionary itself.
    pub node: Option<Reference>,
    /// Indirect object holding the `/Names` or `/Nums` array when that array is
    /// itself indirect, or `None` when it is direct on the leaf dictionary.
    pub array_ref: Option<Reference>,
    /// Index of the value (`2 * pair_index + 1`) inside `/Names` or `/Nums`.
    pub index: usize,
}

/// Result of a copy-on-write path insertion or deletion over a tree root.
#[derive(Debug)]
pub struct TreeEditResult<'b> {
    /// New indirect root dictionary reference, or `None` when the deletion
    /// emptied the tree.
    pub new_root: Option<Reference>,
    /// Indirect node and array object numbers along the replaced path (plus any
    /// collapsed/emptied descendants) eligible for retirement.
    pub retired: BudgetVec<'b, u32>,
    /// `true` when an existing key was replaced or deleted; `false` when a new
    /// key was inserted.
    pub replaced: bool,
}

/// Outcome of a copy-on-write insertion when `allow_new` may forbid adding new
/// keys (e.g. deprecated PDF 2.0 resource trees).
#[derive(Debug)]
pub enum TreeInsertOutcome<'b> {
    /// Tree updated; contains the new root and retired objects.
    Edited(TreeEditResult<'b>),
    /// Key was absent and `allow_new` was `false`; no writes were made.
    RefusedNew,
}

trait TreeKey: Clone {
    const ARRAY_KEY: &'static str;

    fn extract(value: &Value) -> Option<Self>;
    fn cmp_keys(left: &Self, right: &Self) -> Ordering;
    fn into_value(self) -> Value;
    fn text_len(&self) -> u64;
    fn bounds_from_dict(
        version: &Version,
        dict: &Dict,
        budget: &Budget,
    ) -> Result<Option<(Self, Self)>>;
}

impl TreeKey for PdfString {
    const ARRAY_KEY: &'static str = "Names";

    fn extract(value: &Value) -> Option<Self> {
        match value {
            Value::String(s) => Some(s.clone()),
            _ => None,
        }
    }

    fn cmp_keys(left: &Self, right: &Self) -> Ordering {
        left.as_bytes().cmp(right.as_bytes())
    }

    fn into_value(self) -> Value {
        Value::String(self)
    }

    fn text_len(&self) -> u64 {
        self.as_bytes().len() as u64
    }

    fn bounds_from_dict(
        version: &Version,
        dict: &Dict,
        budget: &Budget,
    ) -> Result<Option<(Self, Self)>> {
        let Some(Value::Array(limits)) = resolve_in(version, dict.get("Limits"), budget)? else {
            return Ok(None);
        };
        let [low_val, high_val] = limits.as_slice() else {
            return Ok(None);
        };
        let (Some(Value::String(low)), Some(Value::String(high))) = (
            resolve_in(version, Some(low_val), budget)?,
            resolve_in(version, Some(high_val), budget)?,
        ) else {
            return Ok(None);
        };
        Ok(Some((low, high)))
    }
}

impl TreeKey for i64 {
    const ARRAY_KEY: &'static str = "Nums";

    fn extract(value: &Value) -> Option<Self> {
        match value {
            Value::Integer(n) => Some(*n),
            _ => None,
        }
    }

    fn cmp_keys(left: &Self, right: &Self) -> Ordering {
        left.cmp(right)
    }

    fn into_value(self) -> Value {
        Value::Integer(self)
    }

    fn text_len(&self) -> u64 {
        0
    }

    fn bounds_from_dict(
        version: &Version,
        dict: &Dict,
        budget: &Budget,
    ) -> Result<Option<(Self, Self)>> {
        let Some(Value::Array(limits)) = resolve_in(version, dict.get("Limits"), budget)? else {
            return Ok(None);
        };
        let [low_val, high_val] = limits.as_slice() else {
            return Ok(None);
        };
        let (Some(Value::Integer(low)), Some(Value::Integer(high))) = (
            resolve_in(version, Some(low_val), budget)?,
            resolve_in(version, Some(high_val), budget)?,
        ) else {
            return Ok(None);
        };
        Ok(Some((low, high)))
    }
}

struct WalkNode<K> {
    object: Option<Reference>,
    parent_idx: Option<usize>,
    child_idx: usize,
    first: Option<K>,
    last: Option<K>,
    limits: Option<(K, K)>,
    is_leaf: bool,
}

struct WalkSummary<K> {
    nodes: Vec<WalkNode<K>>,
    found_leaf: Option<(usize, usize)>,
    insert_leaf: usize,
    pair_count_total: usize,
}

struct WalkFrame {
    dict: Dict,
    object: Option<Reference>,
    parent_idx: Option<usize>,
    child_idx: usize,
    depth: usize,
}

type FoundValue = Option<(Value, TreeLocation)>;

enum CollectMode<'a, 'b, K> {
    None,
    All(&'a mut BudgetVec<'b, (K, Value, TreeLocation)>),
    TargetKey { target: &'a K, found: FoundValue },
}

pub(crate) fn resolve_non_null(
    version: &Version,
    value: Option<&Value>,
    budget: &Budget,
) -> Result<Option<(Value, Option<Reference>)>> {
    match located_in(version, value, budget)? {
        None | Some((Value::Null, _)) => Ok(None),
        Some(pair) => Ok(Some(pair)),
    }
}

fn check_node_limits(limits: TreeLimits, count: u64, depth: usize, budget: &Budget) -> Result<()> {
    if depth > limits.max_depth {
        return Err(
            LimitExceeded::new(limits.depth_code.unwrap_or(LimitCode::StructureTreeCount)).into(),
        );
    }
    if count > limits.max_nodes as u64 {
        return Err(LimitExceeded::new(LimitCode::StructureTreeCount).into());
    }
    if let Some(code) = limits.count_code {
        budget.check(code, count)?;
    }
    if let Some(code) = limits.depth_code {
        budget.check(code, depth as u64)?;
    }
    Ok(())
}

/// Validates the full tree rooted at `root` and optionally collects entries or
/// resolves `target_key`.
fn walk_tree<'b, K: TreeKey>(
    version: &Version,
    root: &Value,
    limits: TreeLimits,
    target_key: Option<&K>,
    mut collect: CollectMode<'_, 'b, K>,
    budget: &'b Budget,
) -> Result<(WalkSummary<K>, FoundValue)> {
    let Some((Value::Dict(root_dict), root_ref)) = resolve_non_null(version, Some(root), budget)?
    else {
        return Err(Error::malformed("the tree root must be a dictionary"));
    };

    let mut visited: Table<()> = Table::default();
    let mut stack: BudgetVec<'_, WalkFrame> = BudgetVec::new(budget);
    stack.try_push(WalkFrame {
        dict: root_dict,
        object: root_ref,
        parent_idx: None,
        child_idx: 0,
        depth: 1,
    })?;

    let mut nodes: BudgetVec<'_, WalkNode<K>> = BudgetVec::new(budget);
    let mut pair_count_total = 0_usize;
    let mut previous_key: Option<K> = None;
    let mut found_leaf: Option<(usize, usize)> = None;
    let mut insert_leaf: Option<usize> = None;

    while let Some(WalkFrame {
        dict,
        object: obj_ref,
        parent_idx,
        child_idx,
        depth,
    }) = stack.pop()
    {
        budget.poll()?;
        check_node_limits(limits, (nodes.len() + 1) as u64, depth, budget)?;
        if let Some(reference) = obj_ref
            && visited.insert(reference.number(), (), budget)?.is_some()
        {
            return Err(Error::malformed(
                "the tree contains a cycle or repeated node",
            ));
        }
        editable(&dict)?;
        budget.charge(
            LimitCode::MemorySize,
            128_u64.saturating_mul((1 + dict.len()) as u64),
        )?;

        let node_idx = nodes.len();
        let node_limits = if parent_idx.is_some() {
            K::bounds_from_dict(version, &dict, budget)?
        } else {
            None
        };

        let pairs_entry = resolve_non_null(version, dict.get(K::ARRAY_KEY), budget)?;
        let kids_entry = resolve_non_null(version, dict.get("Kids"), budget)?;

        match (pairs_entry, kids_entry) {
            (Some((Value::Array(arr), arr_ref)), None) if arr.len() % 2 == 0 => {
                let pairs_here = arr.len() / 2;
                let next_total = pair_count_total.saturating_add(pairs_here);
                if next_total > limits.max_nodes {
                    return Err(LimitExceeded::new(LimitCode::StructureTreeCount).into());
                }
                if let Some(code) = limits.count_code {
                    budget.check(code, next_total as u64)?;
                }
                budget.charge(
                    LimitCode::MemorySize,
                    128_u64.saturating_mul(pairs_here as u64),
                )?;

                let mut first: Option<K> = None;
                let mut last: Option<K> = None;
                let slice = arr.as_slice();
                for pair_idx in 0..pairs_here {
                    if pair_idx.is_multiple_of(1024) {
                        budget.poll()?;
                    }
                    let key_val = &slice[2 * pair_idx];
                    let Some(key) = K::extract(key_val) else {
                        return Err(Error::malformed(
                            "tree keys must be unique values of the expected type in ascending order",
                        ));
                    };
                    if let Some(prev) = &previous_key
                        && K::cmp_keys(prev, &key) != Ordering::Less
                    {
                        return Err(Error::malformed(
                            "tree keys must be unique values of the expected type in ascending order",
                        ));
                    }
                    if let Some(code) = limits.text_size_code {
                        let len = key.text_len();
                        if len > 0 {
                            budget.charge(code, len)?;
                        }
                    }
                    if first.is_none() {
                        first = Some(key.clone());
                    }
                    last = Some(key.clone());
                    previous_key = Some(key.clone());

                    let loc = TreeLocation {
                        node: obj_ref,
                        array_ref: arr_ref,
                        index: 2 * pair_idx + 1,
                    };
                    if let Some(target) = target_key
                        && K::cmp_keys(&key, target) == Ordering::Equal
                    {
                        found_leaf = Some((node_idx, pair_idx));
                    }
                    match &mut collect {
                        CollectMode::None => {}
                        CollectMode::All(out) => {
                            out.try_push((
                                key,
                                copy_for_edit(&slice[2 * pair_idx + 1], budget)?,
                                loc,
                            ))?;
                        }
                        CollectMode::TargetKey { target, found } => {
                            if K::cmp_keys(&key, target) == Ordering::Equal {
                                *found =
                                    Some((copy_for_edit(&slice[2 * pair_idx + 1], budget)?, loc));
                            }
                        }
                    }
                }
                pair_count_total = next_total;

                if let (Some(target), Some(last_key)) = (target_key, &last)
                    && insert_leaf.is_none()
                    && K::cmp_keys(last_key, target) != Ordering::Less
                {
                    insert_leaf = Some(node_idx);
                }

                nodes.try_push(WalkNode {
                    object: obj_ref,
                    parent_idx,
                    child_idx,
                    first,
                    last,
                    limits: node_limits,
                    is_leaf: true,
                })?;
            }
            (None, Some((Value::Array(kids), _))) => {
                if let Some(code) = limits.edge_code {
                    budget.charge(code, kids.len() as u64)?;
                }
                budget.charge(
                    LimitCode::MemorySize,
                    128_u64.saturating_mul(kids.len() as u64),
                )?;

                nodes.try_push(WalkNode {
                    object: obj_ref,
                    parent_idx,
                    child_idx,
                    first: None,
                    last: None,
                    limits: node_limits,
                    is_leaf: false,
                })?;

                for (idx, kid) in kids.iter().enumerate().rev() {
                    if idx.is_multiple_of(1024) {
                        budget.poll()?;
                    }
                    let Value::Reference(_) = kid else {
                        return Err(Error::malformed(
                            "a tree child must be an indirect dictionary",
                        ));
                    };
                    let Some((Value::Dict(child_dict), Some(child_ref))) =
                        resolve_non_null(version, Some(kid), budget)?
                    else {
                        return Err(Error::malformed(
                            "a tree child must be an indirect dictionary",
                        ));
                    };
                    stack.try_push(WalkFrame {
                        dict: child_dict,
                        object: Some(child_ref),
                        parent_idx: Some(node_idx),
                        child_idx: idx,
                        depth: depth + 1,
                    })?;
                }
            }
            _ => {
                return Err(Error::malformed(
                    "a tree node needs either key/value pairs or children",
                ));
            }
        }
    }

    // Bottom-up `/Limits` verification and range propagation.
    let mut last_leaf_idx = nodes.len().saturating_sub(1);
    for idx in (0..nodes.len()).rev() {
        budget.poll()?;
        if nodes[idx].is_leaf && last_leaf_idx == nodes.len() - 1 && !nodes[last_leaf_idx].is_leaf {
            last_leaf_idx = idx;
        }
        let parent_idx = nodes[idx].parent_idx;
        if let Some(p) = parent_idx {
            let (Some(first), Some(last), Some((lim_low, lim_high))) =
                (&nodes[idx].first, &nodes[idx].last, &nodes[idx].limits)
            else {
                return Err(Error::malformed(
                    "a tree child's Limits must match its first and last keys",
                ));
            };
            if K::cmp_keys(lim_low, first) != Ordering::Equal
                || K::cmp_keys(lim_high, last) != Ordering::Equal
            {
                return Err(Error::malformed(
                    "a tree child's Limits must match its first and last keys",
                ));
            }
            let first_clone = first.clone();
            let last_clone = last.clone();
            if nodes[p].last.is_none() {
                nodes[p].last = Some(last_clone);
            }
            nodes[p].first = Some(first_clone);
        }
    }

    // Find the last leaf in DFS order if target_key > all existing keys.
    if insert_leaf.is_none() {
        insert_leaf = nodes.iter().rposition(|n| n.is_leaf).or(Some(0));
    }

    let collected = match collect {
        CollectMode::TargetKey { found, .. } => found,
        _ => None,
    };

    Ok((
        WalkSummary {
            nodes: nodes.into_vec(),
            found_leaf,
            insert_leaf: insert_leaf.unwrap_or(0),
            pair_count_total,
        },
        collected,
    ))
}

fn validate_key_limit<K: TreeKey>(key: &K, limits: TreeLimits, budget: &Budget) -> Result<()> {
    if let Some(code) = limits.text_size_code {
        budget.check(code, key.text_len())?;
    }
    Ok(())
}

/// Fast `/Limits`-guided lookup for `target` without scanning unrelated leaves.
fn lookup_guided<K: TreeKey>(
    version: &Version,
    root: &Value,
    target: &K,
    limits: TreeLimits,
    budget: &Budget,
) -> Result<Option<(Value, TreeLocation)>> {
    let Some((Value::Dict(mut cur_dict), mut cur_ref)) =
        resolve_non_null(version, Some(root), budget)?
    else {
        return Err(Error::malformed("the tree root must be a dictionary"));
    };
    let mut visited: Table<()> = Table::default();
    let mut depth = 1_usize;

    loop {
        budget.poll()?;
        check_node_limits(limits, depth as u64, depth, budget)?;
        if let Some(reference) = cur_ref
            && visited.insert(reference.number(), (), budget)?.is_some()
        {
            return Err(Error::malformed(
                "the tree contains a cycle or repeated node",
            ));
        }
        editable(&cur_dict)?;

        if let Some((Value::Array(arr), arr_ref)) =
            resolve_non_null(version, cur_dict.get(K::ARRAY_KEY), budget)?
        {
            let slice = arr.as_slice();
            if slice.len() % 2 != 0 {
                return Err(Error::malformed("a tree leaf array has odd length"));
            }
            let pairs = slice.len() / 2;
            // Binary search assumes sorted keys; fall back to linear scan if a
            // key fails extraction or ordering is non-canonical.
            let mut lo = 0_usize;
            let mut hi = pairs;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let Some(mid_key) = K::extract(&slice[2 * mid]) else {
                    break;
                };
                match K::cmp_keys(&mid_key, target) {
                    Ordering::Less => lo = mid + 1,
                    Ordering::Greater => hi = mid,
                    Ordering::Equal => {
                        return Ok(Some((
                            copy_for_edit(&slice[2 * mid + 1], budget)?,
                            TreeLocation {
                                node: cur_ref,
                                array_ref: arr_ref,
                                index: 2 * mid + 1,
                            },
                        )));
                    }
                }
            }
            for pair_idx in 0..pairs {
                if let Some(key) = K::extract(&slice[2 * pair_idx])
                    && K::cmp_keys(&key, target) == Ordering::Equal
                {
                    return Ok(Some((
                        copy_for_edit(&slice[2 * pair_idx + 1], budget)?,
                        TreeLocation {
                            node: cur_ref,
                            array_ref: arr_ref,
                            index: 2 * pair_idx + 1,
                        },
                    )));
                }
            }
            return Ok(None);
        }

        let Some((Value::Array(kids), _)) =
            resolve_non_null(version, cur_dict.get("Kids"), budget)?
        else {
            return Ok(None);
        };
        if kids.is_empty() {
            return Ok(None);
        }
        if let Some(code) = limits.edge_code {
            budget.charge(code, kids.len() as u64)?;
        }

        let mut next_node: Option<(Dict, Reference)> = None;
        for kid in kids.iter() {
            budget.poll()?;
            let Value::Reference(_) = kid else {
                return Err(Error::malformed(
                    "a tree child must be an indirect dictionary",
                ));
            };
            let Some((Value::Dict(child_dict), Some(child_ref))) =
                resolve_non_null(version, Some(kid), budget)?
            else {
                return Err(Error::malformed(
                    "a tree child must be an indirect dictionary",
                ));
            };
            if let Some((low, high)) = K::bounds_from_dict(version, &child_dict, budget)?
                && K::cmp_keys(&low, target) != Ordering::Greater
                && K::cmp_keys(target, &high) != Ordering::Greater
            {
                next_node = Some((child_dict, child_ref));
                break;
            }
        }
        let Some((next_dict, next_ref)) = next_node else {
            return Ok(None);
        };
        cur_dict = next_dict;
        cur_ref = Some(next_ref);
        depth += 1;
    }
}

fn write_cow_leaf<K: TreeKey>(
    transaction: &mut Transaction,
    template: &Dict,
    chunk: &[(K, Value)],
    with_limits: bool,
    budget: &Budget,
) -> Result<(Reference, K, K)> {
    let low = chunk[0].0.clone();
    let high = chunk[chunk.len() - 1].0.clone();
    let mut arr = BudgetVec::new(budget);
    arr.try_reserve_exact(2 * chunk.len())?;
    for (k, v) in chunk {
        arr.try_push(k.clone().into_value())?;
        arr.try_push(copy_for_edit(v, budget)?)?;
    }
    let mut dict = copy_dict_for_edit(template, budget)?;
    dict.remove("Kids");
    dict.remove("Limits");
    #[expect(
        clippy::disallowed_methods,
        reason = "sets the fixed /Names or /Nums key on a tree leaf"
    )]
    dict.insert(
        Name::from(K::ARRAY_KEY),
        Value::Array(Array::from(arr.into_vec())),
    );
    if with_limits {
        insert_limits(
            &mut dict,
            low.clone().into_value(),
            high.clone().into_value(),
        );
    }
    let reference = transaction.allocate()?;
    transaction.write(reference.number(), &Value::Dict(dict), budget)?;
    Ok((reference, low, high))
}

fn write_cow_intermediate<K: TreeKey>(
    transaction: &mut Transaction,
    template: &Dict,
    entries: &[(Reference, K, K)],
    with_limits: bool,
    budget: &Budget,
) -> Result<(Reference, K, K)> {
    let low = entries[0].1.clone();
    let high = entries[entries.len() - 1].2.clone();
    let mut kids = BudgetVec::new(budget);
    kids.try_reserve_exact(entries.len())?;
    for &(r, _, _) in entries {
        kids.try_push(Value::Reference(r))?;
    }
    let mut dict = copy_dict_for_edit(template, budget)?;
    dict.remove("Names");
    dict.remove("Nums");
    dict.remove("Limits");
    #[expect(
        clippy::disallowed_methods,
        reason = "sets the fixed /Kids key on a tree node"
    )]
    dict.insert(
        Name::from("Kids"),
        Value::Array(Array::from(kids.into_vec())),
    );
    if with_limits {
        insert_limits(
            &mut dict,
            low.clone().into_value(),
            high.clone().into_value(),
        );
    }
    let reference = transaction.allocate()?;
    transaction.write(reference.number(), &Value::Dict(dict), budget)?;
    Ok((reference, low, high))
}

/// Validates and locates a node in `summary.nodes[idx]` by re-resolving its
/// dictionary from `version` (when indirect) or using `root` (when `idx == 0`).
fn node_dict_for_edit(
    version: &Version,
    root: &Value,
    node_ref: Option<Reference>,
    budget: &Budget,
) -> Result<Dict> {
    let val = match node_ref {
        Some(r) => {
            let Some(obj) = version
                .get(r.number(), budget)?
                .filter(|o| o.generation() == r.generation())
            else {
                return Err(Error::malformed("tree node vanished during edit"));
            };
            copy_for_edit(obj.value(), budget)?
        }
        None => copy_for_edit(root, budget)?,
    };
    let Value::Dict(dict) = val else {
        return Err(Error::malformed("tree node is not a dictionary"));
    };
    Ok(dict)
}

fn edit_tree_cow<'b, K: TreeKey>(
    transaction: &mut Transaction,
    root: &Value,
    key: K,
    new_value: Option<Value>,
    allow_new: bool,
    limits: TreeLimits,
    budget: &'b Budget,
) -> Result<Option<TreeInsertOutcome<'b>>> {
    if new_value.is_some() {
        validate_key_limit(&key, limits, budget)?;
    }

    let (summary, _) = walk_tree(
        transaction.version(),
        root,
        limits,
        Some(&key),
        CollectMode::None,
        budget,
    )?;

    let is_remove = new_value.is_none();
    let existing = summary.found_leaf;
    if is_remove && existing.is_none() {
        return Ok(None);
    }
    if !is_remove && existing.is_none() {
        if !allow_new {
            return Ok(Some(TreeInsertOutcome::RefusedNew));
        }
        if let Some(code) = limits.count_code {
            budget.check(code, (summary.pair_count_total + 1) as u64)?;
        }
        if let Some(code) = limits.text_size_code {
            let len = key.text_len();
            if len > 0 {
                budget.charge(code, len)?;
            }
        }
    }

    let target_idx = existing.map_or(summary.insert_leaf, |(idx, _)| idx);
    let mut retired = BudgetVec::new(budget);
    let version = transaction.version();

    let target_ref = summary.nodes[target_idx].object;
    let target_dict = node_dict_for_edit(version, root, target_ref, budget)?;
    if let Some(r) = target_ref {
        retired.try_push(r.number())?;
    }

    let mut entries: BudgetVec<'_, (K, Value)> = BudgetVec::new(budget);
    if let Some((Value::Array(arr), arr_ref)) =
        resolve_non_null(version, target_dict.get(K::ARRAY_KEY), budget)?
    {
        if let Some(r) = arr_ref {
            retired.try_push(r.number())?;
        }
        let slice = arr.as_slice();
        let pairs = slice.len() / 2;
        entries.try_reserve_exact(pairs + usize::from(!is_remove))?;
        for i in 0..pairs {
            let Some(k) = K::extract(&slice[2 * i]) else {
                return Err(Error::malformed("invalid tree leaf key"));
            };
            entries.try_push((k, copy_for_edit(&slice[2 * i + 1], budget)?))?;
        }
    } else if let Some((Value::Array(_), arr_ref)) =
        resolve_non_null(version, target_dict.get("Kids"), budget)?
        && let Some(r) = arr_ref
    {
        retired.try_push(r.number())?;
    }

    if let Some(val) = new_value {
        if let Some((_, pair_pos)) = existing {
            entries.as_mut_slice()[pair_pos].1 = val;
        } else {
            let insert_at = entries
                .iter()
                .position(|(k, _)| K::cmp_keys(k, &key) == Ordering::Greater)
                .unwrap_or(entries.len());
            let mut updated = BudgetVec::new(budget);
            updated.try_reserve_exact(entries.len() + 1)?;
            let mut iter = entries.into_vec().into_iter();
            for _ in 0..insert_at {
                if let Some(item) = iter.next() {
                    updated.try_push(item)?;
                }
            }
            updated.try_push((key, val))?;
            for item in iter {
                updated.try_push(item)?;
            }
            entries = updated;
        }
    } else if let Some((_, pair_pos)) = existing {
        let mut updated = BudgetVec::new(budget);
        updated.try_reserve_exact(entries.len().saturating_sub(1))?;
        for (i, item) in entries.into_vec().into_iter().enumerate() {
            if i != pair_pos {
                updated.try_push(item)?;
            }
        }
        entries = updated;
    }

    // Root itself was the leaf (or empty root).
    if summary.nodes[target_idx].parent_idx.is_none() {
        if entries.is_empty() {
            return Ok(Some(TreeInsertOutcome::Edited(TreeEditResult {
                new_root: None,
                retired,
                replaced: existing.is_some(),
            })));
        }
        if entries.len() <= MAX_LEAF_PAIRS {
            let (root_ref, _, _) =
                write_cow_leaf(transaction, &target_dict, &entries, false, budget)?;
            return Ok(Some(TreeInsertOutcome::Edited(TreeEditResult {
                new_root: Some(root_ref),
                retired,
                replaced: existing.is_some(),
            })));
        }
        let mut leaves = BudgetVec::new(budget);
        leaves.try_reserve_exact(entries.len().div_ceil(MAX_LEAF_PAIRS))?;
        let empty_template = Dict::new();
        for chunk in entries.chunks(MAX_LEAF_PAIRS) {
            budget.poll()?;
            leaves.try_push(write_cow_leaf(
                transaction,
                &empty_template,
                chunk,
                true,
                budget,
            )?)?;
        }
        let kids = build_hierarchy(transaction, leaves, K::into_value, budget)?;
        let mut root_dict = copy_dict_for_edit(&target_dict, budget)?;
        root_dict.remove("Names");
        root_dict.remove("Nums");
        root_dict.remove("Limits");
        #[expect(
            clippy::disallowed_methods,
            reason = "sets the fixed /Kids key on the promoted root"
        )]
        root_dict.insert(Name::from("Kids"), Value::Array(kids));
        let root_ref = transaction.allocate()?;
        transaction.write(root_ref.number(), &Value::Dict(root_dict), budget)?;
        return Ok(Some(TreeInsertOutcome::Edited(TreeEditResult {
            new_root: Some(root_ref),
            retired,
            replaced: existing.is_some(),
        })));
    }

    // Non-root leaf: write replacement leaves with `/Limits` and walk up ancestors.
    let mut replacements: BudgetVec<'_, (Reference, K, K)> = BudgetVec::new(budget);
    if !entries.is_empty() {
        replacements.try_reserve_exact(entries.len().div_ceil(MAX_LEAF_PAIRS))?;
        for chunk in entries.chunks(MAX_LEAF_PAIRS) {
            budget.poll()?;
            replacements.try_push(write_cow_leaf(
                transaction,
                &target_dict,
                chunk,
                true,
                budget,
            )?)?;
        }
    }

    let mut cur_child_idx = summary.nodes[target_idx].child_idx;
    let mut cur_parent = summary.nodes[target_idx].parent_idx;

    while let Some(p_idx) = cur_parent {
        budget.poll()?;
        let version = transaction.version();
        let p_ref = summary.nodes[p_idx].object;
        let p_dict = node_dict_for_edit(version, root, p_ref, budget)?;
        if let Some(r) = p_ref {
            retired.try_push(r.number())?;
        }
        let Some((Value::Array(kids), kids_arr_ref)) =
            resolve_non_null(version, p_dict.get("Kids"), budget)?
        else {
            return Err(Error::malformed("tree parent node lacks /Kids"));
        };
        if let Some(r) = kids_arr_ref {
            retired.try_push(r.number())?;
        }

        let mut combined: BudgetVec<'_, (Reference, K, K)> = BudgetVec::new(budget);
        combined.try_reserve_exact(kids.len() + replacements.len())?;
        for (idx, kid) in kids.iter().enumerate() {
            if idx == cur_child_idx {
                for rep in replacements.iter() {
                    combined.try_push(rep.clone())?;
                }
            } else {
                let Some((Value::Dict(kid_dict), Some(kid_ref))) =
                    resolve_non_null(version, Some(kid), budget)?
                else {
                    return Err(Error::malformed(
                        "a tree child must be an indirect dictionary",
                    ));
                };
                let Some((low, high)) = K::bounds_from_dict(version, &kid_dict, budget)? else {
                    return Err(Error::malformed(
                        "a tree child's Limits must match its first and last keys",
                    ));
                };
                combined.try_push((kid_ref, low, high))?;
            }
        }

        let is_root = summary.nodes[p_idx].parent_idx.is_none();
        if is_root {
            if combined.is_empty() {
                return Ok(Some(TreeInsertOutcome::Edited(TreeEditResult {
                    new_root: None,
                    retired,
                    replaced: existing.is_some(),
                })));
            }
            if combined.len() <= MAX_LEAF_PAIRS {
                let (root_ref, _, _) =
                    write_cow_intermediate(transaction, &p_dict, &combined, false, budget)?;
                return Ok(Some(TreeInsertOutcome::Edited(TreeEditResult {
                    new_root: Some(root_ref),
                    retired,
                    replaced: existing.is_some(),
                })));
            }
            let kids = build_hierarchy(transaction, combined, K::into_value, budget)?;
            let mut root_dict = copy_dict_for_edit(&p_dict, budget)?;
            root_dict.remove("Names");
            root_dict.remove("Nums");
            root_dict.remove("Limits");
            #[expect(
                clippy::disallowed_methods,
                reason = "sets the fixed /Kids key on the tree root"
            )]
            root_dict.insert(Name::from("Kids"), Value::Array(kids));
            let root_ref = transaction.allocate()?;
            transaction.write(root_ref.number(), &Value::Dict(root_dict), budget)?;
            return Ok(Some(TreeInsertOutcome::Edited(TreeEditResult {
                new_root: Some(root_ref),
                retired,
                replaced: existing.is_some(),
            })));
        }

        replacements.clear();
        if !combined.is_empty() {
            for chunk in combined.chunks(MAX_LEAF_PAIRS) {
                budget.poll()?;
                replacements.try_push(write_cow_intermediate(
                    transaction,
                    &p_dict,
                    chunk,
                    true,
                    budget,
                )?)?;
            }
        }
        cur_child_idx = summary.nodes[p_idx].child_idx;
        cur_parent = summary.nodes[p_idx].parent_idx;
    }

    Ok(None)
}

/// Validates a Name Tree rooted at `root` (cycles, depth, strictly ascending
/// unique byte-string keys, indirect non-stream `/Kids`, and non-root `/Limits`).
pub fn validate_name_tree(
    version: &Version,
    root: &Value,
    limits: TreeLimits,
    budget: &Budget,
) -> Result<()> {
    walk_tree::<PdfString>(version, root, limits, None, CollectMode::None, budget).map(|_| ())
}

/// Validates a Number Tree rooted at `root` (cycles, depth, strictly ascending
/// unique integer keys, indirect non-stream `/Kids`, and non-root `/Limits`).
pub fn validate_number_tree(
    version: &Version,
    root: &Value,
    limits: TreeLimits,
    budget: &Budget,
) -> Result<()> {
    walk_tree::<i64>(version, root, limits, None, CollectMode::None, budget).map(|_| ())
}

/// Validates and collects all `(key, value, location)` entries of a Name Tree
/// in ascending key order.
pub fn name_tree_entries<'b>(
    version: &Version,
    root: &Value,
    limits: TreeLimits,
    budget: &'b Budget,
) -> Result<BudgetVec<'b, (PdfString, Value, TreeLocation)>> {
    let mut out = BudgetVec::new(budget);
    walk_tree(
        version,
        root,
        limits,
        None,
        CollectMode::All(&mut out),
        budget,
    )?;
    Ok(out)
}

/// Validates and collects all `(key, value, location)` entries of a Number Tree
/// in ascending key order.
pub fn number_tree_entries<'b>(
    version: &Version,
    root: &Value,
    limits: TreeLimits,
    budget: &'b Budget,
) -> Result<BudgetVec<'b, (i64, Value, TreeLocation)>> {
    let mut out = BudgetVec::new(budget);
    walk_tree(
        version,
        root,
        limits,
        None,
        CollectMode::All(&mut out),
        budget,
    )?;
    Ok(out)
}

/// Looks up `key` in a Name Tree rooted at `root`. When `validate` is `true`,
/// validates the entire tree (matching `NamedResources`); when `false`, performs
/// a `/Limits`-guided search along a single path.
pub fn name_tree_get(
    version: &Version,
    root: &Value,
    key: &[u8],
    validate: bool,
    limits: TreeLimits,
    budget: &Budget,
) -> Result<Option<(Value, TreeLocation)>> {
    let target = PdfString::literal(key);
    if validate {
        let (_, found) = walk_tree(
            version,
            root,
            limits,
            Some(&target),
            CollectMode::TargetKey {
                target: &target,
                found: None,
            },
            budget,
        )?;
        Ok(found)
    } else {
        lookup_guided(version, root, &target, limits, budget)
    }
}

/// Looks up `key` in a Number Tree rooted at `root`. When `validate` is `true`,
/// validates the entire tree; when `false`, performs a `/Limits`-guided search.
pub fn number_tree_get(
    version: &Version,
    root: &Value,
    key: i64,
    validate: bool,
    limits: TreeLimits,
    budget: &Budget,
) -> Result<Option<(Value, TreeLocation)>> {
    if validate {
        let (_, found) = walk_tree(
            version,
            root,
            limits,
            Some(&key),
            CollectMode::TargetKey {
                target: &key,
                found: None,
            },
            budget,
        )?;
        Ok(found)
    } else {
        lookup_guided(version, root, &key, limits, budget)
    }
}

/// Inserts or replaces `(key, value)` in a Name Tree rooted at `root` using
/// copy-on-write path replacement, leaving shared sibling nodes untouched.
pub fn insert_name_tree_cow<'b>(
    transaction: &mut Transaction,
    root: &Value,
    key: PdfString,
    value: Value,
    limits: TreeLimits,
    budget: &'b Budget,
) -> Result<TreeEditResult<'b>> {
    match edit_tree_cow(transaction, root, key, Some(value), true, limits, budget)? {
        Some(TreeInsertOutcome::Edited(res)) => Ok(res),
        _ => unreachable!("allow_new=true always returns Edited"),
    }
}

/// Inserts or replaces `(key, value)` in a Name Tree rooted at `root` when
/// `allow_new` controls whether new keys may be added.
pub fn insert_name_tree_cow_checked<'b>(
    transaction: &mut Transaction,
    root: &Value,
    key: PdfString,
    value: Value,
    allow_new: bool,
    limits: TreeLimits,
    budget: &'b Budget,
) -> Result<TreeInsertOutcome<'b>> {
    match edit_tree_cow(
        transaction,
        root,
        key,
        Some(value),
        allow_new,
        limits,
        budget,
    )? {
        Some(outcome) => Ok(outcome),
        None => unreachable!("insert always returns Some"),
    }
}

/// Removes `key` from a Name Tree rooted at `root` using copy-on-write path
/// replacement. Returns `Ok(None)` when `key` is absent.
pub fn remove_name_tree_cow<'b>(
    transaction: &mut Transaction,
    root: &Value,
    key: &[u8],
    limits: TreeLimits,
    budget: &'b Budget,
) -> Result<Option<TreeEditResult<'b>>> {
    match edit_tree_cow(
        transaction,
        root,
        PdfString::literal(key),
        None,
        true,
        limits,
        budget,
    )? {
        Some(TreeInsertOutcome::Edited(res)) => Ok(Some(res)),
        Some(TreeInsertOutcome::RefusedNew) => unreachable!("remove never returns RefusedNew"),
        None => Ok(None),
    }
}

/// Inserts or replaces `(key, value)` in a Number Tree rooted at `root` using
/// copy-on-write path replacement.
pub fn insert_number_tree_cow<'b>(
    transaction: &mut Transaction,
    root: &Value,
    key: i64,
    value: Value,
    limits: TreeLimits,
    budget: &'b Budget,
) -> Result<TreeEditResult<'b>> {
    match edit_tree_cow(transaction, root, key, Some(value), true, limits, budget)? {
        Some(TreeInsertOutcome::Edited(res)) => Ok(res),
        _ => unreachable!("allow_new=true always returns Edited"),
    }
}

/// Removes `key` from a Number Tree rooted at `root` using copy-on-write path
/// replacement. Returns `Ok(None)` when `key` is absent.
pub fn remove_number_tree_cow<'b>(
    transaction: &mut Transaction,
    root: &Value,
    key: i64,
    limits: TreeLimits,
    budget: &'b Budget,
) -> Result<Option<TreeEditResult<'b>>> {
    match edit_tree_cow(transaction, root, key, None, true, limits, budget)? {
        Some(TreeInsertOutcome::Edited(res)) => Ok(Some(res)),
        Some(TreeInsertOutcome::RefusedNew) => unreachable!("remove never returns RefusedNew"),
        None => Ok(None),
    }
}
