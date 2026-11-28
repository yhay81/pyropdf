//! Whatever the writer writes, hayro-syntax reads back as the same value, and
//! an unchanged value is written as its lexeme (DESIGN.md F3 and section
//! 4.2).

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use hayro_syntax::Pdf;
use hayro_syntax::object::{self as syntax, MaybeRef, Object};
use proptest::prelude::*;

use super::*;
use crate::budget::{Budget, CancellationToken};
use crate::value::{Array, Bytes, Dict, Reference};
use crate::version::{Document, MemoryBase};
use crate::{ErrorKind, LimitExceeded};

thread_local! {
    static CANCEL_AFTER: RefCell<Option<(usize, CancellationToken)>> = const { RefCell::new(None) };
    static CANCELLED_AT: Cell<usize> = const { Cell::new(0) };
    static LAST_CAPACITY: Cell<usize> = const { Cell::new(0) };
    static CAPACITY_GROWTHS: Cell<usize> = const { Cell::new(0) };
}

/// Deterministically cancel after the writer has copied part of its output.
pub(super) fn after_write_chunk(len: usize, capacity: usize) {
    if LAST_CAPACITY.get() != capacity {
        LAST_CAPACITY.set(capacity);
        CAPACITY_GROWTHS.set(CAPACITY_GROWTHS.get() + 1);
    }
    CANCEL_AFTER.with_borrow_mut(|target| {
        if target
            .as_ref()
            .is_some_and(|(threshold, _)| len >= *threshold)
        {
            let (_, token) = target.take().unwrap();
            CANCELLED_AT.set(len);
            token.cancel();
        }
    });
}

#[test]
fn large_copy_reserves_once_even_with_a_tight_budget() {
    let data = vec![b'x'; BYTE_POLL_INTERVAL * 8];
    let budget = Budget::default().with_limit(LimitCode::MemorySize, Some((data.len() + 1) as u64));
    let mut out = BudgetVec::new(&budget);
    out.try_extend_from_slice(b"x").unwrap();
    LAST_CAPACITY.set(out.capacity());
    CAPACITY_GROWTHS.set(0);
    Writer::new(&mut out, true).push(&data).unwrap();
    assert_eq!(CAPACITY_GROWTHS.get(), 1);
    assert_eq!(out.len(), data.len() + 1);
}

#[test]
fn many_small_writes_do_not_repeat_exact_growth_under_a_tight_budget() {
    let budget = Budget::default().with_limit(LimitCode::MemorySize, Some(100_000));
    let mut out = BudgetVec::new(&budget);
    let data = vec![b'x'; BYTE_POLL_INTERVAL * 2];
    out.try_extend_from_slice(&data).unwrap();
    LAST_CAPACITY.set(out.capacity());
    CAPACITY_GROWTHS.set(0);
    let mut writer = Writer::new(&mut out, true);
    let error = (0..=data.len())
        .find_map(|_| writer.push(b"x").err())
        .expect("geometric growth must refuse when both buffers do not fit");
    assert_eq!(
        error.limit().map(LimitExceeded::code),
        Some(LimitCode::MemorySize)
    );
    assert_eq!(CAPACITY_GROWTHS.get(), 1);
    assert_eq!(out.len(), data.len() * 2);
}

#[test]
fn cancellation_during_relocation_keeps_the_old_buffer_and_charge() {
    let token = CancellationToken::new();
    let budget = Budget::default().with_cancellation(token.clone());
    let mut out = BudgetVec::new(&budget);
    let data = vec![b'x'; BYTE_POLL_INTERVAL * 4];
    out.try_extend_from_slice(&data).unwrap();
    let old_capacity = out.capacity();
    let old_charge = budget.used(LimitCode::MemorySize);
    BudgetVec::test_cancel_relocation_after(BYTE_POLL_INTERVAL, token);
    let error = out
        .try_reserve_polled(old_capacity - out.len() + 1)
        .unwrap_err();
    assert_eq!(error.code(), LimitCode::Cancelled);
    assert_eq!(BudgetVec::test_relocated_bytes(), BYTE_POLL_INTERVAL);
    assert_eq!(out.as_slice(), data);
    assert_eq!(out.capacity(), old_capacity);
    assert_eq!(budget.used(LimitCode::MemorySize), old_charge);
}

#[test]
fn relocation_charges_both_live_buffers_and_keeps_old_on_refusal() {
    let len = BYTE_POLL_INTERVAL * 4;
    let budget = Budget::default().with_limit(LimitCode::MemorySize, Some((len * 2) as u64));
    let mut out = BudgetVec::new(&budget);
    let data = vec![b'x'; len];
    out.try_extend_from_slice(&data).unwrap();
    let old_capacity = out.capacity();
    let old_charge = budget.used(LimitCode::MemorySize);
    let error = out
        .try_reserve_polled(old_capacity - out.len() + 1)
        .unwrap_err();
    assert_eq!(error.code(), LimitCode::MemorySize);
    assert_eq!(out.as_slice(), data);
    assert_eq!(out.capacity(), old_capacity);
    assert_eq!(budget.used(LimitCode::MemorySize), old_charge);
}

