//! Function signatures: `<s-n?:s>`.
//!
//! A signature lists the argument types a function accepts. Every built-in
//! has one and a lambda may declare one: `function($x, $y)<n-n:n>{ ... }`.
//! Checking a call against it reports arguments of the wrong type, fills a
//! missing argument from the context value where the signature allows it
//! (`-`), and wraps a single value given where an array is expected.
//!
//! The rules are those of the JSONata reference implementation, which turns a
//! signature into a regular expression over one letter per argument. The
//! same greedy matching is done here with a table, so a hostile signature
//! cannot make it backtrack exponentially.

use std::borrow::Cow;

use bumpalo::Bump;

use crate::evaluator::value::{ArrayFlags, Value};

/// A set of the letters that stand for value types.
type Symbols = u8;

const STRING: Symbols = 1 << 0;
const NUMBER: Symbols = 1 << 1;
const BOOLEAN: Symbols = 1 << 2;
const NULL: Symbols = 1 << 3;
const OBJECT: Symbols = 1 << 4;
const ARRAY: Symbols = 1 << 5;
const FUNCTION: Symbols = 1 << 6;
/// Undefined: no value. It satisfies every type but `f`.
const MISSING: Symbols = 1 << 7;

const ANY_JSON: Symbols = STRING | NUMBER | BOOLEAN | NULL | OBJECT | ARRAY | MISSING;
const ANY: Symbols = ANY_JSON | FUNCTION;

const fn symbol_of_letter(letter: u8) -> Symbols {
    match letter {
        b's' => STRING,
        b'n' => NUMBER,
        b'b' => BOOLEAN,
        b'l' => NULL,
        b'o' => OBJECT,
        b'a' => ARRAY,
        b'f' => FUNCTION,
        b'm' => MISSING,
        _ => 0,
    }
}

fn symbol_of_value(value: &Value<'_>) -> Symbols {
    if value.is_function() {
        return FUNCTION;
    }
    if value.is_number() {
        return NUMBER;
    }
    match value {
        Value::String(..) => STRING,
        Value::Bool(..) => BOOLEAN,
        Value::Null => NULL,
        Value::Array(..) | Value::Range(..) => ARRAY,
        Value::Object(..) => OBJECT,
        // A regex is applied like a function.
        Value::Regex(..) => FUNCTION,
        _ => MISSING,
    }
}

/// One parameter of a signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Param {
    /// The types an argument may have.
    accepts: Symbols,
    /// Declared as `a`: a single value is wrapped in an array.
    array: bool,
    /// The type of the items of an `a<...>` parameter, 0 when not given.
    item: Symbols,
    /// `-`: taken from the context value when the argument is not supplied.
    context: bool,
    /// `?`: may be left out.
    optional: bool,
    /// `+`: takes one argument or more.
    repeated: bool,
}

impl Param {
    const EMPTY: Param = Param {
        accepts: 0,
        array: false,
        item: 0,
        context: false,
        optional: false,
        repeated: false,
    };

    fn fewest(&self) -> usize {
        usize::from(!(self.optional || self.context))
    }
}

/// Why a signature could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignatureError {
    /// A type parameter (`<...>`) on something other than `a` or `f`.
    TypeParameterNotAllowed { offset: usize },
    /// A choice of types that includes a parameterised type: `(sa<n>)`.
    ChoiceWithTypeParameter { offset: usize },
}

/// The index of the bracket that closes the one at `open`, or the end of the
/// signature when it is never closed.
const fn closing_bracket(signature: &[u8], open: usize, opening: u8, closing: u8) -> usize {
    let mut depth = 1usize;
    let mut at = open;
    while at + 1 < signature.len() {
        at += 1;
        if signature[at] == closing {
            depth -= 1;
            if depth == 0 {
                return at;
            }
        } else if signature[at] == opening {
            depth += 1;
        }
    }
    signature.len()
}

/// What `next_param` found.
enum Step {
    /// A parameter, and where to continue from.
    Param(Param, usize),
    End,
    Error(SignatureError),
}

