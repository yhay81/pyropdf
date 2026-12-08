//! Values from the objects that hayro-syntax parses (DESIGN.md F5).
//!
//! hayro-syntax parses every object through its public `FromBytes`, and the
//! store converts what it parsed into owned values. The conversion is
//! iterative, so the depth of an object costs no stack, and every collection
//! that it grows from the input charges the operation's budget (F6).

use std::fmt::{self, Write as _};
use std::mem;
use std::panic::{self, AssertUnwindSafe};

use hayro_syntax::object::array::ArrayIter;
use hayro_syntax::object::{self as syntax, FromBytes, MaybeRef, ObjRef, Object};

use super::{
    Array, Bytes, Dict, LENGTH, Name, PdfString, Real, Reference, Stream, StringForm, Value,
    length_value,
};
use crate::budget::{Budget, BudgetVec, LimitCode, StreamKind};
use crate::index::lex::is_white;
use crate::{Error, LimitExceeded, Result};
use hayro_syntax::reader::{Reader, ReaderExt};

/// How many values the conversion converts between two polls of the budget.
const POLL_INTERVAL: u32 = 1024;

/// The deepest nesting of arrays and dictionaries that the conversion
/// accepts, the outermost container being level 1.
///
/// Cloning, comparing, dropping, copying, and decrypting a value recurse
/// into the values it holds, as does the binding's conversion of an operand.
/// hayro-syntax 0.8 parsed no deeper object, which bounded that recursion;
/// hayro-syntax 0.9 parses 512 levels, so the store keeps this bound as its
/// own (F6).
pub const MAX_NESTING: usize = 64;

