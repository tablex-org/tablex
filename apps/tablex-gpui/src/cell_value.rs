//! Pure helpers behind the cell-detail "Value" section: display modes for
//! JSON-like values, display-only conversion previews and copy conditions.

use crate::mongo_result::ejson_scalar;
use serde_json::Value;

/// How a JSON-like cell value is presented in the Value box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ValueMode {
    /// Pretty-printed; a Mongo value is shown in shell syntax (`Long('5')`,
    /// `ISODate('…')`, `5.0`), the text the editors take back.
    #[default]
    Formatted,
    /// Pretty-printed canonical Extended JSON (Mongo only; equals `Formatted`
    /// for other engines).
    Canonical,
    /// The original text, untouched.
    Raw,
}

/// Presentation of Extended JSON in the whole-document JSON views.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EjsonMode {
    /// [`shell_text`]: mongosh syntax, every BSON type distinguishable, parses
    /// back to the identical BSON.
    #[default]
    Shell,
    /// The stored canonical Extended JSON, unchanged.
    Canonical,
}

/// Relaxed view of canonical Extended JSON, the single convention used by every
/// read-only JSON view: `$oid` becomes its hex string, `$date` an ISO string and
/// `$numberInt/Long/Double/Decimal` plain numbers. Display-only (lossy: values
/// that do not fit a JSON number keep their wrapper); other wrappers such as
/// `$binary` are kept as they are.
pub fn relaxed_ejson(value: &Value) -> Value {
    match value {
        Value::Object(fields) if fields.len() == 1 => {
            let (key, inner) = fields.iter().next().expect("one field");
            match (key.as_str(), inner) {
                ("$oid", Value::String(hex)) => Value::String(hex.clone()),
                // Decimal128 can exceed f64: only unwrap when the number reads
                // back exactly, otherwise keep the lossless wrapper.
                ("$numberDecimal", Value::String(text)) => text
                    .parse::<serde_json::Number>()
                    .ok()
                    .filter(|number| number.to_string() == *text)
                    .map(Value::Number)
                    .unwrap_or_else(|| value.clone()),
                ("$date", _) => ejson_scalar(value)
                    .map(|(iso, _)| Value::String(iso))
                    .unwrap_or_else(|| value.clone()),
                ("$numberInt" | "$numberLong", Value::String(text)) => text
                    .parse::<i64>()
                    .map(Value::from)
                    .unwrap_or_else(|_| value.clone()),
                ("$numberDouble", Value::String(text)) => text
                    .parse::<f64>()
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
                    .unwrap_or_else(|| value.clone()),
                _ => Value::Object(
                    fields
                        .iter()
                        .map(|(key, inner)| (key.clone(), relaxed_ejson(inner)))
                        .collect(),
                ),
            }
        }
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, inner)| (key.clone(), relaxed_ejson(inner)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(relaxed_ejson).collect()),
        other => other.clone(),
    }
}

/// Shell-syntax text of a canonical Extended JSON value (`None` when `value`
/// is not valid Extended JSON).
pub fn shell_text(value: &Value, pretty: bool) -> Option<String> {
    bson::Bson::try_from(value.clone())
        .ok()
        .map(|bson| engine_mongo_script::shell_value::to_shell(&bson, pretty))
}

/// Text shown for a JSON-like value in `mode`. `canonical_pretty` is the
/// already pretty-printed canonical form (`CellDetail::formatted_json`). A
/// Mongo value's `raw` text is already in shell syntax (what the editor takes).
pub fn value_text(
    raw: &str,
    canonical_pretty: &str,
    mode: ValueMode,
    is_mongo: bool,
) -> String {
    match mode {
        ValueMode::Raw => raw.to_string(),
        ValueMode::Canonical => canonical_pretty.to_string(),
        ValueMode::Formatted if is_mongo => raw.to_string(),
        ValueMode::Formatted => canonical_pretty.to_string(),
    }
}

