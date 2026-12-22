//! Number formatting and parsing: `$formatBase`, `$formatNumber`,
//! `$formatInteger` and `$parseInteger`.
//!
//! `$formatNumber` follows the picture-string rules of XPath F&O 3.1 §4.7
//! and `$formatInteger`/`$parseInteger` those of §4.6.1, both as the JSONata
//! reference implementation applies them, including where it departs from
//! the specification. Text is handled as `char`s; index arithmetic mirrors
//! the reference so that the same pictures give the same strings.

use super::max_args;
use crate::evaluator::value::{FnContext, Value};
use crate::{Error, Result, Span};

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// The first argument, or undefined when there is none.
fn first<'a>(context: &FnContext<'a, '_>, args: &[&'a Value<'a>]) -> &'a Value<'a> {
    args.first()
        .copied()
        .unwrap_or_else(|| Value::undefined(context.arena))
}

fn bad_argument(context: &FnContext<'_, '_>, index: usize) -> Error {
    Error::T0410ArgumentNotValid(
        Span::at(context.char_index),
        index,
        context.name.to_string(),
    )
}

/// `x * 10^places`, shifted through the decimal representation so that no
/// binary rounding error is added.
fn shift_decimal(x: f64, places: i32) -> f64 {
    format!("{x}e{places}").parse().unwrap_or(x)
}

/// Round to `precision` decimal places, halves to the even neighbour.
fn round_half_even(x: f64, precision: i32) -> f64 {
    let shifted = shift_decimal(x, precision);
    let floor = shifted.floor();
    let mut rounded = if shifted - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    };
    if (rounded - shifted).abs() == 0.5 && (rounded % 2.0).abs() == 1.0 {
        rounded -= 1.0;
    }
    shift_decimal(rounded, -precision)
}

// ---------------------------------------------------------------------------
// $formatBase(number [, radix])
// ---------------------------------------------------------------------------

const RADIX_MIN: f64 = 2.0;
const RADIX_MAX: f64 = 36.0;

pub fn fn_format_base<'a>(
    context: FnContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 2);
    let number = first(&context, args);
    if number.is_undefined() {
        return Ok(number);
    }
    if !number.is_number() {
        return Err(bad_argument(&context, 1));
    }
    let radix = match args.get(1) {
        None => 10.0,
        Some(radix) if radix.is_undefined() => 10.0,
        Some(radix) if radix.is_number() => round_half_even(radix.as_f64(), 0),
        Some(_) => return Err(bad_argument(&context, 2)),
    };
    if !(RADIX_MIN..=RADIX_MAX).contains(&radix) {
        return Err(Error::D3100RadixOutOfRange(
            Span::at(context.char_index),
            radix.to_string(),
        ));
    }
    let radix = radix as u128;

    let value = round_half_even(number.as_f64(), 0);
    // An f64 above u128::MAX saturates in the cast; its digits past the 39th
    // were not significant anyway.
    let mut magnitude = value.abs() as u128;
    let mut digits: Vec<char> = Vec::new();
    loop {
        let digit = (magnitude % radix) as u32;
        digits.push(char::from_digit(digit, radix as u32).unwrap_or('0'));
        magnitude /= radix;
        if magnitude == 0 {
            break;
        }
    }
    if value < 0.0 {
        digits.push('-');
    }
    let text: String = digits.iter().rev().collect();
    Ok(Value::string(context.arena, &text))
}

// ---------------------------------------------------------------------------
// $formatNumber(number, picture [, options])
// ---------------------------------------------------------------------------

/// First index at or after `from` where `needle` occurs.
fn find(haystack: &[char], needle: &[char], from: usize) -> Option<usize> {
    let last = haystack.len().checked_sub(needle.len())?;
    (from..=last).find(|&at| haystack[at..].starts_with(needle))
}

fn rfind(haystack: &[char], needle: &[char]) -> Option<usize> {
    let last = haystack.len().checked_sub(needle.len())?;
    (0..=last)
        .rev()
        .find(|&at| haystack[at..].starts_with(needle))
}

fn contains(haystack: &[char], needle: &[char]) -> bool {
    find(haystack, needle, 0).is_some()
}

/// The characters from `start` up to `end`, both clamped to the text, in
/// whichever order they come.
fn substring(text: &[char], start: usize, end: usize) -> &[char] {
    let start = start.min(text.len());
    let end = end.min(text.len());
    &text[start.min(end)..start.max(end)]
}

/// Insert `separator` before the character at `at`. A negative `at` counts
/// back from the end of the text.
fn insert_at(text: &mut Vec<char>, at: isize, separator: &[char]) {
    let length = text.len() as isize;
    let at = if at < 0 {
        (length + at).max(0)
    } else {
        at.min(length)
    } as usize;
    text.splice(at..at, separator.iter().copied());
}

