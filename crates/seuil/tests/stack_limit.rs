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

/// Too deep: stopped by the depth limit or the stack limit, whichever the
/// build reaches first. Both report `U1001`.
fn assert_stopped(source: &'static str) {
    let result = eval_on_thread(source, DEFAULT_STACK);
    assert!(
        matches!(
            result,
            Err(Error::DepthLimitExceeded { .. }) | Err(Error::StackLimitExceeded { .. })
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
