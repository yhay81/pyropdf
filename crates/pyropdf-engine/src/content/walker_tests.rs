use std::sync::Arc;

use pyropdf_store::budget::{Budget, LimitCode};
use pyropdf_store::memo::Reads;
use pyropdf_store::pages::PageIndex;
use pyropdf_store::value::{Bytes, Dict, Name, Real, Reference, Value};
use pyropdf_store::version::{Document, MemoryBase};
use pyropdf_store::{ErrorKind, LimitExceeded};

use super::clean::{CleanError, clean_document, clean_page};
use super::sanitize::{SanitizeOptions, sanitize};
use super::serialize::{is_blank_tail, write_value};
use super::transparency::{TransparencyError, page_uses_transparency};

fn open(objects: &[&[u8]]) -> Document {
    let mut trailer = Dict::new();
    trailer.insert(Name::from("Root"), Value::Reference(Reference::new(1, 0)));
    let mut base = MemoryBase::new(trailer);
    for (idx, body) in objects.iter().enumerate() {
        base.insert(
            Reference::new(u32::try_from(idx + 1).unwrap(), 0),
            Bytes::new(body.to_vec()),
        );
    }
    Document::new(Arc::new(base), None)
}

fn stream_obj(extra: &str, data: &[u8]) -> Vec<u8> {
    let mut out = format!("<< /Length {} {}>>\nstream\n", data.len(), extra).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream");
    out
}

#[test]
fn blank_tail_allows_only_comments_and_whitespace() {
    assert!(is_blank_tail(b""));
    assert!(is_blank_tail(b" \t\r\n\x0c\x00% a comment\n  % another\r"));
    assert!(!is_blank_tail(b"% comment\n0 0 m"));
    assert!(!is_blank_tail(b"q"));
}

#[test]
fn write_value_enforces_nesting_limit() {
    let mut v = Value::Integer(1);
    for _ in 0..70 {
        v = Value::Array(vec![v].into());
    }
    let budget = Budget::default();
    let mut out = pyropdf_store::budget::BudgetVec::new(&budget);
    let err = write_value(&mut out, &v, &budget).unwrap_err();
    assert_eq!(
        err.limit().map(LimitExceeded::code),
        Some(LimitCode::ObjectValueDepth)
    );
}

#[test]
fn write_value_formats_reals_without_exponents() {
    let budget = Budget::default();
    let mut out = pyropdf_store::budget::BudgetVec::new(&budget);
    write_value(&mut out, &Value::Real(Real::new(-0.0)), &budget).unwrap();
    assert_eq!(out.as_slice(), b"0");
    out.clear();
    write_value(&mut out, &Value::Real(Real::new(12.5)), &budget).unwrap();
    assert_eq!(out.as_slice(), b"12.5");
}

#[test]
fn transparency_detects_cycles_depth_and_deep_q_memory_limits() {
    // 1. Cycle in Form XObject graph.
    let page = b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Loop 4 0 R >> >> /Contents 5 0 R >>";
    let form = stream_obj(
        "/Type /XObject /Subtype /Form /BBox [0 0 10 10] ",
        b"/Loop Do",
    );
    let contents = stream_obj("", b"/Loop Do");
    let doc = open(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>",
        page,
        &form,
        &contents,
    ]);
    let version = doc.current();
    let budget = Budget::default();
    let index = PageIndex::build(&mut Reads::new(&version, &budget)).unwrap();
    let err = page_uses_transparency(&version, &index, Reference::new(3, 0), &budget).unwrap_err();
    assert!(matches!(err, TransparencyError::Pdf(ref msg) if msg.contains("cycle")));

    // Stale page returns Ok(None).
    assert!(
        page_uses_transparency(&version, &index, Reference::new(999, 0), &budget)
            .unwrap()
            .is_none()
    );

    // 2. Deep nesting (> 32) refuses with ObjectDepth.
    let mut objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /F0 5 0 R >> >> /Contents 4 0 R >>"
            .to_vec(),
        stream_obj("", b"/F0 Do"),
    ];
    for i in 0..34 {
        let extra = format!(
            "/Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /XObject << /F{} {} 0 R >> >> ",
            i + 1,
            6 + i
        );
        let body = format!("/F{} Do", i + 1);
        objects.push(stream_obj(&extra, body.as_bytes()));
    }
    objects.push(stream_obj(
        "/Type /XObject /Subtype /Form /BBox [0 0 10 10] ",
        b"0 0 1 1 re f",
    ));
    let refs: Vec<&[u8]> = objects.iter().map(Vec::as_slice).collect();
    let deep_doc = open(&refs);
    let deep_ver = deep_doc.current();
    let deep_index = PageIndex::build(&mut Reads::new(&deep_ver, &budget)).unwrap();
    let err =
        page_uses_transparency(&deep_ver, &deep_index, Reference::new(3, 0), &budget).unwrap_err();
    assert!(matches!(
        err,
        TransparencyError::Store(ref e) if e.limit().map(LimitExceeded::code) == Some(LimitCode::ObjectDepth)
    ));

    // 3. Deep q/Q under tight MemorySize refuses cleanly.
    let mut q_ops = Vec::new();
    for _ in 0..500 {
        q_ops.extend_from_slice(b"q ");
    }
    for _ in 0..500 {
        q_ops.extend_from_slice(b"Q ");
    }
    let q_stream = stream_obj("", &q_ops);
    let q_doc = open(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>",
        b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>",
        &q_stream,
    ]);
    let q_ver = q_doc.current();
    let tight = Budget::default().with_limit(LimitCode::MemorySize, Some(8_192));
    let q_index = PageIndex::build(&mut Reads::new(&q_ver, &tight)).unwrap();
    let err = page_uses_transparency(&q_ver, &q_index, Reference::new(3, 0), &tight).unwrap_err();
    assert!(matches!(
        err,
        TransparencyError::Store(ref e) if e.limit().map(LimitExceeded::code) == Some(LimitCode::MemorySize)
    ));
}

