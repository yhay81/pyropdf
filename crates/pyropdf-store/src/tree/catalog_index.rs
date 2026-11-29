//! Tolerant indexes for the catalog's public attachment and named-page views.
//! These readers accept unsorted leaves, inaccurate limits, direct nodes and cycles.

use std::collections::HashSet;
use std::sync::Arc;

use crate::budget::{Budget, BudgetVec, LimitCode, try_insert_set};
use crate::memo::Reads;
use crate::pages::{MAX_CHAIN, PageIndex};
use crate::value::{Dict, Reference, Value};
use crate::{Error, LimitExceeded, Result};

/// Catalog namespace and its recovery rules.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CatalogTree {
    /// Keep the first raw key even when its file specification is malformed.
    Attachments,
    /// Keep the first live page target for a raw key.
    NamedPages,
}

impl CatalogTree {
    /// PDF dictionary key below the catalog's /Names.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Attachments => "EmbeddedFiles",
            Self::NamedPages => "Pages",
        }
    }

    fn dictionary(self, value: &Value) -> Option<&Dict> {
        match value {
            Value::Dict(dict) => Some(dict),
            Value::Stream(stream) if self == Self::Attachments => Some(stream.dict()),
            _ => None,
        }
    }
}

/// A component of a direct object's path within an indirect root.
#[derive(Clone, Copy)]
pub enum CatalogStep {
    /// Dictionary key used in tree traversal.
    Key(&'static str),
    /// Child number within a /Kids array.
    Index(usize),
}

/// The handle address of a leaf's /Names array, shared by its file specifications.
pub struct CatalogLocation {
    /// Nearest indirect container.
    pub root: Reference,
    /// Direct steps below the container.
    pub path: Vec<CatalogStep>,
}

impl CatalogLocation {
    fn root(root: Reference) -> Self {
        Self {
            root,
            path: Vec::new(),
        }
    }

    fn child(&self, step: CatalogStep, value: &Resolved<'_>, budget: &Budget) -> Result<Self> {
        if let Some(root) = value.reference() {
            return Ok(Self::root(root));
        }
        let mut path = BudgetVec::new(budget);
        path.try_extend_from_slice(&self.path)?;
        path.try_push(step)?;
        Ok(Self {
            root: self.root,
            path: path.into_vec(),
        })
    }
}

enum Resolved<'a> {
    Direct(&'a Value),
    Indirect(Reference, Arc<Value>),
}

impl Resolved<'_> {
    fn value(&self) -> &Value {
        match self {
            Self::Direct(value) => value,
            Self::Indirect(_, value) => value,
        }
    }

    fn reference(&self) -> Option<Reference> {
        match self {
            Self::Direct(_) => None,
            Self::Indirect(reference, _) => Some(*reference),
        }
    }
}

fn resolve<'a>(reads: &mut Reads<'_>, value: Option<&'a Value>) -> Result<Resolved<'a>> {
    reads.budget().poll()?;
    let value = value.unwrap_or(&Value::Null);
    let Value::Reference(mut current) = *value else {
        return Ok(Resolved::Direct(value));
    };
    for _ in 0..MAX_CHAIN {
        let Some(object) = reads
            .get(current.number())?
            .filter(|o| o.generation() == current.generation())
        else {
            return Ok(Resolved::Direct(&Value::Null));
        };
        match **object.value() {
            Value::Reference(next) => current = next,
            _ => return Ok(Resolved::Indirect(current, Arc::clone(object.value()))),
        }
    }
    Err(Error::malformed(
        "a reference chain is longer than 16 references",
    ))
}

/// What one catalog key names, without reading embedded stream data.
pub enum CatalogTarget {
    /// A file specification at an address whose slot identity the store tracks.
    File(Arc<CatalogLocation>, usize),
    /// A live page identity in the version that supplied the tree.
    Page(Reference),
}

/// One unique raw key in tree order.
pub struct CatalogRow {
    /// Bytes as written in the name tree.
    pub key: Vec<u8>,
    /// Decoded PDF text string.
    pub name: String,
    /// Identity or address of the value.
    pub target: CatalogTarget,
    order: usize,
}

/// Failure of a catalog view's bounded walk.
pub enum CatalogReadError {
    /// Store parsing, operational budget or a missing catalog.
    Store(Error),
    /// More than 32 levels.
    Depth,
    /// More than 4096 string-keyed pairs, including duplicates and stale targets.
    Entries,
}

impl From<Error> for CatalogReadError {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

impl From<LimitExceeded> for CatalogReadError {
    fn from(error: LimitExceeded) -> Self {
        Self::Store(error.into())
    }
}

/// Derived catalog view, ordered by raw keys with a secondary decoded-name index.
pub struct CatalogIndex {
    rows: Vec<CatalogRow>,
    by_name: Vec<usize>,
    page_count: Option<usize>,
}

impl CatalogIndex {
    /// Read the catalog tree and record every object on which the result depends.
    pub fn build(
        reads: &mut Reads<'_>,
        kind: CatalogTree,
        decode: fn(&[u8]) -> String,
    ) -> std::result::Result<Self, CatalogReadError> {
        let budget = reads.budget();
        let mut walk = Walker {
            kind,
            decode,
            seen: HashSet::new(),
            rows: BudgetVec::new(budget),
            scanned: 0,
            pages: None,
        };
        let root = reads.trailer().get("Root");
        let catalog = resolve(reads, root)?;
        let (Some(root), Some(dict)) = (
            catalog.reference(),
            CatalogTree::Attachments.dictionary(catalog.value()),
        ) else {
            return Err(Error::stale("the trailer names no catalog dictionary").into());
        };
        let names = resolve(reads, dict.get("Names"))?;
        if let Some(dict) = kind.dictionary(names.value()) {
            let location =
                CatalogLocation::root(root).child(CatalogStep::Key("Names"), &names, budget)?;
            let tree = resolve(reads, dict.get(kind.key()))?;
            let location = location.child(CatalogStep::Key(kind.key()), &tree, budget)?;
            walk.node(reads, &tree, &location, 1)?;
        }
        let mut rows = walk.rows.into_vec();
        rows.sort_unstable_by(|a, b| a.key.cmp(&b.key).then_with(|| a.order.cmp(&b.order)));
        rows.dedup_by(|a, b| a.key == b.key);
        let mut by_name = BudgetVec::new(budget);
        by_name.try_extend(0..rows.len())?;
        by_name.sort_unstable_by(|&a, &b| rows[a].name.cmp(&rows[b].name).then(a.cmp(&b)));
        Ok(Self {
            rows,
            by_name: by_name.into_vec(),
            page_count: walk.pages.as_ref().map(PageIndex::len),
        })
    }

