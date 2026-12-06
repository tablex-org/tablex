//! "View as": the pure conversions of a cell's text for looking at it (a Unix timestamp as a date-time, JSON and XML
//! pretty or compact, Base64, URL encoding, an integer in another radix). Display only: the stored value is never
//! changed, the Value panel and "Copy as converted" show or copy what these return.

use crate::time_zone::Resolved;
use base64::Engine as _;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

/// The unit a Unix timestamp is read in, told by its number of digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpochUnit {
    Seconds,
    Millis,
    Micros,
    Nanos,
}

/// The unit of an integer by magnitude: 9 to 11 digits are seconds (1973 to 5138), 12 to 14 milliseconds, 15 to 17
/// microseconds, 18 and 19 nanoseconds.
pub fn epoch_unit(value: &str) -> Option<(i128, EpochUnit)> {
    let value = value.trim();
    let digits = value.strip_prefix('-').unwrap_or(value);
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let unit = match digits.len() {
        9..=11 => EpochUnit::Seconds,
        12..=14 => EpochUnit::Millis,
        15..=17 => EpochUnit::Micros,
        18..=19 => EpochUnit::Nanos,
        _ => return None,
    };
    Some((value.parse().ok()?, unit))
}

/// The instant of a Unix timestamp, the unit found by magnitude.
pub fn epoch_instant(value: &str) -> Option<(jiff::Timestamp, EpochUnit)> {
    let (number, unit) = epoch_unit(value)?;
    let at = match unit {
        EpochUnit::Seconds => jiff::Timestamp::from_second(i64::try_from(number).ok()?),
        EpochUnit::Millis => jiff::Timestamp::from_millisecond(i64::try_from(number).ok()?),
        EpochUnit::Micros => jiff::Timestamp::from_microsecond(i64::try_from(number).ok()?),
        EpochUnit::Nanos => jiff::Timestamp::from_nanosecond(number),
    }
    .ok()?;
    Some((at, unit))
}

/// A Unix timestamp as a date-time in the zone the grid shows date-times in (`display`, when it is not UTC) and in
/// UTC: one line each, with the zone's name after it.
pub fn unix_timestamp(value: &str, display: Option<&Resolved>) -> Option<Vec<String>> {
    let (at, _) = epoch_instant(value)?;
    let utc = crate::time_zone::TimeFormat { target: crate::time_zone::Zone::Utc, pattern: crate::time_zone::Pattern::Iso, ..Default::default() }.resolve().ok()?;
    let mut lines = Vec::new();
    if let Some(display) = display {
        if let Some(zone) = display.shown_in().filter(|zone| *zone != "UTC") {
            lines.push(format!("{} ({zone})", display.show_instant(at)));
        }
    }
    lines.push(format!("{} (UTC)", utc.show_instant(at)));
    Some(lines)
}

/// `{` or `[` JSON text that parses, whatever its whitespace.
fn is_json_container(value: &str) -> bool {
    let trimmed = value.trim();
    (trimmed.starts_with('{') || trimmed.starts_with('['))
        && serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_ok()
}

pub fn json_pretty(value: &str) -> Option<String> {
    is_json_container(value).then(|| crate::json_text::pretty(value.trim()))?
}

/// The JSON text with the whitespace between tokens removed; strings and numbers are copied byte for byte.
pub fn json_compact(value: &str) -> Option<String> {
    if !is_json_container(value) {
        return None;
    }
    let mut out = String::with_capacity(value.len());
    let (mut in_string, mut escaped) = (false, false);
    for character in value.trim().chars() {
        if in_string {
            out.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
        } else if character == '"' {
            in_string = true;
            out.push(character);
        } else if !character.is_whitespace() {
            out.push(character);
        }
    }
    Some(out)
}