#[test]
fn clean_page_and_document_handle_tail_refusal_and_inlining() {
    // Non-blank tail refuses cleanly and leaves transaction untouched.
    let bad_stream = stream_obj("", b"q 0 0 10 10 re f Q\n(unterminated");
    let doc = open(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>",
        b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>",
        &bad_stream,
    ]);
    let budget = Budget::default();
    let mut tx = doc.begin();
    let ver = tx.snapshot();
    let index = PageIndex::build(&mut Reads::new(&ver, &budget)).unwrap();
    let err = clean_page(&mut tx, &index, Reference::new(3, 0), true, 4096, &budget).unwrap_err();
    assert!(matches!(err, CleanError::NonBlankTail));
    assert!(!tx.version().has_changes());
    drop(tx);

    // Single-element /Contents array with unshared stream is rewritten in place and collapsed.
    let cleanable = stream_obj("", b"% comment\nq Q\nq 1 0 0 rg 0 0 10 10 re f\n");
    let doc2 = open(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>",
        b"<< /Type /Page /Parent 2 0 R /Contents [4 0 R] >>",
        &cleanable,
    ]);
    let mut tx2 = doc2.begin();
    let ver2 = tx2.snapshot();
    let index2 = PageIndex::build(&mut Reads::new(&ver2, &budget)).unwrap();
    let remap = clean_document(&mut tx2, &index2, true, 4096, &budget).unwrap();
    assert!(remap.is_empty());
    let committed = tx2.commit(&budget).unwrap();
    let page_obj = committed.get(3, &budget).unwrap().unwrap();
    let Value::Dict(page_dict) = page_obj.value().as_ref() else {
        panic!("expected page dict");
    };
    assert_eq!(
        page_dict.get("Contents"),
        Some(&Value::Reference(Reference::new(4, 0)))
    );
}