/// The characters that have a meaning in a picture string.
struct Symbols {
    decimal_separator: Vec<char>,
    grouping_separator: Vec<char>,
    exponent_separator: Vec<char>,
    minus_sign: Vec<char>,
    percent: Vec<char>,
    per_mille: Vec<char>,
    zero_digit: Vec<char>,
    digit: Vec<char>,
    pattern_separator: Vec<char>,
    /// The ten digits that start at `zero_digit`.
    digit_family: Vec<char>,
}

impl Symbols {
    fn new(options: Option<&Value<'_>>) -> Self {
        let symbol = |name: &str, default: &str| -> Vec<char> {
            match options.and_then(|options| options.get_entry(name)) {
                Some(Value::String(text)) => text.chars().collect(),
                _ => default.chars().collect(),
            }
        };
        let zero_digit = symbol("zero-digit", "0");
        let zero_code = zero_digit
            .first()
            .map_or(u32::from('0'), |&zero| zero.into());
        let digit_family = (zero_code..zero_code + 10)
            .filter_map(char::from_u32)
            .collect();
        Self {
            decimal_separator: symbol("decimal-separator", "."),
            grouping_separator: symbol("grouping-separator", ","),
            exponent_separator: symbol("exponent-separator", "e"),
            minus_sign: symbol("minus-sign", "-"),
            percent: symbol("percent", "%"),
            per_mille: symbol("per-mille", "\u{2030}"),
            digit: symbol("digit", "#"),
            pattern_separator: symbol("pattern-separator", ";"),
            zero_digit,
            digit_family,
        }
    }

    fn is_family_digit(&self, ch: char) -> bool {
        self.digit_family.contains(&ch)
    }

    fn is_any_digit(&self, ch: char) -> bool {
        self.is_family_digit(ch) || self.digit == [ch]
    }

    fn is_active(&self, ch: char) -> bool {
        self.is_any_digit(ch)
            || self.decimal_separator == [ch]
            || self.exponent_separator == [ch]
            || self.grouping_separator == [ch]
            || self.pattern_separator == [ch]
    }
}

/// One sub-picture, cut into its parts.
struct Parts {
    prefix: Vec<char>,
    suffix: Vec<char>,
    active: Vec<char>,
    mantissa: Vec<char>,
    exponent: Option<Vec<char>>,
    integer: Vec<char>,
    fractional: Vec<char>,
    subpicture: Vec<char>,
}

fn split_parts(symbols: &Symbols, subpicture: &[char]) -> Parts {
    let significant = |&ch: &char| symbols.is_active(ch) && symbols.exponent_separator != [ch];
    // With no significant character at all, everything is prefix; validation
    // then rejects the empty mantissa.
    let prefix_length = subpicture
        .iter()
        .position(significant)
        .unwrap_or(subpicture.len());
    let suffix_start = subpicture
        .iter()
        .rposition(significant)
        .map_or(subpicture.len(), |at| at + 1);
    let prefix = &subpicture[..prefix_length];
    let suffix = &subpicture[suffix_start..];
    let active = &subpicture[prefix_length..suffix_start];

    // The reference looks for the exponent in the whole sub-picture and then
    // cuts the active part at that index. Kept as it is.
    let (mantissa, exponent) = match find(subpicture, &symbols.exponent_separator, prefix_length) {
        Some(at) if at <= suffix_start => (
            substring(active, 0, at),
            Some(substring(active, at + 1, active.len()).to_vec()),
        ),
        _ => (active, None),
    };
    // Without a decimal separator the reference takes the suffix as the
    // fractional part. Kept as it is.
    let (integer, fractional) = match find(mantissa, &symbols.decimal_separator, 0) {
        Some(at) => (&mantissa[..at], substring(mantissa, at + 1, mantissa.len())),
        None => (mantissa, suffix),
    };
    Parts {
        prefix: prefix.to_vec(),
        suffix: suffix.to_vec(),
        active: active.to_vec(),
        mantissa: mantissa.to_vec(),
        exponent,
        integer: integer.to_vec(),
        fractional: fractional.to_vec(),
        subpicture: subpicture.to_vec(),
    }
}