#[derive(Debug, PartialEq, Eq)]
enum XmlToken<'a> {
    Open(&'a str),
    Close(&'a str),
    /// A self-closing tag, a comment, a processing instruction, a CDATA section or a doctype.
    Standalone(&'a str),
    Text(&'a str),
}

/// The end (exclusive) of the markup starting at `from` (a `<`).
fn xml_markup_end(text: &str, from: usize) -> Option<usize> {
    let rest = &text[from..];
    for (start, end) in [("<!--", "-->"), ("<![CDATA[", "]]>"), ("<?", "?>")] {
        if let Some(inside) = rest.strip_prefix(start) {
            return inside.find(end).map(|at| from + start.len() + at + end.len());
        }
    }
    let (mut quote, mut brackets) = (None::<char>, 0usize);
    let doctype = rest.starts_with("<!");
    for (at, character) in rest.char_indices().skip(1) {
        match (quote, character) {
            (Some(open), character) if character == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(character),
            (None, '[') if doctype => brackets += 1,
            (None, ']') if doctype => brackets = brackets.saturating_sub(1),
            (None, '>') if brackets == 0 => return Some(from + at + 1),
            _ => {}
        }
    }
    None
}

fn xml_tokens(text: &str) -> Option<Vec<XmlToken<'_>>> {
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < text.len() {
        if text[at..].starts_with('<') {
            let end = xml_markup_end(text, at)?;
            let markup = &text[at..end];
            tokens.push(if markup.starts_with("</") {
                XmlToken::Close(markup)
            } else if markup.starts_with("<!") || markup.starts_with("<?") || markup.ends_with("/>") {
                XmlToken::Standalone(markup)
            } else {
                XmlToken::Open(markup)
            });
            at = end;
        } else {
            let end = text[at..].find('<').map_or(text.len(), |next| at + next);
            tokens.push(XmlToken::Text(&text[at..end]));
            at = end;
        }
    }
    Some(tokens)
}

fn is_xml(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with('<')
        && roxmltree::Document::parse_with_options(
            trimmed,
            roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() },
        )
        .is_ok()
}

/// The tokens without the text that is only whitespace, except inside an element that has nothing else (`<t> </t>`).
fn without_blank(tokens: Vec<XmlToken<'_>>) -> Vec<XmlToken<'_>> {
    let keep: Vec<bool> = (0..tokens.len())
        .map(|index| match &tokens[index] {
            XmlToken::Text(text) if text.trim().is_empty() => {
                matches!(index.checked_sub(1).map(|before| &tokens[before]), Some(XmlToken::Open(_)))
                    && matches!(tokens.get(index + 1), Some(XmlToken::Close(_)))
            }
            _ => true,
        })
        .collect();
    tokens.into_iter().zip(keep).filter_map(|(token, keep)| keep.then_some(token)).collect()
}

/// The XML text without the whitespace between its tags (a text that is only whitespace inside an element is kept).
pub fn xml_compact(value: &str) -> Option<String> {
    if !is_xml(value) {
        return None;
    }
    let mut out = String::with_capacity(value.len());
    for token in without_blank(xml_tokens(value.trim())?) {
        let (XmlToken::Text(text) | XmlToken::Open(text) | XmlToken::Close(text) | XmlToken::Standalone(text)) = token;
        out.push_str(text);
    }
    Some(out)
}

/// The XML text indented by two spaces, one tag per line; an element with only text stays on one line.
pub fn xml_pretty(value: &str) -> Option<String> {
    if !is_xml(value) {
        return None;
    }
    let tokens = without_blank(xml_tokens(value.trim())?);
    let mut out = String::with_capacity(value.len() * 2);
    let mut depth = 0usize;
    let mut index = 0;
    let mut line = |depth: usize, parts: &[&str]| {
        out.push_str(&"  ".repeat(depth));
        parts.iter().for_each(|part| out.push_str(part));
        out.push('\n');
    };
    while index < tokens.len() {
        match &tokens[index] {
            XmlToken::Open(open) => match (tokens.get(index + 1), tokens.get(index + 2)) {
                (Some(XmlToken::Text(text)), Some(XmlToken::Close(close))) => {
                    line(depth, &[open, if text.trim().is_empty() { text } else { text.trim() }, close]);
                    index += 2;
                }
                (Some(XmlToken::Close(close)), _) => {
                    line(depth, &[open, close]);
                    index += 1;
                }
                _ => {
                    line(depth, &[open]);
                    depth += 1;
                }
            },
            XmlToken::Close(close) => {
                depth = depth.saturating_sub(1);
                line(depth, &[close]);
            }
            XmlToken::Standalone(tag) => line(depth, &[tag]),
            XmlToken::Text(text) => line(depth, &[text.trim()]),
        }
        index += 1;
    }
    out.truncate(out.trim_end().len());
    Some(out)
}

/// Everything but the unreserved characters is percent-encoded (the form a query string value takes).
const URL_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

/// `%XX` escapes (and `+`, a space in a query string) decoded; `None` for a text with no `%` or one that is not UTF-8
/// once decoded.
pub fn url_decode(value: &str) -> Option<String> {
    if !value.contains('%') {
        return None;
    }
    let spaced = value.replace('+', " ");
    percent_decode_str(&spaced).decode_utf8().ok().map(std::borrow::Cow::into_owned)
}

/// The text with everything but letters, digits and `-._~` percent-encoded; `None` for a text that does not look like
/// part of a URL (one with none of `/ ? & = # :`: a sentence, a name) or that has nothing to encode (a space, a
/// non-ASCII character, `& ? #`).
pub fn url_encode(value: &str) -> Option<String> {
    let needs_encoding = value.contains(|character: char| character.is_whitespace() || !character.is_ascii() || "&?#".contains(character));
    if !needs_encoding || !value.contains(['/', '?', '&', '=', '#', ':']) {
        return None;
    }
    let encoded = utf8_percent_encode(value, URL_COMPONENT).to_string();
    (encoded != value).then_some(encoded)
}

/// The base of an integer shown in another radix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Radix {
    Dec,
    Hex,
    Bin,
    Oct,
}

/// An integer written in decimal or with a `0x`, `0b` or `0o` prefix.
fn parse_integer(value: &str) -> Option<i128> {
    let value = value.trim();
    let (negative, digits) = match value.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let lower = digits.to_ascii_lowercase();
    let magnitude = if let Some(hex) = lower.strip_prefix("0x") {
        i128::from_str_radix(hex, 16).ok()?
    } else if let Some(bin) = lower.strip_prefix("0b") {
        i128::from_str_radix(bin, 2).ok()?
    } else if let Some(oct) = lower.strip_prefix("0o") {
        i128::from_str_radix(oct, 8).ok()?
    } else if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        digits.parse().ok()?
    } else {
        return None;
    };
    Some(if negative { -magnitude } else { magnitude })
}