#[test]
fn sanitize_enforces_bounds_and_rolls_back_on_refusal() {
    let objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /PieceInfo << /App << /K 1 >> >> /Resources << /XObject << /F0 5 0 R >> >> /Contents 4 0 R >>"
            .to_vec(),
        stream_obj("", b"/F0 Do"),
        stream_obj(
            "/Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /XObject << /F1 6 0 R >> >> ",
            b"/F1 Do",
        ),
        stream_obj(
            "/Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /XObject << /F0 5 0 R >> >> ",
            b"/F0 Do BT 3 Tr (Hidden) Tj ET",
        ),
    ];
    let refs: Vec<&[u8]> = objects.iter().map(Vec::as_slice).collect();
    let doc = open(&refs);
    let budget = Budget::default();

    // Cyclic forms terminate cleanly when max_forms allows them.
    let mut tx = doc.begin();
    let ver = tx.snapshot();
    let index = PageIndex::build(&mut Reads::new(&ver, &budget)).unwrap();
    let counts = sanitize(
        &mut tx,
        &index,
        SanitizeOptions {
            javascript: false,
            actions: false,
            attachments: false,
            metadata: true,
            comments: false,
            hidden_text: true,
            max_forms: 16,
        },
        &budget,
    )
    .unwrap();
    assert_eq!(counts.metadata, 1);
    assert_eq!(counts.hidden_text, 1);
    drop(tx);

    // Tight max_forms refuses and savepoint/drop leaves document unchanged.
    let mut tx2 = doc.begin();
    let sp = tx2.savepoint();
    let ver2 = tx2.snapshot();
    let index2 = PageIndex::build(&mut Reads::new(&ver2, &budget)).unwrap();
    let err = sanitize(
        &mut tx2,
        &index2,
        SanitizeOptions {
            javascript: false,
            actions: false,
            attachments: false,
            metadata: true,
            comments: false,
            hidden_text: true,
            max_forms: 1,
        },
        &budget,
    )
    .unwrap_err();
    assert_eq!(
        err.limit().map(LimitExceeded::code),
        Some(LimitCode::SanitizeForms)
    );
    tx2.rollback(sp);
    assert!(!tx2.version().has_changes());
    drop(tx2);

    // Tight ContentInputSize refuses oversized rewritten stream cleanly.
    let tight_out = Budget::default().with_limit(LimitCode::ContentInputSize, Some(10));
    let mut tx3 = doc.begin();
    let ver3 = tx3.snapshot();
    let index3 = PageIndex::build(&mut Reads::new(&ver3, &budget)).unwrap();
    let err3 = sanitize(
        &mut tx3,
        &index3,
        SanitizeOptions {
            javascript: false,
            actions: false,
            attachments: false,
            metadata: false,
            comments: false,
            hidden_text: true,
            max_forms: 16,
        },
        &tight_out,
    )
    .unwrap_err();
    assert!(matches!(
        err3.kind(),
        ErrorKind::Limit(r) if r.code() == LimitCode::ContentInputSize
    ));
}

#[test]
fn sanitize_indirect_aa_with_higher_xref_is_not_resurrected_or_double_counted() {
    // Probe 1A: Page 3 -> /AA 4 0 R (3 < 4), where 4 holds /O JS, /C Named, /A JS.
    let doc = open(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>",
        b"<< /Type /Page /Parent 2 0 R /AA 4 0 R >>",
        b"<< /O << /S /JavaScript /JS (app.alert('SURVIVED')) >> /C << /S /Named /N /NextPage >> /A << /S /JavaScript /JS (app.alert('DECOY')) >> >>",
    ]);
    let budget = Budget::default();
    let mut tx = doc.begin();
    let ver = tx.snapshot();
    let index = PageIndex::build(&mut Reads::new(&ver, &budget)).unwrap();
    let counts = sanitize(
        &mut tx,
        &index,
        SanitizeOptions {
            javascript: true,
            actions: false,
            attachments: false,
            metadata: false,
            comments: false,
            hidden_text: false,
            max_forms: 16,
        },
        &budget,
    )
    .unwrap();
    assert_eq!(counts.javascript, 2);
    let committed = tx.commit(&budget).unwrap();
    let aa_obj = committed.get(4, &budget).unwrap().unwrap();
    let Value::Dict(aa_dict) = aa_obj.value().as_ref() else {
        panic!("expected AA dict");
    };
    assert_eq!(aa_dict.len(), 1);
    assert!(aa_dict.get("C").is_some());
    assert!(aa_dict.get("O").is_none());
    assert!(aa_dict.get("A").is_none());

    // Probe 1B: Two pages and two direct annotations sharing one indirect /AA 5 0 R.
    let doc_shared = open(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 100 100] >>",
        b"<< /Type /Page /Parent 2 0 R /AA 5 0 R /Annots [<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /AA 5 0 R >> << /Type /Annot /Subtype /Link /Rect [10 0 20 10] /AA 5 0 R >>] >>",
        b"<< /Type /Page /Parent 2 0 R /AA 5 0 R >>",
        b"<< /O << /S /JavaScript /JS (1) >> >>",
    ]);
    let mut tx_shared = doc_shared.begin();
    let ver_shared = tx_shared.snapshot();
    let index_shared = PageIndex::build(&mut Reads::new(&ver_shared, &budget)).unwrap();
    let counts_shared = sanitize(
        &mut tx_shared,
        &index_shared,
        SanitizeOptions {
            javascript: true,
            actions: false,
            attachments: false,
            metadata: false,
            comments: false,
            hidden_text: false,
            max_forms: 16,
        },
        &budget,
    )
    .unwrap();
    assert_eq!(counts_shared.javascript, 1);
    let committed_shared = tx_shared.commit(&budget).unwrap();
    for page_num in [3_u32, 4_u32] {
        let page_obj = committed_shared.get(page_num, &budget).unwrap().unwrap();
        let Value::Dict(page_dict) = page_obj.value().as_ref() else {
            panic!("expected page dict");
        };
        assert!(page_dict.get("AA").is_none());
        if page_num == 3 {
            let Some(Value::Array(annots)) = page_dict.get("Annots") else {
                panic!("expected Annots array");
            };
            for annot in annots.iter() {
                let Value::Dict(annot_dict) = annot else {
                    panic!("expected direct annot dict");
                };
                assert!(annot_dict.get("AA").is_none());
            }
        }
    }
}