/// Check a sub-picture against F&O §4.7.3. When several rules are broken the
/// last one is reported, as in the reference.
fn validate(symbols: &Symbols, parts: &Parts) -> std::result::Result<(), &'static str> {
    let picture = &parts.subpicture[..];
    let mut error = None;

    let decimal_at = find(picture, &symbols.decimal_separator, 0);
    if decimal_at != rfind(picture, &symbols.decimal_separator) {
        error = Some("D3081");
    }
    if find(picture, &symbols.percent, 0) != rfind(picture, &symbols.percent) {
        error = Some("D3082");
    }
    if find(picture, &symbols.per_mille, 0) != rfind(picture, &symbols.per_mille) {
        error = Some("D3083");
    }
    let has_percent = contains(picture, &symbols.percent);
    let has_per_mille = contains(picture, &symbols.per_mille);
    if has_percent && has_per_mille {
        error = Some("D3084");
    }
    if !parts.mantissa.iter().any(|&ch| symbols.is_any_digit(ch)) {
        error = Some("D3085");
    }
    if parts.active.iter().any(|&ch| !symbols.is_active(ch)) {
        error = Some("D3086");
    }
    let is_grouping = |at: Option<usize>| {
        at.and_then(|at| picture.get(at))
            .is_some_and(|&ch| symbols.grouping_separator == [ch])
    };
    match decimal_at {
        Some(at) => {
            if is_grouping(at.checked_sub(1)) || is_grouping(Some(at + 1)) {
                error = Some("D3087");
            }
        }
        None => {
            if parts
                .integer
                .last()
                .is_some_and(|&ch| symbols.grouping_separator == [ch])
            {
                error = Some("D3088");
            }
        }
    }
    let doubled = [
        &symbols.grouping_separator[..],
        &symbols.grouping_separator[..],
    ]
    .concat();
    if contains(picture, &doubled) {
        error = Some("D3089");
    }
    if let Some(at) = find(&parts.integer, &symbols.digit, 0) {
        if parts.integer[..at]
            .iter()
            .any(|&ch| symbols.is_family_digit(ch))
        {
            error = Some("D3090");
        }
    }
    if let Some(at) = rfind(&parts.fractional, &symbols.digit) {
        if parts.fractional[at..]
            .iter()
            .any(|&ch| symbols.is_family_digit(ch))
        {
            error = Some("D3091");
        }
    }
    if let Some(exponent) = &parts.exponent {
        if !exponent.is_empty() && (has_percent || has_per_mille) {
            error = Some("D3092");
        }
        if exponent.is_empty() || exponent.iter().any(|&ch| !symbols.is_family_digit(ch)) {
            error = Some("D3093");
        }
    }
    error.map_or(Ok(()), Err)
}

/// What a sub-picture asks for, F&O §4.7.4.
#[derive(Clone)]
struct Layout {
    integer_grouping: Vec<usize>,
    /// The interval when grouping separators come at regular intervals,
    /// otherwise 0.
    regular_grouping: usize,
    minimum_integer_size: usize,
    scaling_factor: usize,
    prefix: Vec<char>,
    fractional_grouping: Vec<usize>,
    minimum_fractional_size: usize,
    maximum_fractional_size: usize,
    minimum_exponent_size: usize,
    suffix: Vec<char>,
    picture: Vec<char>,
}