#[test]
fn relocation_keeps_bytes_and_releases_the_old_buffer_charge() {
    let budget = Budget::default();
    let mut out = BudgetVec::new(&budget);
    let data = vec![b'x'; BYTE_POLL_INTERVAL * 4];
    out.try_extend_from_slice(&data).unwrap();
    let old_capacity = out.capacity();
    out.try_reserve_polled(old_capacity - out.len() + 1)
        .unwrap();
    assert_eq!(out.as_slice(), data);
    assert!(out.capacity() > old_capacity);
    assert_eq!(budget.used(LimitCode::MemorySize), out.capacity() as u64);
}

fn cancel_after_bytes(threshold: usize, token: CancellationToken) {
    CANCELLED_AT.set(0);
    CANCEL_AFTER.set(Some((threshold, token)));
}

/// Writes `value` in canonical syntax with the default budget.
fn canonical_bytes(value: &Value) -> Vec<u8> {
    let budget = Budget::default();
    let mut out = BudgetVec::new(&budget);
    canonical(&mut out, value).unwrap_or_else(|error| panic!("{value:?}: {error}"));
    out.into_vec()
}

/// Writes `value`, keeping its lexemes, with the default budget.
fn lexeme_bytes(value: &Value) -> Vec<u8> {
    let budget = Budget::default();
    let mut out = BudgetVec::new(&budget);
    super::value(&mut out, value).unwrap_or_else(|error| panic!("{value:?}: {error}"));
    out.into_vec()
}

/// Returns the error of writing `value` with `budget`.
fn write_error(value: &Value, budget: &Budget) -> Error {
    let mut out = BudgetVec::new(budget);
    canonical(&mut out, value).unwrap_err()
}

/// Parses `bytes` with the default budget.
fn parse(bytes: Vec<u8>) -> Value {
    Value::parse(&Bytes::from(bytes), &Budget::default()).unwrap_or_else(|error| panic!("{error}"))
}

fn name(name: &str) -> Name {
    Name::from(name)
}

fn real(value: f64) -> Value {
    Value::from(value)
}

fn literal(bytes: &[u8]) -> Value {
    Value::String(PdfString::literal(bytes))
}

fn hexadecimal(bytes: &[u8]) -> Value {
    Value::String(PdfString::hexadecimal(bytes))
}

fn array(items: impl IntoIterator<Item = Value>) -> Value {
    Value::Array(items.into_iter().collect())
}

fn dict<'a>(entries: impl IntoIterator<Item = (&'a str, Value)>) -> Value {
    Value::Dict(
        entries
            .into_iter()
            .map(|(key, value)| (name(key), value))
            .collect(),
    )
}

fn stream(entries: Dict, data: &'static [u8]) -> Value {
    Value::from(Stream::new(entries, Bytes::from(data)))
}

/// Asserts that `value` is written as `text` and reads back as itself.
#[track_caller]
fn assert_writes(value: &Value, text: &[u8]) {
    let written = canonical_bytes(value);
    assert_eq!(
        written.escape_ascii().to_string(),
        text.escape_ascii().to_string()
    );
    assert_eq!(&parse(written), value);
}

#[test]
fn scalars_have_one_canonical_form() {
    let cases: &[(Value, &[u8])] = &[
        (Value::Null, b"null"),
        (Value::Boolean(true), b"true"),
        (Value::Boolean(false), b"false"),
        (Value::Integer(0), b"0"),
        (Value::Integer(-42), b"-42"),
        (Value::Integer(i64::MIN), b"-9223372036854775808"),
        (Value::Integer(i64::MAX), b"9223372036854775807"),
        (Value::Reference(Reference::new(12, 0)), b"12 0 R"),
        (Value::Reference(Reference::new(1, 65_535)), b"1 65535 R"),
    ];
    for (value, text) in cases {
        assert_writes(value, text);
    }
}

#[test]
fn reals_have_the_shortest_decimal_that_reads_back() {
    let cases: &[(f64, &[u8])] = &[
        (35.681_234_5, b"35.6812345"),
        (123_456.789, b"123456.789"),
        (3.0, b"3.0"),
        (-0.0, b"-0.0"),
        (0.0, b"0.0"),
        (0.5, b"0.5"),
        (-0.002, b"-0.002"),
        (0.1 + 0.2, b"0.30000000000000004"),
        (1e-7, b"0.0000001"),
        (1e20, b"100000000000000000000.0"),
        (9_007_199_254_740_993.0, b"9007199254740992.0"),
    ];
    for &(value, text) in cases {
        assert_writes(&real(value), text);
    }
}

