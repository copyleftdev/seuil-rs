//! Grouping: records without a key, and memory that grows with the input.
//!
//! Expected values were checked against jsonata-js 2.x.

use serde_json::{json, Value};
use seuil::{EvalConfig, Seuil};

fn eval(expression: &str, input: &Value) -> seuil::Result<Value> {
    Seuil::compile(expression)?.evaluate(input)
}

fn within(megabytes: usize, expression: &str, input: &Value) -> Value {
    let config = EvalConfig {
        memory_limit_bytes: Some(megabytes << 20),
        ..EvalConfig::default()
    };
    Seuil::compile(expression)
        .and_then(|s| s.evaluate_with_config(input, &config))
        .unwrap_or_else(|e| panic!("{expression}: {e}"))
}

/// Results hold every number as a float.
fn floats(value: Value) -> Value {
    match value {
        Value::Number(n) => json!(n.as_f64()),
        Value::Array(items) => items.into_iter().map(floats).collect(),
        Value::Object(map) => map.into_iter().map(|(k, v)| (k, floats(v))).collect(),
        other => other,
    }
}

fn records(count: usize, groups: usize) -> Value {
    (0..count)
        .map(|i| json!({"k": format!("g{}", i % groups), "a": i}))
        .collect()
}

#[test]
fn a_record_without_the_key_belongs_to_no_group() {
    let data = json!([{"k": "x", "a": 1}, {"a": 5}, {"k": "y"}, {"k": "x", "a": 2}]);
    for (expression, expected) in [
        ("${k: $count($)}", json!({"x": 2, "y": 1})),
        ("${k: $sum(a)}", json!({"x": 3})),
        ("${k: a}", json!({"x": [1, 2]})),
        ("${nope: a}", json!({})),
        ("$[a > 9]{k: $count($)}", json!({})),
        ("nope{k: $count($)}", json!({})),
        ("{nope: 1, \"b\": 2}", json!({"b": 2})),
        // With a position binding the items are tuples.
        ("$#$i{k: $count($)}", json!({"x": 2, "y": 1})),
    ] {
        assert_eq!(
            eval(expression, &data).unwrap(),
            floats(expected),
            "{expression}"
        );
    }
}

#[test]
fn a_key_that_is_not_text_is_still_an_error() {
    let data = json!([{"k": null, "n": 1, "b": true}]);
    for expression in ["${k: 1}", "${n: 1}", "${b: 1}", "$#$i{n: 1}"] {
        let error = eval(expression, &data).unwrap_err();
        assert_eq!(error.code(), "T1003", "{expression}");
    }
}

#[test]
fn two_pairs_with_the_same_key_are_still_an_error() {
    let data = json!([{"k": "x"}, {"k": "y"}]);
    let error = eval("${k: 1, \"y\": 2}", &data).unwrap_err();
    assert_eq!(error.code(), "D1009");
}

/// A group of one is the item itself; from the second on, items are appended
/// the way `$append` does, which opens arrays.
#[test]
fn items_that_are_arrays_are_appended_one_level() {
    let data = json!({"r": [[1, 2], [3, [4]], 5]});
    for (expression, expected) in [
        ("r{\"g\": $}", json!({"g": [1, 2, 3, [4], 5]})),
        ("r{\"g\": $count($)}", json!({"g": 5})),
        ("r[0]{\"g\": $}", json!({"g": [1, 2]})),
    ] {
        assert_eq!(
            eval(expression, &data).unwrap(),
            floats(expected),
            "{expression}"
        );
    }
}

/// Each item added to a group used to copy the group: 134 MB for this input.
#[test]
fn a_large_group_takes_memory_in_proportion_to_its_size() {
    let result = within(16, "${k: $count($)}", &records(8_000, 4));
    assert_eq!(
        result,
        floats(json!({"g0": 2000, "g1": 2000, "g2": 2000, "g3": 2000}))
    );
}

/// In a path the body of the function sees the whole document, so each object
/// it builds groups every record. This took more than 1 GB for 2,000 records.
#[test]
fn a_function_that_builds_objects_in_a_path_stays_small() {
    let result = within(
        64,
        "$each(${k: $count($)}, function($n, $k) { {\"k\": $k, \"n\": $n} })^(>n, k)[0]",
        &records(2_000, 100),
    );
    assert_eq!(result, floats(json!({"k": "g0", "n": 20})));
}

#[test]
fn many_groups_keep_their_order_and_their_items() {
    // With a position binding the items are tuples, grouped by other code.
    for expression in ["${k: a}", "$#$i{k: a}"] {
        let result = eval(expression, &records(6_000, 3_000)).unwrap();
        let groups = result.as_object().unwrap();
        assert!(
            groups
                .keys()
                .eq(&(0..3_000).map(|i| format!("g{i}")).collect::<Vec<_>>()),
            "{expression}"
        );
        assert_eq!(result["g2999"], floats(json!([2999, 5999])), "{expression}");
    }
}