#[test]
fn sanitize_skips_hidden_text_inside_deleted_comment_appearances() {
    // Probe 2: Page 3 has a Text comment whose /AP/N (obj 4) contains `3 Tr` hidden text.
    let ap_stream = stream_obj(
        "/Type /XObject /Subtype /Form /BBox [0 0 20 20] ",
        b"BT /F1 12 Tf 3 Tr (HiddenInComment) Tj ET",
    );
    let doc = open(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>",
        b"<< /Type /Page /Parent 2 0 R /Annots [<< /Type /Annot /Subtype /Text /Rect [0 0 20 20] /AP << /N 4 0 R >> >>] >>",
        &ap_stream,
    ]);
    let budget = Budget::default();
    let mut tx = doc.begin();
    let ver = tx.snapshot();
    let index = PageIndex::build(&mut Reads::new(&ver, &budget)).unwrap();
    let counts = sanitize(
        &mut tx,
        &index,
        SanitizeOptions {
            javascript: false,
            actions: false,
            attachments: false,
            metadata: false,
            comments: true,
            hidden_text: true,
            max_forms: 16,
        },
        &budget,
    )
    .unwrap();
    assert_eq!(counts.comments, 1);
    assert_eq!(counts.hidden_text, 0);
    let committed = tx.commit(&budget).unwrap();
    let page_obj = committed.get(3, &budget).unwrap().unwrap();
    let Value::Dict(page_dict) = page_obj.value().as_ref() else {
        panic!("expected page dict");
    };
    assert!(page_dict.get("Annots").is_none());
    let ap_obj = committed.get(4, &budget).unwrap().unwrap();
    let Value::Stream(ap) = ap_obj.value().as_ref() else {
        panic!("expected AP stream");
    };
    assert_eq!(
        ap.decoded_in(&committed, &budget).unwrap().as_slice(),
        b"BT /F1 12 Tf 3 Tr (HiddenInComment) Tj ET"
    );
}

#[test]
fn sanitize_self_referential_aa_with_a_is_not_double_counted() {
    // Probe 4A: Single indirect object with /A JS and self-referential /AA.
    let doc = open(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>",
        b"<< /Type /Page /Parent 2 0 R >>",
        b"<< /A << /S /JavaScript /JS (1) >> /AA 4 0 R >>",
    ]);
    let budget = Budget::default();
    let mut tx = doc.begin();
    let ver = tx.snapshot();
    let index = PageIndex::build(&mut Reads::new(&ver, &budget)).unwrap();
    let counts = sanitize(
        &mut tx,
        &index,
        SanitizeOptions {
            javascript: true,
            actions: false,
            attachments: false,
            metadata: false,
            comments: false,
            hidden_text: false,
            max_forms: 16,
        },
        &budget,
    )
    .unwrap();
    assert_eq!(counts.javascript, 1);
    let committed = tx.commit(&budget).unwrap();
    let obj4 = committed.get(4, &budget).unwrap().unwrap();
    let Value::Dict(dict4) = obj4.value().as_ref() else {
        panic!("expected dict 4");
    };
    assert!(dict4.get("A").is_none());
    assert!(dict4.get("AA").is_some());

    // Also verify self-referential /AA holding both /A JS and trigger /O JS counts 2, not 3.
    let doc_both = open(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>",
        b"<< /Type /Page /Parent 2 0 R >>",
        b"<< /A << /S /JavaScript /JS (1) >> /O << /S /JavaScript /JS (2) >> /AA 4 0 R >>",
    ]);
    let mut tx_both = doc_both.begin();
    let ver_both = tx_both.snapshot();
    let index_both = PageIndex::build(&mut Reads::new(&ver_both, &budget)).unwrap();
    let counts_both = sanitize(
        &mut tx_both,
        &index_both,
        SanitizeOptions {
            javascript: true,
            actions: false,
            attachments: false,
            metadata: false,
            comments: false,
            hidden_text: false,
            max_forms: 16,
        },
        &budget,
    )
    .unwrap();
    assert_eq!(counts_both.javascript, 2);
    let committed_both = tx_both.commit(&budget).unwrap();
    let obj4_both = committed_both.get(4, &budget).unwrap().unwrap();
    let Value::Dict(dict4_both) = obj4_both.value().as_ref() else {
        panic!("expected dict 4");
    };
    assert!(dict4_both.get("A").is_none());
    assert!(dict4_both.get("O").is_none());
    assert!(dict4_both.get("AA").is_some());
}

