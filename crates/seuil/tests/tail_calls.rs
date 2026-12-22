//! Tail calls run in a loop, so they must not grow the native stack.
//!
//! Each case runs on a thread with a small stack: before the fix, an endless
//! tail call overflowed it and aborted the process instead of returning an
//! error.

use serde_json::{json, Value};
use seuil::{Error, EvalConfig, Seuil};

const SMALL_STACK_BYTES: usize = 1024 * 1024;

fn eval_on_small_stack(source: &'static str, time_limit_ms: u64) -> seuil::Result<Value> {
    std::thread::Builder::new()
        .stack_size(SMALL_STACK_BYTES)
        .spawn(move || {
            let config = EvalConfig {
                time_limit_ms: Some(time_limit_ms),
                ..Default::default()
            };
            Seuil::compile(source)?.evaluate_with_config(&Value::Null, &config)
        })
        .expect("spawn")
        .join()
        .expect("evaluation must not crash the thread")
}

#[test]
fn endless_tail_recursion_hits_the_time_limit() {
    let result = eval_on_small_stack("($inf := function() { $inf() }; $inf())", 300);
    assert!(matches!(result, Err(Error::TimeLimitExceeded { .. })));
}

#[test]
fn deep_tail_recursion_completes() -> seuil::Result<()> {
    let result = eval_on_small_stack(
        "($loop := function($n, $acc) { $n = 0 ? $acc : $loop($n - 1, $acc + 1) }; \
         $loop(5000, 0))",
        120_000,
    )?;
    assert_eq!(result, json!(5000.0));
    Ok(())
}

#[test]
fn mutual_tail_recursion_completes() -> seuil::Result<()> {
    let result = eval_on_small_stack(
        "($even := function($n) { $n = 0 ? true : $odd($n - 1) }; \
         $odd := function($n) { $n = 0 ? false : $even($n - 1) }; \
         $odd(3001))",
        120_000,
    )?;
    assert_eq!(result, json!(true));
    Ok(())
}

#[test]
fn tail_calls_made_by_higher_order_functions_complete() -> seuil::Result<()> {
    let result = eval_on_small_stack(
        "($loop := function($n, $acc) { $n = 0 ? $acc : $loop($n - 1, $acc + 1) }; \
         $map([1000, 2000], function($n) { $loop($n, 0) }))",
        120_000,
    )?;
    assert_eq!(result, json!([1000.0, 2000.0]));
    Ok(())
}