#[cfg(test)]
thread_local! {
    /// The calls of [`Value::parse`] on this thread, which tests count.
    pub(crate) static PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Value {
    /// Parses the value that `source` begins with, through hayro-syntax.
    ///
    /// The arrays and dictionaries of the value keep their lexemes as slices
    /// of `source`, and a stream keeps its data so. Refuses with a malformed
    /// input error when hayro-syntax reads no value there or the value nests
    /// deeper than [`MAX_NESTING`], and with a limit when the budget refuses:
    /// `object_depth` for an array or a dictionary nested deeper than it
    /// allows, or `memory_size` for what the value holds.
    pub fn parse(source: &Bytes, budget: &Budget) -> Result<Self> {
        Self::parse_with_lengths(source, budget, &|_| Ok(None))
    }

    /// Parses the value that `source` begins with, as [`Value::parse`] does,
    /// and reads the data of a stream whose `/Length` refers to an object as
    /// hayro reads it through the file's cross-reference table.
    ///
    /// `fetch` returns the bytes that the value of the object that a
    /// reference names begins with, as [`Base::object`] returns them. When
    /// the length's object is an integer alone, and the data that it gives
    /// ends at white space and `endstream`, the stream holds that data and
    /// its dictionary keeps the reference. Otherwise the stream holds what
    /// [`Value::parse`] reads: the data before `endstream`, without the
    /// white space that ends it, as it does when `fetch` cannot read the
    /// object. Refuses with the limits that `fetch` refuses with, and as
    /// [`Value::parse`] does.
    ///
    /// [`Base::object`]: crate::version::Base::object
    pub fn parse_with_lengths(
        source: &Bytes,
        budget: &Budget,
        fetch: &dyn Fn(Reference) -> Result<Option<Bytes>>,
    ) -> Result<Self> {
        #[cfg(test)]
        PARSES.with(|parses| parses.set(parses.get() + 1));
        // hayro-syntax 0.8 cannot poll or charge its internal parser (#509).
        // Check either side so an already refused operation never starts it,
        // and a refusal while it runs is returned before conversion. Reads
        // of the base check the bytes against `object_parse_size` first.
        budget.poll()?;
        let result = guard(|| {
            // An indexed body can itself be a reference or a stream. Reading
            // Object at the top level lets hayro distinguish a stream from
            // a dictionary embedded inside another value.
            let object = parse_top_level(source);
            budget.poll()?;
            let object = object
                .ok_or_else(|| Error::malformed("the bytes do not begin with a PDF value"))?;
            Converter::new(source, budget, fetch).convert(object)
        });
        budget.poll()?;
        result
    }

    /// Converts `object`, which hayro-syntax parsed, keeping lexemes where it
    /// borrows from `source`, as [`Value::parse`] converts what it parses.
    ///
    /// The engine converts the operands of content streams so. `object` must
    /// borrow from plain bytes: hayro-syntax's `Pdf` decrypts the strings of
    /// an encrypted document but borrows its containers from the encrypted
    /// bytes, so the lexemes of such an object would be encrypted.
    pub fn from_object(object: &Object<'_>, source: &Bytes, budget: &Budget) -> Result<Self> {
        budget.poll()?;
        let result = guard(|| {
            let mut converter = Converter::new(source, budget, &|_| Ok(None));
            let dict = match object {
                Object::Dict(dict) => Some(dict),
                Object::Stream(stream) => Some(stream.dict()),
                _ => None,
            };
            converter.inline_image =
                dict.is_some_and(|d| !d.is_empty() && !d.data().starts_with(b"<<"));
            converter.convert(MaybeRef::NotRef(object.clone()))
        });
        budget.poll()?;
        result
    }
}

impl Real {
    /// Returns the real that `lexeme` writes, keeping `lexeme`, or `None`
    /// when `lexeme` is not a real of PDF syntax: an optional sign, digits,
    /// and one decimal point, with at least one digit.
    ///
    /// The value is the `f64` that hayro-syntax reads from `lexeme`, as it
    /// reads the real back from a saved file.
    #[must_use]
    pub fn from_lexeme(lexeme: Bytes) -> Option<Self> {
        let text = lexeme.as_slice();
        let unsigned = text
            .strip_prefix(b"+")
            .or_else(|| text.strip_prefix(b"-"))
            .unwrap_or(text);
        let points = unsigned.iter().filter(|&&byte| byte == b'.').count();
        let digits = unsigned.iter().filter(|byte| byte.is_ascii_digit()).count();
        if points != 1 || digits == 0 || points + digits != unsigned.len() {
            return None;
        }
        let number = panic::catch_unwind(|| syntax::Number::from_bytes(text)).ok()??;
        let value = number.as_f64();
        value.is_finite().then_some(Self {
            value,
            lexeme: Some(lexeme),
        })
    }
}

impl Stream {
    /// Returns the data decoded through the stream's filters, by
    /// hayro-syntax, charging its decoded size to `budget` as one stream.
    ///
    /// Refuses with a malformed input error a stream whose filters
    /// hayro-syntax does not decode, such as an image filter, or whose data
    /// is in an external file, and with a limit what the budget does not
    /// allow, such as a chain of more filters than its
    /// `stream_filter_count`. hayro-syntax 0.8 decodes a stream whole and
    /// without a bound (yhay81/pyropdf#48), so the budget counts the
    /// decoded bytes once they are decoded.
    pub fn decoded(&self, budget: &Budget) -> Result<Vec<u8>> {
        self.decoded_as(StreamKind::Any, budget)
    }

    /// Returns the data decoded as [`Stream::decoded`] decodes it, charging
    /// its decoded size as a stream of `kind`, whose limits also bound it.
    pub fn decoded_as(&self, kind: StreamKind, budget: &Budget) -> Result<Vec<u8>> {
        // A stream whose `/F` is a file specification, a string or a
        // dictionary, holds its data in that file, and its own bytes are
        // to be ignored (ISO 32000-2 7.3.8.2), so hayro-syntax refuses to
        // decode it (yhay81/pyropdf#224). A value cannot resolve a
        // reference, which names a file specification there too.
        if matches!(
            self.dict.get("F"),
            Some(Value::String(_) | Value::Dict(_) | Value::Reference(_))
        ) {
            return Err(Error::malformed("the stream's data is in an external file"));
        }
        match self.dict.get("Filter") {
            None => {
                let size = u64::try_from(self.data.len()).unwrap_or(u64::MAX);
                budget.decode(kind).charge(size)?;
                return copy(&self.data, budget).map(Vec::from).map_err(Into::into);
            }
            Some(Value::Array(filters)) => {
                budget.check(
                    LimitCode::StreamFilterCount,
                    u64::try_from(filters.len()).unwrap_or(u64::MAX),
                )?;
            }
            Some(_) => {}
        }
        let mut source = BudgetVec::new(budget);
        crate::write::stream(&mut source, self)?;
        let data = panic::catch_unwind(AssertUnwindSafe(|| {
            match Object::from_bytes(source.as_slice())? {
                Object::Stream(stream) => stream.decoded().ok().map(|data| data.into_owned()),
                _ => None,
            }
        }))
        .ok()
        .flatten()
        .ok_or_else(|| Error::malformed("the stream's filters cannot be decoded"))?;
        let size = u64::try_from(data.len()).unwrap_or(u64::MAX);
        budget.decode(kind).charge(size)?;
        Ok(data)
    }
}

/// Runs a conversion, and turns a panic in hayro-syntax into an error.
///
/// hayro-syntax 0.8 panicked on some malformed input that it skipped but
/// could not read, such as an array that holds a name whose `#` is not
/// followed by two hexadecimal digits. hayro-syntax 0.9 reads that input,
/// and the guard stays for a panic that is not known yet (I3,
/// yhay81/pyropdf#19).
fn guard<T>(conversion: impl FnOnce() -> Result<T>) -> Result<T> {
    panic::catch_unwind(AssertUnwindSafe(conversion))
        .unwrap_or_else(|_| Err(Error::malformed("hayro-syntax panicked on the object")))
}

/// Converts the objects that hayro-syntax parsed from one source.
struct Converter<'s, 'b> {
    /// The bytes that the objects borrow from, which lexemes and stream data
    /// share.
    source: &'s Bytes,
    budget: &'b Budget,
    /// Returns the bytes of the object that a stream's `/Length` refers to.
    fetch: &'s dyn Fn(Reference) -> Result<Option<Bytes>>,
    /// How many values the conversion has converted, for polling the budget.
    steps: u32,
    /// Inline image values and their nested dictionaries contain direct operands.
    inline_image: bool,
}

/// An array or a dictionary whose values are being converted.
enum Frame<'a, 'b> {
    Array {
        items: ArrayIter<'a>,
        values: BudgetVec<'b, Value>,
        lexeme: Option<Bytes>,
    },
    Dict {
        fields: BudgetVec<'b, DictField<'a>>,
        /// How many of the keys have had their values started.
        next: usize,
        entries: BudgetVec<'b, (Name, Value)>,
        lexeme: Option<Bytes>,
        /// The stream whose dictionary this is.
        stream: Option<syntax::Stream<'a>>,
    },
}

/// A decoded key, its first position and the source of its last value.
struct DictField<'a> {
    key: Box<[u8]>,
    first: usize,
    value: &'a [u8],
}

