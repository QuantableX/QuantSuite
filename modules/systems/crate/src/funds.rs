//! Funds: one amount split across several Manual systems. Saved with the systems' own store; the calculation is the
//! engine's (`rotation_lab/funds.py`). QuantAlgo's Execution trades them.
//!
//! A fund holds either systems (`members`) or sub-funds (`subFunds`, card dbad98d5): other saved funds, one level
//! deep. The fund splits its money between its sub-funds by its own rule, each sub-fund between its systems by its
//! own. A sub-fund's own amount, deposit and dates are kept but unused while it is one: they come back when it leaves.

use std::collections::HashSet;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tauri::State;

use crate::{with_restriction, EngineManager, PersistedStore, Store};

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

fn strings(fund: &Value, key: &str) -> Vec<String> {
    fund.get(key)
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default()
}

pub(crate) fn id_of(fund: &Value) -> Option<&str> {
    fund.get("id").and_then(Value::as_str)
}

/// The systems a fund holds (none for a fund of sub-funds).
pub(crate) fn members_of(fund: &Value) -> Vec<String> {
    strings(fund, "members")
}

/// The funds a fund holds as sub-funds, in their order (none for a fund of systems).
pub(crate) fn sub_fund_ids(fund: &Value) -> Vec<String> {
    strings(fund, "subFunds")
}

/// Whether a fund runs as a fund of sub-funds: it holds them, or held them and lost them all (it says so on a run).
pub(crate) fn holds_sub_funds(fund: &Value) -> bool {
    fund.get("subFunds").is_some_and(Value::is_array) && members_of(fund).is_empty()
}

/// The fund that holds `id` as a sub-fund.
pub(crate) fn parent_of<'a>(funds: &'a [Value], id: &str) -> Option<&'a Value> {
    funds.iter().find(|f| id_of(f) != Some(id) && sub_fund_ids(f).iter().any(|s| s == id))
}

fn name_or<'a>(fund: Option<&'a Value>, fallback: &'a str) -> &'a str {
    fund.and_then(|f| text_of(f, "name")).unwrap_or(fallback)
}

/// A fund as the store keeps it, or what is wrong with it. `known` says whether a system exists; `others` are the
/// other saved funds (for its sub-funds, and whether it is one itself).
pub(crate) fn validate(fund: &Value, known: impl Fn(&str) -> bool, others: &[Value], new_id: String, today: String) -> Result<Value, String> {
    let name = text_of(fund, "name").ok_or("A fund needs a name.")?;
    if name.chars().count() > 80 {
        return Err("A fund's name can have at most 80 characters.".into());
    }
    let amount = fund.get("amount").and_then(Value::as_f64).filter(|a| a.is_finite() && *a > 0.0).ok_or("A fund needs an amount above 0.")?;
    let monthly = match fund.get("monthlyDeposit") {
        None | Some(Value::Null) => 0.0,
        Some(v) => v.as_f64().filter(|m| m.is_finite() && *m >= 0.0).ok_or("The monthly deposit must be 0 or more.")?,
    };
    let id = text_of(fund, "id").map(String::from).unwrap_or(new_id);
    let members = members_of(fund);
    let subs = sub_fund_ids(fund);
    let find = |fid: &str| others.iter().find(|f| id_of(f) == Some(fid));
    if !subs.is_empty() {
        if !members.is_empty() {
            return Err("A fund holds either systems or sub-funds, not both.".into());
        }
        if let Some(parent) = parent_of(others, &id) {
            return Err(format!("This fund is a sub-fund of {}: a sub-fund holds systems only.", name_or(Some(parent), "another fund")));
        }
        let mut seen = HashSet::new();
        for sub in &subs {
            if !seen.insert(sub.as_str()) {
                return Err("A fund can be a sub-fund only once.".into());
            }
            if *sub == id {
                return Err("A fund cannot be its own sub-fund.".into());
            }
            let found = find(sub).ok_or_else(|| format!("Unknown fund {sub}."))?;
            let sub_name = name_or(Some(found), sub);
            if !sub_fund_ids(found).is_empty() {
                return Err(format!("{sub_name} holds sub-funds itself: a sub-fund holds systems only."));
            }
            if let Some(other) = others.iter().find(|f| id_of(f) != Some(id.as_str()) && sub_fund_ids(f).contains(sub)) {
                return Err(format!("{sub_name} is a sub-fund of {} already.", name_or(Some(other), "another fund")));
            }
        }
    } else {
        if members.is_empty() {
            return Err("A fund needs at least one system or sub-fund.".into());
        }
        let mut seen = HashSet::new();
        for id in &members {
            if !seen.insert(id.as_str()) {
                return Err("A system can only be in a fund once.".into());
            }
            if !known(id) {
                return Err(format!("Unknown system {id}."));
            }
        }
    }
    let held: &[String] = if subs.is_empty() { &members } else { &subs };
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
        for (id, share) in shares.iter().filter(|(id, _)| held.iter().any(|m| m == *id)) {
            let share = share.as_f64().filter(|s| s.is_finite() && *s >= 0.0).ok_or("A fixed share must be 0% or more.")?;
            fixed_total += share;
            fixed.insert(id.clone(), json!(share));
        }
    }
    if fixed_total > 100.000001 {
        return Err("The fixed shares add up to more than 100%.".into());
    }
    if method == "fixed" && fixed_total <= 0.0 {
        return Err(if subs.is_empty() { "Fixed % needs a share for at least one system." } else { "Fixed % needs a share for at least one sub-fund." }.into());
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
    if !subs.is_empty() {
        saved["subFunds"] = json!(subs);
    }
    Ok(saved)
}