#[test]
fn reals_that_hayro_syntax_would_round_twice_are_padded_with_zeros() {
    // hayro-syntax 0.8 reads the shortest decimal of these as an integer
    // divided by a power of ten, which rounds twice and misses by one unit
    // in the last place.
    let cases: &[(f64, &[u8])] = &[
        (519_188.221_071_372_04, b"519188.221071372040000"),
        (-917_330.175_664_149_7, b"-917330.175664149700000"),
        (1e-25, b"0.000000000000000000000000100000000000000000000"),
    ];
    for &(value, text) in cases {
        let shortest = value.to_string();
        let hayro = Number::from_bytes(shortest.as_bytes()).map(|number| number.as_f64());
        assert_ne!(hayro, Some(value), "{shortest}");
        assert_writes(&real(value), text);
    }
    // The smallest subnormal has one significant digit after 323 zeros.
    let tiny = canonical_bytes(&real(f64::from_bits(1)));
    assert_eq!(significant_digits(&tiny), EXACT_DIGITS);
    assert_eq!(parse(tiny), real(f64::from_bits(1)));
}

#[test]
fn reals_keep_their_f64_exactly() {
    // lopdf keeps reals as `f32`, which writes these back as 35.681236 and
    // 123456.79 (yhay81/pylopdf#370).
    for value in [35.681_234_5_f64, 123_456.789, -35.681_234_5, -123_456.789] {
        let source = array([real(value), dict([("X", real(value))])]);
        let Value::Array(read) = parse(canonical_bytes(&source)) else {
            panic!("not an array");
        };
        let Value::Real(item) = &read.as_slice()[0] else {
            panic!("not a real");
        };
        assert_eq!(item.value().to_bits(), value.to_bits());
        assert_ne!(f64::from(value as f32), value);
        assert_eq!(Value::Array(read), source);
    }
}

#[test]
fn names_escape_what_iso_32000_2_requires() {
    let cases: &[(&[u8], &[u8])] = &[
        (b"Type", b"/Type"),
        (b"", b"/"),
        (b"A B", b"/A#20B"),
        (b"#", b"/#23"),
        (b"()<>[]{}/%", b"/#28#29#3C#3E#5B#5D#7B#7D#2F#25"),
        (b"\x00\t\n\x0C\r", b"/#00#09#0A#0C#0D"),
        (b"\x7F\x80\xFF", b"/#7F#80#FF"),
        (b"!~.;*-_", b"/!~.;*-_"),
    ];
    for (bytes, text) in cases {
        assert_writes(&Value::Name(Name::new(*bytes)), text);
    }
}

#[test]
fn strings_escape_what_iso_32000_2_requires() {
    let cases: &[(Value, &[u8])] = &[
        (literal(b"Hello"), b"(Hello)"),
        (literal(b""), b"()"),
        (literal(b"(a) \\"), b"(\\(a\\) \\\\)"),
        (literal(b"\n\r\t\x08\x0C"), b"(\\n\\r\\t\\b\\f)"),
        (
            literal(b"\x00\x1F\x7F\x80\xFE\xFF"),
            b"(\\000\\037\\177\\200\\376\\377)",
        ),
        (literal(b"\r\n\n"), b"(\\r\\n\\n)"),
        (hexadecimal(b""), b"<>"),
        (hexadecimal(b"\x00\xAB\xFF"), b"<00ABFF>"),
    ];
    for (value, text) in cases {
        assert_writes(value, text);
    }
}

#[test]
fn names_and_strings_hold_every_byte_value() {
    let every: Vec<u8> = (0..=u8::MAX).collect();
    for value in [
        Value::Name(Name::new(every.clone())),
        literal(&every),
        hexadecimal(&every),
        dict([("Every", literal(&every))]),
    ] {
        assert_eq!(parse(canonical_bytes(&value)), value);
    }
    let mut keys = Dict::new();
    for byte in 0..=u8::MAX {
        keys.insert(Name::new([byte, byte]), Value::Integer(byte.into()));
    }
    assert_eq!(
        parse(canonical_bytes(&Value::Dict(keys.clone()))),
        Value::Dict(keys)
    );
}

