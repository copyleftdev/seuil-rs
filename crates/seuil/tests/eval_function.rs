//! `$eval`: expressions compiled while an expression runs.

use serde_json::json;
use seuil::{Error, EvalConfig, Seuil};

fn eval(source: &str, input: &serde_json::Value) -> seuil::Result<serde_json::Value> {
    Seuil::compile(source)?.evaluate(input)
}

#[test]
fn evaluates_against_the_context_or_a_given_value() -> seuil::Result<()> {
    let input = json!({"a": 2, "inner": {"a": 10}});
    assert_eq!(eval("$eval('a * 3')", &input)?, json!(6.0));
    assert_eq!(eval("$eval('a * 3', inner)", &input)?, json!(30.0));
    assert_eq!(eval("inner.$eval('a + 1')", &input)?, json!(11.0));
    // An array given as the context is one value, not a sequence of them.
    assert_eq!(eval("$eval('$count($)', [1, 2, 3])", &input)?, json!(3.0));
    Ok(())
}

#[test]
fn sees_the_variables_in_scope() -> seuil::Result<()> {
    assert_eq!(
        eval("($rate := 0.5; $eval('$rate * 4'))", &json!(null))?,
        json!(2.0)
    );
    Ok(())
}

#[test]
fn a_function_defined_in_evaluated_text_outlives_the_call() -> seuil::Result<()> {
    // The function refers to the syntax tree that `$eval` compiled, long
    // after `$eval` has returned.
    assert_eq!(
        eval(
            "($double := $eval('function($x) { $x * 2 }'); [1, 2, 3].$double($))",
            &json!(null)
        )?,
        json!([2.0, 4.0, 6.0])
    );
    Ok(())
}

#[test]
fn errors_name_the_stage_that_failed() {
    assert!(matches!(
        eval("$eval('1 +')", &json!(null)),
        Err(Error::D3120EvalSyntax(..))
    ));
    assert!(matches!(
        eval("$eval('notAFunction(1)')", &json!(null)),
        Err(Error::D3121EvalFailed(..))
    ));
}

#[test]
fn the_limits_still_apply_inside_evaluated_text() {
    let config = EvalConfig {
        time_limit_ms: Some(200),
        ..Default::default()
    };
    let endless = Seuil::compile("$eval('($f := function($n) { $f($n + 1) }; $f(0))')")
        .unwrap()
        .evaluate_with_config(&json!(null), &config);
    assert!(matches!(endless, Err(Error::TimeLimitExceeded { .. })));

    // Text that evaluates itself: each level is a level of depth.
    let itself = eval("($t := '$eval($t)'; $eval($t))", &json!(null));
    assert!(matches!(
        itself,
        Err(Error::DepthLimitExceeded { .. }) | Err(Error::StackLimitExceeded { .. })
    ));
}

#[test]
fn one_text_evaluated_many_times_is_compiled_once() -> seuil::Result<()> {
    // 100,000 evaluations: if each kept its own syntax tree this would hold
    // 100,000 of them until the end.
    assert_eq!(
        eval("$sum([1..100000].$eval('$ * 2'))", &json!(null))?,
        json!(10000100000.0)
    );
    Ok(())
}
