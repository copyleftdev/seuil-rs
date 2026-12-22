//! Closures are lexically scoped: a lambda sees the scope it was created in,
//! including names bound there after it was created, and nothing from the
//! scope of whoever calls it.

use serde_json::{json, Value};
use seuil::Seuil;

fn eval(source: &str) -> seuil::Result<Value> {
    Seuil::compile(source)?.evaluate_empty()
}

#[test]
fn a_function_in_a_nested_block_can_call_itself() -> seuil::Result<()> {
    assert_eq!(
        eval(
            "($factorial := function($n) { \
               ($iter := function($n, $acc) { $n = 0 ? $acc : $iter($n - 1, $n * $acc) }; \
                $iter($n, 1)) }; \
             $factorial(5))"
        )?,
        json!(120.0)
    );
    // Not a tail call, and defined inside a lambda passed to $map.
    assert_eq!(
        eval(
            "$map([3, 4], function($x) { \
               ($fib := function($n) { $n < 2 ? $n : $fib($n - 1) + $fib($n - 2) }; $fib($x)) })"
        )?,
        json!([2.0, 3.0])
    );
    Ok(())
}

#[test]
fn functions_in_a_nested_block_can_call_each_other() -> seuil::Result<()> {
    assert_eq!(
        eval(
            "$map([10, 7], function($x) { \
               ($even := function($n) { $n = 0 ? true : $odd($n - 1) }; \
                $odd := function($n) { $n = 0 ? false : $even($n - 1) }; \
                $even($x)) })"
        )?,
        json!([true, false])
    );
    Ok(())
}

#[test]
fn a_function_named_like_a_builtin_recurses_into_itself() -> seuil::Result<()> {
    assert_eq!(
        eval(
            "($count := function($n, $acc) { $n = 0 ? $acc : $count($n - 1, $acc + 1) }; \
             $count(25, 0))"
        )?,
        json!(25.0)
    );
    Ok(())
}

#[test]
fn a_closure_keeps_the_variables_of_its_defining_scope() -> seuil::Result<()> {
    assert_eq!(
        eval(
            "($adder := function($n) { function($x) { $x + $n } }; \
             $add2 := $adder(2); $add10 := $adder(10); \
             [$add2(1), $add10(1)])"
        )?,
        json!([3.0, 11.0])
    );
    // The inner $n shadows the outer one only inside the inner function.
    assert_eq!(
        eval("($n := 1; $f := function($n) { $n * 10 }; [$f(5), $n])")?,
        json!([50.0, 1.0])
    );
    Ok(())
}

#[test]
fn a_function_does_not_see_its_callers_variables() -> seuil::Result<()> {
    // $x belongs to $g. $f was created outside it, so $x is undefined there.
    assert_eq!(
        eval("($f := function() { $exists($x) }; $g := function($x) { $f() }; $g(1))")?,
        json!(false)
    );
    Ok(())
}

#[test]
fn a_closure_sees_a_name_rebound_in_its_defining_scope() -> seuil::Result<()> {
    assert_eq!(
        eval("($v := 1; $get := function() { $v }; $v := 2; $get())")?,
        json!(2.0)
    );
    Ok(())
}
