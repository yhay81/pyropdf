//! Shared ICC profile header validation, OutputIntents colour-space resolution,
//! and PDF/A used-device-colour screening.

use pyropdf_store::budget::{Budget, BudgetVec, LimitCode};
use pyropdf_store::value::{Dict, Reference, Stream, Value};
use pyropdf_store::version::Version;

use super::{Error, Resolved, Result, object, resolved, value_dict};

/// Minimum length of an ICC profile header in bytes (ICC.1 section 7.2).
pub const ICC_HEADER_SIZE: usize = 128;
/// Default ceiling when decoding an OutputIntent ICC profile stream in checks.
pub const MAX_ICC_SIZE: u64 = 8 * 1024 * 1024;

/// A device colour model recognized in ICC headers and PDF/A output intents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IccColorSpace {
    Gray,
    Rgb,
    Cmyk,
}

impl IccColorSpace {
    /// Parses the 4-byte ICC colour space signature (`data[16..20]`).
    #[must_use]
    pub const fn from_signature(signature: [u8; 4]) -> Option<Self> {
        match &signature {
            b"GRAY" => Some(Self::Gray),
            b"RGB " => Some(Self::Rgb),
            b"CMYK" => Some(Self::Cmyk),
            _ => None,
        }
    }

    /// Expected `/N` component count on an ICC stream dictionary.
    #[must_use]
    pub const fn channels(self) -> i64 {
        match self {
            Self::Gray => 1,
            Self::Rgb => 3,
            Self::Cmyk => 4,
        }
    }

    /// Lowercase device name returned by `archival_colour`.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Gray => "gray",
            Self::Rgb => "rgb",
            Self::Cmyk => "cmyk",
        }
    }

    /// Default colour space resource key for this device model.
    #[must_use]
    pub const fn default_name(self) -> &'static str {
        match self {
            Self::Gray => "DefaultGray",
            Self::Rgb => "DefaultRGB",
            Self::Cmyk => "DefaultCMYK",
        }
    }
}

/// Decoded header fields of an ICC profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IccHeader {
    pub device_class: [u8; 4],
    pub color_space: [u8; 4],
}

impl IccHeader {
    /// Parses the 128-byte ICC header and checks its `acsp` signature.
    #[must_use]
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < ICC_HEADER_SIZE || &data[36..40] != b"acsp" {
            return None;
        }
        let device_class = data[12..16].try_into().ok()?;
        let color_space = data[16..20].try_into().ok()?;
        Some(Self {
            device_class,
            color_space,
        })
    }

    /// Returns whether the profile has output-device class `prtr`.
    #[must_use]
    pub fn is_printer(self) -> bool {
        &self.device_class == b"prtr"
    }

    /// Returns the recognized Gray, RGB, or CMYK device colour space, if any.
    #[must_use]
    pub const fn model(self) -> Option<IccColorSpace> {
        IccColorSpace::from_signature(self.color_space)
    }
}

/// Result of inspecting a `/GTS_PDFA1` entry in an `/OutputIntents` array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputIntentSpace {
    /// Valid ICC header with a recognized device colour model.
    Known(IccColorSpace),
    /// A `/GTS_PDFA1` intent exists, but its profile is missing, unreadable,
    /// invalid, or uses an unrecognized colour space.
    Unknown,
}

/// Decodes a `DestOutputProfile` stream while enforcing `MAX_ICC_SIZE` like
/// Python's `stream.read(max_size=_MAX_ICC_SIZE)`.
pub(super) fn decode_icc_stream(stream: &Stream, budget: &Budget) -> Result<Option<Vec<u8>>> {
    let doc_limit = budget.limit(LimitCode::StreamDataSize);
    match stream.decoded(budget) {
        Ok(data) => {
            if doc_limit.is_none_or(|limit| limit >= MAX_ICC_SIZE)
                && data.len() as u64 > MAX_ICC_SIZE
            {
                return Ok(None);
            }
            Ok(Some(data))
        }
        Err(error) if error.limit().is_none() => Ok(None),
        Err(error) => {
            if let Some(refusal) = error.limit()
                && refusal.code() == LimitCode::StreamDataSize
                && doc_limit.is_none_or(|limit| limit >= MAX_ICC_SIZE)
            {
                return Ok(None);
            }
            Err(Error::Store(error))
        }
    }
}

fn resolve_tracked<'a>(
    version: &'a Version,
    value: Option<&'a Value>,
    owners: &mut Option<&mut BudgetVec<'_, u32>>,
    budget: &Budget,
) -> Result<Option<Resolved<'a>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if let Value::Reference(r) = value {
        if let Some(list) = owners.as_deref_mut() {
            list.try_push(r.number())?;
        }
        if version.generation(r.number()) != Some(r.generation()) {
            return Ok(None);
        }
    }
    resolved(version, value, budget)
}