/// Saves `fund` into the store's funds: a new one, or the one with its id. With `parent_id` it is saved as a
/// sub-fund of that fund too, in one step (a new sub-fund made from its fund's settings).
pub(crate) fn save_into(data: &mut PersistedStore, fund: &Value, parent_id: Option<&str>, new_id: String, today: String) -> Result<Value, String> {
    let own = text_of(fund, "id").map(String::from);
    let others: Vec<Value> = data.funds.iter().filter(|f| own.is_none() || id_of(f) != own.as_deref()).cloned().collect();
    let systems: HashSet<String> = data.systems.iter().map(|s| s.id.clone()).collect();
    let saved = validate(fund, |id| systems.contains(id), &others, new_id, today)?;
    let id = id_of(&saved).unwrap_or_default().to_string();
    if let Some(pid) = parent_id {
        let parent = others.iter().find(|f| id_of(f) == Some(pid)).ok_or_else(|| format!("Unknown fund {pid}."))?;
        let parent_name = name_or(Some(parent), pid);
        if !sub_fund_ids(&saved).is_empty() {
            return Err("A sub-fund holds systems only.".into());
        }
        if !members_of(parent).is_empty() {
            return Err(format!("{parent_name} holds systems: a fund holds either systems or sub-funds."));
        }
        if parent_of(&others, pid).is_some() {
            return Err(format!("{parent_name} is a sub-fund itself: sub-funds go one level deep."));
        }
        if let Some(other) = parent_of(&others, &id).filter(|o| id_of(o) != Some(pid)) {
            return Err(format!("This fund is a sub-fund of {} already.", name_or(Some(other), "another fund")));
        }
    }
    match data.funds.iter_mut().find(|f| id_of(f) == Some(id.as_str())) {
        Some(existing) => *existing = saved.clone(),
        None => data.funds.push(saved.clone()),
    }
    if let Some(parent) = parent_id.and_then(|pid| data.funds.iter_mut().find(|f| id_of(f) == Some(pid))) {
        let mut list = sub_fund_ids(parent);
        if !list.contains(&id) {
            list.push(id);
        }
        parent["subFunds"] = json!(list);
    }
    Ok(saved)
}

/// Deletes a fund. Its sub-funds stay, as funds of their own; a fund it was a sub-fund of loses it (and its share).
pub(crate) fn delete_from(data: &mut PersistedStore, fund_id: &str) {
    data.funds.retain(|f| id_of(f) != Some(fund_id));
    for fund in data.funds.iter_mut() {
        let list = sub_fund_ids(fund);
        if list.iter().any(|s| s == fund_id) {
            fund["subFunds"] = json!(list.into_iter().filter(|s| s != fund_id).collect::<Vec<_>>());
            if let Some(fixed) = fund.get_mut("fixedPct").and_then(Value::as_object_mut) {
                fixed.remove(fund_id);
            }
        }
    }
}

