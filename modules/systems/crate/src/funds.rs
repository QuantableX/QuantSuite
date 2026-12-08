//! Funds: one amount split across several Manual systems. Saved with the systems' own store; the calculation is the
//! engine's (`rotation_lab/funds.py`). No orders: a fund plans and evaluates.

use std::time::Duration;

use serde_json::{json, Map, Value};
use tauri::State;

use crate::{with_restriction, EngineManager, Store};

pub(crate) const METHODS: [&str; 9] = [
    "equal", "fixed", "profit", "sharpe", "sortino", "return_drawdown", "inverse_volatility", "kelly", "combined",
];
const REBALANCES: [&str; 4] = ["never", "weekly", "monthly", "quarterly"];
const LOOKBACKS: [i64; 4] = [30, 90, 180, 365];
const KELLY_FRACTIONS: [f64; 3] = [0.25, 0.5, 1.0];
/// One backtest per member at most; a member whose settings did not change answers from the engine's memory.
pub(crate) const FUND_TIMEOUT: Duration = Duration::from_secs(4 * 3600);

fn text_of<'a>(fund: &'a Value, key: &str) -> Option<&'a str> {
    fund.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// A fund as the store keeps it, or what is wrong with it. `known` says whether a system exists.
pub(crate) fn validate(fund: &Value, known: impl Fn(&str) -> bool, new_id: String, today: String) -> Result<Value, String> {
    let name = text_of(fund, "name").ok_or("A fund needs a name.")?;
    if name.chars().count() > 80 {
        return Err("A fund's name can have at most 80 characters.".into());
    }
    let amount = fund.get("amount").and_then(Value::as_f64).filter(|a| a.is_finite() && *a > 0.0).ok_or("A fund needs an amount above 0.")?;
    let monthly = match fund.get("monthlyDeposit") {
        None | Some(Value::Null) => 0.0,
        Some(v) => v.as_f64().filter(|m| m.is_finite() && *m >= 0.0).ok_or("The monthly deposit must be 0 or more.")?,
    };
    let members: Vec<String> = fund
        .get("members")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default();
    if members.is_empty() {
        return Err("A fund needs at least one system.".into());
    }
    let mut seen = std::collections::HashSet::new();
    for id in &members {
        if !seen.insert(id.as_str()) {
            return Err("A system can only be in a fund once.".into());
        }
        if !known(id) {
            return Err(format!("Unknown system {id}."));
        }
    }
    let method = text_of(fund, "method").unwrap_or("equal");
    if !METHODS.contains(&method) {
        return Err(format!("Unknown method {method}."));
    }
    let lookback = fund.get("lookbackDays").and_then(Value::as_i64).unwrap_or(180);
    if !LOOKBACKS.contains(&lookback) {
        return Err("The lookback must be 30, 90, 180 or 365 days.".into());
    }
    let rebalance = text_of(fund, "rebalance").unwrap_or("monthly");
    if !REBALANCES.contains(&rebalance) {
        return Err("Rebalance must be never, weekly, monthly or quarterly.".into());
    }
    let cap = fund.get("capPct").and_then(Value::as_f64).unwrap_or(50.0);
    if !cap.is_finite() || !(1.0..=100.0).contains(&cap) {
        return Err("The cap must be between 1% and 100%.".into());
    }
    let kelly = fund.get("kellyFraction").and_then(Value::as_f64).unwrap_or(0.25);
    if !KELLY_FRACTIONS.contains(&kelly) {
        return Err("The Kelly fraction must be 1/4, 1/2 or full.".into());
    }
    let mut fixed = Map::new();
    let mut fixed_total = 0.0;
    if let Some(shares) = fund.get("fixedPct").and_then(Value::as_object) {
        for (id, share) in shares.iter().filter(|(id, _)| members.iter().any(|m| m == *id)) {
            let share = share.as_f64().filter(|s| s.is_finite() && *s >= 0.0).ok_or("A fixed share must be 0% or more.")?;
            fixed_total += share;
            fixed.insert(id.clone(), json!(share));
        }
    }
    if fixed_total > 100.000001 {
        return Err("The fixed shares add up to more than 100%.".into());
    }
    if method == "fixed" && fixed_total <= 0.0 {
        return Err("Fixed % needs a share for at least one system.".into());
    }
    let day = |text: &str, what: &str| {
        chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|_| format!("The {what} must be a date (YYYY-MM-DD)."))
    };
    // The backtest window. A fund saved before it existed has none, and its members keep their own windows.
    // Without an end it runs through today, whichever day that is.
    let window = match (text_of(fund, "startDate"), text_of(fund, "endDate")) {
        (None, None) => None,
        (Some(start), end) => {
            let first = day(start, "backtest start")?;
            let last = match end {
                Some(end) => Some(day(end, "backtest end")?),
                None => None,
            };
            let today_day = day(&today, "date")?;
            if last.unwrap_or(today_day) <= first {
                return Err("The backtest end must be after its start.".into());
            }
            if last.is_some_and(|l| l > today_day) {
                return Err("The backtest end cannot be after today.".into());
            }
            Some((start.to_string(), end.map(String::from)))
        }
        (None, Some(_)) => return Err("A backtest window needs a start.".into()),
    };
    let live_start = text_of(fund, "liveStartDate").map(String::from).unwrap_or(today);
    day(&live_start, "live start")?;
    let id = text_of(fund, "id").map(String::from).unwrap_or(new_id);
    let mut saved = json!({
        "id": id,
        "name": name,
        "amount": amount,
        "monthlyDeposit": monthly,
        "members": members,
        "method": method,
        "lookbackDays": lookback,
        "rebalance": rebalance,
        "capPct": cap,
        "kellyFraction": kelly,
        "fixedPct": fixed,
        "liveStartDate": live_start,
    });
    if let Some((start, end)) = window {
        saved["startDate"] = json!(start);
        if let Some(end) = end {
            saved["endDate"] = json!(end);
        }
    }
    Ok(saved)
}

