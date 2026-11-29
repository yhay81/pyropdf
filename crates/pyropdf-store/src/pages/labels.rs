//! Tolerant reading of the catalog's page-label number tree (ISO 32000-2 §12.4.2).
//! A read records every reference followed, including missing targets, for the
//! version memo. Page-reordering writes use the separate settler in `refs`.

use std::collections::HashSet;
use std::sync::Arc;

use crate::budget::{Budget, BudgetVec, LimitCode, try_insert_set};
use crate::memo::Reads;
use crate::value::{Dict, Reference, Value};
use crate::{Error, LimitExceeded, Result};

/// A stored range. An absent or unknown style uses the prefix alone.
#[derive(Debug)]
pub struct Range {
    pub start: i64,
    pub style: Option<char>,
    pub prefix: String,
    pub first: i64,
}

/// The first range of each start, in ascending order.
pub struct LabelIndex(Vec<Range>);

impl LabelIndex {
    /// Decode prefixes with the same PDF text-string decoder as the public object model.
    pub fn read(reads: &mut Reads<'_>, decode: fn(&[u8]) -> String) -> Result<Self> {
        let trailer = reads.trailer();
        let catalog = resolve(reads, trailer.get("Root"))?;
        let catalog = catalog
            .as_ref()
            .filter(|v| v.id().is_some())
            .and_then(Node::dict)
            .ok_or_else(|| Error::stale("the trailer names no catalog dictionary"))?;
        let root = resolve(reads, catalog.get("PageLabels"))?;
        let mut walk = Walk {
            rows: BudgetVec::new(reads.budget()),
            nodes: HashSet::new(),
            starts: HashSet::new(),
            edges: 0,
            pairs: 0,
            text: 0,
            decode,
        };
        if let Some(root) = root
            && let Some(dict) = root.dict()
        {
            if let Some(id) = root.id() {
                try_insert_set(&mut walk.nodes, id, reads.budget())?;
            }
            walk.visit(reads, dict, 0)?;
        }
        walk.rows.sort_unstable_by_key(|row| row.start);
        Ok(Self(walk.rows.into_vec()))
    }

    #[must_use]
    pub fn ranges(&self) -> &[Range] {
        &self.0
    }

    #[must_use]
    pub fn at(&self, page: usize) -> Option<&Range> {
        let end = self
            .0
            .partition_point(|row| row.start as u64 <= page as u64);
        self.0[..end].last()
    }
}

enum Node<'a> {
    Direct(&'a Value),
    Indirect(Reference, Arc<Value>),
}

impl Node<'_> {
    fn value(&self) -> &Value {
        match self {
            Self::Direct(v) => v,
            Self::Indirect(_, v) => v,
        }
    }

    fn dict(&self) -> Option<&Dict> {
        match self.value() {
            Value::Dict(dict) => Some(dict),
            Value::Stream(stream) => Some(stream.dict()),
            _ => None,
        }
    }

    fn id(&self) -> Option<u32> {
        match self {
            Self::Direct(_) => None,
            Self::Indirect(r, _) => Some(r.number()),
        }
    }
}

fn resolve<'a>(reads: &mut Reads<'_>, value: Option<&'a Value>) -> Result<Option<Node<'a>>> {
    let Some(value) = value else { return Ok(None) };
    let Value::Reference(mut reference) = *value else {
        return Ok(Some(Node::Direct(value)));
    };
    for _ in 0..super::MAX_CHAIN {
        let Some(object) = reads
            .get(reference.number())?
            .filter(|object| object.generation() == reference.generation())
        else {
            return Ok(None);
        };
        match &**object.value() {
            Value::Reference(next) => reference = *next,
            _ => return Ok(Some(Node::Indirect(reference, Arc::clone(object.value())))),
        }
    }
    Err(Error::malformed(
        "a reference chain is longer than 16 references",
    ))
}

/// The public walk has hard bounds even if a caller relaxes the operation budget.
fn check(budget: &Budget, code: LimitCode, value: u64) -> Result<()> {
    budget.check(code, value)?;
    if let Some(limit) = code.default_limit()
        && value > limit
    {
        return Err(LimitExceeded::over(code, limit, value).into());
    }
    Ok(())
}