/// Read the parameter that starts at or after `start`, with the modifiers
/// that follow it. Letters with no meaning are skipped, as in the reference.
const fn next_param(signature: &[u8], start: usize) -> Step {
    let mut at = start;
    let mut param = Param::EMPTY;
    let mut found = false;
    // Whether the parameter may carry a type parameter: `a` or `f`.
    let mut parameterisable = false;

    while at < signature.len() {
        let letter = signature[at];
        if letter == b':' {
            // The return type is not checked.
            at = signature.len();
            break;
        }
        match letter {
            b's' | b'n' | b'b' | b'l' | b'o' | b'a' | b'f' | b'j' | b'x' | b'(' if found => break,
            b's' | b'n' | b'b' | b'l' | b'o' => {
                param.accepts = symbol_of_letter(letter) | MISSING;
                found = true;
            }
            b'a' => {
                param.accepts = ANY;
                param.array = true;
                parameterisable = true;
                found = true;
            }
            b'f' => {
                param.accepts = FUNCTION;
                parameterisable = true;
                found = true;
            }
            b'j' => {
                param.accepts = ANY_JSON;
                found = true;
            }
            b'x' => {
                param.accepts = ANY;
                found = true;
            }
            b'(' => {
                let close = closing_bracket(signature, at, b'(', b')');
                let mut accepts = MISSING;
                let mut inner = at + 1;
                while inner < close {
                    if signature[inner] == b'<' {
                        return Step::Error(SignatureError::ChoiceWithTypeParameter { offset: at });
                    }
                    accepts |= symbol_of_letter(signature[inner]);
                    inner += 1;
                }
                param.accepts = accepts;
                found = true;
                at = close;
            }
            b'-' if found => param.context = true,
            b'?' if found => param.optional = true,
            b'+' if found => param.repeated = true,
            b'<' => {
                if !parameterisable {
                    return Step::Error(SignatureError::TypeParameterNotAllowed { offset: at });
                }
                let close = closing_bracket(signature, at, b'<', b'>');
                if param.array && at + 1 < close {
                    param.item = symbol_of_letter(signature[at + 1]);
                    // Only a plain item type can be met by a single value.
                    if close - at != 2 {
                        param.item |= MISSING;
                    }
                }
                at = close;
            }
            _ => {}
        }
        at += 1;
    }
    if found {
        Step::Param(param, at)
    } else {
        Step::End
    }
}

/// The text between the outer `<` and `>` of a signature.
const fn inner(signature: &[u8]) -> (usize, usize) {
    let start = if !signature.is_empty() && signature[0] == b'<' {
        1
    } else {
        0
    };
    let mut end = signature.len();
    if end > start && signature[end - 1] == b'>' {
        end -= 1;
    }
    (start, end)
}

/// Read a signature such as `<s-n?:s>`.
pub fn parse(signature: &str) -> Result<Vec<Param>, SignatureError> {
    let bytes = signature.as_bytes();
    let (start, end) = inner(bytes);
    let bytes = &bytes[..end];
    let mut params = Vec::new();
    let mut at = start;
    loop {
        match next_param(bytes, at) {
            Step::Param(param, next) => {
                params.push(param);
                at = next;
            }
            Step::End => return Ok(params),
            Step::Error(error) => return Err(error),
        }
    }
}

/// The most parameters a built-in function has.
const BUILTIN_PARAMS_MAX: usize = 4;

/// The signature of a built-in function, read at compile time.
#[derive(Debug)]
pub struct BuiltinSignature {
    params: [Param; BUILTIN_PARAMS_MAX],
    count: usize,
}

impl BuiltinSignature {
    /// Read a signature. Fails the build if it is malformed or too long.
    pub const fn parse(signature: &str) -> Self {
        let bytes = signature.as_bytes();
        let (start, end) = inner(bytes);
        let (bytes, _) = bytes.split_at(end);
        let mut params = [Param::EMPTY; BUILTIN_PARAMS_MAX];
        let mut count = 0;
        let mut at = start;
        loop {
            match next_param(bytes, at) {
                Step::Param(param, next) => {
                    assert!(count < BUILTIN_PARAMS_MAX, "too many parameters");
                    params[count] = param;
                    count += 1;
                    at = next;
                }
                Step::End => return Self { params, count },
                Step::Error(_) => panic!("malformed built-in signature"),
            }
        }
    }

    pub fn params(&self) -> &[Param] {
        &self.params[..self.count]
    }
}

/// How a call fails to meet a signature. Positions count from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mismatch {
    /// The argument at this position has the wrong type, or is one too many.
    Argument(usize),
    /// The context value cannot stand in for the argument at this position.
    Context(usize),
    /// The array at this position must hold items of the named type only.
    ArrayItems(usize, &'static str),
}

fn item_type_name(item: Symbols) -> &'static str {
    match item & !MISSING {
        STRING => "strings",
        NUMBER => "numbers",
        BOOLEAN => "booleans",
        OBJECT => "objects",
        ARRAY => "arrays",
        FUNCTION => "functions",
        _ => "values of one type",
    }
}