fn gcd(a: usize, b: usize) -> usize {
    let (mut a, mut b) = (a, b);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// The common interval of `positions`, or 0 when they are not regular.
fn regular_interval(positions: &[usize]) -> usize {
    let Some(factor) = positions.iter().copied().reduce(gcd) else {
        return 0;
    };
    let regular = (1..=positions.len()).all(|index| positions.contains(&(index * factor)));
    if regular {
        factor
    } else {
        0
    }
}

fn analyse(symbols: &Symbols, parts: &Parts) -> Layout {
    let count = |text: &[char], test: &dyn Fn(char) -> bool| -> usize {
        text.iter().filter(|&&ch| test(ch)).count()
    };
    let any_digit = |ch: char| symbols.is_any_digit(ch);
    let family_digit = |ch: char| symbols.is_family_digit(ch);

    let grouping_positions = |part: &[char], to_left: bool| -> Vec<usize> {
        let mut positions = Vec::new();
        let mut next = find(part, &symbols.grouping_separator, 0);
        while let Some(at) = next {
            let side = if to_left {
                substring(part, 0, at)
            } else {
                substring(part, at, part.len())
            };
            positions.push(count(side, &any_digit));
            // The reference continues its search in the integer part, whichever
            // part it is measuring. Kept as it is. `at` grows, so this ends.
            next = find(&parts.integer, &symbols.grouping_separator, at + 1);
        }
        positions
    };

    let integer_grouping = grouping_positions(&parts.integer, false);
    let regular_grouping = regular_interval(&integer_grouping);
    let fractional_grouping = grouping_positions(&parts.fractional, true);

    let mut minimum_integer_size = count(&parts.integer, &family_digit);
    let scaling_factor = minimum_integer_size;
    let mut minimum_fractional_size = count(&parts.fractional, &family_digit);
    let mut maximum_fractional_size = count(&parts.fractional, &any_digit);

    let exponent_present = parts.exponent.is_some();
    if minimum_integer_size == 0 && maximum_fractional_size == 0 {
        if exponent_present {
            minimum_fractional_size = 1;
            maximum_fractional_size = 1;
        } else {
            minimum_integer_size = 1;
        }
    }
    if exponent_present && minimum_integer_size == 0 && contains(&parts.integer, &symbols.digit) {
        minimum_integer_size = 1;
    }
    if minimum_integer_size == 0 && minimum_fractional_size == 0 {
        minimum_fractional_size = 1;
    }
    let minimum_exponent_size = parts
        .exponent
        .as_ref()
        .map_or(0, |exponent| count(exponent, &family_digit));

    Layout {
        integer_grouping,
        regular_grouping,
        minimum_integer_size,
        scaling_factor,
        prefix: parts.prefix.clone(),
        fractional_grouping,
        minimum_fractional_size,
        maximum_fractional_size,
        minimum_exponent_size,
        suffix: parts.suffix.clone(),
        picture: parts.subpicture.clone(),
    }
}

/// Twice the span of decimal exponents an `f64` can take, subnormals
/// included: more steps of scaling by ten than any finite number needs.
const SCALING_STEPS_MAX: u32 = 2 * (f64::MAX_10_EXP - f64::MIN_10_EXP) as u32;

fn format_number(symbols: &Symbols, value: f64, picture: &[char]) -> Result<String> {
    let subpictures: Vec<&[char]> = if symbols.pattern_separator.is_empty() {
        vec![picture]
    } else {
        let mut pieces = Vec::new();
        let mut start = 0;
        while let Some(at) = find(picture, &symbols.pattern_separator, start) {
            pieces.push(&picture[start..at]);
            start = at + symbols.pattern_separator.len();
        }
        pieces.push(&picture[start..]);
        pieces
    };
    if subpictures.len() > 2 {
        return Err(Error::PictureStringInvalid { code: "D3080" });
    }

    let mut layouts = Vec::with_capacity(2);
    for subpicture in &subpictures {
        let parts = split_parts(symbols, subpicture);
        validate(symbols, &parts).map_err(|code| Error::PictureStringInvalid { code })?;
        layouts.push(analyse(symbols, &parts));
    }
    if layouts.len() == 1 {
        let mut negative = layouts[0].clone();
        negative.prefix = [&symbols.minus_sign[..], &negative.prefix[..]].concat();
        layouts.push(negative);
    }
    let layout = if value >= 0.0 {
        &layouts[0]
    } else {
        &layouts[1]
    };

    let adjusted = if contains(&layout.picture, &symbols.percent) {
        value * 100.0
    } else if contains(&layout.picture, &symbols.per_mille) {
        value * 1000.0
    } else {
        value
    };

    let mut mantissa = adjusted;
    let mut exponent: Option<i32> = None;
    if layout.minimum_exponent_size != 0 {
        // Scaled by magnitude, so that a negative number or zero ends too.
        let maximum = 10f64.powi(layout.scaling_factor as i32);
        let minimum = 10f64.powi(layout.scaling_factor as i32 - 1);
        let mut power = 0;
        let mut steps = 0;
        while mantissa != 0.0 && mantissa.abs() < minimum && steps < SCALING_STEPS_MAX {
            mantissa *= 10.0;
            power -= 1;
            steps += 1;
        }
        while mantissa.abs() > maximum && steps < SCALING_STEPS_MAX {
            mantissa /= 10.0;
            power += 1;
            steps += 1;
        }
        exponent = Some(power);
    }

    let to_family = |text: String| -> Vec<char> {
        text.chars()
            .map(|ch| match ch.to_digit(10) {
                Some(digit) => symbols
                    .digit_family
                    .get(digit as usize)
                    .copied()
                    .unwrap_or(ch),
                None => ch,
            })
            .collect()
    };
    let zero = &symbols.zero_digit[..];
    let separator = &symbols.decimal_separator[..];

    let places = layout.maximum_fractional_size;
    let rounded = round_half_even(mantissa, places as i32);
    let fixed = format!("{:.*}", places, rounded.abs());
    let (whole, fraction) = fixed.split_once('.').unwrap_or((&fixed, ""));
    let mut whole = to_family(whole.to_string());
    let mut fraction = to_family(fraction.to_string());
    while !zero.is_empty() && whole.starts_with(zero) {
        whole.drain(..zero.len());
    }
    while !zero.is_empty() && fraction.ends_with(zero) {
        fraction.truncate(fraction.len() - zero.len());
    }
    while whole.len() < layout.minimum_integer_size {
        whole.splice(0..0, zero.iter().copied());
        if zero.is_empty() {
            break;
        }
    }
    while fraction.len() < layout.minimum_fractional_size {
        fraction.extend_from_slice(zero);
        if zero.is_empty() {
            break;
        }
    }

    let mut text = whole;
    let mut decimal_at = text.len() as isize;
    text.extend_from_slice(separator);
    text.extend_from_slice(&fraction);

    if layout.regular_grouping > 0 {
        let interval = layout.regular_grouping as isize;
        let groups = (decimal_at - 1).div_euclid(interval);
        for group in 1..=groups {
            insert_at(
                &mut text,
                decimal_at - group * interval,
                &symbols.grouping_separator,
            );
        }
    } else {
        for &position in &layout.integer_grouping {
            insert_at(
                &mut text,
                decimal_at - position as isize,
                &symbols.grouping_separator,
            );
            decimal_at += 1;
        }
    }
    let decimal_at = find(&text, separator, 0).unwrap_or(text.len());
    for &position in &layout.fractional_grouping {
        insert_at(
            &mut text,
            (position + decimal_at + 1) as isize,
            &symbols.grouping_separator,
        );
    }
    let decimal_at = find(&text, separator, 0).unwrap_or(text.len());
    let ends_with_separator = decimal_at + separator.len() == text.len();
    if !contains(&layout.picture, separator) || ends_with_separator {
        text.truncate(text.len().saturating_sub(separator.len()));
    }

    if let Some(power) = exponent {
        let mut digits = to_family(power.unsigned_abs().to_string());
        while digits.len() < layout.minimum_exponent_size && !zero.is_empty() {
            digits.splice(0..0, zero.iter().copied());
        }
        text.extend_from_slice(&symbols.exponent_separator);
        if power < 0 {
            text.extend_from_slice(&symbols.minus_sign);
        }
        text.extend_from_slice(&digits);
    }

    Ok(layout
        .prefix
        .iter()
        .chain(&text)
        .chain(&layout.suffix)
        .collect())
}

pub fn fn_format_number<'a>(
    context: FnContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 3);
    let number = first(&context, args);
    if number.is_undefined() {
        return Ok(number);
    }
    if !number.is_number() {
        return Err(bad_argument(&context, 1));
    }
    let picture: Vec<char> = match args.get(1) {
        Some(Value::String(picture)) => picture.chars().collect(),
        _ => return Err(bad_argument(&context, 2)),
    };
    let options = match args.get(2) {
        None => None,
        Some(options) if options.is_undefined() => None,
        Some(options) if options.is_object() => Some(*options),
        Some(_) => return Err(bad_argument(&context, 3)),
    };
    let symbols = Symbols::new(options);
    let text = format_number(&symbols, number.as_f64(), &picture)?;
    Ok(Value::string(context.arena, &text))
}

