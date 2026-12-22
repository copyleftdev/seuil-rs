# EvalConfig

`EvalConfig` controls resource limits and the environment used during expression evaluation.

## Definition

```rust
pub struct EvalConfig<'a> {
    /// Maximum recursion depth. Default: 1000.
    pub max_depth: Option<usize>,

    /// Maximum evaluation time in milliseconds. Default: 5000.
    pub time_limit_ms: Option<u64>,

    /// Maximum memory usage in bytes. Default: None (unlimited).
    pub memory_limit_bytes: Option<usize>,

    /// Maximum native stack in bytes. Default: 1 MiB.
    pub max_stack_bytes: Option<usize>,

    /// Maximum nesting of arrays and objects in a value. Default: 128.
    pub max_nesting: Option<usize>,

    /// The environment providing time, randomness, and UUIDs.
    /// Default: RealEnvironment.
    pub environment: &'a dyn Environment,
}
```

## Default Configuration

```rust
use seuil::EvalConfig;

let config = EvalConfig::default();
// max_depth: Some(1000)
// time_limit_ms: Some(5000)       -- 5 seconds
// memory_limit_bytes: None         -- unlimited
// max_stack_bytes: Some(1048576)  -- 1 MiB
// max_nesting: Some(128)
// environment: &RealEnvironment
```

The defaults are safe for most use cases. The 5-second timeout prevents runaway expressions, and the depth and stack limits together prevent stack overflows from deeply recursive expressions.

## Fields

### max_depth

Maximum recursion depth for expression evaluation. Protects against infinite recursion in recursive lambdas or deeply nested data.

Set to `None` to disable the limit (not recommended).

```rust
let config = EvalConfig {
    max_depth: Some(50),  // stricter limit
    ..Default::default()
};
```

When exceeded, returns `Error::DepthLimitExceeded` (code `U1001`).

### time_limit_ms

Maximum wall-clock time in milliseconds for a single evaluation. Protects against expressions that take too long (e.g., cartesian products on large arrays).

Set to `None` to disable the timeout.

```rust
let config = EvalConfig {
    time_limit_ms: Some(100),  // 100ms limit for latency-sensitive paths
    ..Default::default()
};
```

When exceeded, returns `Error::TimeLimitExceeded` (code `U1001`).

### max_stack_bytes

Maximum native stack, in bytes, that one evaluation may use. Deep nesting or recursion that passes it returns `Error::StackLimitExceeded` (code `U1001`) instead of overflowing the stack, which would abort the process.

Default is 1 MiB: half of the 2 MiB stack Rust gives a spawned thread. How much stack one level of recursion takes depends on the build. An optimized build uses about 750 KiB at the default depth limit of 1000, so there the depth limit comes first. An unoptimized build uses more than ten times as much per level and reaches the stack limit after roughly 30 levels of recursion.

Raise it when the calling thread has a larger stack:

```rust
let config = EvalConfig {
    max_stack_bytes: Some(6 * 1024 * 1024),  // main thread, 8 MiB stack
    ..Default::default()
};
```

### max_nesting

Maximum levels of arrays and objects nested in one another, in any value the expression produces. Past it the evaluation returns `Error::NestingLimitExceeded` (code `U1001`).

A loop can nest a value thousands of levels deep without any deep recursion: `$reduce([1..100000], function($a, $i) { {"a": $a} }, {})`. Comparing, serializing or returning such a value recurses once per level and would overflow the stack. The default of 128 is the depth `serde_json` accepts when it parses JSON text, so any document read that way fits.

The limits cover what the expression does. The input is converted before they apply: a `serde_json::Value` built in code and nested deeper than the stack allows is the caller's to avoid.

### memory_limit_bytes

Maximum memory, in bytes, for the values of one evaluation: the converted input, the bindings and everything the expression builds. The limit is checked at every evaluation step, so a single step can overshoot it before the evaluation stops.

When exceeded, returns `Error::MemoryLimitExceeded` (code `U1002`).

Default is `None` (unlimited). Set this if you are evaluating untrusted expressions.

```rust
let config = EvalConfig {
    memory_limit_bytes: Some(10 * 1024 * 1024),  // 10 MB
    ..Default::default()
};
```

When exceeded, returns `Error::MemoryLimitExceeded` (code `U1002`).

### environment

The `Environment` trait implementation providing time, randomness, and UUID generation. Default is `RealEnvironment`, which uses real system time and OS randomness.

For testing, use `MockEnvironment`:

```rust
use seuil::clock::MockEnvironment;
use seuil::EvalConfig;

let env = MockEnvironment::new(42);
let config = EvalConfig::with_environment(&env);
```

See [Deterministic Testing](./deterministic.md) for details.

## Constructor: with_environment

```rust
pub fn with_environment(env: &'a dyn Environment) -> Self
```

Create a config with a custom environment, using defaults for all other fields.

```rust
use seuil::clock::MockEnvironment;
use seuil::EvalConfig;

let env = MockEnvironment::new(0xDEAD_BEEF);
let config = EvalConfig::with_environment(&env);
assert_eq!(config.max_depth, Some(1000));  // other fields are default
```

## Examples

### Strict Limits for Untrusted Input

```rust
use seuil::{Seuil, EvalConfig};

let config = EvalConfig {
    max_depth: Some(50),
    time_limit_ms: Some(100),
    memory_limit_bytes: Some(1024 * 1024),  // 1 MB
    ..Default::default()
};

let expr = Seuil::compile(&user_expression)?;
match expr.evaluate_with_config(&user_data, &config) {
    Ok(result) => handle_result(result),
    Err(e) if e.code() == "U1001" => eprintln!("Expression too complex"),
    Err(e) if e.code() == "U1002" => eprintln!("Expression uses too much memory"),
    Err(e) => eprintln!("Evaluation error: {}", e),
}
```

### Relaxed Limits for Trusted Expressions

```rust
let config = EvalConfig {
    max_depth: None,
    time_limit_ms: None,
    memory_limit_bytes: None,
    max_stack_bytes: None,  // only if the thread's stack is large enough
    max_nesting: None,
    ..Default::default()
};
```

### Per-Request Configuration

```rust
fn handle_request(data: &serde_json::Value, timeout_ms: u64) -> seuil::Result<serde_json::Value> {
    let config = EvalConfig {
        time_limit_ms: Some(timeout_ms),
        ..Default::default()
    };
    let expr = Seuil::compile("orders[status='active']")?;
    expr.evaluate_with_config(data, &config)
}
```
