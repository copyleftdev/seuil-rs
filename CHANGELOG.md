# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0] - Unreleased

### Added

- Opt-in `bigdecimal` feature for decimal arithmetic, numeric functions, and
  arbitrary-precision JSON numbers. Numeric functions also accept decimal strings
  and return strings when given string operands (issue #1).
- Precision regression tests and CI coverage with the feature enabled and disabled.
- Partial application with `?` placeholders, for lambdas and built-in
  functions: `$add(?, 2)`, `$substring(?, 0, ?)`. Errors `T1007` and `T1008`
  report an attempt to partially apply a non-function.
- A regex can be applied with `~>`: `name ~> /hat/i` gives the first match, or
  nothing.
- `Evaluator::with_memory_limit` and `Evaluator::evaluate_input`.
- `EvalConfig::max_stack_bytes` (default 1 MiB) and `Error::StackLimitExceeded`:
  evaluation that uses more native stack than this returns an error instead
  of overflowing the stack.
- `EvalConfig::max_nesting` (default 128) and `Error::NestingLimitExceeded`:
  an expression can no longer build a value nested so deeply that comparing,
  serializing or returning it overflows the stack.

- `$formatNumber`, `$formatInteger`, `$parseInteger` and `$formatBase`.
- `$eval`, with errors `D3120` and `D3121`. The evaluated text runs under the
  limits of the expression that calls it.
- `$encodeUrl`, `$encodeUrlComponent`, `$decodeUrl` and `$decodeUrlComponent`.
- Function signatures. Every built-in checks its arguments against its
  JSONata signature (`T0410`, `T0411`, `T0412`) and takes the context value
  for an argument its signature allows to be left out, and a lambda can
  declare one: `function($x)<n:n>{ ... }`. `seuil::signature` holds the
  parser and the matcher.
- The parent operator `%`. An expression in which the parent cannot be
  worked out fails to compile with `S0217`.
- `Seuil::evaluate_without_input`, and `evaluator::engine::EvalStore`, which
  owns what `$eval` compiles.
- `$match` accepts a matcher function, `$number` reads `0x`, `0o` and `0b`
  literals, and `$reduce` passes the index and the array to a function that
  takes them.

### Changed

- `Seuil::evaluate_empty` evaluates with no input: the context value is
  undefined. It was `null`.
- `$map` and `$filter` give a sequence, as in JSONata: a single result is
  that value, not an array of one.
- `$sift` passes the object as the third argument, and gives nothing when it
  keeps nothing.
- `Value::NativeFn` has a `signature` field, `Value::Array` holds an `Items`
  instead of a `Vec`, and `AstKind::Parent` carries a label. `Ast` has
  `ancestors`, and its `seeking_parent` is a list.
- 336 more cases of the official test suite pass: 1,603 of 1,605. The harness
  did not read cases that keep their expression in a separate file, so 25
  were never run and the total was reported as 1,580.

### Fixed

- An item without the group's key is left out of the groups, as in JSONata;
  it was the error `T1003`. A key that is `null`, a number or a boolean still
  is that error.
- Grouping copied a group for every item added to it, so memory grew with the
  square of the group's size. An object built inside a function in a path
  groups the function's whole context, so `$map(...).x` with such a function
  could take gigabytes for a few thousand records. Many distinct keys no
  longer take quadratic time either.
- `$sort` used native stack for every item, so sorting a few thousand items
  with a function failed with `U1001`.
- Grouping after an expression that is not a path (`$x{key: value}`) was
  ignored.
- The wildcard `*` over an array of arrays skipped the inner items.
- `[[` and `]]` next to a component in a date picture.
- A lone `!` and an unfinished expression report `S0204` and `S0207`.
- Endless or very deep tail recursion overflowed the native stack and aborted
  the process. Tail calls now run in a loop, so `($f := function() { $f() };
  $f())` stops at the time limit with an error.
- Recursion through the callback of `$map`, `$reduce`, `$sort` and other
  built-ins, or through a chain of partial applications, did not count
  toward the depth limit, and overflowed the stack with the default
  configuration.
- A function whose last expression is a partial application (`$f(?)`)
  failed with `U9999`.
- Closures are lexically scoped. A function defined in a nested block can
  call itself after the block has returned, a function named like a built-in
  recurses into itself, and a function no longer sees its caller's variables.
- `EvalConfig::max_depth: None` now means no depth limit, as documented. It
  was treated as 1000.
- A top-level array input is treated as one value, as in JSONata: `phone[0]`
  over an array of records gives the first phone of them all, and a predicate
  on a path step applies to each item (`$.phone[0]`, `[...].a[0].b`).
- The official test suite only reported its results. It now fails on any
  failing case, and 211 cases that already passed moved out of `skip/`
  (1,267 of 1,580 pass; the documentation said 99.6%).
- `EvalConfig::memory_limit_bytes` was ignored. It is now enforced and returns
  `Error::MemoryLimitExceeded`.
- Chaining two functions (`$trim ~> $uppercase`) through the `Seuil` API called
  the right function with the left one as its argument instead of composing
  them.
- Every evaluation leaked heap memory: object tables and keys, native function
  names, and the AST copies held by lambdas, regexes and transformers were never
  freed, because the arena does not run destructors. No `Value` variant owns
  memory outside the arena any more (issue #3).

### Changed

- `Value::Object` holds the new arena-backed `ObjectMap` in place of
  `IndexMap<String, _>`, and `Value::entries()` yields `(&str, &Value)` pairs.
- `Value::Lambda`, `Value::Regex` and `Value::Transformer` borrow their AST from
  the compiled expression, and `Value::NativeFn::name` is a `&str`.
- `Evaluator::new` takes the chain AST as `Option<&Ast>`, and
  `Evaluator::evaluate` requires the AST to outlive the arena borrow.
- `indexmap` is no longer a dependency.
- The minimum supported Rust version is 1.88, and CI checks it. The declared
  1.77 had stopped building: the `regress` dependency needs 1.88.
- `Value` has a new `Partial` variant, and `Error` has four new variants.
- `Value::Array` holds `Items`, which reads like a slice, in place of a
  `bumpalo` vector.
- `Value::Lambda` holds the frame it was created in (`env`) in place of a copy
  of the bindings (`captures`). `ScopeStack::new` takes the arena.
- `EvalConfig` has two new fields, so code that lists every field must add it or
  use `..Default::default()`.

## [0.1.0] - 2026-04-04

### Added

- Complete JSONata expression parser (Pratt parser with all operators)
- Arena-allocated evaluator engine with zero unsafe code
- 47 built-in functions across 8 categories (string, numeric, array, object, HOF, datetime, type, URL)
- Higher-order functions: `$map`, `$filter`, `$reduce`, `$single`, `$each`, `$sift`
- Stack-based scoping (replaces `Rc<RefCell<HashMap>>` from jsonata-rs)
- Fast-path JSON input via direct `serde_json::Value` conversion
- Expression compilation: `Seuil::compile()` + `evaluate()`
- Ergonomic public API: `evaluate()`, `evaluate_str()`, `evaluate_empty()`
- Injectable `Environment` trait for deterministic simulation testing
- `MockEnvironment` with seed-based deterministic clock and RNG
- `EvalConfig` with depth limits, time limits, and custom environments
- VOPR campaign harness (10K+ seed verification)
- Chaos testing (9 fault injection categories)
- Property-based testing via proptest (5 properties, ~14K generated cases)
- Fuzzing infrastructure (libfuzzer targets, corpus, dictionary)
- GitHub Actions CI: test, clippy, fmt, VOPR, chaos, fuzzing
- Parent operator (`%`) support (was `unimplemented!()` in jsonata-rs)
- Transform expressions via clone-and-rebuild (no UB)
- Tail-call optimization trampoline

### Security

- `#![forbid(unsafe_code)]` enforced at crate level
- No `unimplemented!()` or `todo!()` — all paths return proper errors
- Resource limits (depth, time) prevent denial-of-service
- All panics eliminated from parser and evaluator