// ---------------------------------------------------------------------------
// Integer pictures, shared by $formatInteger and $parseInteger
// ---------------------------------------------------------------------------

/// The code point of zero in each Unicode decimal-digit range of the Basic
/// Multilingual Plane. The nine digits follow it.
const DECIMAL_ZEROS: [u32; 37] = [
    0x30, 0x0660, 0x06F0, 0x07C0, 0x0966, 0x09E6, 0x0A66, 0x0AE6, 0x0B66, 0x0BE6, 0x0C66, 0x0CE6,
    0x0D66, 0x0DE6, 0x0E50, 0x0ED0, 0x0F20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80,
    0x1A90, 0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0,
    0xFF10,
];

#[derive(Clone, Copy, PartialEq)]
enum LetterCase {
    Lower,
    Upper,
    Title,
}

struct Separator {
    /// Digits to the right of the separator.
    position: usize,
    character: char,
}

enum Grouping {
    /// The same character every `interval` digits.
    Regular { interval: usize, character: char },
    /// Separators as written, rightmost first.
    Irregular(Vec<Separator>),
}

enum Primary {
    Letters,
    Roman,
    Words,
    Decimal {
        zero_code: u32,
        mandatory_digits: usize,
        grouping: Grouping,
    },
}

struct IntegerFormat {
    primary: Primary,
    case: LetterCase,
    ordinal: bool,
}

fn analyse_integer_picture(picture: &str) -> Result<IntegerFormat> {
    let (primary, modifier) = match picture.rfind(';') {
        Some(at) => (&picture[..at], &picture[at + 1..]),
        None => (picture, ""),
    };
    let ordinal = modifier.starts_with('o');
    let named = |primary, case| IntegerFormat {
        primary,
        case,
        ordinal,
    };
    match primary {
        "A" => return Ok(named(Primary::Letters, LetterCase::Upper)),
        "a" => return Ok(named(Primary::Letters, LetterCase::Lower)),
        "I" => return Ok(named(Primary::Roman, LetterCase::Upper)),
        "i" => return Ok(named(Primary::Roman, LetterCase::Lower)),
        "W" => return Ok(named(Primary::Words, LetterCase::Upper)),
        "Ww" => return Ok(named(Primary::Words, LetterCase::Title)),
        "w" => return Ok(named(Primary::Words, LetterCase::Lower)),
        _ => {}
    }

    // A decimal-digit pattern, read from the right.
    let mut zero_code: Option<u32> = None;
    let mut mandatory_digits = 0;
    let mut position = 0;
    let mut separators = Vec::new();
    for character in primary.chars().rev() {
        let code = u32::from(character);
        let group = DECIMAL_ZEROS
            .iter()
            .copied()
            .find(|&zero| (zero..=zero + 9).contains(&code));
        match group {
            Some(group) => {
                mandatory_digits += 1;
                position += 1;
                match zero_code {
                    None => zero_code = Some(group),
                    Some(zero) if zero != group => {
                        return Err(Error::D3131MixedDigitGroups(picture.to_string()));
                    }
                    Some(_) => {}
                }
            }
            None if character == '#' => position += 1,
            None => separators.push(Separator {
                position,
                character,
            }),
        }
    }
    let Some(zero_code) = zero_code else {
        // A numbering sequence, which the specification leaves to the
        // implementation. None is supported.
        return Err(Error::D3130FormatNotSupported(picture.to_string()));
    };

    let same_character = separators
        .iter()
        .all(|separator| separator.character == separators[0].character);
    let positions: Vec<usize> = separators.iter().map(|s| s.position).collect();
    let interval = if same_character {
        regular_interval(&positions)
    } else {
        0
    };
    let grouping = if interval > 0 {
        Grouping::Regular {
            interval,
            character: separators[0].character,
        }
    } else {
        Grouping::Irregular(separators)
    };
    Ok(IntegerFormat {
        primary: Primary::Decimal {
            zero_code,
            mandatory_digits,
            grouping,
        },
        case: LetterCase::Lower,
        ordinal,
    })
}

