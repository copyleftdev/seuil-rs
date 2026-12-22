//! `$encodeUrl`, `$encodeUrlComponent`, `$decodeUrl`, `$decodeUrlComponent`.
//!
//! Percent-encoding of UTF-8 as in RFC 3986, with the character sets of
//! JavaScript's `encodeURI` and `encodeURIComponent`, which the JSONata
//! reference implementation calls.

use super::max_args;
use crate::evaluator::value::{FnContext, Value};
use crate::{Error, Result, Span};

/// Left as they are by `encodeURIComponent`, besides letters and digits.
const UNRESERVED_MARKS: &[u8] = b"-_.!~*'()";
/// Also left as they are by `encodeURI`: they structure a URL. `decodeURI`
/// keeps their escapes for the same reason.
const RESERVED: &[u8] = b";/?:@&=+$,#";

fn encode(text: &str, keep_reserved: bool) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        let kept = byte.is_ascii_alphanumeric()
            || UNRESERVED_MARKS.contains(&byte)
            || keep_reserved && RESERVED.contains(&byte);
        if kept {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// `None` when an escape is cut short or not hexadecimal, or when the bytes
/// the escapes stand for are not UTF-8.
fn decode(text: &str, keep_reserved: bool) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'%' {
            decoded.push(bytes[at]);
            at += 1;
            continue;
        }
        let escape = text.get(at + 1..at + 3)?;
        if !escape.bytes().all(|digit| digit.is_ascii_hexdigit()) {
            return None;
        }
        let byte = u8::from_str_radix(escape, 16).ok()?;
        if keep_reserved && RESERVED.contains(&byte) {
            decoded.extend_from_slice(&bytes[at..at + 3]);
        } else {
            decoded.push(byte);
        }
        at += 3;
    }
    String::from_utf8(decoded).ok()
}

fn apply<'a>(
    context: FnContext<'a, '_>,
    args: &[&'a Value<'a>],
    convert: impl Fn(&str) -> Option<String>,
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);
    match args.first() {
        None | Some(Value::Undefined) => Ok(Value::undefined(context.arena)),
        Some(Value::String(text)) => match convert(text) {
            Some(converted) => Ok(Value::string(context.arena, &converted)),
            None => Err(Error::D3140MalformedUrl(
                Span::at(context.char_index),
                context.name.to_string(),
                text.to_string(),
            )),
        },
        Some(_) => Err(Error::T0410ArgumentNotValid(
            Span::at(context.char_index),
            1,
            context.name.to_string(),
        )),
    }
}

pub fn fn_encode_url<'a>(
    context: FnContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    apply(context, args, |text| Some(encode(text, true)))
}

pub fn fn_encode_url_component<'a>(
    context: FnContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    apply(context, args, |text| Some(encode(text, false)))
}

pub fn fn_decode_url<'a>(
    context: FnContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    apply(context, args, |text| decode(text, true))
}

pub fn fn_decode_url_component<'a>(
    context: FnContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    apply(context, args, |text| decode(text, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_like_javascript() {
        assert_eq!(encode("?x=test", false), "%3Fx%3Dtest");
        assert_eq!(encode("?x=test", true), "?x=test");
        assert_eq!(encode("a b/ü", true), "a%20b/%C3%BC");
        assert_eq!(encode("-_.!~*'()", false), "-_.!~*'()");
    }

    #[test]
    fn decodes_and_rejects() {
        assert_eq!(decode("%3Fx%3Dtest", false).as_deref(), Some("?x=test"));
        // A reserved character stays escaped in a whole URL.
        assert_eq!(decode("a%2Fb%20c", true).as_deref(), Some("a%2Fb c"));
        assert_eq!(decode("%C3%BC", true).as_deref(), Some("ü"));
        assert_eq!(decode("%E0%A4%A", false), None);
        assert_eq!(decode("%zz", false), None);
        assert_eq!(decode("%C3", false), None);
        assert_eq!(decode("100%", false), None);
    }

    #[test]
    fn round_trips() {
        for text in ["", "plain", "a b&c=d/e?f#g", "шеллы", "100% 🎉"] {
            assert_eq!(decode(&encode(text, false), false).as_deref(), Some(text));
        }
    }
}