#[test]
fn multi_chunk_names_strings_streams_and_lexemes_keep_their_bytes() {
    let count = BYTE_POLL_INTERVAL * 3 + 7;
    let mut raw = vec![b'a'; count];
    raw[BYTE_POLL_INTERVAL - 1] = b' ';
    raw[BYTE_POLL_INTERVAL] = b'(';
    let name = Value::Name(Name::new(raw.clone()));
    let mut expected = Vec::with_capacity(count + 5);
    expected.push(b'/');
    expected.extend_from_slice(&raw[..BYTE_POLL_INTERVAL - 1]);
    expected.extend_from_slice(b"#20#28");
    expected.extend_from_slice(&raw[BYTE_POLL_INTERVAL + 1..]);
    assert_eq!(canonical_bytes(&name), expected);

    let string = literal(&raw);
    let mut expected = Vec::with_capacity(count + 3);
    expected.push(b'(');
    expected.extend_from_slice(&raw[..BYTE_POLL_INTERVAL]);
    expected.extend_from_slice(b"\\(");
    expected.extend_from_slice(&raw[BYTE_POLL_INTERVAL + 1..]);
    expected.push(b')');
    assert_eq!(canonical_bytes(&string), expected);

    let stream = Value::from(Stream::new(Dict::new(), Bytes::from(raw.clone())));
    let mut expected = format!("<</Length {count}>>\nstream\n").into_bytes();
    expected.extend_from_slice(&raw);
    expected.extend_from_slice(b"\nendstream");
    assert_eq!(canonical_bytes(&stream), expected);

    let mut source = vec![b'['];
    source.extend(std::iter::repeat_n(b' ', count));
    source.extend_from_slice(b"null]");
    let value = parse(source.clone());
    assert_eq!(lexeme_bytes(&value), source);
}

#[test]
fn cancellation_during_a_large_stream_leaves_the_transaction_unchanged() {
    let document = Document::new(Arc::new(MemoryBase::default()), None);
    let good = Budget::default();
    let mut transaction = document.begin();
    transaction.write(1, &Value::Integer(7), &good).unwrap();

    let token = CancellationToken::new();
    let budget = Budget::default().with_cancellation(token.clone());
    cancel_after_bytes(BYTE_POLL_INTERVAL, token);
    let data = vec![b'x'; BYTE_POLL_INTERVAL * 4];
    let value = Value::from(Stream::new(Dict::new(), Bytes::from(data)));
    let error = transaction.write(1, &value, &budget).unwrap_err();
    assert_eq!(
        error.limit().map(|limit| limit.code()),
        Some(LimitCode::Cancelled)
    );
    let copied = CANCELLED_AT.get();
    assert!((BYTE_POLL_INTERVAL..BYTE_POLL_INTERVAL * 4).contains(&copied));

    let version = transaction.commit(&good).unwrap();
    let object = version.get(1, &good).unwrap().unwrap();
    assert_eq!(object.value().as_ref(), &Value::Integer(7));
    assert_eq!(
        document
            .current()
            .get(1, &good)
            .unwrap()
            .unwrap()
            .value()
            .as_ref(),
        &Value::Integer(7)
    );
}

#[test]
fn cancellation_stops_long_name_string_and_lexeme_writes() {
    let data = vec![b'a'; BYTE_POLL_INTERVAL * 4];
    let mut source = vec![b'['];
    source.extend(std::iter::repeat_n(b' ', data.len()));
    source.extend_from_slice(b"null]");
    let values = [
        Value::Name(Name::new(data.clone())),
        literal(&data),
        parse(source),
    ];
    for value in values {
        let token = CancellationToken::new();
        let budget = Budget::default().with_cancellation(token.clone());
        cancel_after_bytes(BYTE_POLL_INTERVAL, token);
        let mut out = BudgetVec::new(&budget);
        let error = super::value(&mut out, &value).unwrap_err();
        assert_eq!(
            error.limit().map(LimitExceeded::code),
            Some(LimitCode::Cancelled)
        );
        assert!(CANCELLED_AT.get() < data.len());
        assert!(out.len() < data.len());
    }
}

#[test]
fn containers_separate_their_tokens_with_one_space() {
    assert_writes(&array([]), b"[]");
    assert_writes(&dict([]), b"<<>>");
    assert_writes(
        &array([0, 0, 612, 792].map(Value::Integer)),
        b"[0 0 612 792]",
    );
    assert_writes(
        &dict([
            ("Type", Value::Name(name("Page"))),
            ("Parent", Value::Reference(Reference::new(3, 0))),
            ("Kids", array([])),
        ]),
        b"<</Type /Page /Parent 3 0 R /Kids []>>",
    );
    assert_writes(
        &array([
            array([Value::Null]),
            dict([("A", array([Value::Integer(1), literal(b"x")]))]),
            hexadecimal(b"\x01"),
            Value::Name(name("")),
            Value::Name(name("")),
        ]),
        b"[[null] <</A [1 (x)]>> <01> / /]",
    );
}