    /// A cached named-page result still observes the active operation's page limit.
    pub fn check_budget(&self, budget: &Budget) -> Result<()> {
        budget.poll()?;
        if let Some(count) = self.page_count {
            budget.check(LimitCode::PageCount, count as u64)?;
        }
        Ok(())
    }

    /// The ordered rows; decoded names can occur more than once.
    pub fn rows(&self) -> &[CatalogRow] {
        &self.rows
    }

    /// First entry in raw key order matching a decoded name.
    pub fn find(&self, name: &[u8]) -> Option<usize> {
        let at = self
            .by_name
            .partition_point(|&i| self.rows[i].name.as_bytes() < name);
        self.by_name
            .get(at)
            .copied()
            .filter(|&i| self.rows[i].name.as_bytes() == name)
    }
}

struct Walker<'b> {
    kind: CatalogTree,
    decode: fn(&[u8]) -> String,
    seen: HashSet<Reference>,
    rows: BudgetVec<'b, CatalogRow>,
    scanned: usize,
    pages: Option<PageIndex>,
}

impl Walker<'_> {
    // Recursion is bounded by the public 32-level safety limit before descending.
    fn node(
        &mut self,
        reads: &mut Reads<'_>,
        value: &Resolved<'_>,
        location: &CatalogLocation,
        depth: usize,
    ) -> std::result::Result<(), CatalogReadError> {
        let Some(dict) = self.kind.dictionary(value.value()) else {
            return Ok(());
        };
        if let Some(r) = value.reference()
            && !try_insert_set(&mut self.seen, r, reads.budget())?
        {
            return Ok(());
        }
        if depth > 32 {
            return Err(CatalogReadError::Depth);
        }
        let names = resolve(reads, dict.get("Names"))?;
        if let Value::Array(items) = names.value() {
            // Each attachment leaf shares one owned slot address across its rows.
            reads.budget().charge(
                LimitCode::MemorySize,
                (size_of::<CatalogLocation>() + 2 * size_of::<usize>()) as u64,
            )?;
            let location =
                Arc::new(location.child(CatalogStep::Key("Names"), &names, reads.budget())?);
            if self.kind == CatalogTree::NamedPages {
                // This reader resolves the entire array, including an odd trailing item.
                for item in items.as_slice() {
                    resolve(reads, Some(item))?;
                }
            }
            for (i, pair) in items.as_slice().as_chunks::<2>().0.iter().enumerate() {
                let key = resolve(reads, Some(&pair[0]))?;
                let Value::String(key) = key.value() else {
                    continue;
                };
                let value = resolve(reads, Some(&pair[1]))?;
                self.scanned += 1;
                if self.scanned > 4096 {
                    return Err(CatalogReadError::Entries);
                }
                let target = match self.kind {
                    CatalogTree::Attachments => {
                        CatalogTarget::File(Arc::clone(&location), 2 * i + 1)
                    }
                    CatalogTree::NamedPages => {
                        let Some(reference) = value
                            .reference()
                            .filter(|_| matches!(value.value(), Value::Dict(_)))
                        else {
                            continue;
                        };
                        let pages = match &self.pages {
                            Some(pages) => pages,
                            None => self.pages.insert(PageIndex::build(reads)?),
                        };
                        if pages.index_of(reference).is_none() {
                            continue;
                        }
                        CatalogTarget::Page(reference)
                    }
                };
                let mut raw = BudgetVec::new(reads.budget());
                raw.try_extend_from_slice(key.as_bytes())?;
                // The decoder emits up to three UTF-8 bytes per input byte. Allow for
                // geometric String growth, then keep only the actual capacity charged.
                let reserve = (raw.len() as u64).saturating_mul(6).max(8);
                reads.budget().charge(LimitCode::MemorySize, reserve)?;
                let name = (self.decode)(&raw);
                reads.budget().release(
                    LimitCode::MemorySize,
                    reserve.saturating_sub(name.capacity() as u64),
                );
                self.rows.try_push(CatalogRow {
                    key: raw.into_vec(),
                    name,
                    target,
                    order: self.scanned,
                })?;
            }
        }
        let kids = resolve(reads, dict.get("Kids"))?;
        if let Value::Array(items) = kids.value() {
            let location = location.child(CatalogStep::Key("Kids"), &kids, reads.budget())?;
            let mut children = BudgetVec::new(reads.budget());
            for item in items.as_slice() {
                children.try_push(resolve(reads, Some(item))?)?;
            }
            for (i, child) in children.iter().enumerate() {
                if self.kind.dictionary(child.value()).is_some() {
                    let child_location =
                        location.child(CatalogStep::Index(i), child, reads.budget())?;
                    self.node(reads, child, &child_location, depth + 1)?;
                }
            }
        }
        Ok(())
    }
}
