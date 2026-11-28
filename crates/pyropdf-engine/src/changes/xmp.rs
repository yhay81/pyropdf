//! Shared XMP profile identification for conformance checking (`Document.check()`,
//! `Document.profiles`, `Document.pdfa_claim`) and edit impact reports (`Document.changes()`).

use pyropdf_store::budget::{Budget, BudgetVec, LimitCode};
use quick_xml::XmlVersion;
use quick_xml::events::Event;
use quick_xml::name::{Namespace, ResolveResult};
use quick_xml::reader::NsReader;

use super::Result;

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const PDFA_ID: &str = "http://www.aiim.org/pdfa/ns/id/";
const PDFUA_ID: &str = "http://www.aiim.org/pdfua/ns/id/";
const PDFX_ID: &str = "http://www.npes.org/pdfx/ns/id/";
const PDFVT_ID: &str = "http://www.npes.org/pdfvt/ns/id/";

/// Profile identification fields read from an XMP metadata packet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct XmpIdentification {
    pub pdfa_part: Option<String>,
    pub pdfa_conformance: Option<String>,
    pub pdfa_rev: Option<String>,
    pub pdfua_part: Option<String>,
    pub pdfua_rev: Option<String>,
    pub pdfx_version: Option<String>,
    pub pdfvt_version: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    PdfaPart,
    PdfaConformance,
    PdfaRev,
    PdfuaPart,
    PdfuaRev,
    PdfxVersion,
    PdfvtVersion,
}

impl Field {
    const ALL: [(Self, &[u8]); 7] = [
        (Self::PdfaPart, b"pdfaid:part"),
        (Self::PdfaConformance, b"pdfaid:conformance"),
        (Self::PdfaRev, b"pdfaid:rev"),
        (Self::PdfuaPart, b"pdfuaid:part"),
        (Self::PdfuaRev, b"pdfuaid:rev"),
        (Self::PdfxVersion, b"pdfxid:GTS_PDFXVersion"),
        (Self::PdfvtVersion, b"pdfvtid:GTS_PDFVTVersion"),
    ];
}

fn match_field(ns: &ResolveResult<'_>, local: &str) -> Option<Field> {
    let ResolveResult::Bound(Namespace(uri)) = ns else {
        return None;
    };
    match (*uri, local) {
        (PDFA_ID, "part") => Some(Field::PdfaPart),
        (PDFA_ID, "conformance") => Some(Field::PdfaConformance),
        (PDFA_ID, "rev") => Some(Field::PdfaRev),
        (PDFUA_ID, "part") => Some(Field::PdfuaPart),
        (PDFUA_ID, "rev") => Some(Field::PdfuaRev),
        (PDFX_ID, "GTS_PDFXVersion") => Some(Field::PdfxVersion),
        (PDFVT_ID, "GTS_PDFVTVersion") => Some(Field::PdfvtVersion),
        _ => None,
    }
}

fn slot(id: &mut XmpIdentification, field: Field) -> &mut Option<String> {
    match field {
        Field::PdfaPart => &mut id.pdfa_part,
        Field::PdfaConformance => &mut id.pdfa_conformance,
        Field::PdfaRev => &mut id.pdfa_rev,
        Field::PdfuaPart => &mut id.pdfua_part,
        Field::PdfuaRev => &mut id.pdfua_rev,
        Field::PdfxVersion => &mut id.pdfx_version,
        Field::PdfvtVersion => &mut id.pdfvt_version,
    }
}

fn set_if_empty(
    id: &mut XmpIdentification,
    field: Field,
    value: &str,
    budget: &Budget,
) -> Result<()> {
    let target = slot(id, field);
    if target.is_none() {
        budget.charge(LimitCode::MemorySize, value.len() as u64)?;
        *target = Some(value.to_owned());
    }
    Ok(())
}

enum ParseOutcome {
    Parsed(XmpIdentification),
    DocType,
    Fallback,
}