const FEW: [&str; 20] = [
    "Zero",
    "One",
    "Two",
    "Three",
    "Four",
    "Five",
    "Six",
    "Seven",
    "Eight",
    "Nine",
    "Ten",
    "Eleven",
    "Twelve",
    "Thirteen",
    "Fourteen",
    "Fifteen",
    "Sixteen",
    "Seventeen",
    "Eighteen",
    "Nineteen",
];
const ORDINALS: [&str; 20] = [
    "Zeroth",
    "First",
    "Second",
    "Third",
    "Fourth",
    "Fifth",
    "Sixth",
    "Seventh",
    "Eighth",
    "Ninth",
    "Tenth",
    "Eleventh",
    "Twelfth",
    "Thirteenth",
    "Fourteenth",
    "Fifteenth",
    "Sixteenth",
    "Seventeenth",
    "Eighteenth",
    "Nineteenth",
];
const DECADES: [&str; 8] = [
    "Twenty", "Thirty", "Forty", "Fifty", "Sixty", "Seventy", "Eighty", "Ninety",
];
const MAGNITUDES: [&str; 4] = ["Thousand", "Million", "Billion", "Trillion"];

/// English words for a non-negative whole number, in title case. Numbers past
/// the trillions repeat the largest word: "one thousand trillion".
///
/// Recursion is on the number of digits, at most a few hundred for an `f64`.
fn number_to_words(number: f64, after_larger: bool, ordinal: bool) -> String {
    let small = |index: usize| if ordinal { ORDINALS[index] } else { FEW[index] };
    let joiner = if after_larger { " and " } else { "" };
    if number <= 19.0 {
        return format!("{joiner}{}", small(number as usize));
    }
    if number < 100.0 {
        let tens = (number / 10.0).floor() as usize;
        let remainder = (number % 10.0) as usize;
        let decade = DECADES[tens - 2];
        return if remainder > 0 {
            format!("{joiner}{decade}-{}", small(remainder))
        } else if ordinal {
            format!("{joiner}{}ieth", &decade[..decade.len() - 1])
        } else {
            format!("{joiner}{decade}")
        };
    }
    let lead = if after_larger { ", " } else { "" };
    let (mut words, remainder) = if number < 1000.0 {
        let hundreds = (number / 100.0).floor() as usize;
        (format!("{lead}{} Hundred", FEW[hundreds]), number % 100.0)
    } else {
        let magnitude = ((number.log10() / 3.0).floor() as usize).min(MAGNITUDES.len());
        let factor = 10f64.powi(magnitude as i32 * 3);
        let count = (number / factor).floor();
        (
            format!(
                "{lead}{} {}",
                number_to_words(count, false, false),
                MAGNITUDES[magnitude - 1]
            ),
            number - count * factor,
        )
    };
    if remainder > 0.0 {
        words.push_str(&number_to_words(remainder, true, ordinal));
    } else if ordinal {
        words.push_str("th");
    }
    words
}

/// The value of one English number word, lower case.
fn word_value(word: &str) -> Option<f64> {
    let position = |table: &[&str]| {
        table
            .iter()
            .position(|entry| entry.eq_ignore_ascii_case(word))
    };
    if let Some(index) = position(&FEW).or_else(|| position(&ORDINALS)) {
        return Some(index as f64);
    }
    for (index, decade) in DECADES.iter().enumerate() {
        let stem = &decade[..decade.len() - 1];
        let is_ordinal = word
            .strip_suffix("ieth")
            .is_some_and(|rest| rest.eq_ignore_ascii_case(stem));
        if decade.eq_ignore_ascii_case(word) || is_ordinal {
            return Some((index as f64 + 2.0) * 10.0);
        }
    }
    if word == "hundred" || word == "hundredth" {
        return Some(100.0);
    }
    for (index, magnitude) in MAGNITUDES.iter().enumerate() {
        let cardinal = word.strip_suffix("th").unwrap_or(word);
        if magnitude.eq_ignore_ascii_case(cardinal) {
            return Some(10f64.powi((index as i32 + 1) * 3));
        }
    }
    None
}