#[test]
fn a_stream_writes_its_length_and_its_data_after_its_dictionary() {
    let entries = Dict::from_iter([(name("Filter"), Value::Name(name("X")))]);
    assert_writes(
        &stream(entries, b"abc"),
        b"<</Filter /X /Length 3>>\nstream\nabc\nendstream",
    );
    // A dictionary's /Length keeps its place, and the writer writes the
    // length of the data whatever the dictionary says.
    let mut made = Stream::new(
        Dict::from_iter([
            (name("Length"), Value::Null),
            (name("Filter"), Value::Name(name("X"))),
        ]),
        Bytes::from(&b"\nab \r\n"[..]),
    );
    made.dict_mut().insert(name("Length"), Value::Integer(99));
    let written = canonical_bytes(&Value::from(made));
    assert_eq!(
        written,
        b"<</Length 6 /Filter /X>>\nstream\n\nab \r\n\nendstream"
    );
    let Value::Stream(read) = parse(written) else {
        panic!("not a stream");
    };
    assert_eq!(read.data().as_slice(), b"\nab \r\n");
    assert_writes(
        &stream(Dict::new(), b""),
        b"<</Length 0>>\nstream\n\nendstream",
    );
}

#[test]
fn values_that_kept_their_lexemes_are_written_as_read() {
    let sources: &[&[u8]] = &[
        b"<< /B  [1   2] % a comment\n /A (x)>>",
        b"[ 1.50 +3 /N#41me <414243> << >> ]",
        b"<</Length 3/Filter/X>>stream\r\nabc\r\nendstream",
    ];
    let expected: &[&[u8]] = &[
        b"<< /B  [1   2] % a comment\n /A (x)>>",
        b"[ 1.50 +3 /N#41me <414243> << >> ]",
        b"<</Length 3/Filter/X>>\nstream\nabc\nendstream",
    ];
    for (source, expected) in sources.iter().zip(expected) {
        let value = parse(source.to_vec());
        assert_eq!(
            lexeme_bytes(&value).escape_ascii().to_string(),
            expected.escape_ascii().to_string()
        );
        assert_eq!(parse(lexeme_bytes(&value)), value);
        assert_eq!(parse(canonical_bytes(&value)), value);
    }
    assert_eq!(
        canonical_bytes(&parse(sources[0].to_vec())),
        b"<</B [1 2] /A (x)>>"
    );
}

#[test]
fn an_edited_value_keeps_the_lexemes_of_what_the_edit_did_not_change() {
    let mut value = parse(b"<< /Kids [ 1 0 R  2 0 R ] /Count 2 /Box [0 0 612.0 792] >>".to_vec());
    let Value::Dict(page) = &mut value else {
        panic!("not a dictionary");
    };
    page.insert(name("Count"), Value::Integer(3));
    assert_eq!(
        lexeme_bytes(&value),
        b"<</Kids [ 1 0 R  2 0 R ] /Count 3 /Box [0 0 612.0 792]>>"
    );
    let Value::Dict(page) = &mut value else {
        panic!("not a dictionary");
    };
    if let Some(Value::Array(kids)) = page.get_mut("Kids") {
        kids.push(Value::Reference(Reference::new(4, 0)));
    }
    assert_eq!(
        lexeme_bytes(&value),
        b"<</Kids [1 0 R 2 0 R 4 0 R] /Count 3 /Box [0 0 612.0 792]>>"
    );
    assert_eq!(parse(lexeme_bytes(&value)), value);
}

#[test]
fn what_pdf_cannot_write_is_refused() {
    let budget = Budget::default();
    for value in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
        let error = write_error(&real(value), &budget);
        assert!(matches!(error.kind(), ErrorKind::Malformed(_)), "{error}");
    }
    let inner = stream(Dict::new(), b"x");
    for container in [array([inner.clone()]), dict([("S", inner)])] {
        let error = write_error(&container, &budget);
        assert!(matches!(error.kind(), ErrorKind::Malformed(_)), "{error}");
    }
}

#[test]
fn the_budget_bounds_the_writer() {
    let mut deep = Value::Null;
    for _ in 0..33 {
        deep = array([deep]);
    }
    assert_eq!(
        write_error(&deep, &Budget::default()).limit(),
        Some(&LimitExceeded::over(LimitCode::ObjectValueDepth, 32, 33))
    );
    let Value::Array(shallower) = &deep else {
        panic!("not an array");
    };
    assert!(canonical_bytes(&shallower.as_slice()[0]).starts_with(b"[[["));
    let unbounded = Budget::default().with_limit(LimitCode::ObjectValueDepth, None);
    let mut out = BudgetVec::new(&unbounded);
    assert!(canonical(&mut out, &deep).is_ok());

    let small = Budget::default().with_limit(LimitCode::MemorySize, Some(8));
    assert_eq!(
        write_error(&literal(b"more than eight bytes"), &small)
            .limit()
            .map(LimitExceeded::code),
        Some(LimitCode::MemorySize)
    );
}

/// Bytes of any value, up to `max` of them.
fn bytes(max: usize) -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..max)
}