/// What converting an object starts with: the value, or the frame of a
/// container whose values come next.
enum Start<'a, 'b> {
    Value(Value),
    Frame(Frame<'a, 'b>),
}

impl<'s, 'b> Converter<'s, 'b> {
    const fn new(
        source: &'s Bytes,
        budget: &'b Budget,
        fetch: &'s dyn Fn(Reference) -> Result<Option<Bytes>>,
    ) -> Self {
        Self {
            source,
            budget,
            fetch,
            steps: 0,
            inline_image: false,
        }
    }

    /// Converts `object` and everything in it.
    fn convert<'a>(&mut self, object: MaybeRef<Object<'a>>) -> Result<Value> {
        let mut current = match self.start(object, 1)? {
            Start::Value(value) => return Ok(value),
            Start::Frame(frame) => frame,
        };
        // The containers that hold the current one, outermost first.
        let mut parents = BudgetVec::new(self.budget);
        loop {
            self.tick()?;
            if let Some(object) = current.next_object(self.inline_image) {
                match self.start(object, parents.len() + 2)? {
                    Start::Value(value) => current.accept(value)?,
                    Start::Frame(frame) => parents.try_push(mem::replace(&mut current, frame))?,
                }
                continue;
            }
            let value = self.finish(current)?;
            match parents.pop() {
                Some(mut parent) => {
                    parent.accept(value)?;
                    current = parent;
                }
                None => return Ok(value),
            }
        }
    }

    /// Converts `object` at `depth`, or starts its frame when it is a
    /// container, after checking `object_depth`.
    fn start<'a>(&self, object: MaybeRef<Object<'a>>, depth: usize) -> Result<Start<'a, 'b>> {
        let object = match object {
            MaybeRef::Ref(reference) => return Ok(Start::Value(reference_value(reference))),
            MaybeRef::NotRef(object) => object,
        };
        let value = match object {
            Object::Null(_) => Value::Null,
            Object::Boolean(value) => Value::Boolean(value),
            Object::Number(number) => number_value(number),
            Object::Name(name) => Value::Name(self.name(&name)?),
            Object::String(string) => Value::String(self.string(&string)?),
            Object::Array(array) => {
                self.check_depth(depth)?;
                return Ok(Start::Frame(Frame::Array {
                    lexeme: self.array_lexeme(&array),
                    items: array.raw_iter(),
                    values: BudgetVec::new(self.budget),
                }));
            }
            Object::Dict(dict) => {
                self.check_depth(depth)?;
                return Ok(Start::Frame(self.dict_frame(dict, None)?));
            }
            Object::Stream(stream) => {
                self.check_depth(depth)?;
                let dict = stream.dict().clone();
                return Ok(Start::Frame(self.dict_frame(dict, Some(stream))?));
            }
        };
        Ok(Start::Value(value))
    }

    /// Returns the value of a container whose values are all converted.
    fn finish(&self, frame: Frame<'_, 'b>) -> Result<Value> {
        Ok(match frame {
            Frame::Array { values, lexeme, .. } => Value::Array(Array {
                items: values.into_vec(),
                lexeme,
            }),
            Frame::Dict {
                entries,
                lexeme,
                stream: None,
                ..
            } => Value::Dict(Dict {
                entries: entries.into_vec(),
                lexeme,
            }),
            Frame::Dict {
                mut entries,
                mut lexeme,
                stream: Some(stream),
                ..
            } => {
                // hayro reads the data that an indirect length gives, and
                // the dictionary keeps the reference.
                if let Some((_, Value::Reference(reference))) =
                    entries.iter().find(|(key, _)| key.as_bytes() == LENGTH)
                    && let Some(data) = self.indirect_data(&stream, *reference)?
                {
                    let dict = Dict {
                        entries: entries.into_vec(),
                        lexeme,
                    };
                    return Ok(Value::Stream(Box::new(Stream { dict, data })));
                }
                let data = self.stream_data(&stream)?;
                // The data is what hayro-syntax found, which its length
                // describes. A dictionary that says otherwise, or refers to
                // a length that does not fit the data, is changed and
                // forgets its lexeme.
                let length = length_value(data.len());
                match entries.iter_mut().find(|(key, _)| key.as_bytes() == LENGTH) {
                    Some((_, value)) if *value == length => {}
                    Some((_, value)) => {
                        *value = length;
                        lexeme = None;
                    }
                    None => {
                        entries.try_push((Name(copy(LENGTH, self.budget)?), length))?;
                        lexeme = None;
                    }
                }
                let dict = Dict {
                    entries: entries.into_vec(),
                    lexeme,
                };
                Value::Stream(Box::new(Stream { dict, data }))
            }
        })
    }

    /// Returns the frame of `dict`, the dictionary of `stream` if it has one.
    fn dict_frame<'a>(
        &self,
        dict: syntax::Dict<'a>,
        stream: Option<syntax::Stream<'a>>,
    ) -> Result<Frame<'a, 'b>> {
        let fields = self.dict_fields(&dict)?;
        let mut entries = BudgetVec::new(self.budget);
        // A stream's dictionary may gain its `/Length`.
        entries.try_reserve_exact(fields.len() + usize::from(stream.is_some()))?;
        Ok(Frame::Dict {
            lexeme: self.source.share(dict.data()),
            fields,
            next: 0,
            entries,
            stream,
        })
    }

    /// Reads the entries in source order with hayro's object reader. The
    /// reader's keyed lookup has varied across releases for duplicated keys.
    fn dict_fields<'a>(&self, dict: &syntax::Dict<'a>) -> Result<BudgetVec<'b, DictField<'a>>> {
        let mut fields = BudgetVec::new(self.budget);
        if dict.is_empty() {
            return Ok(fields);
        }
        fields.try_reserve_exact(dict.len())?;
        let mut reader = Reader::new(dict.data());
        let inline = reader.forward_tag(b"<<").is_none();
        let terminator = if inline { b"ID" } else { b">>" };
        loop {
            self.budget.poll()?;
            reader.skip_white_spaces_and_comments();
            if reader.forward_tag(terminator).is_some() {
                break;
            }
            let first = reader.offset();
            let Some(name) = reader.skip::<syntax::Name<'_>>(self.inline_image) else {
                // Hayro tolerates a stray object between dictionary entries.
                reader
                    .skip::<Object<'_>>(self.inline_image)
                    .ok_or_else(|| Error::malformed("unreadable dictionary key"))?;
                continue;
            };
            reader.skip_white_spaces_and_comments();
            let start = reader.offset();
            let token = if self.inline_image {
                reader.skip::<Object<'_>>(true)
            } else {
                reader.skip::<MaybeRef<Object<'_>>>(false)
            }
            .ok_or_else(|| Error::malformed("unreadable dictionary value boundary"))?;
            // Hayro can read a lone number sign as zero only with its delimiter.
            let value = if matches!(token, b"+" | b"-") {
                reader
                    .range(start..reader.offset().saturating_add(1))
                    .unwrap_or(token)
            } else {
                token
            };
            fields.try_push(DictField {
                key: self.dict_key(name)?,
                first,
                value,
            })?;
        }
        // Group equal decoded names in their written order. Keep the first
        // position for output and the last source for conversion.
        fields.sort_unstable_by(|a, b| a.key.cmp(&b.key).then(a.first.cmp(&b.first)));
        let mut kept = 0;
        for next in 0..fields.len() {
            if kept != 0 && fields[kept - 1].key == fields[next].key {
                fields[kept - 1].value = fields[next].value;
            } else {
                fields.swap(kept, next);
                kept += 1;
            }
        }
        fields.truncate(kept);
        fields.sort_unstable_by_key(|field| field.first);
        Ok(fields)
    }

    /// Copies the decoded key. Plain names copy directly from the source.
    /// An escaped name can make hayro allocate a temporary decoded buffer.
    fn dict_key(&self, token: &[u8]) -> Result<Box<[u8]>> {
        let spelling = &token[1..];
        if !spelling.contains(&b'#') {
            return Ok(copy(spelling, self.budget)?);
        }
        let temporary = u64::try_from(spelling.len()).unwrap_or(u64::MAX);
        self.budget.charge(LimitCode::MemorySize, temporary)?;
        let key = syntax::Name::from_bytes(token)
            .ok_or_else(|| Error::malformed("unreadable dictionary key"))
            .and_then(|name| Ok(copy(&name, self.budget)?));
        self.budget.release(LimitCode::MemorySize, temporary);
        key
    }

    /// Returns the lexeme of `array`: its data, which hayro-syntax reports
    /// without the brackets, and the brackets around it.
    fn array_lexeme(&self, array: &syntax::Array<'_>) -> Option<Bytes> {
        let inner = array.data();
        let start = self.source.offset_of(inner)?.checked_sub(1)?;
        let lexeme = self.source.slice(start..start + inner.len() + 2)?;
        (lexeme.first() == Some(&b'[') && lexeme.last() == Some(&b']')).then_some(lexeme)
    }

    /// Returns the data of `stream` that its length's object, which
    /// `reference` names, gives, as hayro reads it: the bytes after the end
    /// of line that follows `stream`, when white space and `endstream`
    /// follow them in the source.
    ///
    /// Returns `None` when the object is unreadable or not an integer alone,
    /// or the data that it gives does not fit, so that the stream falls back
    /// to what hayro-syntax found. Refuses as the budget refuses reading the
    /// object. The object is read alone, resolving no length of its own, so
    /// a length that names its own stream reads no object again.
    fn indirect_data(
        &self,
        stream: &syntax::Stream<'_>,
        reference: Reference,
    ) -> Result<Option<Bytes>> {
        let bytes = match (self.fetch)(reference) {
            Ok(bytes) => bytes,
            // hayro reads an object that it cannot read as no length.
            Err(error) if error.limit().is_none() => None,
            Err(error) => return Err(error),
        };
        let Some(length) = bytes.as_deref().and_then(length_object) else {
            return Ok(None);
        };
        let Some(start) = self.source.offset_of(&stream.raw_data()) else {
            return Ok(None);
        };
        let Some(end) = start.checked_add(length) else {
            return Ok(None);
        };
        let Some(after) = self.source.get(end..) else {
            return Ok(None);
        };
        let keyword = after
            .iter()
            .position(|&byte| !is_white(byte))
            .unwrap_or(after.len());
        if !after[keyword..].starts_with(b"endstream") {
            return Ok(None);
        }
        Ok(self.source.slice(start..end))
    }

    /// Returns the encoded data of `stream`: a slice of the source when it is
    /// one, and a copy otherwise.
    fn stream_data(&self, stream: &syntax::Stream<'_>) -> Result<Bytes> {
        let data = stream.raw_data();
        if let Some(shared) = self.source.share(&data) {
            return Ok(shared);
        }
        Ok(Bytes::from(copy(&data, self.budget)?.into_vec()))
    }

    /// Returns the name of the bytes of `name`.
    fn name(&self, name: &syntax::Name<'_>) -> Result<Name> {
        Ok(Name(copy(name, self.budget)?))
    }

    /// Returns the string of the bytes of `string`.
    ///
    /// hayro-syntax 0.8 does not report the form of a string, which waits
    /// for I7 (yhay81/pyropdf#16). It borrows a literal string that needs no
    /// decoding from the bytes, so such a string is literal. It decodes every
    /// other string, hexadecimal or literal, and such a string takes the
    /// literal form when its bytes are text and the hexadecimal form
    /// otherwise.
    fn string(&self, string: &syntax::String<'_>) -> Result<PdfString> {
        let bytes = string.as_bytes();
        let form = if self.source.offset_of(bytes).is_some() || is_text(bytes) {
            StringForm::Literal
        } else {
            StringForm::Hexadecimal
        };
        Ok(PdfString {
            bytes: copy(bytes, self.budget)?,
            form,
        })
    }

    /// Refuses with `object_depth` an array or a dictionary at `depth`, the
    /// outermost being at depth 1, when that is deeper than the budget
    /// allows, and as malformed input when it is deeper than
    /// [`MAX_NESTING`].
    fn check_depth(&self, depth: usize) -> Result<()> {
        self.budget.check(
            LimitCode::ObjectDepth,
            u64::try_from(depth).unwrap_or(u64::MAX),
        )?;
        if depth > MAX_NESTING {
            return Err(Error::malformed(
                "an object nests arrays and dictionaries deeper than 64 levels",
            ));
        }
        Ok(())
    }

    /// Counts one converted value, and polls the budget every
    /// [`POLL_INTERVAL`] values, so that a long conversion stops at the
    /// operation's deadline or cancellation.
    fn tick(&mut self) -> Result<(), LimitExceeded> {
        self.steps = self.steps.wrapping_add(1);
        if self.steps.is_multiple_of(POLL_INTERVAL) {
            self.budget.poll()?;
        }
        Ok(())
    }
}