/// An integer in `radix` (`255` as `0xff`, `0b11111111`, `0o377`); `None` for text that is not an integer.
pub fn radix(value: &str, radix: Radix) -> Option<String> {
    let number = parse_integer(value)?;
    let sign = if number < 0 { "-" } else { "" };
    let magnitude = number.unsigned_abs();
    Some(match radix {
        Radix::Dec => format!("{sign}{magnitude}"),
        Radix::Hex => format!("{sign}0x{magnitude:x}"),
        Radix::Bin => format!("{sign}0b{magnitude:b}"),
        Radix::Oct => format!("{sign}0o{magnitude:o}"),
    })
}

/// The bytes of standard Base64 text (padded, multiple of four, no other characters).
pub fn decode_base64(value: &str) -> Option<Vec<u8>> {
    let value = value.trim();
    let unpadded = value.trim_end_matches('=');
    // Digits alone are a number, and a shorter text is more likely a word than Base64.
    if value.len() < 8
        || value.bytes().all(|byte| byte.is_ascii_digit())
        || !value.len().is_multiple_of(4)
        || value.len() - unpadded.len() > 2
        || !unpadded.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')
    {
        return None;
    }
    base64::engine::general_purpose::STANDARD.decode(value).ok()
}

/// The bytes of Base64 text that are an image (PNG, JPEG, GIF, WebP, BMP) within the preview cap. The kind is read
/// from the first bytes before the rest is decoded.
pub fn base64_image(value: &str) -> Option<(Vec<u8>, crate::binary_value::ImageKind)> {
    let value = value.trim();
    // 16 characters are 12 bytes: enough for every magic number.
    let head = decode_base64(value.get(..16)?)?;
    crate::binary_value::detect_image(&head)?;
    if value.len() / 4 * 3 > crate::binary_value::PREVIEW_CAP_BYTES {
        return None;
    }
    let bytes = decode_base64(value)?;
    let kind = crate::binary_value::detect_image(&bytes)?;
    Some((bytes, kind))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time_zone::{Pattern, TimeFormat, Zone};

    fn bangkok() -> Resolved {
        TimeFormat { target: Zone::Named("+07:00".into()), pattern: Pattern::Iso, ..TimeFormat::default() }.resolve().unwrap()
    }

    #[test]
    fn a_unix_timestamp_is_read_in_the_unit_its_magnitude_says() {
        for (value, unit) in [
            ("1752033379", EpochUnit::Seconds),
            ("1752033379687", EpochUnit::Millis),
            ("1752033379687123", EpochUnit::Micros),
            ("1752033379687123456", EpochUnit::Nanos),
            ("-1752033379", EpochUnit::Seconds),
        ] {
            assert_eq!(epoch_unit(value).map(|(_, unit)| unit), Some(unit), "{value}");
        }
        for value in ["42", "12345678", "17520x33379", "", "1.5", "99999999999999999999"] {
            assert!(epoch_unit(value).is_none(), "{value}");
        }
    }

    #[test]
    fn a_unix_timestamp_shows_the_display_zone_and_utc() {
        assert_eq!(
            unix_timestamp("1752033379687", Some(&bangkok())).unwrap(),
            vec!["2025-07-09T10:56:19.687+07:00 (+07:00)", "2025-07-09T03:56:19.687Z (UTC)"]
        );
        assert_eq!(unix_timestamp("1752033379", None).unwrap(), vec!["2025-07-09T03:56:19Z (UTC)"]);
        assert_eq!(unix_timestamp("1752033379687123", None).unwrap(), vec!["2025-07-09T03:56:19.687123Z (UTC)"]);
        assert_eq!(unix_timestamp("1752033379687123456", None).unwrap(), vec!["2025-07-09T03:56:19.687123456Z (UTC)"]);
        // UTC as the display zone says it once.
        let utc = TimeFormat { target: Zone::Utc, pattern: Pattern::Iso, ..TimeFormat::default() }.resolve().unwrap();
        assert_eq!(unix_timestamp("1752033379", Some(&utc)).unwrap().len(), 1);
        assert!(unix_timestamp("hello", None).is_none());
    }

    #[test]
    fn json_is_pretty_or_compact_and_numbers_stay_as_written() {
        let compact = r#"{"a":1.10,"b":[1,2,{"c":"x y \" z"}],"big":12345678901234567890}"#;
        let pretty = json_pretty(compact).unwrap();
        assert!(pretty.contains("1.10") && pretty.contains("12345678901234567890") && pretty.lines().count() > 5);
        assert_eq!(json_compact(&pretty).as_deref(), Some(compact));
        assert_eq!(json_compact("  [ 1 , 2 ]  ").as_deref(), Some("[1,2]"));
        // Not JSON, or a bare scalar: nothing to offer.
        for value in ["{broken", "plain", "42", "\"text\"", ""] {
            assert!(json_pretty(value).is_none() && json_compact(value).is_none(), "{value}");
        }
    }

    #[test]
    fn xml_is_pretty_or_compact() {
        let source = "<?xml version=\"1.0\"?>\n<root a=\"1>2\">\n\n  <item id=\"1\">one</item><item/>\n<!-- note -->\n<group><empty></empty><t> </t></group></root>";
        let pretty = xml_pretty(source).unwrap();
        assert_eq!(
            pretty,
            "<?xml version=\"1.0\"?>\n<root a=\"1>2\">\n  <item id=\"1\">one</item>\n  <item/>\n  <!-- note -->\n  <group>\n    <empty></empty>\n    <t> </t>\n  </group>\n</root>"
        );
        let compact = xml_compact(source).unwrap();
        assert_eq!(
            compact,
            "<?xml version=\"1.0\"?><root a=\"1>2\"><item id=\"1\">one</item><item/><!-- note --><group><empty></empty><t> </t></group></root>"
        );
        // Pretty and compact are the same document.
        assert_eq!(xml_compact(&pretty).unwrap(), compact);
        for value in ["<a><b></a>", "text", "<a>", ""] {
            assert!(xml_pretty(value).is_none() && xml_compact(value).is_none(), "{value}");
        }
    }

    #[test]
    fn url_text_is_decoded_and_encoded() {
        assert_eq!(url_decode("a%20b%2Fc+d").as_deref(), Some("a b/c d"));
        assert_eq!(url_decode("%E2%9C%93").as_deref(), Some("✓"));
        assert!(url_decode("plain").is_none());
        assert!(url_decode("%FF").is_none());
        assert_eq!(url_encode("a b/c?d=é").as_deref(), Some("a%20b%2Fc%3Fd%3D%C3%A9"));
        assert!(url_encode("safe-text_1.~").is_none());
        // A sentence or a name is not part of a URL.
        assert!(url_encode("hello world").is_none() && url_encode("東京 café").is_none());
    }

    #[test]
    fn integers_are_written_in_every_radix() {
        assert_eq!(radix("255", Radix::Hex).as_deref(), Some("0xff"));
        assert_eq!(radix("255", Radix::Bin).as_deref(), Some("0b11111111"));
        assert_eq!(radix("255", Radix::Oct).as_deref(), Some("0o377"));
        assert_eq!(radix("0xFF", Radix::Dec).as_deref(), Some("255"));
        assert_eq!(radix("-16", Radix::Hex).as_deref(), Some("-0x10"));
        assert_eq!(radix("0b101", Radix::Oct).as_deref(), Some("0o5"));
        assert_eq!(radix("170141183460469231731687303715884105727", Radix::Hex).as_deref(), Some("0x7fffffffffffffffffffffffffffffff"));
        for value in ["1.5", "abc", "0x", "", "-", "12 3"] {
            assert!(radix(value, Radix::Dec).is_none(), "{value}");
        }
    }

    #[test]
    fn base64_is_text_or_an_image() {
        assert_eq!(decode_base64("aGVsbG8gd29ybGQ=").as_deref(), Some(&b"hello world"[..]));
        assert!(decode_base64("hello").is_none() && decode_base64("aGk").is_none() && decode_base64("a===").is_none());
        // A 1x1 PNG.
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
        let (bytes, kind) = base64_image(png).unwrap();
        assert_eq!(kind, crate::binary_value::ImageKind::Png);
        assert_eq!(crate::binary_value::image_dimensions(&bytes, kind), Some((1, 1)));
        assert!(base64_image("aGVsbG8gd29ybGQ=").is_none());
        assert!(base64_image("short").is_none());
    }
}
