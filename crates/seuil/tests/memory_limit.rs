//! `EvalConfig::memory_limit_bytes` stops an evaluation that needs too much
//! memory.

use serde_json::json;
use seuil::{Error, EvalConfig, Seuil};

fn config(limit: Option<usize>) -> EvalConfig<'static> {
    EvalConfig {
        memory_limit_bytes: limit,
        ..Default::default()
    }
}

#[test]
fn growth_past_the_limit_is_stopped() -> seuil::Result<()> {
    // Builds a 20,000-element array of strings, a few megabytes of values.
    let expr = Seuil::compile("[1..20000].($string($) & '-padding-padding-padding')")?;
    let input = json!(null);

    let result = expr.evaluate_with_config(&input, &config(Some(256 * 1024)));
    assert!(matches!(
        result,
        Err(Error::MemoryLimitExceeded { limit_bytes }) if limit_bytes == 256 * 1024
    ));
    assert_eq!(result.unwrap_err().code(), "U1002");

    // The same expression fits in a generous limit, and with no limit.
    let generous = expr.evaluate_with_config(&input, &config(Some(256 * 1024 * 1024)))?;
    assert_eq!(generous.as_array().map(Vec::len), Some(20_000));
    let unlimited = expr.evaluate_with_config(&input, &config(None))?;
    assert_eq!(unlimited, generous);
    Ok(())
}

#[test]
fn input_larger_than_the_limit_is_rejected() -> seuil::Result<()> {
    let items: Vec<_> = (0..5_000)
        .map(|i| json!({"id": i, "name": format!("item-{i}")}))
        .collect();
    let input = json!({ "items": items });
    let expr = Seuil::compile("$count(items)")?;

    assert!(matches!(
        expr.evaluate_with_config(&input, &config(Some(64 * 1024))),
        Err(Error::MemoryLimitExceeded { .. })
    ));
    assert_eq!(
        expr.evaluate_with_config(&input, &config(Some(64 * 1024 * 1024)))?,
        json!(5000.0)
    );
    Ok(())
}

#[test]
fn small_evaluations_fit_in_a_small_limit() -> seuil::Result<()> {
    let expr = Seuil::compile("a + b")?;
    assert_eq!(
        expr.evaluate_with_config(&json!({"a": 1, "b": 2}), &config(Some(64 * 1024)))?,
        json!(3.0)
    );
    Ok(())
}
