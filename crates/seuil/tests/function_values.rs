//! Functions as values: composition with `~>`, partial application with `?`,
//! and applying a regex.

use serde_json::{json, Value};
use seuil::{Error, Seuil};

fn eval(source: &str) -> seuil::Result<Value> {
    Seuil::compile(source)?.evaluate(&json!({"names": ["Red Hat", "cap", "Top hat"]}))
}

#[test]
fn chaining_two_functions_composes_them() -> seuil::Result<()> {
    assert_eq!(
        eval("($f := $trim ~> $uppercase; $f('  hello   world '))")?,
        json!("HELLO WORLD")
    );
    // The left function runs first.
    assert_eq!(
        eval("($f := function($x) { $x + 1 } ~> function($x) { $x * 2 }; $f(3))")?,
        json!(8.0)
    );
    // Three in a row, then used as the right side of a chain.
    assert_eq!(
        eval("($f := $sum ~> $string ~> $length; [10, 20, 70] ~> $f())")?,
        json!(3.0)
    );
    Ok(())
}

#[test]
fn placeholders_make_a_function_of_the_missing_arguments() -> seuil::Result<()> {
    assert_eq!(
        eval("($add := function($a, $b) { $a + $b }; $add(?, 2)(3))")?,
        json!(5.0)
    );
    // Placeholders are filled left to right.
    assert_eq!(
        eval("($sub := function($a, $b) { $a - $b }; [$sub(?, 1)(10), $sub(1, ?)(10)])")?,
        json!([9.0, -9.0])
    );
    // Built-in functions, and a partial of a partial.
    assert_eq!(
        eval("($firstn := $substring(?, 0, ?); $first5 := $firstn(?, 5); $first5('Hello World'))")?,
        json!("Hello")
    );
    // Higher-order functions see only the open arguments.
    assert_eq!(
        eval("$map([1, 2, 3], $power(?, 2))")?,
        json!([1.0, 4.0, 9.0])
    );
    // A placeholder left without an argument is undefined.
    assert_eq!(
        eval("($pair := function($a, $b) { [$exists($a), $exists($b)] }; $pair(?, ?)(1))")?,
        json!([true, false])
    );
    assert_eq!(eval("$type($sum(?))")?, json!("function"));
    Ok(())
}

#[test]
fn partials_and_chains_combine() -> seuil::Result<()> {
    assert_eq!(
        eval(
            "($domain := $substringAfter(?, '@') ~> $substringBefore(?, '.'); \
             $domain('john@example.com'))"
        )?,
        json!("example")
    );
    assert_eq!(
        eval(
            "($square := function($x) { $x * $x }; \
             $sum_of_squares := $map(?, $square) ~> $sum; \
             [1..5] ~> $sum_of_squares())"
        )?,
        json!(55.0)
    );
    Ok(())
}

#[test]
fn partially_applying_a_non_function_is_an_error() {
    assert!(matches!(
        eval("substring(?, 0, ?)"),
        Err(Error::T1007PartialApplyNonFunctionSuggest(_, name)) if name == "substring"
    ));
    assert!(matches!(
        eval("unknown(?)"),
        Err(Error::T1008PartialApplyNonFunction(_))
    ));
    assert!(matches!(
        eval("($n := 5; $n(?))"),
        Err(Error::T1008PartialApplyNonFunction(_))
    ));
}

#[test]
fn a_regex_can_be_applied_to_a_string() -> seuil::Result<()> {
    assert_eq!(eval("names[$ ~> /hat/i]")?, json!(["Red Hat", "Top hat"]));
    assert_eq!(
        eval("'order 42' ~> /([a-z]+) (\\d+)/")?,
        json!({"match": "order 42", "start": 0.0, "end": 8.0, "groups": ["order", "42"]})
    );
    assert_eq!(eval("'abc' ~> /x/")?, Value::Null);
    assert!(matches!(
        eval("42 ~> 'hello'"),
        Err(Error::T2006RightSideNotFunction(_))
    ));
    Ok(())
}

#[test]
fn a_function_can_return_a_partial_application() -> seuil::Result<()> {
    // The last expression of a function body is a deferred call when it is a
    // call. A partial application is not one.
    assert_eq!(
        eval(
            "($add := function($a, $b) { $a + $b }; \
              $adder := function($n) { $add(?, $n) }; $adder(10)(5))"
        )?,
        json!(15.0)
    );
    assert_eq!(
        eval("$map([$count], function($f) { $f(?) })[0]([1, 2])")?,
        json!(2.0)
    );
    Ok(())
}