impl<'a, 'b> Frame<'a, 'b> {
    /// Returns the next object of the container to convert, or `None` when
    /// it has no values left.
    fn next_object(&mut self, inline_image: bool) -> Option<MaybeRef<Object<'a>>> {
        match self {
            Self::Array { items, .. } => items.next(),
            Self::Dict { fields, next, .. } => {
                let field = fields.get(*next)?;
                *next += 1;
                // A value that hayro can skip but cannot read counts as null.
                let object = if inline_image {
                    Reader::new(field.value)
                        .read_without_context::<Object<'a>>()
                        .map(MaybeRef::NotRef)
                } else {
                    MaybeRef::<Object<'a>>::from_bytes(field.value)
                };
                Some(object.unwrap_or(MaybeRef::NotRef(Object::Null(syntax::Null))))
            }
        }
    }

    /// Adds `value`, the value of the object that [`Frame::next_object`]
    /// returned last.
    fn accept(&mut self, value: Value) -> Result<()> {
        match self {
            Self::Array { values, .. } => values.try_push(value)?,
            Self::Dict {
                fields,
                next,
                entries,
                ..
            } => {
                let key = mem::take(&mut fields[*next - 1].key);
                entries.try_push((Name(key), value))?;
            }
        }
        Ok(())
    }
}