#[tauri::command(async)]
pub(crate) fn list_funds(store: State<'_, Store>) -> Result<Vec<Value>, String> {
    store.data.lock().map(|s| s.funds.clone()).map_err(|e| format!("Lock funds: {e}"))
}

/// `parent_id`: save it as a sub-fund of that fund too (a new sub-fund made in its fund's settings).
#[tauri::command(async)]
pub(crate) fn save_fund(fund: Value, parent_id: Option<String>, store: State<'_, Store>) -> Result<Value, String> {
    store.update(|data| {
        save_into(
            data,
            &fund,
            parent_id.as_deref().map(str::trim).filter(|p| !p.is_empty()),
            uuid::Uuid::new_v4().to_string(),
            chrono::Utc::now().format("%Y-%m-%d").to_string(),
        )
    })
}

#[tauri::command(async)]
pub(crate) fn delete_fund(fund_id: String, store: State<'_, Store>) -> Result<(), String> {
    store.update(|data| {
        delete_from(data, &fund_id);
        Ok(())
    })
}

/// Each system of a fund with its name and settings, and the systems deleted since.
fn member_params(fund: &Value, data: &PersistedStore) -> (Vec<Value>, Vec<String>) {
    let mut members = Vec::new();
    let mut removed = Vec::new();
    for id in members_of(fund) {
        match data.systems.iter().find(|s| s.id == id) {
            Some(system) => {
                let config = data.system_configs.get(&id).cloned().unwrap_or_else(|| crate::default_run_config(&id));
                members.push(json!({ "id": id, "name": system.name, "config": with_restriction(&id, config) }));
            }
            None => removed.push(id),
        }
    }
    (members, removed)
}