#[test]
fn sanitize_direct_annot_aa_pointing_to_page_does_not_resurrect_page_trigger() {
    // Probe 4B: Page 3 holds trigger /O JS and direct /Annots whose annot has /A JS and /AA 3 0 R.
    let doc = open(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>",
        b"<< /Type /Page /Parent 2 0 R /O << /S /JavaScript /JS (1) >> /Annots [<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /A << /S /JavaScript /JS (2) >> /AA 3 0 R >>] >>",
    ]);
    let budget = Budget::default();
    let mut tx = doc.begin();
    let ver = tx.snapshot();
    let index = PageIndex::build(&mut Reads::new(&ver, &budget)).unwrap();
    let counts = sanitize(
        &mut tx,
        &index,
        SanitizeOptions {
            javascript: true,
            actions: false,
            attachments: false,
            metadata: false,
            comments: false,
            hidden_text: false,
            max_forms: 16,
        },
        &budget,
    )
    .unwrap();
    assert_eq!(counts.javascript, 2);
    let committed = tx.commit(&budget).unwrap();
    let page_obj = committed.get(3, &budget).unwrap().unwrap();
    let Value::Dict(page_dict) = page_obj.value().as_ref() else {
        panic!("expected page dict");
    };
    assert!(page_dict.get("O").is_none());
    let Some(Value::Array(annots)) = page_dict.get("Annots") else {
        panic!("expected Annots array");
    };
    let Some(Value::Dict(annot_dict)) = annots.iter().next() else {
        panic!("expected direct annot dict");
    };
    assert!(annot_dict.get("A").is_none());

    // Sibling direct annot variant: first annot edits page_ref via /AA, second annot sets changed = true.
    let doc_sib = open(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>",
        b"<< /Type /Page /Parent 2 0 R /E << /S /JavaScript /JS (1) >> /Annots [<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /AA 3 0 R >> << /Type /Annot /Subtype /Link /Rect [10 0 20 10] /A << /S /JavaScript /JS (2) >> >>] >>",
    ]);
    let mut tx_sib = doc_sib.begin();
    let ver_sib = tx_sib.snapshot();
    let index_sib = PageIndex::build(&mut Reads::new(&ver_sib, &budget)).unwrap();
    let counts_sib = sanitize(
        &mut tx_sib,
        &index_sib,
        SanitizeOptions {
            javascript: true,
            actions: false,
            attachments: false,
            metadata: false,
            comments: false,
            hidden_text: false,
            max_forms: 16,
        },
        &budget,
    )
    .unwrap();
    assert_eq!(counts_sib.javascript, 2);
    let committed_sib = tx_sib.commit(&budget).unwrap();
    let page_obj_sib = committed_sib.get(3, &budget).unwrap().unwrap();
    let Value::Dict(page_dict_sib) = page_obj_sib.value().as_ref() else {
        panic!("expected page dict");
    };
    assert!(page_dict_sib.get("E").is_none());
    let Some(Value::Array(annots_sib)) = page_dict_sib.get("Annots") else {
        panic!("expected Annots array");
    };
    let Some(Value::Dict(annot1_sib)) = annots_sib.iter().nth(1) else {
        panic!("expected second direct annot dict");
    };
    assert!(annot1_sib.get("A").is_none());
}