#[tauri::command(async)]
pub(crate) fn list_funds(store: State<'_, Store>) -> Result<Vec<Value>, String> {
    store.data.lock().map(|s| s.funds.clone()).map_err(|e| format!("Lock funds: {e}"))
}

#[tauri::command(async)]
pub(crate) fn save_fund(fund: Value, store: State<'_, Store>) -> Result<Value, String> {
    store.update(|data| {
        let saved = validate(
            &fund,
            |id| data.systems.iter().any(|s| s.id == id),
            uuid::Uuid::new_v4().to_string(),
            chrono::Utc::now().format("%Y-%m-%d").to_string(),
        )?;
        match data.funds.iter_mut().find(|f| f.get("id") == saved.get("id")) {
            Some(existing) => *existing = saved.clone(),
            None => data.funds.push(saved.clone()),
        }
        Ok(saved)
    })
}

#[tauri::command(async)]
pub(crate) fn delete_fund(fund_id: String, store: State<'_, Store>) -> Result<(), String> {
    store.update(|data| {
        data.funds.retain(|f| f.get("id").and_then(Value::as_str) != Some(fund_id.as_str()));
        Ok(())
    })
}

/// What the engine needs for one run: each member's name and settings, and the systems deleted since.
pub(crate) fn run_params(fund: &Value, data: &crate::PersistedStore, live: bool) -> Value {
    let mut members = Vec::new();
    let mut removed = Vec::new();
    for id in fund.get("members").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        match data.systems.iter().find(|s| s.id == id) {
            Some(system) => {
                let config = data.system_configs.get(id).cloned().unwrap_or_else(|| crate::default_run_config(id));
                members.push(json!({ "id": id, "name": system.name, "config": with_restriction(id, config) }));
            }
            None => removed.push(id.to_string()),
        }
    }
    json!({
        "members": members,
        "removed": removed,
        "amount": fund.get("amount"),
        "monthlyDeposit": fund.get("monthlyDeposit").cloned().unwrap_or(json!(0.0)),
        "live": live,
        "liveStartDate": fund.get("liveStartDate"),
        "startDate": fund.get("startDate"),
        "endDate": fund.get("endDate"),
        "rule": fund,
    })
}

