//! What an agent gets back from a backtest, a live evaluation or a fund run
//! unless it asks for `full`: every metric, the holdings and the last trades,
//! without the per-day series.
//!
//! The full result of a 2020–2026 rotation backtest is ~2.8 MB (buy-and-hold
//! and benchmark curves alone ~2.3 MB), a live evaluation ~1 MB. pi cuts tool
//! results over 20 KB to their start and end, and the alphabetically ordered
//! metrics sat in the cut-out middle: Qwen4 could run the backtest but not
//! read its numbers (2026-12-07). The summary of that backtest is ~16 KB. The
//! UI asks for `full` and gets the engine's result unchanged.

use serde_json::{json, Map, Value};

/// Dictionaries of whole curves; their numbers stay in `metricsBenchmarks` and
/// `metricsBuyAndHold`, so the summary keeps only their names.
const SERIES_MAPS: &[&str] = &["benchmarks", "buyAndHold"];
/// Points kept from an equity curve, evenly spaced, the last one included.
const SAMPLES: usize = 40;
/// Most recent trades and holding switches kept.
const LAST: usize = 10;
/// Longer arrays shrink to their count, first and last entries.
const MAX_ARRAY: usize = 100;

pub const NOTE: &str = "Summary for agents: every metric, the holdings and the last trades. Call again with full=true for every daily series (several MB).";

/// The agent's view of an engine result; anything that is not an object is
/// returned as it is.
pub fn summarize(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = object(map);
            out.insert("agentSummary".into(), Value::String(NOTE.into()));
            Value::Object(out)
        }
        other => other,
    }
}

/// `full` unless the caller asked for the whole result.
pub fn for_caller(value: Value, full: Option<bool>) -> Value {
    if full == Some(true) {
        value
    } else {
        summarize(value)
    }
}

fn any(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(object(map)),
        Value::Array(items) => array(items),
        other => other,
    }
}

fn object(map: Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in map {
        let value = match (key.as_str(), value) {
            (name, Value::Object(series)) if SERIES_MAPS.contains(&name) => {
                Value::Array(series.keys().cloned().map(Value::String).collect())
            }
            ("equityStrategy", Value::Array(points)) => equity(&points),
            ("heldAsset", Value::Array(held)) => holdings(&held),
            ("trades", Value::Array(trades)) => last(trades),
            (_, value) => any(value),
        };
        out.insert(key, value);
    }
    out
}

fn array(items: Vec<Value>) -> Value {
    if items.len() <= MAX_ARRAY {
        return Value::Array(items.into_iter().map(any).collect());
    }
    let count = items.len();
    let first: Vec<Value> = items.iter().take(3).cloned().map(any).collect();
    let last: Vec<Value> = items.into_iter().skip(count - LAST).map(any).collect();
    json!({ "count": count, "first": first, "last": last })
}

fn last(items: Vec<Value>) -> Value {
    let count = items.len();
    let last: Vec<Value> = items.into_iter().skip(count.saturating_sub(LAST)).collect();
    json!({ "count": count, "last": last })
}

/// Start, end and up to SAMPLES evenly spaced `[time, value]` points.
fn equity(points: &[Value]) -> Value {
    let (Some(first), Some(end)) = (points.first(), points.last()) else {
        return json!({ "points": 0 });
    };
    let n = points.len();
    let step = if n > SAMPLES { (n - 1) / (SAMPLES - 1) } else { 1 }.max(1);
    let mut picks: Vec<usize> = (0..n).step_by(step).collect();
    if picks.last() != Some(&(n - 1)) {
        picks.push(n - 1);
    }
    let sampled: Vec<Value> = picks.iter().map(|&i| json!([points[i].get("time"), points[i].get("value")])).collect();
    json!({
        "points": n,
        "from": first.get("time"),
        "to": end.get("time"),
        "start": first.get("value"),
        "end": end.get("value"),
        "sampled": sampled,
    })
}