/// How many arguments each parameter takes, matching greedily from the left
/// like the regular expression of the reference. With `whole`, every argument
/// must be taken; without, a prefix of them is enough.
fn assign(params: &[Param], symbols: &[Symbols], whole: bool) -> Option<Vec<usize>> {
    let columns = symbols.len() + 1;
    // feasible[p * columns + a]: params[p..] can match symbols[a..].
    let mut feasible = vec![false; (params.len() + 1) * columns];
    for at in 0..columns {
        feasible[params.len() * columns + at] = !whole || at == symbols.len();
    }
    // run[a]: how many symbols from `a` on the parameter accepts in a row.
    let mut run = vec![0usize; columns];
    for (index, param) in params.iter().enumerate().rev() {
        for at in (0..symbols.len()).rev() {
            run[at] = if symbols[at] & param.accepts != 0 {
                run[at + 1] + 1
            } else {
                0
            };
        }
        run[symbols.len()] = 0;
        for at in 0..columns {
            let most = if param.repeated {
                run[at]
            } else {
                run[at].min(1)
            };
            feasible[index * columns + at] =
                (param.fewest()..=most).any(|taken| feasible[(index + 1) * columns + at + taken]);
        }
    }
    if !feasible[0] {
        return None;
    }

    let mut counts = Vec::with_capacity(params.len());
    let mut at = 0;
    for (index, param) in params.iter().enumerate() {
        let available = symbols[at..]
            .iter()
            .take_while(|&&symbol| symbol & param.accepts != 0)
            .count();
        let most = if param.repeated {
            available
        } else {
            available.min(1)
        };
        let taken = (param.fewest()..=most)
            .rev()
            .find(|&taken| feasible[(index + 1) * columns + at + taken])?;
        counts.push(taken);
        at += taken;
    }
    Some(counts)
}

/// The position to blame when the arguments do not match at all: the first
/// argument that the parameters, taken one more at a time, cannot get past.
fn first_bad_argument(params: &[Param], symbols: &[Symbols]) -> usize {
    let mut good_to = 0;
    for upto in 1..=params.len() {
        match assign(&params[..upto], symbols, false) {
            Some(counts) => good_to = counts.iter().sum(),
            None => break,
        }
    }
    good_to + 1
}

/// Whether the arguments already are what the function should receive: one
/// per parameter, each of an accepted type, none needing to be wrapped.
fn matches_as_given<'a>(params: &[Param], args: &[&'a Value<'a>]) -> bool {
    args.len() == params.len()
        && params.iter().zip(args).all(|(param, arg)| {
            let symbol = symbol_of_value(arg);
            !param.repeated
                && symbol & param.accepts != 0
                && (!param.array
                    || symbol == MISSING
                    || symbol == ARRAY && items_match(param, arg, symbol))
        })
}

/// Whether an argument for an `a<...>` parameter holds the declared type: an
/// array all of whose items have it, or a single value that has it.
fn items_match<'a>(param: &Param, arg: &'a Value<'a>, symbol: Symbols) -> bool {
    if param.item == 0 {
        return true;
    }
    if symbol != ARRAY {
        return symbol == param.item;
    }
    let mut items = arg.members().map(symbol_of_value);
    match items.next() {
        None => true,
        Some(first) => first & param.item & !MISSING != 0 && items.all(|item| item == first),
    }
}