fn parse_rdf_xml(xml: &str, budget: &Budget) -> Result<ParseOutcome> {
    let mut reader = NsReader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    reader.config_mut().check_comments = true;

    let mut id = XmpIdentification::default();
    let mut depth: usize = 0;
    let mut rdf_depth: Option<usize> = None;
    let mut description_depth: Option<usize> = None;
    let mut active_field: Option<Field> = None;
    let mut text = BudgetVec::<u8>::new(budget);

    loop {
        budget.poll()?;
        let (ns, event) = match reader.read_resolved_event() {
            Ok(pair) => pair,
            Err(_) => return Ok(ParseOutcome::Fallback),
        };
        match event {
            Event::DocType(_) => return Ok(ParseOutcome::DocType),
            Event::Start(start) => {
                if matches!(ns, ResolveResult::Unknown(_)) {
                    return Ok(ParseOutcome::Fallback);
                }
                depth += 1;
                let local = start.local_name();
                if ns == ResolveResult::Bound(Namespace(RDF))
                    && local.as_ref() == "RDF"
                    && rdf_depth.is_none()
                {
                    rdf_depth = Some(depth);
                }
                active_field = if description_depth == Some(depth - 1) {
                    match_field(&ns, local.as_ref())
                } else {
                    None
                };
                if active_field.is_some() {
                    text.clear();
                }
                if ns == ResolveResult::Bound(Namespace(RDF))
                    && local.as_ref() == "Description"
                    && (depth == 1 || rdf_depth == Some(depth - 1))
                {
                    description_depth = Some(depth);
                    for attr in start.attributes() {
                        budget.poll()?;
                        let Ok(attr) = attr else {
                            return Ok(ParseOutcome::Fallback);
                        };
                        let (attr_ns, _) = reader.resolver().resolve_attribute(attr.key);
                        if matches!(attr_ns, ResolveResult::Unknown(_)) {
                            return Ok(ParseOutcome::Fallback);
                        }
                        if let Some(field) = match_field(&attr_ns, attr.key.local_name().as_ref()) {
                            let Ok(value) = attr.normalized_value(XmlVersion::Implicit1_0) else {
                                return Ok(ParseOutcome::Fallback);
                            };
                            set_if_empty(&mut id, field, value.trim(), budget)?;
                        }
                    }
                }
            }
            Event::Text(chunk) if active_field.is_some() => {
                let s = chunk.xml_content(XmlVersion::Implicit1_0);
                text.try_extend_from_slice(s.as_bytes())?;
            }
            Event::CData(chunk) if active_field.is_some() => {
                let s = chunk.xml_content(XmlVersion::Implicit1_0);
                text.try_extend_from_slice(s.as_bytes())?;
            }
            Event::GeneralRef(reference) if active_field.is_some() => {
                if let Ok(Some(ch)) = reference.resolve_char_ref() {
                    let mut buf = [0_u8; 4];
                    let encoded = ch.encode_utf8(&mut buf);
                    text.try_extend_from_slice(encoded.as_bytes())?;
                } else if let Some(entity) =
                    quick_xml::escape::resolve_predefined_entity(reference.as_ref())
                {
                    text.try_extend_from_slice(entity.as_bytes())?;
                } else {
                    return Ok(ParseOutcome::Fallback);
                }
            }
            Event::End(end) => {
                if let Some(field) = active_field
                    && match_field(&ns, end.local_name().as_ref()) == Some(field)
                {
                    let value = std::str::from_utf8(text.as_slice())
                        .unwrap_or_default()
                        .trim();
                    set_if_empty(&mut id, field, value, budget)?;
                }
                if Some(depth) == description_depth {
                    description_depth = None;
                }
                if Some(depth) == rdf_depth {
                    rdf_depth = None;
                }
                active_field = None;
                depth = depth.saturating_sub(1);
            }
            Event::Eof => return Ok(ParseOutcome::Parsed(id)),
            Event::Comment(_)
            | Event::PI(_)
            | Event::Decl(_)
            | Event::Text(_)
            | Event::CData(_)
            | Event::GeneralRef(_)
            | Event::Empty(_) => {}
        }
    }
}

/// Parses XMP identification scalars using namespace-aware RDF/XML parsing,
/// rejecting `<!DOCTYPE>` declarations and falling back to prefixed property
/// matching for incomplete legacy RDF fragments without namespace declarations.
pub fn parse_xmp(packet: &[u8], budget: &Budget) -> Result<XmpIdentification> {
    if packet.is_empty() {
        return Ok(XmpIdentification::default());
    }
    let decoded = String::from_utf8_lossy(packet);
    let xml = decoded.strip_prefix('\u{FEFF}').unwrap_or(&decoded);
    match parse_rdf_xml(xml, budget)? {
        ParseOutcome::Parsed(id) => Ok(id),
        ParseOutcome::DocType => Ok(XmpIdentification::default()),
        ParseOutcome::Fallback => {
            let mut id = XmpIdentification::default();
            for (field, name) in Field::ALL {
                if let Some(raw) = property(xml.as_bytes(), name) {
                    let text = std::str::from_utf8(raw).unwrap_or_default();
                    set_if_empty(&mut id, field, text, budget)?;
                }
            }
            Ok(id)
        }
    }
}