/// Display-only conversions offered by the "View as" menu (see `value_view`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConvertKind {
    /// The bytes the text stands for, unpacked: gzip, MessagePack, Protobuf (see `value_codec`).
    Decoded,
    /// A Unix timestamp (s, ms, µs or ns by its magnitude) as a date-time in the display zone and in UTC.
    UnixTimestamp,
    IsoToUnixSeconds,
    IsoToUnixMillis,
    /// A date-time or an epoch integer in another time zone: the unit, the zone a value without an
    /// offset is read in, the target zone and the pattern are the controls under the preview.
    TimeZone,
    JsonPretty,
    JsonCompact,
    XmlPretty,
    XmlCompact,
    Base64ToText,
    Base64ToImage,
    Base64ToHex,
    HexToText,
    UrlDecode,
    UrlEncode,
    RadixDec,
    RadixHex,
    RadixBin,
    RadixOct,
}

impl ConvertKind {
    pub const ALL: [ConvertKind; 19] = [
        Self::Decoded,
        Self::UnixTimestamp,
        Self::IsoToUnixSeconds,
        Self::IsoToUnixMillis,
        Self::TimeZone,
        Self::JsonPretty,
        Self::JsonCompact,
        Self::XmlPretty,
        Self::XmlCompact,
        Self::Base64ToText,
        Self::Base64ToImage,
        Self::Base64ToHex,
        Self::HexToText,
        Self::UrlDecode,
        Self::UrlEncode,
        Self::RadixDec,
        Self::RadixHex,
        Self::RadixBin,
        Self::RadixOct,
    ];

    pub fn label(self) -> String {
        match self {
            Self::Decoded => t!("grid.view_as_decoded"),
            Self::UnixTimestamp => t!("grid.view_as_unix_timestamp"),
            Self::IsoToUnixSeconds => t!("grid.view_as_iso_to_seconds"),
            Self::IsoToUnixMillis => t!("grid.view_as_iso_to_millis"),
            Self::TimeZone => t!("grid.convert_time_zone"),
            Self::JsonPretty => t!("grid.view_as_json_pretty"),
            Self::JsonCompact => t!("grid.view_as_json_compact"),
            Self::XmlPretty => t!("grid.view_as_xml_pretty"),
            Self::XmlCompact => t!("grid.view_as_xml_compact"),
            Self::Base64ToText => t!("grid.view_as_base64_text"),
            Self::Base64ToImage => t!("grid.view_as_base64_image"),
            Self::Base64ToHex => t!("grid.view_as_base64_hex"),
            Self::HexToText => t!("grid.view_as_hex_text"),
            Self::UrlDecode => t!("grid.view_as_url_decode"),
            Self::UrlEncode => t!("grid.view_as_url_encode"),
            Self::RadixDec => t!("grid.view_as_radix_dec"),
            Self::RadixHex => t!("grid.view_as_radix_hex"),
            Self::RadixBin => t!("grid.view_as_radix_bin"),
            Self::RadixOct => t!("grid.view_as_radix_oct"),
        }
        .to_string()
    }

    /// Whether the conversion makes an image rather than text.
    pub fn is_image(self) -> bool {
        self == Self::Base64ToImage
    }
}

/// Longest text the format conversions work on: the JSON formatting limit of the panel.
const MAX_CONVERT_LENGTH: usize = crate::cell_detail::MAX_JSON_FORMAT_LENGTH;

/// Conversions that apply to `value`, in menu order. Empty for most values. A conversion that would give the text
/// it was given (pretty JSON that already is) is not offered.
pub fn convert_options(value: &str) -> Vec<ConvertKind> {
    // Cheap early exit: a Base64 image is the only conversion of a text this long.
    if value.len() > crate::binary_value::PREVIEW_CAP_BYTES / 3 * 4 {
        return Vec::new();
    }
    let short = value.len() <= 4096;
    let medium = value.len() <= MAX_CONVERT_LENGTH;
    ConvertKind::ALL
        .into_iter()
        .filter(|kind| match kind {
            ConvertKind::Decoded => crate::value_codec::decode_text(value).is_some(),
            ConvertKind::Base64ToImage => crate::value_view::base64_image(value).is_some(),
            ConvertKind::TimeZone => short && crate::time_zone::offered(value),
            ConvertKind::JsonPretty | ConvertKind::JsonCompact | ConvertKind::XmlPretty | ConvertKind::XmlCompact => {
                medium && convert_preview(*kind, value, None).is_some_and(|text| text != value.trim())
            }
            ConvertKind::RadixDec | ConvertKind::RadixHex | ConvertKind::RadixBin | ConvertKind::RadixOct => {
                short && convert_preview(*kind, value, None).is_some_and(|text| text != value.trim())
            }
            // A date-time with a space in it is not text to encode.
            ConvertKind::UrlEncode => short && !crate::time_zone::offered(value) && convert_preview(*kind, value, None).is_some(),
            kind => short && convert_preview(*kind, value, None).is_some(),
        })
        .collect()
}