fn words_to_number(text: &str) -> Option<f64> {
    let lower = text.to_lowercase();
    let mut segments: Vec<f64> = vec![0.0];
    let words = lower
        .split([' ', '-', ','])
        .filter(|word| !word.is_empty() && *word != "and");
    for word in words {
        let value = word_value(word)?;
        let top = segments.pop().unwrap_or(0.0);
        if value < 100.0 {
            // A small number after a completed thousand starts a new segment.
            if top >= 1000.0 {
                segments.push(top);
                segments.push(value);
            } else {
                segments.push(top + value);
            }
        } else {
            segments.push(top * value);
        }
    }
    Some(segments.iter().sum())
}

const ROMAN: [(u32, &str); 13] = [
    (1000, "m"),
    (900, "cm"),
    (500, "d"),
    (400, "cd"),
    (100, "c"),
    (90, "xc"),
    (50, "l"),
    (40, "xl"),
    (10, "x"),
    (9, "ix"),
    (5, "v"),
    (4, "iv"),
    (1, "i"),
];

/// Roman numerals stop being a sensible notation long before this, and each
/// thousand costs one more "m".
const ROMAN_MAX: f64 = 1_000_000.0;

fn decimal_to_roman(number: f64) -> Option<String> {
    if number > ROMAN_MAX {
        return None;
    }
    let mut rest = number as u32;
    let mut numeral = String::new();
    for (value, letters) in ROMAN {
        while rest >= value {
            numeral.push_str(letters);
            rest -= value;
        }
    }
    Some(numeral)
}

fn roman_to_decimal(numeral: &str) -> Option<f64> {
    let mut total = 0.0;
    let mut largest = 1.0;
    for letter in numeral.chars().rev() {
        let value = match letter.to_ascii_lowercase() {
            'm' => 1000.0,
            'd' => 500.0,
            'c' => 100.0,
            'l' => 50.0,
            'x' => 10.0,
            'v' => 5.0,
            'i' => 1.0,
            _ => return None,
        };
        if value < largest {
            total -= value;
        } else {
            largest = value;
            total += value;
        }
    }
    Some(total)
}

const ALPHABET_SIZE: f64 = 26.0;

/// Spreadsheet-style column letters: 1 is "a", 27 is "aa".
fn decimal_to_letters(number: f64, first_letter: char) -> String {
    let mut letters = Vec::new();
    let mut rest = number;
    while rest > 0.0 {
        let offset = ((rest - 1.0) % ALPHABET_SIZE) as u8;
        letters.push(char::from(first_letter as u8 + offset));
        rest = ((rest - 1.0) / ALPHABET_SIZE).floor();
    }
    letters.iter().rev().collect()
}

fn letters_to_decimal(letters: &str, first_letter: char) -> Option<f64> {
    let mut total = 0.0;
    for letter in letters.chars() {
        let offset = u32::from(letter).checked_sub(u32::from(first_letter))?;
        if f64::from(offset) >= ALPHABET_SIZE {
            return None;
        }
        total = total * ALPHABET_SIZE + f64::from(offset + 1);
    }
    Some(total)
}

fn format_decimal(
    number: f64,
    zero_code: u32,
    mandatory_digits: usize,
    grouping: &Grouping,
    ordinal: bool,
) -> String {
    let plain = format!("{number:.0}");
    let padded = format!("{plain:0>mandatory_digits$}");
    let mut digits: Vec<char> = padded
        .chars()
        .map(|ch| {
            ch.to_digit(10)
                .and_then(|digit| char::from_u32(zero_code + digit))
                .unwrap_or(ch)
        })
        .collect();
    let suffix = if ordinal {
        let tail: Vec<char> = padded.chars().rev().take(2).collect();
        match (tail.first(), tail.get(1)) {
            (_, Some('1')) => "th",
            (Some('1'), _) => "st",
            (Some('2'), _) => "nd",
            (Some('3'), _) => "rd",
            _ => "th",
        }
    } else {
        ""
    };

    match grouping {
        Grouping::Regular {
            interval,
            character,
        } => {
            let groups = (digits.len() - 1) / interval;
            for group in (1..=groups).rev() {
                let at = digits.len() - group * interval;
                digits.insert(at, *character);
            }
        }
        // Leftmost first, so that the count of digits to the right of each
        // later separator is still what the picture said.
        Grouping::Irregular(separators) => {
            for separator in separators.iter().rev() {
                if let Some(at) = digits.len().checked_sub(separator.position) {
                    digits.insert(at, separator.character);
                }
            }
        }
    }
    let mut text: String = digits.into_iter().collect();
    text.push_str(suffix);
    text
}