/// Any finite `f64`, and decimals of the kind that documents hold.
fn finite_real() -> impl Strategy<Value = f64> {
    prop_oneof![
        any::<u64>()
            .prop_map(f64::from_bits)
            .prop_filter("PDF has only finite reals", |value| value.is_finite()),
        (-10_000_000_i64..10_000_000, 0_i32..10)
            .prop_map(|(digits, scale)| digits as f64 / 10_f64.powi(scale)),
        Just(-0.0),
        Just(35.681_234_5),
        Just(123_456.789),
    ]
}

/// Any value that is not a container.
fn scalar() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Boolean),
        any::<i64>().prop_map(Value::Integer),
        finite_real().prop_map(real),
        bytes(12).prop_map(|bytes| Value::Name(Name::new(bytes))),
        (bytes(24), any::<bool>()).prop_map(|(bytes, hex)| {
            Value::String(if hex {
                PdfString::hexadecimal(bytes)
            } else {
                PdfString::literal(bytes)
            })
        }),
        // hayro-syntax reads object numbers as `u32` (I8, yhay81/pyropdf#18).
        (any::<u32>(), any::<u16>())
            .prop_map(|(number, generation)| Value::Reference(Reference::new(number, generation))),
    ]
}

/// Any value but a stream, nesting arrays and dictionaries up to five deep.
fn direct_value() -> impl Strategy<Value = Value> {
    scalar().prop_recursive(4, 64, 6, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..6)
                .prop_map(|items| Value::Array(Array::from(items))),
            proptest::collection::vec((bytes(8), inner), 0..6).prop_map(|entries| {
                Value::Dict(
                    entries
                        .into_iter()
                        .map(|(key, value)| (Name::new(key), value))
                        .collect(),
                )
            }),
        ]
    })
}

/// Any value, a stream included.
fn any_value() -> impl Strategy<Value = Value> {
    // A stream's dictionary may have /F, which names a file that holds the
    // data; hayro-syntax 0.9 reads such a stream (#224).
    let key = prop_oneof![1 => Just(b"F".to_vec()), 7 => bytes(8)];
    let stream = (
        proptest::collection::vec((key, direct_value()), 0..4),
        bytes(64),
    )
        .prop_map(|(entries, data)| {
            let dict = entries
                .into_iter()
                .map(|(key, value)| (Name::new(key), value))
                .collect();
            Value::from(Stream::new(dict, Bytes::from(data)))
        });
    prop_oneof![4 => direct_value(), 1 => stream]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn written_values_read_back_as_themselves(value in any_value()) {
        let written = canonical_bytes(&value);
        let read = Value::parse(&Bytes::from(written.clone()), &Budget::default());
        prop_assert_eq!(read, Ok(value), "{}", written.escape_ascii());
    }

    #[test]
    fn values_read_back_write_their_bytes_again(value in any_value()) {
        // A container read back keeps the bytes written as its lexeme. A
        // string keeps no lexeme, and hayro-syntax 0.8 does not report its
        // form, which the bytes of a decoded string decide (I7,
        // yhay81/pyropdf#16).
        let written = canonical_bytes(&value);
        let read = parse(written.clone());
        if !matches!(read, Value::String(_)) {
            prop_assert_eq!(&lexeme_bytes(&read), &written);
        }
        prop_assert_eq!(parse(canonical_bytes(&read)), read);
    }

    #[test]
    fn edits_keep_the_lexemes_of_the_rest(
        entries in proptest::collection::vec((bytes(8), direct_value()), 1..6),
        replacement in direct_value(),
        pick in any::<prop::sample::Index>(),
    ) {
        let source: Dict = entries.into_iter().map(|(key, value)| (Name::new(key), value)).collect();
        let mut value = parse(canonical_bytes(&Value::Dict(source)));
        let Value::Dict(read) = &mut value else {
            panic!("not a dictionary");
        };
        let key = pick.get(read.entries()).0.clone();
        let unchanged: Vec<Vec<u8>> = read
            .iter()
            .filter(|(other, _)| **other != key)
            .filter_map(|(_, value)| value.lexeme().map(|lexeme| lexeme.to_vec()))
            .collect();
        read.insert(key, replacement);
        let written = lexeme_bytes(&value);
        for lexeme in unchanged {
            prop_assert!(
                written.windows(lexeme.len()).any(|window| window == lexeme),
                "{} is not in {}", lexeme.escape_ascii(), written.escape_ascii()
            );
        }
        prop_assert_eq!(parse(written), value);
    }

    #[test]
    fn every_finite_real_reads_back_exactly(value in finite_real()) {
        let read = parse(canonical_bytes(&real(value)));
        let Value::Real(read) = read else {
            panic!("{value} does not read back as a real");
        };
        prop_assert_eq!(read.value().to_bits(), value.to_bits());
    }
}