/// Inspects the first `/GTS_PDFA1` output intent in `owner`'s `/OutputIntents`
/// array and validates its embedded ICC profile header.
pub(super) fn archival_output_intent(
    version: &Version,
    owner: Option<&Dict>,
    mut owners: Option<&mut BudgetVec<'_, u32>>,
    budget: &Budget,
    charge_fuel: bool,
) -> Result<Option<OutputIntentSpace>> {
    let Some(intents) = resolve_tracked(
        version,
        owner.and_then(|dict| dict.get("OutputIntents")),
        &mut owners,
        budget,
    )?
    else {
        return Ok(None);
    };
    let Value::Array(entries) = &*intents else {
        return Ok(None);
    };
    for raw_entry in entries.iter() {
        if charge_fuel {
            budget.charge(LimitCode::InterpretationFuel, 1)?;
        } else {
            budget.poll()?;
        }
        let entry = resolve_tracked(version, Some(raw_entry), &mut owners, budget)?;
        let Some(dict) = entry.as_deref().and_then(value_dict) else {
            continue;
        };
        if !matches!(
            dict.get("S").map(|v| resolved(version, v, budget)).transpose()?.flatten().as_deref(),
            Some(Value::Name(name)) if name.as_bytes() == b"GTS_PDFA1"
        ) {
            continue;
        }
        let profile = resolve_tracked(version, dict.get("DestOutputProfile"), &mut owners, budget)?;
        let Some(Value::Stream(stream)) = profile.as_deref() else {
            return Ok(Some(OutputIntentSpace::Unknown));
        };
        let Some(data) = decode_icc_stream(stream, budget)? else {
            return Ok(Some(OutputIntentSpace::Unknown));
        };
        if charge_fuel {
            budget.charge(LimitCode::ContentInputSize, data.len() as u64)?;
        }
        let space = IccHeader::parse(&data)
            .and_then(IccHeader::model)
            .map_or(OutputIntentSpace::Unknown, OutputIntentSpace::Known);
        return Ok(Some(space));
    }
    Ok(None)
}

/// Validates an embedded PDF/X-4 or PDF/VT-1 `DestOutputProfile` stream
/// under the document's budget. Returns `Some((entry_path, message))` on error.
pub fn validate_print_profile(
    version: &Version,
    root: Reference,
    budget: &Budget,
) -> Result<Option<(&'static str, &'static str)>> {
    let Some(value) = object(version, root.number(), budget)? else {
        return Ok(Some((
            "",
            "The embedded ICC output profile cannot be decoded",
        )));
    };
    let Value::Stream(stream) = &*value else {
        return Ok(Some((
            "",
            "The embedded ICC output profile cannot be decoded",
        )));
    };
    let data = match stream.decoded(budget) {
        Ok(data) => data,
        Err(error) if error.limit().is_none() => {
            return Ok(Some((
                "",
                "The embedded ICC output profile cannot be decoded",
            )));
        }
        Err(error) => return Err(Error::Store(error)),
    };
    let Some(header) = IccHeader::parse(&data) else {
        return Ok(Some((
            "",
            "The embedded ICC output profile needs a complete header with the acsp signature",
        )));
    };
    if !header.is_printer() {
        return Ok(Some((
            "",
            "The embedded ICC profile must have output-device class prtr",
        )));
    }
    let Some(model) = header.model() else {
        return Ok(Some((
            "",
            "The characterized printing condition must be Gray, RGB, or CMYK",
        )));
    };
    let count = stream
        .dict()
        .get("N")
        .map(|value| resolved(version, value, budget))
        .transpose()?
        .flatten();
    if !matches!(count.as_deref(), Some(Value::Integer(n)) if *n == model.channels()) {
        return Ok(Some((
            "N",
            "The ICC stream component count must match its device colour model",
        )));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_icc(class: &[u8; 4], space: &[u8; 4], sig: &[u8; 4]) -> Vec<u8> {
        let mut data = vec![0_u8; ICC_HEADER_SIZE];
        data[12..16].copy_from_slice(class);
        data[16..20].copy_from_slice(space);
        data[36..40].copy_from_slice(sig);
        data
    }

    #[test]
    fn parses_valid_headers_and_rejects_short_or_unsigned_headers() {
        assert!(IccHeader::parse(&[0_u8; 127]).is_none());
        assert!(IccHeader::parse(&synthetic_icc(b"prtr", b"CMYK", b"nope")).is_none());

        let rgb = IccHeader::parse(&synthetic_icc(b"mntr", b"RGB ", b"acsp")).unwrap();
        assert!(!rgb.is_printer());
        assert_eq!(rgb.model(), Some(IccColorSpace::Rgb));

        let cmyk = IccHeader::parse(&synthetic_icc(b"prtr", b"CMYK", b"acsp")).unwrap();
        assert!(cmyk.is_printer());
        assert_eq!(cmyk.model(), Some(IccColorSpace::Cmyk));
        assert_eq!(IccColorSpace::Cmyk.channels(), 4);

        let unknown = IccHeader::parse(&synthetic_icc(b"prtr", b"5CLR", b"acsp")).unwrap();
        assert_eq!(unknown.model(), None);
    }
}