/// The preview of `kind` for `value`; `display` is the zone date-times are shown in (the time zone one uses the
/// default controls, the panel passes the user's, see `time_zone_preview`). An image conversion previews as a
/// line saying what the image is.
pub fn convert_preview(kind: ConvertKind, value: &str, display: Option<&crate::time_zone::Resolved>) -> Option<String> {
    use crate::value_view as view;
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    match kind {
        // The panel paints the whole preview: a long one shows its start, "Copy as converted" copies all of it.
        ConvertKind::Decoded => crate::value_codec::decode_text(value).map(|made| {
            let (text, cut) = crate::binary_value::decode_text(made.text.as_bytes(), crate::binary_value::TextEncoding::Utf8);
            format!("{}\n{text}{}", made.label(), if cut || made.truncated { "\n\u{2026}" } else { "" })
        }),
        ConvertKind::UnixTimestamp => view::unix_timestamp(value, display).map(|lines| lines.join("\n")),
        ConvertKind::IsoToUnixSeconds => parse_instant(value).map(|millis| (millis.div_euclid(1000)).to_string()),
        ConvertKind::IsoToUnixMillis => parse_instant(value).map(|millis| millis.to_string()),
        ConvertKind::TimeZone => time_zone_preview(value, &crate::time_zone::TimeFormat::default())
            .ok()
            .map(|converted| converted.text),
        ConvertKind::JsonPretty => view::json_pretty(value),
        ConvertKind::JsonCompact => view::json_compact(value),
        ConvertKind::XmlPretty => view::xml_pretty(value),
        ConvertKind::XmlCompact => view::xml_compact(value),
        ConvertKind::Base64ToText => printable_utf8(view::decode_base64(value)?),
        ConvertKind::Base64ToImage => view::base64_image(value).map(|(bytes, image)| {
            let size = crate::binary_value::format_size(bytes.len());
            match crate::binary_value::image_dimensions(&bytes, image) {
                Some((width, height)) => format!("{} {width}×{height} · {size}", image.label()),
                None => format!("{} · {size}", image.label()),
            }
        }),
        ConvertKind::Base64ToHex => {
            let bytes = view::decode_base64(value)?;
            Some(crate::binary_value::to_hex_form(&bytes, crate::binary_value::HexForm::ZeroX))
        }
        ConvertKind::HexToText => {
            let digits = value
                .strip_prefix("0x")
                .or_else(|| value.strip_prefix("0X"))
                .or_else(|| value.strip_prefix("\\x"))
                .unwrap_or(value);
            if digits.is_empty()
                || !digits.len().is_multiple_of(2)
                || !digits.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return None;
            }
            let bytes = (0..digits.len())
                .step_by(2)
                .map(|index| u8::from_str_radix(&digits[index..index + 2], 16).ok())
                .collect::<Option<Vec<u8>>>()?;
            printable_utf8(bytes)
        }
        ConvertKind::UrlDecode => view::url_decode(value),
        ConvertKind::UrlEncode => view::url_encode(value),
        ConvertKind::RadixDec => view::radix(value, view::Radix::Dec),
        ConvertKind::RadixHex => view::radix(value, view::Radix::Hex),
        ConvertKind::RadixBin => view::radix(value, view::Radix::Bin),
        ConvertKind::RadixOct => view::radix(value, view::Radix::Oct),
    }
}

/// What "Copy as converted" puts on the clipboard for `value`: the preview (a timestamp: the one line of the display
/// zone, UTC when that is the display zone too), `None` for an image and for a value the conversion does not apply to.
pub fn convert_copy(kind: ConvertKind, value: &str, display: Option<&crate::time_zone::Resolved>) -> Option<String> {
    if kind.is_image() {
        return None;
    }
    if kind == ConvertKind::Decoded {
        return crate::value_codec::decode_text(value.trim()).map(|made| made.text);
    }
    let text = convert_preview(kind, value, display)?;
    Some(match kind {
        ConvertKind::UnixTimestamp => {
            let line = text.lines().next()?;
            line.rsplit_once(" (").map_or(line, |(date, _)| date).to_owned()
        }
        _ => text,
    })
}