/// Returns the value of an XMP property, written as an attribute
/// `name="value"` or as an element `<name>value</name>`, trimmed.
pub(crate) fn property<'a>(xmp: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let mut at = 0;
    while let Some(found) = find(&xmp[at..], name) {
        let start = at + found;
        at = start + name.len();
        // The name must not continue a longer name, such as `notpdfaid:part`.
        if start > 0
            && (xmp[start - 1].is_ascii_alphanumeric() || matches!(xmp[start - 1], b'_' | b':'))
        {
            continue;
        }
        let rest = trim_start(&xmp[at..]);
        if let Some(rest) = rest.strip_prefix(b"=") {
            let rest = trim_start(rest);
            let Some((&quote, rest)) = rest.split_first() else {
                continue;
            };
            if quote != b'"' && quote != b'\'' {
                continue;
            }
            if let Some(end) = rest.iter().position(|&byte| byte == quote) {
                return Some(trim(&rest[..end]));
            }
        } else if start > 0
            && xmp[start - 1] == b'<'
            && let Some(rest) = rest.strip_prefix(b">")
            && let Some(end) = rest.iter().position(|&byte| byte == b'<')
        {
            return Some(trim(&rest[..end]));
        }
    }
    None
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn trim_start(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[start..]
}

fn trim(bytes: &[u8]) -> &[u8] {
    let bytes = trim_start(bytes);
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(0, |end| end + 1);
    &bytes[..end]
}

#[cfg(test)]
mod tests {
    use pyropdf_store::budget::DocumentLimits;

    use super::*;

    #[test]
    fn parses_namespaced_elements_attributes_entities_and_bom() {
        let packet = "\u{FEFF}<?xpacket begin='' id='W5M0MpCehiHzreSzNTczkc9d'?>\
            <x:xmpmeta xmlns:x='adobe:ns:meta/'>\
            <rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#'>\
            <rdf:Description xmlns:a='http://www.aiim.org/pdfa/ns/id/' \
                xmlns:ua='http://www.aiim.org/pdfua/ns/id/' \
                xmlns:pdfaid='https://example.org/decoy' \
                pdfaid:part='9' a:part='&#52;' ua:part='2' ua:rev='2024'>\
                <!-- <a:conformance>B</a:conformance> -->\
                <a:conformance> e </a:conformance>\
                <a:rev>2020</a:rev>\
            </rdf:Description>\
            </rdf:RDF></x:xmpmeta>";
        let parsed = parse_xmp(packet.as_bytes(), &Budget::default()).unwrap();
        assert_eq!(parsed.pdfa_part.as_deref(), Some("4"));
        assert_eq!(parsed.pdfa_conformance.as_deref(), Some("e"));
        assert_eq!(parsed.pdfa_rev.as_deref(), Some("2020"));
        assert_eq!(parsed.pdfua_part.as_deref(), Some("2"));
        assert_eq!(parsed.pdfua_rev.as_deref(), Some("2024"));
    }

    #[test]
    fn refuses_doctype_without_falling_back() {
        let packet = b"<!DOCTYPE rdf:RDF [<!ENTITY e '1'>]><rdf:Description pdfaid:part='1'/>";
        let parsed = parse_xmp(packet, &Budget::default()).unwrap();
        assert_eq!(parsed, XmpIdentification::default());
    }

    #[test]
    fn falls_back_for_unbound_fragments_and_respects_budget() {
        let fragment =
            b"<rdf:Description notpdfaid:part='9' pdfaid:part='2' pdfaid:conformance='b'/>";
        let parsed = parse_xmp(fragment, &Budget::default()).unwrap();
        assert_eq!(parsed.pdfa_part.as_deref(), Some("2"));
        assert_eq!(parsed.pdfa_conformance.as_deref(), Some("b"));

        let tight =
            Budget::new(&DocumentLimits::default()).with_limit(LimitCode::MemorySize, Some(1));
        let err = parse_xmp(fragment, &tight).unwrap_err();
        assert_eq!(err.limit_code(), Some(LimitCode::MemorySize));
    }
}
