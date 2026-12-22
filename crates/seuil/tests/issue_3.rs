//! Issue #3: values in the evaluation arena must not own heap memory.
//!
//! The arena never runs destructors, so anything a `Value` keeps on the global
//! heap is leaked on every evaluation. This test evaluates a range of
//! expressions repeatedly and requires the heap to end exactly where it began.
//!
//! The profiler is global to the process, so this file holds a single test.

use serde_json::{json, Map, Value};
use seuil::{EvalConfig, Seuil};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

/// (expression, uses the document as input)
const CASES: &[(&str, bool)] = &[
    // Native function bindings alone
    ("1 + 2", false),
    // Objects from the input and from bindings
    ("$count($doc.items[labels.stage = 'review'])", true),
    ("$count(items)", true),
    // Objects built during evaluation
    ("items.{'i': id, 'n': author.name}", true),
    ("items{labels.stage: $count(id)}", true),
    ("$keys($merge(items.author))", true),
    (
        "$each($sift(items[0], function($v, $k) { $k != 'id' }), function($v, $k) { $k })",
        true,
    ),
    // An object large enough to need the hash index
    ("$count($keys($merge(items.{id: body})))", true),
    // Lambdas, closures, partial application, composition, tail calls
    ("$map([1, 2, 3], function($x) { $x * 2 })", false),
    (
        "($f := function($n) { function($x) { $x + $n } }; $map([1, 2, 3], $f(2)))",
        false,
    ),
    (
        "($add := function($a, $b) { $a + $b }; $inc := $add(?, 1); $inc(5))",
        false,
    ),
    ("($f := $uppercase ~> $trim; $f(' a '))", false),
    (
        "($loop := function($n) { $n = 0 ? 0 : $loop($n - 1) }; $loop(50))",
        false,
    ),
    (
        "$sort(items, function($a, $b) { $a.id < $b.id })[0].id",
        true,
    ),
    // Regexes
    ("$match('abcabc', /b(c)/)", false),
    (
        "$replace('abcabc', /b/, function($m) { $m.match & 'x' })",
        false,
    ),
    // Transformers
    ("$ ~> |items|{'x': 1}, ['body']|", true),
    // Evaluations that end in an error
    ("$string(1, 2, 3, 4)", false),
    ("items.($undefined_function(id))", true),
];

#[test]
fn evaluation_leaves_nothing_on_the_heap() {
    let items: Vec<Value> = (0..50)
        .map(|i| {
            json!({
                "id": format!("id_{i:04}"),
                "author": {"kind": "user", "name": format!("name-{i}")},
                "labels": {"stage": "review", "team": "core"},
                "body": format!("item {i} with some words in it"),
            })
        })
        .collect();
    let doc = json!({"key": "K-1", "items": items});
    let mut bindings = Map::new();
    bindings.insert("doc".to_string(), doc.clone());
    let config = EvalConfig::default();

    let compiled: Vec<(&str, Seuil, &Value)> = CASES
        .iter()
        .map(|&(source, uses_doc)| {
            let input = if uses_doc { &doc } else { &Value::Null };
            (source, Seuil::compile(source).unwrap(), input)
        })
        .collect();

    // Evaluate once before measuring, so one-time setup (thread-local hasher
    // seeds, lazily compiled regexes) is not counted.
    for (_, expr, input) in &compiled {
        let _ = expr.evaluate_with_config_and_bindings(input, &config, Some(&bindings));
    }

    let _profiler = dhat::Profiler::builder().testing().build();

    for (source, expr, input) in &compiled {
        let before = dhat::HeapStats::get();
        for _ in 0..5 {
            let _ = expr.evaluate_with_config_and_bindings(input, &config, Some(&bindings));
        }
        let after = dhat::HeapStats::get();

        assert_eq!(
            (after.curr_blocks, after.curr_bytes),
            (before.curr_blocks, before.curr_bytes),
            "`{source}` left {} bytes in {} allocations behind",
            after.curr_bytes as i64 - before.curr_bytes as i64,
            after.curr_blocks as i64 - before.curr_blocks as i64,
        );
    }
}