/// The "Date/time → time zone" conversion of `value` with the controls the user set.
pub fn time_zone_preview(
    value: &str,
    format: &crate::time_zone::TimeFormat,
) -> Result<crate::time_zone::Converted, crate::time_zone::TimeError> {
    format.resolve()?.convert(crate::time_zone::time_text(value))
}

/// Milliseconds since the Unix epoch; timestamps without an offset are UTC.
fn parse_instant(value: &str) -> Option<i64> {
    if let Ok(date) = chrono::DateTime::parse_from_rfc3339(value) {
        return Some(date.timestamp_millis());
    }
    for format in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"] {
        if let Ok(date) = chrono::NaiveDateTime::parse_from_str(value, format) {
            return Some(date.and_utc().timestamp_millis());
        }
    }
    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|date| date.and_utc().timestamp_millis())
}

fn printable_utf8(bytes: Vec<u8>) -> Option<String> {
    let text = String::from_utf8(bytes).ok()?;
    let printable = !text.is_empty()
        && text
            .chars()
            .all(|character| !character.is_control() || matches!(character, '\n' | '\r' | '\t'));
    printable.then_some(text)
}

/// Mongo copy condition: `{ "field": <value in shell syntax> }`, which the find
/// bar parses back to the same typed value.
pub fn mongo_condition(field: &str, value: &Value) -> String {
    format!(
        "{{ {}: {} }}",
        serde_json::to_string(field).unwrap_or_default(),
        shell_text(value, false).unwrap_or_else(|| serde_json::to_string(value).unwrap_or_default())
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A double the fast parser of `serde_json` reads one unit off (its `float_roundtrip` feature is needed).
    #[test]
    fn a_double_in_json_text_keeps_its_last_digit() {
        let value: serde_json::Value = serde_json::from_str("907.3038322028689").unwrap();
        assert_eq!(value.to_string(), "907.3038322028689");
    }

    #[test]
    fn relaxed_ejson_flattens_dates_and_numbers_only() {
        let canonical = json!({
            "_id": {"$oid": "68a1"},
            "bin": {"$binary": {"base64": "aGk=", "subType": "00"}},
            "createdAt": {"$date": {"$numberLong": "1752033379687"}},
            "count": {"$numberLong": "42"},
            "small": {"$numberInt": "7"},
            "ratio": {"$numberDouble": "1.5"},
            "price": {"$numberDecimal": "9.25"},
            "huge": {"$numberDecimal": "NaN"},
            "precise": {"$numberDecimal": "12345678901234567890.25"},
            "items": [{"$numberInt": "1"}, {"nested": {"$date": "2025-01-01T00:00:00Z"}}],
        });

        assert_eq!(
            relaxed_ejson(&canonical),
            json!({
                "_id": "68a1",
                "bin": {"$binary": {"base64": "aGk=", "subType": "00"}},
                "createdAt": "2025-07-09T03:56:19.687Z",
                "count": 42,
                "small": 7,
                "ratio": 1.5,
                "price": 9.25,
                "huge": {"$numberDecimal": "NaN"},
                "precise": {"$numberDecimal": "12345678901234567890.25"},
                "items": [1, {"nested": "2025-01-01T00:00:00Z"}],
            })
        );
    }

    #[test]
    fn value_text_follows_the_selected_mode() {
        let raw = "{\n  \"n\": Long('5')\n}";
        let canonical = "{\n  \"n\": {\n    \"$numberLong\": \"5\"\n  }\n}";

        assert_eq!(value_text(raw, canonical, ValueMode::Raw, true), raw);
        assert_eq!(value_text(raw, canonical, ValueMode::Canonical, true), canonical);
        assert_eq!(value_text(raw, canonical, ValueMode::Formatted, true), raw);
        // Non-Mongo values never get EJSON treatment.
        assert_eq!(value_text(raw, canonical, ValueMode::Formatted, false), canonical);
    }

    #[test]
    fn unix_timestamps_convert_to_iso_datetimes() {
        let preview = |value| convert_preview(ConvertKind::UnixTimestamp, value, None);
        assert_eq!(preview("1752033379").as_deref(), Some("2025-07-09T03:56:19Z (UTC)"));
        assert_eq!(preview("1752033379687").as_deref(), Some("2025-07-09T03:56:19.687Z (UTC)"));
        assert_eq!(preview("1752033379687123").as_deref(), Some("2025-07-09T03:56:19.687123Z (UTC)"));
        // Wrong magnitude for a unit, or not an integer.
        assert!(preview("42").is_none());
        assert!(preview("17520x3379").is_none());
        // The display zone leads, UTC follows; a copy takes the display zone's line only.
        let zone = crate::time_zone::TimeFormat {
            target: crate::time_zone::Zone::Named("+07:00".into()),
            pattern: crate::time_zone::Pattern::Iso,
            ..Default::default()
        }
        .resolve()
        .unwrap();
        assert_eq!(
            convert_preview(ConvertKind::UnixTimestamp, "1752033379", Some(&zone)).as_deref(),
            Some("2025-07-09T10:56:19+07:00 (+07:00)\n2025-07-09T03:56:19Z (UTC)")
        );
        assert_eq!(
            convert_copy(ConvertKind::UnixTimestamp, "1752033379", Some(&zone)).as_deref(),
            Some("2025-07-09T10:56:19+07:00")
        );
    }

    #[test]
    fn the_time_zone_conversion_uses_the_default_controls_for_a_plain_preview() {
        // Default controls: read as UTC, shown in this computer's zone, ISO 8601: the offset is
        // the computer's, so only the shape is pinned here (the zones have their own tests).
        let text = convert_preview(ConvertKind::TimeZone, "2025-07-09T03:56:19Z", None).expect("a preview");
        assert!(text.starts_with("2025-07-0"), "{text}");
        assert!(convert_preview(ConvertKind::TimeZone, "not a date", None).is_none());
        let utc = crate::time_zone::TimeFormat { target: crate::time_zone::Zone::Utc, ..Default::default() };
        assert_eq!(time_zone_preview("ISODate('2025-07-09T03:56:19.687Z')", &utc).unwrap().text, "2025-07-09T03:56:19.687Z");
    }

    #[test]
    fn iso_dates_convert_to_unix_time() {
        assert_eq!(
            convert_preview(ConvertKind::IsoToUnixMillis, "2025-07-09T03:56:19.687Z", None).as_deref(),
            Some("1752033379687")
        );
        assert_eq!(
            convert_preview(ConvertKind::IsoToUnixSeconds, "2025-07-09 03:56:19", None).as_deref(),
            Some("1752033379")
        );
        assert_eq!(
            convert_preview(ConvertKind::IsoToUnixMillis, "2025-07-09", None).as_deref(),
            Some("1752019200000")
        );
        assert!(convert_preview(ConvertKind::IsoToUnixMillis, "not a date", None).is_none());
    }

    #[test]
    fn base64_and_hex_decode_only_to_printable_text() {
        assert_eq!(
            convert_preview(ConvertKind::Base64ToText, "aGVsbG8gd29ybGQ=", None).as_deref(),
            Some("hello world")
        );
        assert_eq!(
            convert_preview(ConvertKind::HexToText, "68656c6c6f", None).as_deref(),
            Some("hello")
        );
        assert_eq!(
            convert_preview(ConvertKind::HexToText, "0x68656c6c6f", None).as_deref(),
            Some("hello")
        );
        // Binary payloads, bad padding and plain numbers are not offered.
        assert!(convert_preview(ConvertKind::Base64ToText, "//79/A==", None).is_none());
        assert!(convert_preview(ConvertKind::Base64ToText, "hello", None).is_none());
        assert!(convert_preview(ConvertKind::HexToText, "1234", None).is_none());
        assert!(convert_preview(ConvertKind::HexToText, "abc", None).is_none());
    }

    #[test]
    fn only_applicable_conversions_are_listed() {
        use ConvertKind::*;
        assert_eq!(convert_options("1752033379"), vec![UnixTimestamp, TimeZone, RadixHex, RadixBin, RadixOct]);
        assert_eq!(convert_options("2025-07-09T03:56:19Z"), vec![IsoToUnixSeconds, IsoToUnixMillis, TimeZone]);
        assert_eq!(convert_options("2025-07-09T10:56:19+07:00"), vec![IsoToUnixSeconds, IsoToUnixMillis, TimeZone]);
        assert_eq!(convert_options("2025-07-09 10:56:19"), vec![IsoToUnixSeconds, IsoToUnixMillis, TimeZone]);
        // Microseconds are an epoch integer: read as such by magnitude (the time zone control takes a unit).
        assert_eq!(convert_options("1752033379687123"), vec![UnixTimestamp, TimeZone, RadixHex, RadixBin, RadixOct]);
        assert_eq!(convert_options("ISODate('2025-07-09T03:56:19.687Z')"), vec![TimeZone]);
        assert_eq!(convert_options("68656c6c6f"), vec![HexToText]);
        assert_eq!(convert_options("255"), vec![RadixHex, RadixBin, RadixOct]);
        assert_eq!(convert_options("0xff"), vec![RadixDec, RadixBin, RadixOct]);
        assert_eq!(convert_options(r#"{"a":1,"b":[2]}"#), vec![JsonPretty]);
        assert_eq!(convert_options("{\n  \"a\": 1\n}"), vec![JsonCompact, UrlEncode]);
        assert_eq!(convert_options("<a><b>1</b></a>"), vec![XmlPretty]);
        assert_eq!(convert_options("<a>\n  <b>1</b>\n</a>"), vec![XmlCompact, UrlEncode]);
        assert_eq!(convert_options("aGVsbG8gd29ybGQ="), vec![Base64ToText, Base64ToHex]);
        assert_eq!(convert_options("a%20b"), vec![UrlDecode]);
        assert_eq!(convert_options("a=b&c=d%3D"), vec![UrlDecode, UrlEncode]);
        assert_eq!(convert_options("a b/c"), vec![UrlEncode]);
        assert!(convert_options("hello world").is_empty(), "a sentence is not part of a URL");
        assert!(convert_options("plain").is_empty());
        assert!(convert_options("").is_empty());
        // A long text offers the format conversions up to the JSON limit, nothing else.
        let long = format!("[{}0]", "1,".repeat(3000));
        assert_eq!(convert_options(&long), vec![JsonPretty]);
        assert!(convert_options(&"x".repeat(60_000)).is_empty());
    }

    #[test]
    fn view_as_copies_the_converted_text_and_not_an_image() {
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
        assert_eq!(convert_options(png), vec![ConvertKind::Base64ToImage, ConvertKind::Base64ToHex]);
        assert_eq!(convert_preview(ConvertKind::Base64ToImage, png, None).as_deref(), Some("PNG 1×1 · 70 B"));
        assert!(convert_copy(ConvertKind::Base64ToImage, png, None).is_none());
        assert_eq!(convert_copy(ConvertKind::Base64ToText, "aGVsbG8=", None).as_deref(), Some("hello"));
        assert_eq!(convert_copy(ConvertKind::RadixHex, "255", None).as_deref(), Some("0xff"));
        assert_eq!(convert_copy(ConvertKind::Base64ToHex, "aGVsbG8=", None).as_deref(), Some("0x68656c6c6f"));
        assert!(convert_copy(ConvertKind::JsonPretty, "plain", None).is_none());
    }

    #[test]
    fn mongo_condition_quotes_the_field_and_pastes_back_as_the_same_typed_value() {
        let id = "66d4f84d0000000000000003";
        assert_eq!(
            mongo_condition("_id", &json!({"$oid": id})),
            format!(r#"{{ "_id": ObjectId('{id}') }}"#)
        );
        assert_eq!(mongo_condition("na\"me", &json!("Ada")), r#"{ "na\"me": "Ada" }"#);
        assert_eq!(mongo_condition("x", &json!(null)), r#"{ "x": null }"#);
        // Every type pastes back into the find bar as the very same BSON.
        let values = [
            json!({"$numberLong": "5"}), json!({"$numberInt": "5"}), json!({"$numberDouble": "5.0"}),
            json!({"$numberDouble": "NaN"}), json!({"$numberDecimal": "5"}),
            json!({"$date": {"$numberLong": "1725148800123"}}),
            json!({"$binary": {"base64": "AAH/", "subType": "00"}}),
            json!({"$regularExpression": {"pattern": "^a", "options": "i"}}),
            json!({"$timestamp": {"t": 1, "i": 2}}),
        ];
        for value in values {
            let condition = mongo_condition("f", &value);
            let parsed = engine_mongo_script::shell_value::parse_document(
                &condition,
                engine_mongo_script::shell_value::NumberTyping::Filter,
            )
            .expect(&condition);
            assert_eq!(
                bson::Bson::Document(parsed).into_canonical_extjson(),
                json!({"f": value}),
                "{condition}"
            );
        }
    }
}