#[tauri::command]
pub(crate) async fn run_fund(
    fund_id: String,
    live: Option<bool>,
    full: Option<bool>,
    store: State<'_, Store>,
    engine: State<'_, EngineManager>,
) -> Result<Value, String> {
    let params = {
        let data = store.data.lock().map_err(|e| format!("Lock funds: {e}"))?;
        let fund = data
            .funds
            .iter()
            .find(|f| f.get("id").and_then(Value::as_str) == Some(fund_id.as_str()))
            .ok_or_else(|| format!("Unknown fund {fund_id}."))?;
        run_params(fund, &data, live.unwrap_or(false))
    };
    let mgr = engine.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || mgr.request("fund", params, FUND_TIMEOUT))
        .await
        .map_err(|e| e.to_string())??;
    // An agent gets the summary unless it asks for `full`; the UI always does.
    Ok(crate::agent_summary::for_caller(result, full))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fund() -> Value {
        json!({ "name": "Core", "amount": 500.0, "members": ["a", "b"], "method": "sharpe", "lookbackDays": 90,
                "rebalance": "weekly", "capPct": 40.0, "kellyFraction": 0.5 })
    }

    fn check(value: &Value) -> Result<Value, String> {
        validate(value, |id| id == "a" || id == "b", "new-id".into(), "2026-11-06".into())
    }

    #[test]
    fn a_valid_fund_is_kept_and_completed() {
        let saved = check(&fund()).unwrap();
        assert_eq!(saved["id"], "new-id");
        assert_eq!(saved["liveStartDate"], "2026-11-06");
        assert_eq!(saved["lookbackDays"], 90);
        assert_eq!(saved["capPct"], 40.0);
        // Saving it again keeps its id and start.
        let again = validate(&saved, |_| true, "other".into(), "2030-01-01".into()).unwrap();
        assert_eq!(again["id"], "new-id");
        assert_eq!(again["liveStartDate"], "2026-11-06");
    }

    #[test]
    fn defaults_fill_what_is_missing() {
        let saved = check(&json!({ "name": "x", "amount": 1, "members": ["a"] })).unwrap();
        assert_eq!(saved["method"], "equal");
        assert_eq!(saved["rebalance"], "monthly");
        assert_eq!(saved["lookbackDays"], 180);
        assert_eq!(saved["capPct"], 50.0);
        assert_eq!(saved["kellyFraction"], 0.25);
        assert_eq!(saved["monthlyDeposit"], 0.0);
    }

    #[test]
    fn the_backtest_window_is_kept_checked_and_sent_to_the_engine() {
        let mut f = fund();
        f["startDate"] = json!("2023-01-01");
        f["endDate"] = json!("2026-11-06");
        let saved = check(&f).unwrap();
        assert_eq!((saved["startDate"].as_str(), saved["endDate"].as_str()), (Some("2023-01-01"), Some("2026-11-06")));
        let data: crate::PersistedStore = serde_json::from_value(json!({ "systems": [] })).unwrap();
        let params = run_params(&saved, &data, false);
        assert_eq!((params["startDate"].as_str(), params["endDate"].as_str()), (Some("2023-01-01"), Some("2026-11-06")));
        // An end before the start, an end after today.
        for (start, end) in [("2024-05-01", "2024-04-30"), ("2024-05-01", "2026-11-07")] {
            let mut bad = fund();
            bad["startDate"] = json!(start);
            bad["endDate"] = json!(end);
            assert!(check(&bad).is_err(), "{start}..{end} passed");
        }
        // A fund from before the window keeps none.
        assert!(check(&fund()).unwrap().get("startDate").is_none());
        // A start without an end runs through today, and stays without an end.
        let mut open = fund();
        open["startDate"] = json!("2024-05-01");
        let saved = check(&open).unwrap();
        assert!(saved.get("endDate").is_none());
        assert!(run_params(&saved, &data, false)["endDate"].is_null());
        let mut no_start = fund();
        no_start["endDate"] = json!("2025-01-01");
        assert!(check(&no_start).is_err());
    }

    #[test]
    fn a_monthly_deposit_is_kept_and_sent_to_the_engine() {
        let mut f = fund();
        f["monthlyDeposit"] = json!(100);
        let saved = check(&f).unwrap();
        assert_eq!(saved["monthlyDeposit"], 100.0);
        let data: crate::PersistedStore = serde_json::from_value(json!({ "systems": [] })).unwrap();
        assert_eq!(run_params(&saved, &data, false)["monthlyDeposit"], 100.0);
        // A fund saved before deposits existed runs without one.
        assert_eq!(run_params(&fund(), &data, false)["monthlyDeposit"], 0.0);
    }

    #[test]
    fn a_wrong_fund_is_refused() {
        for (key, value) in [
            ("name", json!("  ")),
            ("amount", json!(0)),
            ("amount", json!(-5)),
            ("members", json!([])),
            ("members", json!(["a", "a"])),
            ("members", json!(["ghost"])),
            ("method", json!("luck")),
            ("lookbackDays", json!(45)),
            ("rebalance", json!("daily")),
            ("capPct", json!(0)),
            ("capPct", json!(150)),
            ("kellyFraction", json!(0.3)),
            ("liveStartDate", json!("soon")),
            ("monthlyDeposit", json!(-1)),
            ("monthlyDeposit", json!("ten")),
            ("startDate", json!("2025-02-30")),
        ] {
            let mut bad = fund();
            bad[key] = value.clone();
            assert!(check(&bad).is_err(), "{key} = {value} passed");
        }
    }

    #[test]
    fn fixed_shares_are_checked() {
        let mut f = fund();
        f["method"] = json!("fixed");
        assert!(check(&f).is_err(), "no shares");
        f["fixedPct"] = json!({ "a": 60, "b": 50 });
        assert!(check(&f).is_err(), "above 100%");
        f["fixedPct"] = json!({ "a": 60, "b": 30, "gone": 5 });
        let saved = check(&f).unwrap();
        assert_eq!(saved["fixedPct"], json!({ "a": 60.0, "b": 30.0 }));
    }

    #[test]
    fn the_run_uses_each_members_settings_and_names_a_deleted_one() {
        let mut data: crate::PersistedStore = serde_json::from_value(json!({ "systems": [] })).unwrap();
        data.systems = serde_json::from_value(json!([{ "id": "a", "name": "Alpha", "short": "A", "status": "ready", "description": "" }])).unwrap();
        data.system_configs.insert("a".into(), json!({ "topN": 5 }));
        let params = run_params(&json!({ "amount": 500, "members": ["a", "gone"], "liveStartDate": "2026-11-06" }), &data, true);
        assert_eq!(params["members"][0]["name"], "Alpha");
        assert_eq!(params["members"][0]["config"]["topN"], 5);
        assert_eq!(params["removed"], json!(["gone"]));
        assert_eq!(params["live"], true);
    }
}