struct Walk<'b> {
    rows: BudgetVec<'b, Range>,
    nodes: HashSet<u32>,
    starts: HashSet<i64>,
    edges: u64,
    pairs: u64,
    text: u64,
    decode: fn(&[u8]) -> String,
}

impl Walk<'_> {
    fn visit(&mut self, reads: &mut Reads<'_>, dict: &Dict, depth: u64) -> Result<()> {
        let budget = reads.budget();
        if let Some(nums) = resolve(reads, dict.get("Nums"))?
            && let Value::Array(nums) = nums.value()
        {
            for [key, value] in nums.as_slice().as_chunks::<2>().0 {
                self.pairs += 1;
                check(budget, LimitCode::PageLabelRanges, self.pairs)?;
                let start = resolve(reads, Some(key))?;
                let entry = resolve(reads, Some(value))?;
                if let Some(Value::Integer(start)) = start.as_ref().map(Node::value)
                    && *start >= 0
                    && let Some(dict) = entry.as_ref().and_then(Node::dict)
                {
                    self.range(reads, *start, dict)?;
                }
            }
        }
        let kids = resolve(reads, dict.get("Kids"))?;
        let Some(Value::Array(kids)) = kids.as_ref().map(Node::value) else {
            return Ok(());
        };
        // This also checks a node at the depth limit with an empty /Kids.
        check(budget, LimitCode::PageLabelTreeDepth, depth + 1)?;
        let mut pending = BudgetVec::new(budget);
        // Mark on scheduling, in reverse order, as the public traversal does for aliases.
        for kid in kids.iter().rev() {
            self.edges += 1;
            check(budget, LimitCode::PageLabelTreeEdges, self.edges)?;
            if let Some(kid) = resolve(reads, Some(kid))?
                && kid.dict().is_some()
            {
                if let Some(id) = kid.id()
                    && !try_insert_set(&mut self.nodes, id, budget)?
                {
                    continue;
                }
                pending.try_push(kid)?;
            }
        }
        while let Some(kid) = pending.pop() {
            if let Some(dict) = kid.dict() {
                self.visit(reads, dict, depth + 1)?;
            }
        }
        Ok(())
    }

    fn range(&mut self, reads: &mut Reads<'_>, start: i64, dict: &Dict) -> Result<()> {
        let budget = reads.budget();
        let style = match resolve(reads, dict.get("S"))?.as_ref().map(Node::value) {
            Some(Value::Name(name)) => match name.as_bytes() {
                [byte @ (b'D' | b'R' | b'r' | b'A' | b'a')] => Some(char::from(*byte)),
                _ => None,
            },
            _ => None,
        };
        let prefix = resolve(reads, dict.get("P"))?;
        let first = match resolve(reads, dict.get("St"))?.as_ref().map(Node::value) {
            Some(Value::Integer(n)) if *n >= 1 => *n,
            _ => 1,
        };
        self.text += u64::from(style.is_some());
        let code = LimitCode::PageLabelTextSize;
        check(budget, code, self.text)?;
        let prefix = if let Some(Value::String(s)) = prefix.as_ref().map(Node::value) {
            let bytes = s.as_bytes();
            // Even UTF-16BE can encode at most two input bytes per decoded UTF-8 byte,
            // plus a BOM and a trailing odd byte. Bound the temporary before decoding.
            let minimum = (bytes.len() as u64).saturating_sub(3) / 2;
            check(budget, code, self.text.saturating_add(minimum))?;
            budget.charge(
                LimitCode::MemorySize,
                (bytes.len() as u64).saturating_mul(3),
            )?;
            (self.decode)(bytes)
        } else {
            String::new()
        };
        self.text += prefix.len() as u64;
        check(budget, code, self.text)?;
        if try_insert_set(&mut self.starts, start, budget)? {
            self.rows.try_push(Range {
                start,
                style,
                prefix,
                first,
            })?;
        }
        Ok(())
    }
}