/// Returns a copy of `bytes`, charged to `budget`.
fn copy(bytes: &[u8], budget: &Budget) -> Result<Box<[u8]>, LimitExceeded> {
    let mut copy = BudgetVec::new(budget);
    copy.try_reserve_exact(bytes.len())?;
    copy.try_extend_from_slice(bytes)?;
    Ok(copy.into_vec().into_boxed_slice())
}

/// Returns the length that `bytes`, the bytes that a stream's length object
/// begins with, give: an integer from 0, which hayro-syntax reads alone.
///
/// A reference or any other value gives no length. hayro-syntax reads the
/// bytes as one value, so it reads a stream there through no other object.
fn length_object(bytes: &[u8]) -> Option<usize> {
    let object = panic::catch_unwind(|| MaybeRef::<Object<'_>>::from_bytes(bytes)).ok()??;
    match object {
        MaybeRef::NotRef(Object::Number(number)) if is_integer(number) => {
            usize::try_from(number.as_i64()).ok()
        }
        _ => None,
    }
}

/// Parses one top-level PDF object or indirect reference from the start of
/// `bytes`, returning `None` for stray closing delimiters or braces.
///
/// hayro-syntax 0.10 treats stray `)`, `]`, `{`, `}`, and solitary `>` as
/// `Null` inside `Object::read` so containers can recover from misplaced
/// delimiters, which would otherwise let unparseable top-level object stubs
/// parse as `null`.
pub(crate) fn parse_top_level(bytes: &[u8]) -> Option<MaybeRef<Object<'_>>> {
    if matches!(bytes.first(), Some(b')' | b']' | b'{' | b'}' | b'>')) {
        return None;
    }
    ObjRef::from_bytes(bytes)
        .map(MaybeRef::Ref)
        .or_else(|| Object::from_bytes(bytes).map(MaybeRef::NotRef))
}