/// What the engine needs for one run: each member's name and settings, and the systems deleted since. A fund of
/// sub-funds sends its sub-funds instead (each with its systems and its rule) and the sub-funds deleted since. A
/// sub-fund run by itself (its own Backtest and Live pages) takes its fund's money and dates: its own are unused.
pub(crate) fn run_params(fund: &Value, data: &PersistedStore, live: bool) -> Value {
    let money = id_of(fund).and_then(|id| parent_of(&data.funds, id)).unwrap_or(fund);
    let mut params = json!({
        "amount": money.get("amount"),
        "monthlyDeposit": money.get("monthlyDeposit").cloned().unwrap_or(json!(0.0)),
        "live": live,
        "liveStartDate": money.get("liveStartDate"),
        "startDate": money.get("startDate"),
        "endDate": money.get("endDate"),
        "rule": fund,
    });
    if holds_sub_funds(fund) {
        let mut subs = Vec::new();
        let mut removed = Vec::new();
        for id in sub_fund_ids(fund) {
            match data.funds.iter().find(|f| id_of(f) == Some(id.as_str())) {
                Some(sub) => {
                    let (members, gone) = member_params(sub, data);
                    subs.push(json!({ "id": id, "name": sub.get("name"), "members": members, "removed": gone, "rule": sub }));
                }
                None => removed.push(id),
            }
        }
        params["members"] = json!([]);
        params["subFunds"] = json!(subs);
        params["removed"] = json!(removed);
    } else {
        let (members, removed) = member_params(fund, data);
        params["members"] = json!(members);
        params["removed"] = json!(removed);
    }
    params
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
        validate(value, |id| id == "a" || id == "b", &[], "new-id".into(), "2026-11-06".into())
    }

    #[test]
    fn a_valid_fund_is_kept_and_completed() {
        let saved = check(&fund()).unwrap();
        assert_eq!(saved["id"], "new-id");
        assert_eq!(saved["liveStartDate"], "2026-11-06");
        assert_eq!(saved["lookbackDays"], 90);
        assert_eq!(saved["capPct"], 40.0);
        // Saving it again keeps its id and start.
        let again = validate(&saved, |_| true, &[], "other".into(), "2030-01-01".into()).unwrap();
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

    /// Systems a, b, c and two funds of systems: LCES (a, b) and SCES (c).
    fn store() -> PersistedStore {
        let mut data: PersistedStore = serde_json::from_value(json!({ "systems": [] })).unwrap();
        data.systems = serde_json::from_value(json!([
            { "id": "a", "name": "Alpha", "short": "A", "status": "ready", "description": "" },
            { "id": "b", "name": "Beta", "short": "B", "status": "ready", "description": "" },
            { "id": "c", "name": "Gamma", "short": "C", "status": "ready", "description": "" },
        ]))
        .unwrap();
        for (id, name, members) in [("lces", "LCES", json!(["a", "b"])), ("sces", "SCES", json!(["c"]))] {
            save_into(&mut data, &json!({ "id": id, "name": name, "amount": 250, "monthlyDeposit": 250, "members": members,
                "method": "equal", "rebalance": "never", "startDate": "2024-01-01", "liveStartDate": "2026-01-01" }), None, id.into(), "2026-12-17".into())
            .unwrap();
        }
        data
    }

    fn parent(subs: Value) -> Value {
        json!({ "name": "Crypto", "amount": 1000, "monthlyDeposit": 200, "members": [], "subFunds": subs, "method": "fixed",
                "fixedPct": { "lces": 70, "sces": 30, "gone": 5 }, "startDate": "2023-01-01", "liveStartDate": "2026-12-01" })
    }

    #[test]
    fn a_fund_holds_sub_funds_and_runs_them_with_their_systems() {
        let mut data = store();
        let saved = save_into(&mut data, &parent(json!(["lces", "sces"])), None, "crypto".into(), "2026-12-17".into()).unwrap();
        assert_eq!(saved["subFunds"], json!(["lces", "sces"]));
        assert_eq!(saved["fixedPct"], json!({ "lces": 70.0, "sces": 30.0 }));
        assert!(holds_sub_funds(&saved));
        let params = run_params(&saved, &data, false);
        assert_eq!(params["members"], json!([]));
        assert_eq!(params["subFunds"][0]["name"], "LCES");
        assert_eq!(params["subFunds"][0]["members"][1]["name"], "Beta");
        assert_eq!(params["subFunds"][1]["rule"]["rebalance"], "never");
        assert_eq!((params["amount"].as_f64(), params["startDate"].as_str()), (Some(1000.0), Some("2023-01-01")));
        // A sub-fund by itself runs with its fund's money and dates, not its own (unused while it is a sub-fund).
        let lces = data.funds.iter().find(|f| id_of(f) == Some("lces")).unwrap().clone();
        let alone = run_params(&lces, &data, true);
        assert_eq!((alone["amount"].as_f64(), alone["monthlyDeposit"].as_f64()), (Some(1000.0), Some(200.0)));
        assert_eq!(alone["liveStartDate"], "2026-12-01");
        assert!(alone.get("subFunds").is_none());
        assert_eq!(alone["members"][0]["id"], "a");
    }

    #[test]
    fn sub_funds_go_one_level_deep_and_belong_to_one_fund() {
        let mut data = store();
        let save = |data: &mut PersistedStore, fund: Value, into: Option<&str>| save_into(data, &fund, into, "new".into(), "2026-12-17".into());
        // Systems and sub-funds in one fund, a fund in itself, an unknown fund.
        let mut both = parent(json!(["lces"]));
        both["members"] = json!(["a"]);
        assert!(save(&mut data, both, None).unwrap_err().contains("either systems or sub-funds"));
        assert!(save(&mut data, parent(json!(["ghost"])), None).unwrap_err().contains("Unknown fund"));
        assert!(save(&mut data, parent(json!(["lces", "lces"])), None).is_err());
        let mut own = parent(json!(["lces"]));
        own["id"] = json!("crypto");
        assert!(save(&mut data, own.clone(), None).is_ok());
        own["subFunds"] = json!(["crypto"]);
        assert!(save(&mut data, own, None).unwrap_err().contains("its own sub-fund"));
        // LCES now belongs to Crypto: a second fund cannot take it, and it cannot take sub-funds itself.
        let mut second = parent(json!(["lces"]));
        second["id"] = json!("second");
        assert!(save(&mut data, second, None).unwrap_err().contains("sub-fund of Crypto already"));
        let mut lces = data.funds.iter().find(|f| id_of(f) == Some("lces")).unwrap().clone();
        lces["members"] = json!([]);
        lces["subFunds"] = json!(["sces"]);
        assert!(save(&mut data, lces, None).unwrap_err().contains("sub-fund of Crypto"));
        // Crypto cannot become a sub-fund: it holds sub-funds.
        let mut outer = parent(json!(["crypto"]));
        outer["id"] = json!("outer");
        assert!(save(&mut data, outer, None).unwrap_err().contains("holds sub-funds itself"));
        // A fund with neither is refused.
        assert!(save(&mut data, parent(json!([])), None).unwrap_err().contains("at least one system or sub-fund"));
        // Fixed % names a sub-fund.
        let mut fixed = parent(json!(["sces"]));
        fixed["id"] = json!("fixed");
        fixed["fixedPct"] = json!({ "lces": 50 });
        assert!(save(&mut data, fixed, None).unwrap_err().contains("one sub-fund"));
    }

    #[test]
    fn a_new_sub_fund_is_saved_into_its_fund_in_one_step() {
        let mut data = store();
        save_into(&mut data, &parent(json!(["lces"])), None, "crypto".into(), "2026-12-17".into()).unwrap();
        let fresh = json!({ "name": "Alts", "amount": 500, "members": ["c"] });
        let saved = save_into(&mut data, &fresh, Some("crypto"), "alts".into(), "2026-12-17".into()).unwrap();
        assert_eq!(saved["id"], "alts");
        let crypto = data.funds.iter().find(|f| id_of(f) == Some("crypto")).unwrap();
        assert_eq!(crypto["subFunds"], json!(["lces", "alts"]));
        // Saving it again into the same fund keeps one entry; into a fund of systems, or another fund, is refused.
        save_into(&mut data, &saved, Some("crypto"), "x".into(), "2026-12-17".into()).unwrap();
        assert_eq!(data.funds.iter().find(|f| id_of(f) == Some("crypto")).unwrap()["subFunds"], json!(["lces", "alts"]));
        assert!(save_into(&mut data, &fresh, Some("sces"), "y".into(), "2026-12-17".into()).unwrap_err().contains("holds systems"));
        assert!(save_into(&mut data, &fresh, Some("lces"), "z".into(), "2026-12-17".into()).unwrap_err().contains("holds systems"));
        assert!(save_into(&mut data, &fresh, Some("ghost"), "w".into(), "2026-12-17".into()).unwrap_err().contains("Unknown fund"));
    }

    #[test]
    fn deleting_a_sub_fund_takes_it_out_of_its_fund_and_deleting_the_fund_frees_its_sub_funds() {
        let mut data = store();
        save_into(&mut data, &parent(json!(["lces", "sces"])), None, "crypto".into(), "2026-12-17".into()).unwrap();
        delete_from(&mut data, "sces");
        let crypto = data.funds.iter().find(|f| id_of(f) == Some("crypto")).unwrap().clone();
        assert_eq!(crypto["subFunds"], json!(["lces"]));
        assert_eq!(crypto["fixedPct"], json!({ "lces": 70.0 }));
        delete_from(&mut data, "crypto");
        let lces = data.funds.iter().find(|f| id_of(f) == Some("lces")).unwrap();
        assert!(parent_of(&data.funds, "lces").is_none());
        // Its own money is back.
        assert_eq!(run_params(lces, &data, false)["amount"].as_f64(), Some(250.0));
    }

    #[test]
    fn a_fund_that_lost_every_sub_fund_still_runs_as_one_and_says_so() {
        let mut data = store();
        save_into(&mut data, &parent(json!(["lces"])), None, "crypto".into(), "2026-12-17".into()).unwrap();
        delete_from(&mut data, "lces");
        let crypto = data.funds.iter().find(|f| id_of(f) == Some("crypto")).unwrap();
        assert!(holds_sub_funds(crypto));
        assert_eq!(run_params(crypto, &data, false)["subFunds"], json!([]));
    }
}