pub fn fn_format_integer<'a>(
    context: FnContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 2);
    let number = first(&context, args);
    if number.is_undefined() {
        return Ok(number);
    }
    if !number.is_number() {
        return Err(bad_argument(&context, 1));
    }
    let Some(Value::String(picture)) = args.get(1) else {
        return Err(bad_argument(&context, 2));
    };
    let format = analyse_integer_picture(picture)?;

    let value = number.as_f64().floor();
    let magnitude = value.abs();
    let recase = |text: String| match format.case {
        LetterCase::Upper => text.to_uppercase(),
        LetterCase::Lower => text.to_lowercase(),
        LetterCase::Title => text,
    };
    let mut text = match &format.primary {
        Primary::Letters => {
            let first_letter = if format.case == LetterCase::Upper {
                'A'
            } else {
                'a'
            };
            decimal_to_letters(magnitude, first_letter)
        }
        Primary::Roman => {
            let numeral = decimal_to_roman(magnitude)
                .ok_or_else(|| Error::D3130FormatNotSupported(picture.to_string()))?;
            recase(numeral)
        }
        Primary::Words => recase(number_to_words(magnitude, false, format.ordinal)),
        Primary::Decimal {
            zero_code,
            mandatory_digits,
            grouping,
        } => format_decimal(
            magnitude,
            *zero_code,
            *mandatory_digits,
            grouping,
            format.ordinal,
        ),
    };
    if value < 0.0 {
        text.insert(0, '-');
    }
    Ok(Value::string(context.arena, &text))
}

/// Read the digits of a decimal-digit pattern back into a number.
fn parse_decimal(text: &str, zero_code: u32, grouping: &Grouping, ordinal: bool) -> Option<f64> {
    let mut characters: Vec<char> = text.chars().collect();
    if ordinal {
        // The two letters of "st", "nd", "rd" or "th".
        characters.truncate(characters.len().saturating_sub(2));
    }
    let is_separator = |ch: char| match grouping {
        Grouping::Regular { character, .. } => ch == *character,
        Grouping::Irregular(separators) => separators.iter().any(|s| s.character == ch),
    };
    let mut total = 0.0;
    let mut seen_digit = false;
    for ch in characters {
        if is_separator(ch) {
            continue;
        }
        let digit = u32::from(ch).checked_sub(zero_code).filter(|&d| d <= 9)?;
        total = total * 10.0 + f64::from(digit);
        seen_digit = true;
    }
    seen_digit.then_some(total)
}

pub fn fn_parse_integer<'a>(
    context: FnContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 2);
    let text = first(&context, args);
    if text.is_undefined() {
        return Ok(text);
    }
    let Value::String(text) = text else {
        return Err(bad_argument(&context, 1));
    };
    let Some(Value::String(picture)) = args.get(1) else {
        return Err(bad_argument(&context, 2));
    };
    let format = analyse_integer_picture(picture)?;

    let number = match &format.primary {
        Primary::Letters => {
            let first_letter = if format.case == LetterCase::Upper {
                'A'
            } else {
                'a'
            };
            letters_to_decimal(text, first_letter)
        }
        Primary::Roman => roman_to_decimal(text),
        Primary::Words => words_to_number(text),
        Primary::Decimal {
            zero_code,
            grouping,
            ..
        } => parse_decimal(text, *zero_code, grouping, format.ordinal),
    };
    match number {
        Some(number) => Ok(Value::number(context.arena, number)),
        None => Err(Error::D3137Error(format!(
            "{}: \"{text}\" does not match the picture \"{picture}\"",
            context.name
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_even_rounding() {
        assert_eq!(round_half_even(2.5, 0), 2.0);
        assert_eq!(round_half_even(3.5, 0), 4.0);
        assert_eq!(round_half_even(-2.5, 0), -2.0);
        assert_eq!(round_half_even(1.005, 2), 1.0);
        assert_eq!(round_half_even(1234.5678, 3), 1234.568);
    }

    #[test]
    fn words_round_trip() {
        for number in [
            0.0, 7.0, 19.0, 20.0, 21.0, 99.0, 100.0, 101.0, 999.0, 1000.0, 1001.0,
        ]
        .into_iter()
        .chain((0..200).map(|step| f64::from(step) * 7919.0 + 13.0))
        {
            for ordinal in [false, true] {
                let words = number_to_words(number, false, ordinal);
                assert_eq!(words_to_number(&words), Some(number), "{words}");
            }
        }
    }

    #[test]
    fn letters_and_roman_round_trip() {
        for number in 1..=5000 {
            let number = f64::from(number);
            let letters = decimal_to_letters(number, 'a');
            assert_eq!(letters_to_decimal(&letters, 'a'), Some(number), "{letters}");
            let roman = decimal_to_roman(number).unwrap();
            assert_eq!(roman_to_decimal(&roman), Some(number), "{roman}");
        }
        assert_eq!(letters_to_decimal("a1", 'a'), None);
        assert_eq!(roman_to_decimal("abc"), None);
    }

    #[test]
    fn a_negative_number_or_zero_in_scientific_notation_ends() {
        let symbols = Symbols::new(None);
        let picture: Vec<char> = "0.0e0".chars().collect();
        assert_eq!(format_number(&symbols, 0.0, &picture).unwrap(), "0.0e0");
        assert_eq!(
            format_number(&symbols, -1234.0, &picture).unwrap(),
            "-1.2e3"
        );
    }
}