/// Returns the value of a reference that hayro-syntax read.
///
/// hayro-syntax reads an object number only from 0 to `u32::MAX`, so `-1 0
/// R` is no reference (I8, yhay81/pyropdf#18). A reference names an object
/// only with a generation from 0 to 65535; any other refers to no object,
/// which PDF reads as null.
fn reference_value(reference: ObjRef) -> Value {
    match u16::try_from(reference.gen_number) {
        Ok(generation) => Value::Reference(Reference::new(reference.obj_number, generation)),
        Err(_) => Value::Null,
    }
}

/// Returns the value of a number that hayro-syntax read.
fn number_value(number: syntax::Number) -> Value {
    if is_integer(number) {
        Value::Integer(number.as_i64())
    } else {
        Value::Real(Real::new(number.as_f64()))
    }
}

/// Returns whether hayro-syntax read `number` as an integer.
///
/// hayro-syntax 0.8 keeps the kind of a number private, but its `Display`
/// writes an integer as its decimal digits and a real as Rust's `Debug` form
/// of an `f64`, which always has a decimal point, an exponent, `inf`, or
/// `NaN`.
pub(crate) fn is_integer(number: syntax::Number) -> bool {
    /// Whether all the text written to it is digits and minus signs.
    struct Digits(bool);

    impl fmt::Write for Digits {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            self.0 &= text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'-');
            Ok(())
        }
    }

    let mut digits = Digits(true);
    write!(digits, "{number}").is_ok() && digits.0
}

/// Returns whether `bytes` read as text: printable ASCII, and the white space
/// and control characters that a literal string escapes by name.
fn is_text(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|&byte| matches!(byte, b' '..=b'~' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0C))
}