/// The corpus of real documents (tests/assets/real_world).
fn corpus() -> Vec<std::path::PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/assets/real_world");
    let mut files: Vec<_> = fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "pdf"))
        .collect();
    files.sort();
    files
}

/// Returns whether hayro-syntax read `a` and `b` as the same value: the
/// oracle of the corpus, which reads hayro-syntax's objects through its own
/// accessors rather than through the store's values.
///
/// A number compares by its `Display`, which tells an integer from a real
/// and writes the shortest decimal of a real's `f64`. A dictionary compares
/// its entries whatever their order, which hayro-syntax does not keep, and a
/// stream its data rather than its `/Length`. A reference that names no
/// object, and a value that hayro-syntax skips but cannot read, are null.
fn same(a: &MaybeRef<Object<'_>>, b: &MaybeRef<Object<'_>>) -> bool {
    let null = |object: &MaybeRef<Object<'_>>| match object {
        MaybeRef::NotRef(Object::Null(_)) => true,
        MaybeRef::Ref(reference) => u16::try_from(reference.gen_number).is_err(),
        MaybeRef::NotRef(_) => false,
    };
    match (a, b) {
        (MaybeRef::Ref(x), MaybeRef::Ref(y)) => x == y,
        (MaybeRef::NotRef(x), MaybeRef::NotRef(y)) => match (x, y) {
            (Object::Null(_), Object::Null(_)) => true,
            (Object::Boolean(x), Object::Boolean(y)) => x == y,
            (Object::Number(x), Object::Number(y)) => x.to_string() == y.to_string(),
            (Object::Name(x), Object::Name(y)) => x.as_ref() == y.as_ref(),
            (Object::String(x), Object::String(y)) => x.as_bytes() == y.as_bytes(),
            (Object::Array(x), Object::Array(y)) => {
                let (x, y): (Vec<_>, Vec<_>) = (x.raw_iter().collect(), y.raw_iter().collect());
                x.len() == y.len() && x.iter().zip(&y).all(|(x, y)| same(x, y))
            }
            (Object::Dict(x), Object::Dict(y)) => same_entries(x, y, &[]),
            (Object::Stream(x), Object::Stream(y)) => {
                same_entries(x.dict(), y.dict(), &[b"Length"]) && x.raw_data() == y.raw_data()
            }
            _ => false,
        },
        _ => null(a) && null(b),
    }
}

/// Returns whether hayro-syntax read the same entries in `a` and `b`, but
/// for the keys in `except`.
fn same_entries(a: &syntax::Dict<'_>, b: &syntax::Dict<'_>, except: &[&[u8]]) -> bool {
    let keys = |dict: &syntax::Dict<'_>| {
        let mut keys: Vec<Vec<u8>> = dict
            .keys()
            .map(|key| key.to_vec())
            .filter(|key| !except.contains(&key.as_slice()))
            .collect();
        keys.sort();
        keys
    };
    let null = || MaybeRef::NotRef(Object::Null(syntax::Null));
    keys(a) == keys(b)
        && keys(a).iter().all(|key| {
            let x = a.get_raw::<Object<'_>>(key).unwrap_or_else(null);
            let y = b.get_raw::<Object<'_>>(key).unwrap_or_else(null);
            same(&x, &y)
        })
}

#[test]
fn every_object_of_the_corpus_reads_back_as_itself() {
    let files = corpus();
    assert!(!files.is_empty(), "the corpus is empty");
    for path in files {
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        let pdf =
            Pdf::new(fs::read(&path).unwrap()).unwrap_or_else(|error| panic!("{file}: {error:?}"));
        let source = Bytes::new(pdf.data().clone());
        let budget = Budget::default();
        let mut objects = 0;
        for object in pdf.objects() {
            objects += 1;
            let value = Value::from_object(&object, &source, &budget)
                .unwrap_or_else(|error| panic!("{file}, object {objects}: {error}"));
            let object = MaybeRef::NotRef(object);
            for written in [
                lexeme_bytes(&value),
                canonical_bytes(&value),
                pretty_bytes(&value),
            ] {
                // hayro-syntax reads the bytes as the object it read from the
                // file, and the store reads them as the same value, keys in
                // the same order.
                let reread = Object::from_bytes(&written).map(MaybeRef::NotRef);
                assert!(
                    reread.is_some_and(|reread| same(&object, &reread)),
                    "{file}, object {objects}: {}",
                    written.escape_ascii()
                );
                let read = Value::parse(&Bytes::from(written), &budget)
                    .unwrap_or_else(|error| panic!("{file}, object {objects}: {error}"));
                assert_eq!(read, value, "{file}, object {objects}");
            }
        }
        assert!(objects > 0, "{file} has no objects");
    }
}