/// The current holding, `[symbol, days]` pairs (most days first; a JSON
/// object would sort its keys by name), and the last switches.
fn holdings(held: &[Value]) -> Value {
    let symbol = |h: &Value| h.get("symbol").and_then(Value::as_str).unwrap_or("none").to_string();
    let mut days: Vec<(String, u64)> = Vec::new();
    let mut switches: Vec<Value> = Vec::new();
    let mut previous: Option<String> = None;
    for h in held {
        let s = symbol(h);
        match days.iter_mut().find(|(name, _)| *name == s) {
            Some((_, count)) => *count += 1,
            None => days.push((s.clone(), 1)),
        }
        if previous.as_deref() != Some(s.as_str()) {
            switches.push(json!({ "time": h.get("time"), "symbol": s }));
            previous = Some(s);
        }
    }
    days.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    let days: Vec<Value> = days.into_iter().map(|(s, n)| json!([s, n])).collect();
    let total = switches.len();
    json!({
        "current": held.last(),
        "days": days,
        "switches": total.saturating_sub(1),
        "lastSwitches": switches.into_iter().skip(total.saturating_sub(LAST)).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backtest shaped like the engine's, 2,513 days long.
    fn backtest() -> Value {
        let days = 2513;
        let day = |i: usize| format!("D{i:04}");
        let equity: Vec<Value> = (0..days).map(|i| json!({ "time": day(i), "value": 1.0 + i as f64 })).collect();
        let held: Vec<Value> = (0..days)
            .map(|i| json!({ "time": day(i), "symbol": if i < 10 { Value::Null } else if i % 300 < 200 { json!("USD") } else { json!("SOL") } }))
            .collect();
        let trades: Vec<Value> = (0..168).map(|i| json!({ "from": day(i), "to": day(i + 1), "symbol": "SOL", "tradePct": i })).collect();
        let curve = Value::Array(equity.clone());
        json!({
            "metricsStrategy": { "netReturnMultiplier": 592.2, "cagrPct": 153.0 },
            "metricsBuyAndHold": { "BTC": { "netReturnMultiplier": 9.0 } },
            "buyAndHold": { "BTC": curve.clone(), "ETH": curve.clone() },
            "benchmarks": { "BTC EMA L/C": curve },
            "equityStrategy": equity,
            "heldAsset": held,
            "coins": [{ "symbol": "BTC" }],
            "strategies": [{ "key": "agg", "trades": trades, "equityStrategy": [], "heldAsset": [] }],
            "notes": ["kept"],
        })
    }

    #[test]
    fn a_backtest_shrinks_to_its_numbers() {
        let full = backtest();
        let size = serde_json::to_string(&full).unwrap().len();
        let summary = summarize(full);
        let text = serde_json::to_string(&summary).unwrap();
        assert!(text.len() < 20_000 && text.len() * 20 < size, "{} of {size} bytes", text.len());
        // Every metric survives unchanged; the curves keep only their names.
        assert_eq!(summary["metricsStrategy"]["netReturnMultiplier"], 592.2);
        assert_eq!(summary["metricsBuyAndHold"]["BTC"]["netReturnMultiplier"], 9.0);
        assert_eq!(summary["buyAndHold"], json!(["BTC", "ETH"]));
        assert_eq!(summary["benchmarks"], json!(["BTC EMA L/C"]));
        assert_eq!(summary["notes"], json!(["kept"]));
        assert_eq!(summary["agentSummary"], NOTE);
        // Equity: start, end and evenly spaced points, the last one included.
        let eq = &summary["equityStrategy"];
        assert_eq!((eq["points"].as_u64(), eq["start"].as_f64(), eq["end"].as_f64()), (Some(2513), Some(1.0), Some(2513.0)));
        let sampled = eq["sampled"].as_array().unwrap();
        assert!(sampled.len() <= SAMPLES + 1);
        assert_eq!(sampled.last().unwrap(), &json!(["D2512", 2513.0]));
        // Holdings: current, days per symbol (most first), last switches.
        let held = &summary["heldAsset"];
        assert_eq!(held["current"]["time"], "D2512");
        let days = held["days"].as_array().unwrap();
        assert_eq!(days[0][0], "USD", "most days first: {days:?}");
        assert!(days.windows(2).all(|w| w[0][1].as_u64() >= w[1][1].as_u64()));
        assert!(days.contains(&json!(["none", 10])));
        assert!(held["lastSwitches"].as_array().unwrap().len() <= LAST);
        // Trades inside a strategy: count and the most recent ones.
        let trades = &summary["strategies"][0]["trades"];
        assert_eq!(trades["count"], 168);
        assert_eq!(trades["last"].as_array().unwrap().last().unwrap()["tradePct"], 167);
    }

    #[test]
    fn full_returns_the_engine_result_unchanged() {
        let full = backtest();
        assert_eq!(for_caller(full.clone(), Some(true)), full);
        assert_ne!(for_caller(full.clone(), None), full);
        assert_ne!(for_caller(full.clone(), Some(false)), full);
    }

    #[test]
    fn a_live_evaluation_keeps_its_signal_and_shrinks_its_tracking() {
        let live = json!({ "best": "USD", "asOf": "2026-12-06", "scores": { "BTC": 1.0 }, "tracking": backtest(), "universe": [{ "symbol": "BTC" }] });
        let summary = summarize(live);
        assert_eq!(summary["best"], "USD");
        assert_eq!(summary["scores"]["BTC"], 1.0);
        assert_eq!(summary["tracking"]["metricsStrategy"]["cagrPct"], 153.0);
        assert_eq!(summary["tracking"]["buyAndHold"], json!(["BTC", "ETH"]));
        assert!(serde_json::to_string(&summary).unwrap().len() < 20_000);
    }

    #[test]
    fn other_long_arrays_keep_count_first_and_last() {
        let summary = summarize(json!({ "rows": (0..500).collect::<Vec<_>>(), "short": [1, 2, 3] }));
        assert_eq!(summary["rows"]["count"], 500);
        assert_eq!(summary["rows"]["first"], json!([0, 1, 2]));
        assert_eq!(summary["rows"]["last"].as_array().unwrap().last().unwrap(), 499);
        assert_eq!(summary["short"], json!([1, 2, 3]));
        assert_eq!(summarize(json!("text")), json!("text"));
    }
}