/// Check `args` against `params` and give the arguments the function should
/// receive. `context` stands in for arguments marked `-` that were left out.
///
/// Optional arguments that were not supplied are not added: the result can be
/// shorter than `params`.
pub fn validate<'a, 'args>(
    params: &[Param],
    args: &'args [&'a Value<'a>],
    context: &'a Value<'a>,
    arena: &'a Bump,
) -> Result<Cow<'args, [&'a Value<'a>]>, Mismatch> {
    if matches_as_given(params, args) {
        return Ok(Cow::Borrowed(args));
    }

    let symbols: Vec<Symbols> = args.iter().map(|arg| symbol_of_value(arg)).collect();
    let Some(counts) = assign(params, &symbols, true) else {
        return Err(Mismatch::Argument(first_bad_argument(params, &symbols)));
    };

    let mut validated: Vec<&'a Value<'a>> = Vec::with_capacity(params.len());
    let mut at = 0;
    for (param, &taken) in params.iter().zip(&counts) {
        if taken == 0 {
            if param.context {
                if symbol_of_value(context) & param.accepts == 0 {
                    return Err(Mismatch::Context(at + 1));
                }
                validated.push(context);
            } else if let Some(arg) = args.get(at) {
                // The reference hands the next argument to a parameter that
                // matched nothing. Kept as it is.
                validated.push(arg);
                at += 1;
            }
            continue;
        }
        for _ in 0..taken {
            let Some(&arg) = args.get(at) else {
                break;
            };
            let symbol = symbols[at];
            at += 1;
            if !param.array || symbol == MISSING {
                validated.push(arg);
                continue;
            }
            if !items_match(param, arg, symbol) {
                return Err(Mismatch::ArrayItems(at, item_type_name(param.item)));
            }
            validated.push(if symbol == ARRAY {
                arg
            } else {
                Value::wrap_in_array(arena, arg, ArrayFlags::empty())
            });
        }
    }
    Ok(Cow::Owned(validated))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check<'a>(
        signature: &str,
        args: &[&'a Value<'a>],
        context: &'a Value<'a>,
        arena: &'a Bump,
    ) -> Result<Vec<String>, Mismatch> {
        let params = parse(signature).expect("signature");
        validate(&params, args, context, arena)
            .map(|validated| validated.iter().map(|value| format!("{value:?}")).collect())
    }

    #[test]
    fn reads_the_builtin_signatures() {
        const SUBSTRING: BuiltinSignature = BuiltinSignature::parse("<s-nn?:s>");
        let params = SUBSTRING.params();
        assert_eq!(params.len(), 3);
        assert!(params[0].context && !params[0].optional);
        assert!(!params[1].context && !params[1].optional);
        assert!(params[2].optional);

        const REPLACE: BuiltinSignature = BuiltinSignature::parse("<s-(sf)(sf)n?:s>");
        assert_eq!(REPLACE.params().len(), 4);
        assert_eq!(REPLACE.params()[1].accepts, STRING | FUNCTION | MISSING);

        const SUM: BuiltinSignature = BuiltinSignature::parse("<a<n>:n>");
        assert_eq!(SUM.params().len(), 1);
        assert_eq!(SUM.params()[0].item, NUMBER);

        assert_eq!(parse("<:n>"), Ok(vec![]));
        assert_eq!(parse("<a+>").map(|p| p[0].repeated), Ok(true));
    }

    #[test]
    fn rejects_malformed_signatures() {
        assert_eq!(
            parse("<s<n>:n>"),
            Err(SignatureError::TypeParameterNotAllowed { offset: 2 })
        );
        assert_eq!(
            parse("<(sa<n>):n>"),
            Err(SignatureError::ChoiceWithTypeParameter { offset: 1 })
        );
    }

    #[test]
    fn checks_fills_and_wraps() {
        let arena = Bump::new();
        let text = &*Value::string(&arena, "abc");
        let one = &*Value::number(&arena, 1);
        let undefined = &*Value::undefined(&arena);

        // As given.
        assert_eq!(
            check("<s-:s>", &[text], undefined, &arena).unwrap(),
            ["\"abc\""]
        );
        // From the context.
        assert_eq!(check("<s-:s>", &[], text, &arena).unwrap(), ["\"abc\""]);
        assert_eq!(
            check("<s-n:s>", &[one], text, &arena).unwrap(),
            ["\"abc\"", "1.0"]
        );
        // The context has the wrong type.
        assert_eq!(check("<s-:s>", &[], one, &arena), Err(Mismatch::Context(1)));
        // The argument has the wrong type, or is one too many.
        assert_eq!(
            check("<s-:s>", &[one], text, &arena),
            Err(Mismatch::Argument(1))
        );
        assert_eq!(
            check("<s-:s>", &[text, text], text, &arena),
            Err(Mismatch::Argument(2))
        );
        assert_eq!(
            check("<sn:s>", &[text, text], text, &arena),
            Err(Mismatch::Argument(2))
        );
        // A value where an array is expected.
        assert_eq!(
            check("<a<n>:n>", &[one], undefined, &arena).unwrap(),
            ["[1.0]"]
        );
        assert_eq!(
            check("<a<n>:n>", &[text], undefined, &arena),
            Err(Mismatch::ArrayItems(1, "numbers"))
        );
        let mixed = Value::array(&arena, ArrayFlags::empty());
        mixed.push(one);
        mixed.push(text);
        assert_eq!(
            check("<a<n>:n>", &[mixed], undefined, &arena),
            Err(Mismatch::ArrayItems(1, "numbers"))
        );
        // An optional argument left out is not added.
        assert_eq!(
            check("<sn?:s>", &[text], undefined, &arena).unwrap().len(),
            1
        );
        // Undefined satisfies any type but a function.
        assert!(check("<n:n>", &[undefined], undefined, &arena).is_ok());
        assert_eq!(
            check("<f:n>", &[undefined], undefined, &arena),
            Err(Mismatch::Argument(1))
        );
        // One or more.
        assert_eq!(
            check("<a+>", &[one, text, one], undefined, &arena)
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            check("<a+>", &[], undefined, &arena),
            Err(Mismatch::Argument(1))
        );
    }

    #[test]
    fn a_long_ambiguous_signature_is_matched_without_backtracking() {
        let arena = Bump::new();
        let text = &*Value::string(&arena, "abc");
        let one = &*Value::number(&arena, 1);
        let undefined = &*Value::undefined(&arena);
        // A regular expression engine tries 2^60 ways before it gives up.
        let signature = format!("<{}:s>", "s?".repeat(60));
        let mut args = vec![text; 59];
        args.push(one);
        assert_eq!(
            check(&signature, &args, undefined, &arena),
            Err(Mismatch::Argument(60))
        );
    }
}
