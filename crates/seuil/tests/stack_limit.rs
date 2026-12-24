//! Deep recursion ends in an error, never in a stack overflow.
//!
//! Every case runs on a thread with Rust's default 2 MiB stack and the default
//! configuration. A stack overflow would abort the whole test binary.

use serde_json::{json, Value};
use seuil::{Error, EvalConfig, Seuil};

const THREAD_STACK_BYTES: usize = 2 * 1024 * 1024;

fn eval_on_thread(source: &'static str, max_stack_bytes: Option<usize>) -> seuil::Result<Value> {
    std::thread::Builder::new()
        .stack_size(THREAD_STACK_BYTES)
        .spawn(move || {
            let config = EvalConfig {
                max_stack_bytes,
                ..Default::default()
            };
            Seuil::compile(source)?.evaluate_with_config(&Value::Null, &config)
        })
        .expect("spawn")
        .join()
        .expect("evaluation must not crash the thread")
}

const DEFAULT_STACK: Option<usize> = Some(1024 * 1024);

/// Too deep: stopped by the depth, stack or nesting limit, whichever the
/// build reaches first. All report `U1001`.
fn assert_stopped(source: &'static str) {
    let result = eval_on_thread(source, DEFAULT_STACK);
    assert!(
        matches!(
            result,
            Err(Error::DepthLimitExceeded { .. })
                | Err(Error::StackLimitExceeded { .. })
                | Err(Error::NestingLimitExceeded { .. })
        ),
        "`{source}` gave {result:?}"
    );
    assert_eq!(result.unwrap_err().code(), "U1001");
}

#[test]
fn unbounded_recursion_is_stopped() {
    assert_stopped("($f := function($n) { $n + $f($n + 1) }; $f(0))");
}

#[test]
fn recursion_through_callbacks_is_stopped() {
    // Each level re-enters the evaluator from inside a built-in function.
    assert_stopped(
        "($f := function($n) { $n = 0 ? [1] : $map([1], function($x) { $f($n - 1) }) }; \
         $f(100000))",
    );
    assert_stopped(
        "($f := function($n) { $n = 0 ? 1 : $reduce([1, 2], function($a, $b) { $f($n - 1) }) }; \
         $f(100000))",
    );
    assert_stopped(
        "($f := function($n) { \
           $n = 0 ? [1] : $sort([2, 1], function($a, $b) { $f($n - 1)[0] > 0 }) }; \
         $f(100000))",
    );
    assert_stopped(
        "($f := function($n) { $n = 0 ? {'a': 1} : {'a': [1].($f($n - 1).a)} }; $f(100000))",
    );
}

#[test]
fn a_small_stack_limit_stops_modest_recursion() {
    let result = eval_on_thread(
        "($f := function($n) { $n = 0 ? 0 : 1 + $f($n - 1) }; $f(200))",
        Some(16 * 1024),
    );
    assert!(matches!(
        result,
        Err(Error::StackLimitExceeded { limit_bytes }) if limit_bytes == 16 * 1024
    ));
}

#[test]
fn shallow_recursion_fits_in_the_default_limit() -> seuil::Result<()> {
    let result = eval_on_thread(
        "($f := function($n) { $n = 0 ? 0 : 1 + $f($n - 1) }; $f(15))",
        DEFAULT_STACK,
    )?;
    assert_eq!(result, json!(15.0));
    Ok(())
}

#[test]
fn a_chain_of_partials_is_stopped() {
    // The chain is built by a loop; no expression node is evaluated between
    // its layers when it is called.
    assert_stopped(
        "($wrap := function($n, $f) { $n = 0 ? $f : $wrap($n - 1, $f(?)) }; \
         $wrap(100000, $count)([1]))",
    );
    assert_stopped(
        "($wrap := function($n, $f) { $n = 0 ? $f : $wrap($n - 1, $map(?, $f)) }; \
         $wrap(100000, $count)(1))",
    );
}

#[test]
fn a_value_nested_past_the_limit_is_stopped() {
    // Built by a loop, with no deep recursion: every later walk over the
    // value (comparison, `$string`, `**`, the conversion of the result) would
    // recurse once per level.
    const DEEP: &str = "$reduce([1..100000], function($a, $i) { {'a': $a} }, {})";
    for use_of_it in [
        "$d",
        "$string($d)",
        "$d = $d",
        "$count($d.**)",
        "$distinct([$d, $d])",
    ] {
        let source: &'static str =
            Box::leak(format!("($d := {DEEP}; {use_of_it})").into_boxed_str());
        assert_stopped(source);
    }
    // Arrays nest too, through tail recursion this time.
    assert_stopped(
        "($b := function($n, $a) { $n = 0 ? $a : $b($n - 1, [[$a], 1]) }; $b(100000, [1]))",
    );
}

#[test]
fn a_value_nested_within_the_limit_is_returned() -> seuil::Result<()> {
    // 126 objects around an empty one: 127 levels, and the sequence that
    // `**` gives is one level more.
    let result = eval_on_thread(
        "($d := $reduce([1..126], function($a, $i) { {'a': $a} }, {}); \
         $d = $d and $length($string($d)) > 0 ? $count($d.**) : 0)",
        DEFAULT_STACK,
    )?;
    assert_eq!(result, json!(127.0));

    // Exactly at the limit, and one past it.
    let at_the_limit = eval_on_thread(
        "$reduce([1..127], function($a, $i) { {'a': $a} }, {})",
        DEFAULT_STACK,
    );
    assert!(at_the_limit.is_ok());
    let one_more = eval_on_thread(
        "$reduce([1..128], function($a, $i) { {'a': $a} }, {})",
        DEFAULT_STACK,
    );
    assert!(matches!(
        one_more,
        Err(Error::NestingLimitExceeded { limit: 128, .. })
    ));
    Ok(())
}

#[test]
fn sorting_does_not_use_stack_for_each_item() {
    // In order already, in reverse, and with the default order.
    for (sorted, first, last) in [
        (
            "$sort([1..8000], function($l, $r) { $l > $r })",
            1.0_f64,
            8e3_f64,
        ),
        ("$sort([1..8000], function($l, $r) { $l < $r })", 8e3, 1.0),
        ("$sort($reverse([1..30000]))", 1.0, 3e4),
    ] {
        let source = format!("($s := {sorted}; [$count($s), $s[0], $s[-1]])");
        let result = eval_on_thread(source.leak(), DEFAULT_STACK);
        assert_eq!(
            result.unwrap_or_else(|e| panic!("`{sorted}`: {e}")),
            json!([first.max(last), first, last]),
            "`{sorted}`"
        );
    }
}

#[test]
fn sorting_keeps_equal_items_in_order() {
    let result = eval_on_thread(
        "$sort([1..9], function($l, $r) { $l % 3 > $r % 3 })",
        DEFAULT_STACK,
    );
    assert_eq!(
        result.unwrap(),
        json!([3.0, 6.0, 9.0, 1.0, 4.0, 7.0, 2.0, 5.0, 8.0])
    );
}
