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

/// (expression, uses the document as input, evaluates without error)
const CASES: &[(&str, bool, bool)] = &[
    // Native function bindings alone
    ("1 + 2", false, true),
    // Objects from the input and from bindings
    ("$count($doc.items[labels.stage = 'review'])", true, true),
    ("$count(items)", true, true),
    // Objects built during evaluation
    ("items.{'i': id, 'n': author.name}", true, true),
    ("items{labels.stage: $count(id)}", true, true),
    ("$keys($merge(items.author))", true, true),
    (
        "$each($sift(items[0], function($v, $k) { $k != 'id' }), function($v, $k) { $k })",
        true,
        true,
    ),
    // An object large enough to need the hash index
    ("$count($keys($merge(items.{id: body})))", true, true),
    // Lambdas, closures, function chains, tail calls
    ("$map([1, 2, 3], function($x) { $x * 2 })", false, true),
    (
        "($f := function($n) { function($x) { $x + $n } }; $map([1, 2, 3], $f(2)))",
        false,
        true,
    ),
    ("' a ' ~> $uppercase ~> $trim", false, true),
    (
        "($loop := function($n) { $n = 0 ? 0 : $loop($n - 1) }; $loop(50))",
        false,
        true,
    ),
    (
        "$sort(items, function($a, $b) { $a.id < $b.id })[0].id",
        true,
        true,
    ),
    // Functions as values: composition, partial application
    ("($f := $trim ~> $uppercase; $f(' a '))", false, true),
    (
        "($add := function($a, $b) { $a + $b }; $map([1, 2, 3], $add(?, 1)))",
        false,
        true,
    ),
    (
        "($firstn := $substring(?, 0, ?); $firstn(?, 5)('Hello World'))",
        false,
        true,
    ),
    // Regexes
    ("'abcabc' ~> /b(c)/", false, true),
    ("$match('abcabc', /b(c)/)", false, true),
    (
        "$replace('abcabc', /b/, function($m) { $m.match & 'x' })",
        false,
        true,
    ),
    // Transformers
    ("$ ~> |items|{'x': 1}, ['body']|", true, true),
    // `$eval` compiles a syntax tree mid-evaluation, which no arena owns.
    ("$sum([1, 2, 3].$eval('$ * 2'))", false, true),
    (
        "($f := $eval('function($x) { $x + 1 }'); $f(1))",
        false,
        true,
    ),
    ("$eval('1 +')", false, false),
    // Signatures: arguments from the context, wrapped, and refused.
    ("items.id.$string()", true, true),
    ("$sum(1) + function($x)<n:n>{ $x }(2)", false, true),
    ("$uppercase(1)", false, false),
    (
        "$formatNumber(1234.5, '#,##0.00') & $formatInteger(12, 'w')",
        false,
        true,
    ),
    // Evaluations that end in an error
    ("$string(1, 2, 3, 4)", false, false),
    (
        "$map([1, 2], function($x) { $x.a.b + $string(1, 2, 3) })",
        false,
        false,
    ),
    ("items.($undefined_function(id))", true, false),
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

    let compiled: Vec<(&str, Seuil, &Value, bool)> = CASES
        .iter()
        .map(|&(source, uses_doc, succeeds)| {
            let input = if uses_doc { &doc } else { &Value::Null };
            (source, Seuil::compile(source).unwrap(), input, succeeds)
        })
        .collect();

    // A case that fails early would leave the heap clean without exercising
    // the code it is here for, so every outcome is checked.
    let run = |source: &str, expr: &Seuil, input: &Value, succeeds: bool| {
        let result = expr.evaluate_with_config_and_bindings(input, &config, Some(&bindings));
        assert_eq!(result.is_ok(), succeeds, "`{source}` gave {result:?}");
    };

    // Evaluate once before measuring, so one-time setup (thread-local hasher
    // seeds, lazily compiled regexes) is not counted.
    for &(source, ref expr, input, succeeds) in &compiled {
        run(source, expr, input, succeeds);
    }

    let _profiler = dhat::Profiler::builder().testing().build();

    for &(source, ref expr, input, succeeds) in &compiled {
        let before = dhat::HeapStats::get();
        for _ in 0..5 {
            run(source, expr, input, succeeds);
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