/// Writes `value` in pretty-printed syntax with the default budget.
fn pretty_bytes(value: &Value) -> Vec<u8> {
    let budget = Budget::default();
    let mut out = BudgetVec::new(&budget);
    super::pretty(&mut out, value).unwrap_or_else(|error| panic!("{value:?}: {error}"));
    out.into_vec()
}

#[test]
fn pretty_formats_nested_dicts_and_arrays_deterministically() {
    let budget = Budget::default();
    let source = Bytes::from(
        &b"<< /Type /Page /MediaBox [0 0 612 792] /Empty <<>> /EmptyArr [] /Resources << /Font << /F1 5 0 R >> >> /Nested [<< /A 1 >> << /B (hi\xff) >>] /Long [1 2 3 4 5 6 7 8 9] >>"[..],
    );
    let value = Value::parse(&source, &budget).unwrap();
    let first = pretty_bytes(&value);
    let second = pretty_bytes(&value);
    assert_eq!(first, second);
    let expected = concat!(
        "<<\n",
        "  /Type /Page\n",
        "  /MediaBox [0 0 612 792]\n",
        "  /Empty <<>>\n",
        "  /EmptyArr []\n",
        "  /Resources <<\n",
        "    /Font <<\n",
        "      /F1 5 0 R\n",
        "    >>\n",
        "  >>\n",
        "  /Nested [\n",
        "    <<\n",
        "      /A 1\n",
        "    >>\n",
        "    <<\n",
        "      /B (hi\\377)\n",
        "    >>\n",
        "  ]\n",
        "  /Long [\n",
        "    1\n",
        "    2\n",
        "    3\n",
        "    4\n",
        "    5\n",
        "    6\n",
        "    7\n",
        "    8\n",
        "    9\n",
        "  ]\n",
        ">>",
    );
    assert_eq!(std::str::from_utf8(&first).unwrap(), expected);
    assert!(
        first
            .iter()
            .all(|&b| matches!(b, b'\t' | b'\n' | b'\r' | 0x20..=0x7E))
    );
    assert_eq!(Value::parse(&Bytes::from(first), &budget).unwrap(), value);
}

#[test]
fn pretty_respects_object_depth_and_memory_budgets() {
    let mut nested = Value::Integer(1);
    for _ in 0..8 {
        nested = Value::Array(Array::from(vec![nested]));
    }
    let shallow = Budget::default().with_limit(LimitCode::ObjectValueDepth, Some(4));
    let mut out = BudgetVec::new(&shallow);
    let err = super::pretty(&mut out, &nested).unwrap_err();
    assert_eq!(
        err.limit().map(LimitExceeded::code),
        Some(LimitCode::ObjectValueDepth)
    );

    let tight = Budget::default().with_limit(LimitCode::MemorySize, Some(8));
    let mut out = BudgetVec::new(&tight);
    let err = super::pretty(&mut out, &nested).unwrap_err();
    assert_eq!(
        err.limit().map(LimitExceeded::code),
        Some(LimitCode::MemorySize)
    );
}

#[test]
fn content_value_matches_content_stream_syntax_and_depth_bounds() {
    use crate::value::Real;

    let budget = Budget::default();
    let render = |val: &Value| -> Vec<u8> {
        let mut out = BudgetVec::new(&budget);
        super::content_value(&mut out, val).unwrap();
        out.into_vec()
    };

    assert_eq!(render(&Value::Real(Real::new(-0.0))), b"0");
    assert_eq!(render(&Value::Real(Real::new(2.0))), b"2");
    assert_eq!(render(&Value::Real(Real::new(-1e-7))), b"-0.0000001");
    assert_eq!(
        render(&Value::Real(
            Real::from_lexeme(Bytes::from(&b"0.50"[..])).unwrap()
        )),
        b"0.50"
    );
    assert_eq!(
        render(&Value::Name(Name::from("F 1#\x00"))),
        b"/F#201#23#00"
    );
    assert_eq!(
        render(&Value::String(PdfString::literal(&b"a(b)\\c\n\xff"[..]))),
        b"(a\\(b\\)\\\\c\\012\\377)"
    );
    let mut dict = Dict::new();
    dict.insert(Name::from("A"), Value::Integer(1));
    dict.insert(Name::from("B"), Value::Boolean(true));
    assert_eq!(render(&Value::Dict(dict)), b"<</A 1 /B true >>");

    // 64 levels of nesting succeeds even when ObjectValueDepth is default 32.
    let mut deep = Value::Integer(1);
    for _ in 0..64 {
        deep = Value::Array(Array::from(vec![deep]));
    }
    assert_eq!(render(&deep).len(), 129);

    let too_deep = Value::Array(Array::from(vec![deep]));
    let mut out = BudgetVec::new(&budget);
    let err = super::content_value(&mut out, &too_deep).unwrap_err();
    assert_eq!(
        err.limit().map(LimitExceeded::code),
        Some(LimitCode::ObjectValueDepth)
    );
}
