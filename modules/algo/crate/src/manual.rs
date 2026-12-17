//! Manual systems trade by themselves (PLAN-AUTO-EXECUTION §2.3–§2.5, card 3).
//!
//! Every saved QuantSystems system gets an Execution setting: Off (default),
//! Paper or Live, the account, the capital, the run time after the daily
//! close (00:15 UTC) and a retry window (6 h). An in-process scheduler sleeps
//! until the next due time; at it, the system's live signal is evaluated,
//! checked for fresh data (the closed candle of every coin it scored), turned
//! into a target and handed to the execution core. Exactly one run per
//! (system, close date): the run id is `manual-<system>-<date>`, a finished
//! run is never run again, an interrupted one resumes.
//!
//! The settings live here in quantalgo.db, not in the system's config: a
//! saved system stays exactly as it was.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, NaiveTime, TimeZone, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State, Wry};

use crate::execution::engine::{Engine, RunRequest};
use crate::execution::guards::GuardConfig;
use crate::execution::paper::PaperVenue;
use crate::execution::store::{self as exec_store, Holdings, OrderRecord, PortfolioTarget, RunRecord, RunStatus, RunStore, SqliteStore, Target};
use crate::execution::mapping::quote_for;
use crate::execution::venue::{free_balance, ExecutionVenue, MarketType};
use crate::runtime::Mode;
use crate::AppState;

/// The event every finished, skipped or stopped run sends to the pages.
pub const RUN_EVENT: &str = "algo:manual-run";
/// The account quote of the CEX venues.
const USD: &str = "USD";
/// Data that is not there yet is asked again this often inside the window.
const RETRY_EVERY: ChronoDuration = ChronoDuration::minutes(5);

// ── settings ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExecMode {
    #[default]
    Off,
    Paper,
    Live,
}

/// How much a system trades with: a fixed amount, a share of the account's
/// quote balance, or the whole (sub-)account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Capital {
    /// `fixed` | `percent` | `whole`
    pub kind: String,
    pub value: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ManualSettings {
    pub mode: ExecMode,
    pub exchange_id: Option<String>,
    /// `spot`, or `perp` on a venue that has one (Hyperliquid).
    pub market: String,
    /// Perp: the position's leverage, isolated margin (1x default; capped
    /// in Settings, Venues 4/5). Always 1 on spot.
    pub leverage: f64,
    pub capital: Capital,
    /// `HH:MM`, UTC.
    pub run_time: String,
    /// The run may wait for data until this many hours after the close.
    pub retry_hours: u32,
    /// A coin the venue cannot trade: `hold_usd` (hold USD when it is the
    /// pick; backtest ≠ live) or `restrict` (drop `restricted_symbols` from
    /// the universe in backtest and live alike; card 3b).
    pub coverage_policy: String,
    /// The coins dropped under `restrict`.
    pub restricted_symbols: Vec<String>,
    pub max_order_value: Option<f64>,
    pub daily_turnover_cap: Option<f64>,
    pub paper_fee_pct: f64,
    pub paper_slippage_pct: f64,
}

impl Default for ManualSettings {
    fn default() -> Self {
        Self {
            mode: ExecMode::Off,
            exchange_id: None,
            market: "spot".into(),
            capital: Capital { kind: "fixed".into(), value: 1_000.0 },
            leverage: 1.0,
            run_time: "00:15".into(),
            retry_hours: 6,
            coverage_policy: "hold_usd".into(),
            restricted_symbols: Vec::new(),
            max_order_value: None,
            daily_turnover_cap: None,
            paper_fee_pct: 0.1,
            paper_slippage_pct: 0.05,
        }
    }
}

impl ManualSettings {
    pub fn validate(&self) -> Result<(), String> {
        parse_run_time(&self.run_time)?;
        if !(1..=23).contains(&self.retry_hours) {
            return Err("The retry window is 1 to 23 hours.".into());
        }
        match self.capital.kind.as_str() {
            "fixed" if self.capital.value > 0.0 => {}
            "percent" if self.capital.value > 0.0 && self.capital.value <= 100.0 => {}
            "whole" => {}
            "fixed" => return Err("A fixed capital needs an amount above 0.".into()),
            "percent" => return Err("A share of the balance is between 0 and 100 %.".into()),
            other => return Err(format!("Unknown capital kind {other:?}.")),
        }
        if !matches!(self.market.as_str(), "spot" | "perp") {
            return Err(format!("Unknown market {:?}.", self.market));
        }
        if !self.leverage.is_finite() || self.leverage < 1.0 {
            return Err("Leverage is 1x or more.".into());
        }
        if self.market == "spot" && self.leverage != 1.0 {
            return Err("Leverage is a perp setting; spot is always 1x.".into());
        }
        if !matches!(self.coverage_policy.as_str(), "hold_usd" | "restrict") {
            return Err(format!("Unknown coverage policy {:?}.", self.coverage_policy));
        }
        if self.restricted_symbols.iter().any(|s| s.trim().is_empty() || s.contains(['/', ' '])) {
            return Err("Restricted coins are plain symbols like SOL.".into());
        }
        if self.mode != ExecMode::Off && self.exchange_id.as_deref().unwrap_or("").is_empty() {
            return Err("Choose the account the system trades on.".into());
        }
        for (label, v) in [("max order value", self.max_order_value), ("daily turnover cap", self.daily_turnover_cap)] {
            if v.is_some_and(|v| v <= 0.0) {
                return Err(format!("The {label} must be above 0 (or empty for none)."));
            }
        }
        if !(0.0..=1.0).contains(&self.paper_fee_pct) || !(0.0..=1.0).contains(&self.paper_slippage_pct) {
            return Err("Paper fee and slippage are between 0 and 1 %.".into());
        }
        Ok(())
    }

    /// The fields whose change disarms Live.
    #[allow(clippy::type_complexity)]
    fn arming_key(&self) -> (ExecMode, Option<String>, String, String, u64, u64, Option<u64>, Option<u64>) {
        // Leverage and the guards' limits too: raising one must not keep a system armed.
        (
            self.mode,
            self.exchange_id.clone(),
            self.market.clone(),
            self.capital.kind.clone(),
            self.capital.value.to_bits(),
            self.leverage.to_bits(),
            self.max_order_value.map(f64::to_bits),
            self.daily_turnover_cap.map(f64::to_bits),
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ManualRow {
    pub system_id: String,
    pub settings: ManualSettings,
    pub armed: bool,
    pub armed_at: Option<String>,
    pub ack_not_robust: bool,
    pub updated_at: String,
}

pub fn create_table(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS manual_execution (
            system_id TEXT PRIMARY KEY,
            settings_json TEXT NOT NULL,
            armed INTEGER NOT NULL DEFAULT 0,
            armed_at TEXT,
            ack_not_robust INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL
        );",
    )
}

fn row_from(r: &rusqlite::Row) -> rusqlite::Result<ManualRow> {
    let json: String = r.get(1)?;
    Ok(ManualRow {
        system_id: r.get(0)?,
        settings: serde_json::from_str(&json).unwrap_or_default(),
        armed: r.get::<_, i64>(2)? != 0,
        armed_at: r.get(3)?,
        ack_not_robust: r.get::<_, i64>(4)? != 0,
        updated_at: r.get(5)?,
    })
}

pub fn load_row(conn: &Connection, system_id: &str) -> Result<Option<ManualRow>, String> {
    conn.query_row(
        "SELECT system_id, settings_json, armed, armed_at, ack_not_robust, updated_at FROM manual_execution WHERE system_id = ?1",
        params![system_id],
        row_from,
    )
    .optional()
    .map_err(|e| format!("manual_execution: {e}"))
}

pub fn active_rows(conn: &Connection) -> Result<Vec<ManualRow>, String> {
    let mut stmt = conn
        .prepare("SELECT system_id, settings_json, armed, armed_at, ack_not_robust, updated_at FROM manual_execution")
        .map_err(|e| format!("manual_execution: {e}"))?;
    let rows = stmt
        .query_map([], row_from)
        .map_err(|e| format!("manual_execution: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("manual_execution: {e}"))?;
    Ok(rows.into_iter().filter(|r| r.settings.mode != ExecMode::Off).collect())
}

/// Save settings; a change of mode, account, market or capital disarms Live.
pub fn save_settings(conn: &Connection, system_id: &str, settings: &ManualSettings) -> Result<ManualRow, String> {
    settings.validate()?;
    let now = Utc::now().to_rfc3339();
    let previous = load_row(conn, system_id)?;
    let keep_armed = previous
        .as_ref()
        .is_some_and(|p| p.armed && p.settings.arming_key() == settings.arming_key() && settings.mode == ExecMode::Live);
    let json = serde_json::to_string(settings).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO manual_execution (system_id, settings_json, armed, armed_at, ack_not_robust, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(system_id) DO UPDATE SET settings_json = excluded.settings_json, armed = excluded.armed,
           armed_at = excluded.armed_at, ack_not_robust = excluded.ack_not_robust, updated_at = excluded.updated_at",
        params![
            system_id,
            json,
            keep_armed as i64,
            previous.as_ref().filter(|_| keep_armed).and_then(|p| p.armed_at.clone()),
            previous.as_ref().filter(|_| keep_armed).map(|p| p.ack_not_robust as i64).unwrap_or(0),
            now
        ],
    )
    .map_err(|e| format!("manual_execution: {e}"))?;
    let row = load_row(conn, system_id)?.ok_or_else(|| "manual_execution: row missing".to_string())?;
    write_restrictions(conn)?;
    Ok(row)
}

/// Every `restrict` system's coins, for QuantSystems to merge into the
/// engine config of its backtests and live evaluations (card 3b).
pub fn restrictions(conn: &Connection) -> Result<std::collections::BTreeMap<String, Vec<String>>, String> {
    let mut stmt = conn
        .prepare("SELECT system_id, settings_json FROM manual_execution")
        .map_err(|e| format!("manual_execution: {e}"))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| format!("manual_execution: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("manual_execution: {e}"))?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, json)| {
            let s: ManualSettings = serde_json::from_str(&json).ok()?;
            let mut coins: Vec<String> = s.restricted_symbols.iter().map(|c| c.trim().to_uppercase()).collect();
            coins.sort();
            coins.dedup();
            (s.coverage_policy == "restrict" && !coins.is_empty()).then_some((id, coins))
        })
        .collect())
}

fn write_restrictions(conn: &Connection) -> Result<(), String> {
    if cfg!(test) {
        // Unit tests never write into a real data root.
        return Ok(());
    }
    let map = restrictions(conn)?;
    let path = qs_mod_systems::restrictions_path();
    if map.is_empty() && !path.exists() {
        return Ok(());
    }
    let json = serde_json::to_vec_pretty(&map).map_err(|e| e.to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    qs_core::paths::write_atomic(&path, &json).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn set_armed(conn: &Connection, system_id: &str, armed: bool, ack_not_robust: bool) -> Result<(), String> {
    conn.execute(
        "UPDATE manual_execution SET armed = ?2, armed_at = ?3, ack_not_robust = ?4, updated_at = ?5 WHERE system_id = ?1",
        params![
            system_id,
            armed as i64,
            armed.then(|| Utc::now().to_rfc3339()),
            (armed && ack_not_robust) as i64,
            Utc::now().to_rfc3339()
        ],
    )
    .map(|_| ())
    .map_err(|e| format!("manual_execution: {e}"))
}

/// Disarm every Manual system (the kill switch, card 4).
pub fn disarm_all(conn: &Connection) -> Result<usize, String> {
    conn.execute("UPDATE manual_execution SET armed = 0, armed_at = NULL WHERE armed = 1", [])
        .map_err(|e| format!("manual_execution: {e}"))
}

// ── the schedule ────────────────────────────────────────────────────────────

pub fn parse_run_time(text: &str) -> Result<NaiveTime, String> {
    NaiveTime::parse_from_str(text.trim(), "%H:%M").map_err(|_| format!("{text:?} is not a time like 00:15 (UTC)."))
}

/// When the run for the close at `close` 00:00 UTC is due.
pub fn due_at(close: NaiveDate, run_time: NaiveTime) -> DateTime<Utc> {
    Utc.from_utc_datetime(&close.and_time(run_time))
}

/// The end of the retry window: `retry_hours` after the close, at least half
/// an hour after the due time.
pub fn window_end(close: NaiveDate, run_time: NaiveTime, retry_hours: u32) -> DateTime<Utc> {
    let by_close = Utc.from_utc_datetime(&close.and_time(NaiveTime::MIN)) + ChronoDuration::hours(retry_hours as i64);
    by_close.max(due_at(close, run_time) + ChronoDuration::minutes(30))
}

/// The close whose run is due now, if `now` is inside its window. A suite
/// started after the due time runs once if the window is still open, else
/// the day is skipped (§2.3 "If the suite was off at run time").
pub fn current_close(now: DateTime<Utc>, run_time: NaiveTime, retry_hours: u32) -> Option<NaiveDate> {
    let today = now.date_naive();
    // Yesterday's too: a run time late in the day (23:45) has its window reach past midnight.
    [today, today - ChronoDuration::days(1)]
        .into_iter()
        .find(|day| due_at(*day, run_time) <= now && now < window_end(*day, run_time, retry_hours))
}

/// The next due time strictly after `now`.
pub fn next_due(now: DateTime<Utc>, run_time: NaiveTime) -> DateTime<Utc> {
    let today = now.date_naive();
    let due = due_at(today, run_time);
    if due > now {
        due
    } else {
        due_at(today + ChronoDuration::days(1), run_time)
    }
}

pub fn run_id(system_id: &str, close: NaiveDate) -> String {
    format!("manual-{system_id}-{close}")
}

pub fn owner(system_id: &str) -> String {
    format!("system:{system_id}")
}

/// Whom a system trades as in a mode: live under `system:<id>`, paper under `paper:system:<id>`. Paper never touches
/// the live books, so a week of paper cannot make the first live run claim coins on the account as its own.
pub fn owner_in(system_id: &str, mode: ExecMode) -> String {
    match mode {
        ExecMode::Paper => format!("paper:{}", owner(system_id)),
        _ => owner(system_id),
    }
}

/// A run id per mode: a paper run and a live run on the same close never share one record.
pub fn run_id_in(system_id: &str, mode: ExecMode, close: NaiveDate) -> String {
    match mode {
        ExecMode::Paper => format!("manual-paper-{system_id}-{close}"),
        _ => run_id(system_id, close),
    }
}

// ── the signal ──────────────────────────────────────────────────────────────

/// What a run trades on, read from the engine's live result.
#[derive(Debug, Clone, PartialEq)]
pub struct Signal {
    pub as_of: String,
    /// The coin to hold, or `None` for USD / cash.
    pub hold: Option<String>,
    /// Every coin the signal scored (the closed candle of each must exist).
    pub scored: Vec<String>,
    pub single_asset: bool,
    /// Single asset: when the signal's bar closed; its close price.
    pub closed_at: Option<String>,
    pub close: Option<f64>,
    /// The signal is short (single-asset systems): a short on perp, cash
    /// on spot.
    pub short: bool,
    /// Portfolio mode: tomorrow's weights from the engine (`portfolioTarget`),
    /// cash as `USD`. `hold` keeps the single pick's meaning and is not traded.
    pub portfolio: Option<BTreeMap<String, f64>>,
}

/// A saved run config with portfolio mode switched on (rotation systems only, as the engine reads it).
pub fn portfolio_on(config: &Value) -> bool {
    config.get("mode").and_then(|v| v.as_str()).unwrap_or("rotation") == "rotation"
        && config.pointer("/portfolio/enabled").and_then(|v| v.as_bool()).unwrap_or(false)
}

/// What makes two portfolio configs the same system for its verdict: the
/// portfolio block with its defaults (`withUsd` = `with_usd`). `None` = off.
pub fn portfolio_key(config: &Value) -> Option<(i64, String, String, String)> {
    if !portfolio_on(config) {
        return None;
    }
    let p = config.get("portfolio")?;
    let text = |keys: [&str; 2], default: &str| {
        keys.iter()
            .find_map(|k| p.get(*k).and_then(|v| v.as_str()))
            .unwrap_or(default)
            .to_lowercase()
            .replace('_', "")
    };
    Some((
        p.get("positions").and_then(|v| v.as_i64()).unwrap_or(0),
        text(["weighting", "weighting"], "equal"),
        text(["notTrending", "not_trending"], "withUsd"),
        text(["rebalance", "rebalance"], "onChange"),
    ))
}

/// The backtest's rebalancing rule of a portfolio config: every day, or
/// only when the set of assets changes (the default).
pub fn portfolio_rebalances_daily(config: &Value) -> bool {
    portfolio_key(config).is_some_and(|k| k.3 == "daily")
}

/// The engine's `live` result → the signal.
pub fn parse_signal(live: &Value) -> Result<Signal, String> {
    let as_of = live.get("asOf").and_then(|v| v.as_str()).ok_or("the live result has no asOf")?.to_string();
    let portfolio = match live.get("portfolioTarget") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => {
            let mut weights = BTreeMap::new();
            for (asset, w) in map {
                let w = w.as_f64().filter(|w| w.is_finite() && *w >= 0.0).ok_or_else(|| format!("the portfolio weight of {asset} is not a share"))?;
                if w > 0.0 {
                    weights.insert(asset.clone(), w);
                }
            }
            let total: f64 = weights.values().sum();
            if (total - 1.0).abs() > 1e-6 {
                return Err(format!("the portfolio weights add up to {total}, not 1"));
            }
            Some(weights)
        }
        Some(_) => return Err("the portfolio target is not a list of weights".into()),
    };
    if live.get("mode").and_then(|v| v.as_str()) == Some("single_asset") {
        let sig = live.get("singleAssetSignal").ok_or("the single-asset result has no signal")?;
        let base = live
            .get("symbols")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .ok_or("the single-asset result names no pair")?
            .to_string();
        let position = sig.get("position").and_then(|v| v.as_str()).unwrap_or("cash");
        return Ok(Signal {
            as_of,
            hold: (position == "long").then(|| base.clone()),
            scored: vec![base],
            single_asset: true,
            closed_at: sig.get("closedAt").and_then(|v| v.as_str()).map(String::from),
            close: sig.get("close").and_then(|v| v.as_f64()),
            short: position == "short",
            portfolio: None,
        });
    }
    let best = live.get("best").and_then(|v| v.as_str());
    let scored: Vec<String> = live
        .get("symbols")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).filter(|s| *s != USD).map(String::from).collect())
        .unwrap_or_default();
    if scored.is_empty() {
        return Err("the live result has no scored coins (no ranking for the day?)".into());
    }
    Ok(Signal {
        as_of,
        hold: best.filter(|b| *b != USD).map(String::from),
        scored,
        single_asset: false,
        closed_at: None,
        close: None,
        short: false,
        portfolio,
    })
}

/// The compared coins whose closed day has no hourly path yet although the
/// day before has one (the engine's `pathMissing`): a venue that is late with
/// the last hours. Empty for an engine that does not report it.
pub fn path_missing(live: &Value) -> Vec<String> {
    live.get("pathMissing")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).map(String::from).collect())
        .unwrap_or_default()
}

/// Whether the data the signal used is the closed candle of `close - 1 day`:
/// `Ok(())` or the reason. `closes` holds the reference exchange's close of
/// that candle per coin (missing = not there yet).
pub fn freshness(signal: &Signal, close: NaiveDate, closes: &HashMap<String, f64>) -> Result<(), String> {
    if signal.as_of != close.to_string() {
        return Err(format!("the signal is as of {}, not {close}", signal.as_of));
    }
    let closed_day = close - ChronoDuration::days(1);
    if signal.single_asset {
        let closed = signal
            .closed_at
            .as_deref()
            .and_then(|t| DateTime::parse_from_rfc3339(&t.replace("+00:00Z", "Z")).ok())
            .map(|t| t.with_timezone(&Utc));
        let need = Utc.from_utc_datetime(&close.and_time(NaiveTime::MIN));
        return match closed {
            Some(t) if t >= need => Ok(()),
            Some(t) => Err(format!("the newest closed bar ends {t}, before {need}")),
            None => Err("the signal does not say when its bar closed".into()),
        };
    }
    let missing: Vec<&str> = signal.scored.iter().filter(|s| !closes.contains_key(*s)).map(String::as_str).collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!("no {closed_day} candle yet for {}", missing.join(", ")))
    }
}

/// The run's target and its note: the pick, or USD when the venue cannot
/// trade it (policy `hold_usd`, flagged backtest ≠ live). A short signal is a
/// short on perp and cash on spot (spot stays long-only).
pub fn target_for(signal: &Signal, tradable: &dyn Fn(&str) -> bool, perp: bool) -> (Target, Vec<String>) {
    let mut notes = Vec::new();
    if signal.short {
        let coin = signal.scored.first().cloned().unwrap_or_default();
        if !perp {
            notes.push("the signal is short; spot is long-only, so the system holds USD (choose Perp to short)".into());
            return (Target::Flat, notes);
        }
        if !tradable(&coin) {
            notes.push(format!("{coin} has no perp here: holding USD instead (backtest ≠ live)"));
            return (Target::Flat, notes);
        }
        return (Target::Short(coin), notes);
    }
    match &signal.hold {
        None => (Target::Flat, notes),
        Some(coin) if tradable(coin) => (Target::Hold(coin.clone()), notes),
        Some(coin) => {
            notes.push(format!("{coin} is not tradable on this venue: holding USD instead (backtest ≠ live)"));
            (Target::Flat, notes)
        }
    }
}

/// A portfolio signal → the weights the account trades to (card 791a9140).
/// `USD` becomes the account's quote. A coin the venue cannot trade gives
/// its share to the quote, flagged backtest ≠ live (policy `hold_usd`; under
/// `restrict` the coin is out of the universe and never in the weights).
pub fn portfolio_weights(
    weights: &BTreeMap<String, f64>,
    quote: &str,
    tradable: &dyn Fn(&str) -> bool,
) -> (BTreeMap<String, f64>, Vec<String>) {
    let mut out = BTreeMap::new();
    let mut notes = Vec::new();
    for (asset, w) in weights {
        let key = if asset.eq_ignore_ascii_case(USD) || asset.eq_ignore_ascii_case(quote) {
            quote.to_string()
        } else if tradable(asset) {
            asset.clone()
        } else {
            notes.push(format!(
                "{asset} ({:.1} %) is not tradable on this venue: that share is held as {quote} (backtest ≠ live)",
                w * 100.0
            ));
            quote.to_string()
        };
        *out.entry(key).or_insert(0.0) += w;
    }
    (out, notes)
}

/// The backtest's rebalancing rule, live (card 791a9140): back to the
/// weights every day (`daily`), or only when the set of assets changes
/// against the last run's target (`onChange`); otherwise nothing trades and
/// the weights drift. The last run must have finished: after a partial,
/// failed or stopped run the account is not what its target said, so the
/// run trades back to the weights.
pub fn portfolio_rebalance(daily: bool, previous: Option<&RunRecord>, today: &PortfolioTarget) -> (bool, String) {
    if daily {
        return (true, "rebalancing every day, as the backtest does".into());
    }
    let Some(prev) = previous else {
        return (true, "the system's first run: trading to the weights".into());
    };
    let day = prev.close_date.as_deref().unwrap_or("?");
    if prev.status != RunStatus::Done {
        return (true, format!("the last run ({day}) ended {}: trading back to the weights", prev.status.as_str()));
    }
    let before: BTreeSet<String> = match &prev.target {
        Target::Portfolio(p) => p.assets(),
        Target::Flat => [prev.quote.clone()].into(),
        Target::Hold(a) if a.eq_ignore_ascii_case(&prev.quote) => [prev.quote.clone()].into(),
        Target::Hold(a) | Target::Short(a) => [a.clone()].into(),
    };
    let now = today.assets();
    let list = |s: &BTreeSet<String>| s.iter().cloned().collect::<Vec<_>>().join(", ");
    if before == now {
        (false, format!("the same assets as after the last run ({day}: {}): the weights drift, as in the backtest", list(&now)))
    } else {
        (true, format!("the assets change from {} to {}: trading to the weights", list(&before), list(&now)))
    }
}

/// The account's venue and market, for its reference prices.
struct VenueMarket<'a> {
    provider: &'a str,
    testnet: bool,
    market: MarketType,
    quote: &'a str,
}

/// The closed daily candle of `day` for every coin: the venue's own market
/// when it lists one (Hyperliquid's UBTC/USDC for BTC), else Binance (the
/// suite's first data source).
fn reference_closes(venue: &VenueMarket, coins: &[String], day: NaiveDate, listed: &dyn Fn(&str) -> bool) -> HashMap<String, f64> {
    let mut out = HashMap::new();
    for coin in coins {
        let binance = || crate::venues::daily_close("binance", false, MarketType::Spot, coin, "USDT", day);
        // A venue without candles (Jupiter) falls back to Binance too.
        let close = if listed(coin) {
            crate::venues::daily_close(venue.provider, venue.testnet, venue.market, coin, venue.quote, day).or_else(binance)
        } else {
            binance()
        };
        if let Some(c) = close {
            out.insert(coin.clone(), c);
        }
    }
    out
}

// ── robustness ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Verdict {
    pub run_id: String,
    pub status: String,
    pub robust: bool,
    pub finished_at: String,
}

/// The newest finished System Gauntlet verdict of a system (docs/ROBUSTNESS.md),
/// read from QuantScript's research runs. `None` when there is none.
///
/// `portfolio` is the system's portfolio block today ([`portfolio_key`]):
/// only a run of the same block counts, so a portfolio system is never armed
/// on its single-pick verdict, nor a single-pick system on a portfolio one.
pub fn robustness_verdict(research_dir: &Path, system_id: &str, portfolio: Option<&(i64, String, String, String)>) -> Option<Verdict> {
    let mut best: Option<Verdict> = None;
    for entry in std::fs::read_dir(research_dir).ok()?.flatten() {
        let dir = entry.path();
        let Ok(run) = std::fs::read_to_string(dir.join("run.json")) else { continue };
        let Ok(run) = serde_json::from_str::<Value>(&run) else { continue };
        if run.get("kind").and_then(|v| v.as_str()) != Some("robustness")
            || run.get("status").and_then(|v| v.as_str()) != Some("done")
            || run.pointer("/system/id").and_then(|v| v.as_str()) != Some(system_id)
            || run.get("config").and_then(portfolio_key).as_ref() != portfolio
        {
            continue;
        }
        let verdict = std::fs::read_to_string(dir.join("verdict.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .or_else(|| {
                std::fs::read_to_string(dir.join("results.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .and_then(|r| r.get("verdict").cloned())
            });
        let Some(verdict) = verdict else { continue };
        let finished = run.get("finished_at").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let candidate = Verdict {
            run_id: run.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            status: verdict.get("status").and_then(|v| v.as_str()).unwrap_or("unknown").to_string(),
            robust: verdict.get("robust").and_then(|v| v.as_bool()).unwrap_or(false),
            finished_at: finished,
        };
        if best.as_ref().map_or(true, |b| b.finished_at < candidate.finished_at) {
            best = Some(candidate);
        }
    }
    best
}

fn research_dir() -> std::path::PathBuf {
    qs_core::paths::module_dir("script").join("research")
}

// ── running ─────────────────────────────────────────────────────────────────

fn exchange_provider(conn: &Connection, exchange_id: &str) -> Result<(String, bool), String> {
    conn.query_row("SELECT provider, sandbox FROM exchanges WHERE id = ?1", params![exchange_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
    })
    .map_err(|_| "the system's account is not connected any more".to_string())
}

/// The leverage against the user's cap (QuantAlgo Settings, default 3x).
pub fn check_leverage(leverage: f64, cap: f64) -> Result<(), String> {
    if leverage.fract() != 0.0 {
        return Err("Leverage is a whole number (1x, 2x, 3x).".into());
    }
    if leverage > cap + 1e-9 {
        return Err(format!(
            "{leverage}x is above the leverage cap of {cap}x. A rotation system has no reason for leverage; raise the cap in QuantAlgo Settings if you mean it."
        ));
    }
    Ok(())
}

impl ManualSettings {
    pub fn market_type(&self) -> MarketType {
        if self.market == "perp" {
            MarketType::Perp
        } else {
            MarketType::Spot
        }
    }
}

/// The live venue (keys from the vault) of an account, for the system's
/// market and leverage.
fn live_venue(state: &AppState, exchange_id: &str, market: MarketType, leverage: f64) -> Result<Box<dyn ExecutionVenue>, String> {
    let creds = {
        let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
        crate::exchanges::load_credentials(&db, exchange_id)?
    };
    crate::venues::open_leveraged(&creds, market, leverage.round() as u32)
}

/// What a run starts with when the system holds nothing yet.
fn starting_capital(
    settings: &ManualSettings,
    account: Option<&dyn ExecutionVenue>,
    quote: &str,
) -> Result<(Option<f64>, Option<Holdings>), String> {
    match settings.capital.kind.as_str() {
        "fixed" => Ok((Some(settings.capital.value), None)),
        kind => {
            let venue = account.ok_or("a share of the balance or the whole account needs the account's keys to read it")?;
            let balances = venue.balances()?;
            if kind == "percent" {
                Ok((Some(free_balance(&balances, quote) * settings.capital.value / 100.0), None))
            } else {
                let all: Holdings = balances.into_iter().filter(|b| b.free > 0.0).map(|b| (b.asset, b.free)).collect();
                Ok((None, Some(all)))
            }
        }
    }
}

/// What one system decides for a close: its target, the prices it was judged
/// at, and whether its data was fresh.
struct Decision {
    target: Target,
    notes: Vec<String>,
    reference_prices: BTreeMap<String, f64>,
    fresh: Result<(), String>,
    signal: Value,
}

/// The decision of `system_id` for the close at `close`, for the books of
/// `owner_id` (the system itself, or its slice of a fund). `Ok(None)`: the
/// data is not there yet and the window is still open.
fn decide(
    app: &AppHandle<Wry>,
    system_id: &str,
    owner_id: &str,
    close: NaiveDate,
    window: DateTime<Utc>,
    venue_market: &VenueMarket,
    public: &dyn ExecutionVenue,
) -> Result<Option<Decision>, String> {
    let state = app.state::<AppState>();
    let (market, quote) = (venue_market.market, venue_market.quote);
    // The signal.
    let config = qs_mod_systems::signals::run_config(app, system_id)?;
    let rebalance_daily = portfolio_rebalances_daily(&config);
    let result = qs_mod_systems::signals::live(app, config)?;
    let signal = parse_signal(&result)?;

    // Coverage and freshness, from the venue's public data.
    let listed: HashSet<String> = public
        .instruments()?
        .into_iter()
        .filter(|i| i.quote().eq_ignore_ascii_case(quote))
        .map(|i| i.base().to_uppercase())
        .collect();
    let is_listed = |coin: &str| listed.contains(&coin.to_uppercase());
    let closed_day = close - ChronoDuration::days(1);
    let mut closes = reference_closes(venue_market, &signal.scored, closed_day, &is_listed);
    if let (true, Some(c)) = (signal.single_asset, signal.close) {
        closes.insert(signal.scored[0].clone(), c);
    }
    let fresh = freshness(&signal, close, &closes);
    if let Err(why) = &fresh {
        if Utc::now() + RETRY_EVERY < window {
            log::info!(target: "algo", "manual {system_id} {close}: waiting for data ({why})");
            return Ok(None);
        }
    }
    // The coin-vs-coin candles follow the ratio hour by hour. A venue can be
    // late with the closed day's last hours: wait for them like for the day's
    // candle, so the backtest later judges the candle this run judged. They
    // never stop a run: past the window it trades on the stand-in candle.
    let late_paths = path_missing(&result);
    if fresh.is_ok() && !late_paths.is_empty() && Utc::now() + RETRY_EVERY < window {
        log::info!(target: "algo", "manual {system_id} {close}: waiting for the hourly candles of {}", late_paths.join(", "));
        return Ok(None);
    }

    let (target, mut notes) = match &signal.portfolio {
        Some(weights) => {
            let (weights, mut notes) = portfolio_weights(weights, quote, &is_listed);
            let previous = {
                let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
                exec_store::previous_run(&db, owner_id, &close.to_string())?
            };
            let mut p = PortfolioTarget { weights, rebalance: true };
            let (rebalance, why) = portfolio_rebalance(rebalance_daily, previous.as_ref(), &p);
            p.rebalance = rebalance;
            notes.push(why);
            (Target::Portfolio(p), notes)
        }
        None => target_for(&signal, &is_listed, market == MarketType::Perp),
    };
    if !late_paths.is_empty() {
        notes.push(format!(
            "no hourly candles of {closed_day} yet for {}: their coin-vs-coin candles use the stand-in (backtest ≠ live if the hours arrive later)",
            late_paths.join(", ")
        ));
    }
    let mut reference_prices: BTreeMap<String, f64> = closes.into_iter().collect();
    reference_prices.insert(quote.into(), 1.0);
    let mut signal_json = json!({
        "asOf": signal.as_of,
        "best": result.get("best"),
        "scores": result.get("scores"),
        "marketFilter": result.get("marketFilter"),
        "singleAssetSignal": result.get("singleAssetSignal"),
        "freshness": fresh.as_ref().err(),
        "notes": notes,
    });
    // Portfolio mode: the engine's weights stay with the run (Live Eval's expected holdings).
    if let (Some(weights), Some(object)) = (result.get("portfolioTarget"), signal_json.as_object_mut()) {
        object.insert("portfolioTarget".into(), weights.clone());
    }
    Ok(Some(Decision { target, notes, reference_prices, fresh, signal: signal_json }))
}

/// Test networks trade play money at prices of their own (testnet ETH was
/// 499 USDC against a 120 close on 2026-11-04): the 2 % check against the
/// data source would stop every run there, so it compares with the venue's mid.
fn testnet_prices(venue: &dyn ExecutionVenue, prices: &mut BTreeMap<String, f64>, quote: &str, notes: &mut Vec<String>) {
    for (coin, price) in prices.iter_mut().filter(|(c, _)| !c.eq_ignore_ascii_case(quote)) {
        if let Some(mid) = venue.instrument(&format!("{coin}/{quote}")).and_then(|i| venue.order_book(&i)).ok().and_then(|b| b.mid()) {
            *price = mid;
        }
    }
    notes.push("test network: its prices are its own, so the price check compares with the venue's mid".into());
}

/// One attempt at the run of `system` (or a fund, `fund:<id>`) for the close at `close`.
/// `Ok(None)`: the data is not there yet and the window is still open.
pub fn attempt(app: &AppHandle<Wry>, system_id: &str, close: NaiveDate) -> Result<Option<RunRecord>, String> {
    // One trader: a PC that became a client leaves the run to the server.
    if qs_core::server::executors_allowed().is_err() {
        return Ok(None);
    }
    if system_id.starts_with(FUND_PREFIX) {
        return attempt_fund(app, system_id, close);
    }
    let state = app.state::<AppState>();
    let row = {
        let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
        load_row(&db, system_id)?
    };
    let Some(row) = row.filter(|r| r.settings.mode != ExecMode::Off) else { return Ok(None) };
    let settings = row.settings.clone();
    let exchange_id = settings.exchange_id.clone().ok_or("no account chosen")?;
    let (provider, testnet) = {
        let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
        exchange_provider(&db, &exchange_id)?
    };
    let market = settings.market_type();
    let quote = quote_for(&provider);
    let live = settings.mode == ExecMode::Live;
    let rt = parse_run_time(&settings.run_time)?;
    let public = crate::venues::public(&provider, testnet, market)?;
    let venue_market = VenueMarket { provider: &provider, testnet, market, quote };
    let window = window_end(close, rt, settings.retry_hours);
    let me = owner_in(system_id, settings.mode);
    if market == MarketType::Perp {
        // The cap may have been lowered in Settings since the system was armed.
        let cap = state.settings.lock().map(|s| s.perp_max_leverage).unwrap_or(crate::settings::DEFAULT_PERP_MAX_LEVERAGE);
        check_leverage(settings.leverage, cap)?;
    }
    {
        // Paper books under the live name (before paper had its own) move to the paper name before the first live run.
        let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
        if !has_live_day(&db, system_id)? {
            move_books(&db, &exchange_id, &owner(system_id), &owner_in(system_id, ExecMode::Paper))?;
        }
    }
    let Some(Decision { target, mut notes, mut reference_prices, fresh, signal }) =
        decide(app, system_id, &me, close, window, &venue_market, public.as_ref())?
    else {
        return Ok(None);
    };
    let account = if live { Some(live_venue(&state, &exchange_id, market, settings.leverage)?) } else { None };
    if let (true, Some(venue)) = (testnet, account.as_deref()) {
        testnet_prices(venue, &mut reference_prices, quote, &mut notes);
    }
    let (initial_capital, initial_holdings) = starting_capital(&settings, account.as_deref(), quote)?;
    let req = RunRequest {
        run_id: run_id_in(system_id, settings.mode, close),
        owner: me.clone(),
        exchange_id: exchange_id.clone(),
        mode: if live { Mode::Live } else { Mode::Paper },
        quote: quote.into(),
        target,
        reference_prices,
        data_fresh: fresh.is_ok(),
        armed: row.armed,
        account_belongs: true,
        close_date: Some(close.to_string()),
        signal,
        initial_capital,
        initial_holdings,
        leverage: if market == MarketType::Perp { settings.leverage } else { 1.0 },
        armed_rows: if live { vec![system_id.to_string()] } else { Vec::new() },
    };
    let engine = run_engine(&state, &settings);
    let store = SqliteStore { conn: &state.db };
    if let Some(venue) = account.as_deref() {
        // A run of an earlier day left Interrupted (its window passed with an order of unknown outcome) is settled
        // first: its fills reach the books, so today's run starts from what the account really holds.
        let stale = {
            let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
            stale_interrupted(&db, &me, &exchange_id, &req.run_id)?
        };
        for id in stale {
            match engine.settle(&store, venue, &id) {
                Ok(old) if old.status == RunStatus::Interrupted => {
                    notes.push(format!("{id} (an earlier day) still has an order the venue cannot answer for; its books may be short"))
                }
                Ok(_) => notes.push(format!("{id} (an earlier day, interrupted) was settled first")),
                Err(e) => notes.push(format!("{id} (an earlier day, interrupted) could not be settled: {e}")),
            }
        }
    }
    let record = match &account {
        Some(venue) => engine.run(&store, venue.as_ref(), &req)?,
        None => {
            let paper = PaperVenue::new(
                public.as_ref(),
                &state.db,
                &req.owner,
                &exchange_id,
                settings.paper_fee_pct / 100.0,
                settings.paper_slippage_pct / 100.0,
            )
            .with_leverage(req.leverage);
            // A paper account kept under the live name before paper had its own.
            paper.absorb(&owner(system_id))?;
            if let Some(capital) = req.initial_capital {
                paper.fund_if_empty(quote, capital)?;
            }
            engine.run(&store, &paper, &req)?
        }
    };
    let mut record = record;
    if !notes.is_empty() {
        record.notes.extend(notes);
        store.save_run(&record)?;
    }
    Ok(Some(record))
}

/// The owner's runs on the account left Interrupted, other than `today`, oldest first.
fn stale_interrupted(conn: &Connection, owner: &str, exchange_id: &str, today: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare("SELECT id FROM execution_runs WHERE owner = ?1 AND exchange_id = ?2 AND status = 'interrupted' AND id != ?3 ORDER BY started_at")
        .map_err(|e| e.to_string())?;
    let ids = stmt.query_map(params![owner, exchange_id, today], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
    ids.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// The engine with a row's own limits and the app's perp margin setting.
fn run_engine(state: &AppState, settings: &ManualSettings) -> Engine {
    let min_liquidation_distance = state
        .settings
        .lock()
        .map(|s| s.perp_min_liquidation_distance_pct / 100.0)
        .unwrap_or(GuardConfig::default().min_liquidation_distance);
    Engine::new(GuardConfig {
        max_order_value: settings.max_order_value,
        daily_turnover_cap: settings.daily_turnover_cap,
        min_liquidation_distance,
    })
}

// ── funds (card f338e314) ───────────────────────────────────────────────────

/// A fund's Execution row is `fund:<fund id>` in the same table as the systems'.
pub const FUND_PREFIX: &str = "fund:";

/// The systems of a saved fund that still exist.
fn fund_members(app: &AppHandle<Wry>, fund: &Value) -> Vec<String> {
    let known: HashSet<String> = qs_mod_systems::signals::systems(app).into_iter().map(|(id, _)| id).collect();
    fund.get("members")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| known.contains(*id))
        .map(String::from)
        .collect()
}

/// A sub-fund of a fund of sub-funds, as the fund's day and its checks see it.
struct SubFundLayout {
    id: String,
    name: String,
    fund: Value,
    /// Its systems' book keys in the fund (`<sub-fund>/<system>`).
    keys: Vec<String>,
}

/// What a fund trades: each slice as (book key, system id, label), and a fund of sub-funds' sub-funds (card
/// dbad98d5). A fund of systems' book keys are its systems' ids.
struct FundLayout {
    slices: Vec<(String, String, String)>,
    groups: Vec<SubFundLayout>,
    nested: bool,
}

impl FundLayout {
    /// Every system the fund trades, once (a system can sit in two sub-funds).
    fn systems(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (_, system, _) in &self.slices {
            if !out.contains(system) {
                out.push(system.clone());
            }
        }
        out
    }

    fn keys(&self) -> Vec<String> {
        self.slices.iter().map(|(key, _, _)| key.clone()).collect()
    }
}

/// A saved fund's slices: its systems that still exist, or its sub-funds' (a deleted one left out).
fn fund_layout(app: &AppHandle<Wry>, fund_id: &str, fund: &Value) -> Result<FundLayout, String> {
    use crate::execution::fund::slice_key;
    let names: HashMap<String, String> = qs_mod_systems::signals::systems(app).into_iter().collect();
    let name = |id: &str| names.get(id).cloned().unwrap_or_else(|| id.to_string());
    if !qs_mod_systems::signals::holds_sub_funds(fund) {
        let slices = fund_members(app, fund).into_iter().map(|m| (m.clone(), m.clone(), name(&m))).collect();
        return Ok(FundLayout { slices, groups: Vec::new(), nested: false });
    }
    let mut slices = Vec::new();
    let mut groups = Vec::new();
    for sub in qs_mod_systems::signals::sub_funds(app, fund_id)? {
        let id = sub.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
        let sub_name = sub.get("name").and_then(Value::as_str).unwrap_or(&id).to_string();
        let systems = fund_members(app, &sub);
        for system in &systems {
            slices.push((slice_key(&id, system), system.clone(), format!("{sub_name} · {}", name(system))));
        }
        let keys = systems.iter().map(|s| slice_key(&id, s)).collect();
        groups.push(SubFundLayout { id, name: sub_name, fund: sub, keys });
    }
    Ok(FundLayout { slices, groups, nested: true })
}

/// Sub-funds whose own Execution is not Off: a fund of sub-funds trades them, they never trade by themselves too.
fn sub_funds_trading_alone(conn: &Connection, groups: &[SubFundLayout]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for g in groups {
        if load_row(conn, &format!("{FUND_PREFIX}{}", g.id))?.is_some_and(|r| r.settings.mode != ExecMode::Off) {
            out.push(g.name.clone());
        }
    }
    Ok(out)
}

/// Each fund of a batch record (`signal.funds`) → the slices that batch planned for it, none when the record is from
/// before they were kept.
fn planned_members(signal: &Value) -> BTreeMap<String, Option<Vec<String>>> {
    signal
        .get("funds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|f| {
            let id = f.get("id")?.as_str()?.to_string();
            let members = f.get("members").and_then(Value::as_array).map(|list| list.iter().filter_map(Value::as_str).map(String::from).collect());
            Some((id, members))
        })
        .collect()
}

/// The slices of the last day a fund traded (done) in this mode, as its record names them; none for a record
/// from before they were kept.
fn last_members(conn: &Connection, fund_owner: &str, mode: &str, before: &str) -> Result<Option<Vec<String>>, String> {
    let json: Option<String> = conn
        .query_row(
            "SELECT record_json FROM execution_runs WHERE owner = ?1 AND mode = ?2 AND status = 'done' AND close_date IS NOT NULL
             AND close_date < ?3 ORDER BY close_date DESC LIMIT 1",
            params![fund_owner, mode, before],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some(json) = json else { return Ok(None) };
    let record: Value = serde_json::from_str(&json).map_err(|e| format!("run record: {e}"))?;
    Ok(record
        .pointer("/signal/members")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_str).map(String::from).collect()))
}

/// Members whose own Execution is not Off: a system trades either by itself or through a fund, never both.
fn members_trading_alone(conn: &Connection, members: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for m in members {
        if load_row(conn, m)?.is_some_and(|r| r.settings.mode != ExecMode::Off) {
            out.push(m.clone());
        }
    }
    Ok(out)
}

/// The funds (ids) with Execution on that hold `system_id`.
fn active_funds_holding(app: &AppHandle<Wry>, conn: &Connection, system_id: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for (fund_id, name, members) in qs_mod_systems::signals::funds(app) {
        if members.iter().any(|m| m == system_id)
            && load_row(conn, &format!("{FUND_PREFIX}{fund_id}"))?.is_some_and(|r| r.settings.mode != ExecMode::Off)
        {
            out.push(name);
        }
    }
    Ok(out)
}

/// The fund's rebalance rule between two closes: a new week, month or quarter.
pub fn fund_rebalances(rule: &str, previous: NaiveDate, close: NaiveDate) -> bool {
    use chrono::Datelike;
    // The day a close judges is the day before it, as in the backtest.
    let (a, b) = (previous - ChronoDuration::days(1), close - ChronoDuration::days(1));
    match rule {
        "weekly" => a.iso_week() != b.iso_week(),
        "monthly" => (a.year(), a.month()) != (b.year(), b.month()),
        "quarterly" => (a.year(), (a.month() - 1) / 3) != (b.year(), (b.month() - 1) / 3),
        _ => false,
    }
}

/// Whether a fund's method judges performance: its split comes from the engine's evaluation.
fn splits_by_performance(fund: &Value) -> bool {
    !matches!(fund.get("method").and_then(Value::as_str).unwrap_or("equal"), "equal" | "fixed")
}

/// A split by a fund's own rule over `members`: Equal and Fixed % from the fund itself, the performance methods from
/// the engine's rows (`[{id, targetShare}]`, the split decided at the last close).
fn own_split(fund: &Value, members: &[String], rows: Option<&Value>) -> Result<BTreeMap<String, f64>, String> {
    match fund.get("method").and_then(Value::as_str).unwrap_or("equal") {
        "equal" => Ok(members.iter().map(|m| (m.clone(), 1.0 / members.len().max(1) as f64)).collect()),
        "fixed" => Ok(members
            .iter()
            .map(|m| (m.clone(), fund.pointer(&format!("/fixedPct/{m}")).and_then(Value::as_f64).unwrap_or(0.0) / 100.0))
            .collect()),
        _ => {
            let rows = rows.and_then(Value::as_array).ok_or("the fund evaluation has no split")?;
            Ok(rows
                .iter()
                .filter_map(|r| Some((r.get("id")?.as_str()?.to_string(), r.get("targetShare")?.as_f64()?)))
                .filter(|(m, _)| members.contains(m))
                .collect())
        }
    }
}

/// The method's split of the fund today: Equal and Fixed % from the fund itself, the performance methods from the
/// engine's fund evaluation through today (the split decided at the last close).
fn method_split(app: &AppHandle<Wry>, fund_id: &str, fund: &Value, members: &[String]) -> Result<BTreeMap<String, f64>, String> {
    let result = if splits_by_performance(fund) { Some(qs_mod_systems::signals::fund_live(app, fund_id)?) } else { None };
    own_split(fund, members, result.as_ref().and_then(|r| r.pointer("/fund/members")))
}

/// A fund's split between its sub-funds (by sub-fund id) and each sub-fund's between its systems (by book key).
type GroupSplits = (BTreeMap<String, f64>, BTreeMap<String, BTreeMap<String, f64>>);

/// A fund of sub-funds' splits today: the fund's between its sub-funds (by sub-fund id), and each sub-fund's between
/// its systems (by book key). One engine evaluation of the fund when any of them judges performance.
fn group_splits(
    app: &AppHandle<Wry>,
    fund_id: &str,
    fund: &Value,
    groups: &[GroupPrep],
) -> Result<GroupSplits, String> {
    use crate::execution::fund::slice_key;
    let result = if splits_by_performance(fund) || groups.iter().any(|g| splits_by_performance(&g.fund)) {
        Some(qs_mod_systems::signals::fund_live(app, fund_id)?)
    } else {
        None
    };
    let ids: Vec<String> = groups.iter().map(|g| g.id.clone()).collect();
    let outer = own_split(fund, &ids, result.as_ref().and_then(|r| r.pointer("/fund/members")))?;
    let mut inner = BTreeMap::new();
    for g in groups {
        let systems: Vec<String> = g.keys.iter().filter_map(|k| k.split_once('/').map(|(_, s)| s.to_string())).collect();
        let rows = result
            .as_ref()
            .and_then(|r| r.pointer("/fund/subFunds"))
            .and_then(Value::as_array)
            .and_then(|subs| subs.iter().find(|s| s.get("id").and_then(Value::as_str) == Some(g.id.as_str())))
            .and_then(|s| s.get("members"));
        let split = own_split(&g.fund, &systems, rows).map_err(|e| format!("{}: {e}", g.name))?;
        inner.insert(g.id.clone(), split.into_iter().map(|(s, share)| (slice_key(&g.id, &s), share)).collect());
    }
    Ok((outer, inner))
}

/// What every owner's books hold of `asset` on an account.
fn booked(conn: &Connection, exchange_id: &str, asset: &str) -> Result<f64, String> {
    conn.query_row(
        "SELECT COALESCE(SUM(qty), 0) FROM execution_holdings WHERE exchange_id = ?1 AND UPPER(asset) = UPPER(?2)",
        params![exchange_id, asset],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

/// Batches running right now (account · run time · mode): one attempt runs a batch, the others wait for it.
fn batches_in_flight() -> &'static Mutex<HashSet<String>> {
    static IN_FLIGHT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

/// One fund of a batch, decided and planned.
struct FundPrep {
    row_id: String,
    fund_id: String,
    /// Whose books the fund's slices use: the fund id live, `paper-<id>` on paper, so paper never touches live books.
    book_id: String,
    name: String,
    fund: Value,
    /// Today's slices (book keys): the systems' ids, or `<sub-fund>/<system>` in a fund of sub-funds.
    members: Vec<String>,
    /// Book key → book, the fund's cash and systems that left it included.
    books: BTreeMap<String, Holdings>,
    slices: Vec<crate::execution::fund::SliceDay>,
    split_day: bool,
    first: bool,
    notes: Vec<String>,
    /// A fund of sub-funds' sub-funds; none for a fund of systems.
    groups: Vec<GroupPrep>,
    /// The slices of the fund's last day, when its record names them.
    before: Option<Vec<String>>,
    /// Book key → what the pages call it (a fund of sub-funds: "sub-fund · system").
    labels: BTreeMap<String, String>,
}

/// A sub-fund of a fund's day: its rule and whether its money moves between its systems today.
struct GroupPrep {
    id: String,
    name: String,
    fund: Value,
    keys: Vec<String>,
    split_day: bool,
}

/// One attempt at a fund's day. Every fund on the same account with the same run time and mode runs with it as
/// one batch (`execution::fund::run_batch`): their trades are netted, only the difference reaches the venue.
fn attempt_fund(app: &AppHandle<Wry>, row_id: &str, close: NaiveDate) -> Result<Option<RunRecord>, String> {
    use crate::execution::fund::{self as fund_exec, Batch, FundInput, SliceDay, MIN_MOVE};
    let state = app.state::<AppState>();
    let store = SqliteStore { conn: &state.db };
    let (row, rows) = {
        let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
        (load_row(&db, row_id)?, active_rows(&db)?)
    };
    let Some(row) = row.filter(|r| r.settings.mode != ExecMode::Off) else { return Ok(None) };
    let settings = row.settings.clone();
    let exchange_id = settings.exchange_id.clone().ok_or("no account chosen")?;
    let day_id = |row: &str| run_id_in(row, settings.mode, close);
    if let Some(done) = store.load_run(&day_id(row_id))?.filter(|r| r.status.is_final()) {
        return Ok(Some(done));
    }
    // The batch: every fund with Execution on this account, at this run time, in this mode.
    let batch_rows: Vec<ManualRow> = rows
        .into_iter()
        .filter(|r| {
            r.system_id.starts_with(FUND_PREFIX)
                && r.settings.exchange_id.as_deref() == Some(exchange_id.as_str())
                && r.settings.run_time == settings.run_time
                && r.settings.mode == settings.mode
        })
        .collect();
    let key = format!("{exchange_id}|{}|{:?}", settings.run_time, settings.mode);
    if !batches_in_flight().lock().map_err(|_| "batch lock poisoned")?.insert(key.clone()) {
        return Ok(None);
    }
    struct Release(String);
    impl Drop for Release {
        fn drop(&mut self) {
            if let Ok(mut set) = batches_in_flight().lock() {
                set.remove(&self.0);
            }
        }
    }
    let _release = Release(key);

    let (provider, testnet) = {
        let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
        exchange_provider(&db, &exchange_id)?
    };
    let quote = quote_for(&provider);
    let live = settings.mode == ExecMode::Live;
    let mode = if live { Mode::Live } else { Mode::Paper };
    let book_id = |fid: &str| if live { fid.to_string() } else { format!("paper-{fid}") };
    let rt = parse_run_time(&settings.run_time)?;
    let public = crate::venues::public(&provider, testnet, MarketType::Spot)?;
    let venue_market = VenueMarket { provider: &provider, testnet, market: MarketType::Spot, quote };
    // The batch waits for data as long as the most patient of its funds.
    let retry_hours = batch_rows.iter().map(|r| r.settings.retry_hours).max().unwrap_or(settings.retry_hours);
    let window = window_end(close, rt, retry_hours);
    let names: HashMap<String, String> = qs_mod_systems::signals::systems(app).into_iter().collect();

    // Every fund's decisions. A fund that cannot run gets a day record of its own and stays out of the batch.
    let mut preps: Vec<FundPrep> = Vec::new();
    let mut prices = BTreeMap::new();
    let fail = |r: &ManualRow, status: RunStatus, why: String| -> Result<(), String> {
        let record = RunRecord {
            id: day_id(&r.system_id),
            owner: owner(&r.system_id),
            exchange_id: exchange_id.clone(),
            mode: if live { "live" } else { "paper" }.into(),
            close_date: Some(close.to_string()),
            status,
            target: Target::Flat,
            quote: quote.into(),
            signal: json!({}),
            reference_prices: BTreeMap::new(),
            route: None,
            guards: Vec::new(),
            holdings_before: None,
            holdings_after: None,
            dust: Vec::new(),
            planned: None,
            notes: Vec::new(),
            errors: vec![why],
            cost: 0.0,
            fees: 0.0,
            started_at: crate::execution::engine::now_rfc3339(),
            finished_at: Some(crate::execution::engine::now_rfc3339()),
            timings: BTreeMap::new(),
        };
        store.save_run(&record)
    };
    for r in &batch_rows {
        let Some(fid) = r.system_id.strip_prefix(FUND_PREFIX) else { continue };
        if store.load_run(&day_id(&r.system_id))?.is_some_and(|d| d.status.is_final()) {
            continue;
        }
        if live && !r.armed {
            fail(r, RunStatus::GuardStopped, "not armed: Live funds trade once armed".into())?;
            continue;
        }
        let fund = match qs_mod_systems::signals::fund(app, fid) {
            Ok(f) => f,
            Err(e) => {
                fail(r, RunStatus::Failed, e)?;
                continue;
            }
        };
        // A sub-fund trades through its fund, never by itself (it may have become one after its Execution was set).
        if let Some(parent) = qs_mod_systems::signals::parent_fund(app, fid) {
            let parent_name = parent.get("name").and_then(Value::as_str).unwrap_or("another fund").to_string();
            fail(r, RunStatus::GuardStopped, format!("a sub-fund of {parent_name}, which trades it: set this fund's Execution to Off"))?;
            continue;
        }
        let layout = match fund_layout(app, fid, &fund) {
            Ok(layout) => layout,
            Err(e) => {
                fail(r, RunStatus::Failed, e)?;
                continue;
            }
        };
        let members = layout.keys();
        let (alone, subs_alone) = {
            let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
            (members_trading_alone(&db, &layout.systems())?, sub_funds_trading_alone(&db, &layout.groups)?)
        };
        let empty_sub = layout.groups.iter().find(|g| g.keys.is_empty());
        if members.is_empty() || empty_sub.is_some() || !alone.is_empty() || !subs_alone.is_empty() {
            let why = if let Some(g) = empty_sub {
                format!("the sub-fund {} has no systems left", g.name)
            } else if members.is_empty() {
                if layout.nested { "this fund has no sub-funds left" } else { "this fund has no systems left" }.to_string()
            } else if !subs_alone.is_empty() {
                format!("{} trade(s) on their own: set their Execution to Off, this fund trades them", subs_alone.join(", "))
            } else {
                let alone: Vec<String> = alone.iter().map(|m| names.get(m).cloned().unwrap_or_else(|| m.clone())).collect();
                format!("{} trade(s) on their own: set their Execution to Off, or take them out of the fund", alone.join(", "))
            };
            fail(r, RunStatus::GuardStopped, why)?;
            continue;
        }
        let mut slices = Vec::new();
        let mut notes = Vec::new();
        for (key, system, label) in &layout.slices {
            let Some(d) = decide(app, system, &fund_exec::slice_owner(&book_id(fid), key), close, window, &venue_market, public.as_ref())? else {
                // One system waits for its data: the whole batch waits, so it stays one netted run.
                return Ok(None);
            };
            prices.extend(d.reference_prices);
            notes.extend(d.notes.iter().map(|n| format!("{label}: {n}")));
            if let Err(why) = &d.fresh {
                notes.push(format!("{label}: {why}"));
            }
            slices.push(SliceDay { member: key.clone(), label: label.clone(), target: d.target, data_fresh: d.fresh.is_ok() });
        }
        let (books, last_done, before) = {
            let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
            // v1.1.19 kept a fund's paper books under its live names. Before its first live day they can only be that.
            if !has_live_day(&db, &r.system_id)? {
                move_paper_leftovers(&db, fid, &exchange_id)?;
            }
            (
                fund_books(&db, &book_id(fid), &exchange_id, &members)?,
                last_done_close(&db, &owner(&r.system_id), &close.to_string())?,
                last_members(&db, &owner(&r.system_id), if live { "live" } else { "paper" }, &close.to_string())?,
            )
        };
        let books_empty = books.values().all(|h| h.is_empty());
        // Against the last close the fund really traded: a rebalance day that failed or was stopped is caught up.
        let rebalances = |f: &Value| {
            let rule = f.get("rebalance").and_then(Value::as_str).unwrap_or("monthly");
            books_empty
                || match last_done {
                    Some(before) => fund_rebalances(rule, before, close),
                    None => true,
                }
        };
        let split_day = rebalances(&fund);
        let groups: Vec<GroupPrep> = layout
            .groups
            .iter()
            .map(|g| GroupPrep { id: g.id.clone(), name: g.name.clone(), fund: g.fund.clone(), keys: g.keys.clone(), split_day: rebalances(&g.fund) })
            .collect();
        let labels = layout.slices.iter().map(|(key, _, label)| (key.clone(), label.clone())).collect();
        let name = fund.get("name").and_then(Value::as_str).unwrap_or(fid).to_string();
        preps.push(FundPrep {
            row_id: r.system_id.clone(),
            fund_id: fid.to_string(),
            book_id: book_id(fid),
            name,
            fund,
            members,
            books,
            slices,
            split_day,
            first: books_empty,
            notes,
            groups,
            before,
            labels,
        });
    }
    if preps.is_empty() {
        return store.load_run(&day_id(row_id));
    }

    // Coins a slice still holds but no system scored today: the venue's mid.
    for p in &preps {
        for book in p.books.values() {
            for asset in book.keys().cloned() {
                if !prices.contains_key(&asset) && !asset.eq_ignore_ascii_case(quote) {
                    if let Some(mid) = public.instrument(&format!("{asset}/{quote}")).and_then(|i| public.order_book(&i)).ok().and_then(|b| b.mid()) {
                        prices.insert(asset, mid);
                    }
                }
            }
        }
    }
    // A fund whose systems changed (one joined, one left with money) splits today, once every book can be valued;
    // in a fund of sub-funds the sub-fund whose systems changed does, or the whole fund when a sub-fund came or went.
    for p in preps.iter_mut().filter(|p| !p.first) {
        let ids: Vec<String> = p.groups.iter().map(|g| g.id.clone()).collect();
        let found = fund_exec::changes(&p.books, &p.members, &ids, p.before.as_deref(), &prices, quote);
        if found.fund && !p.split_day {
            p.split_day = true;
            let what = if p.groups.is_empty() { "its systems" } else { "its sub-funds" };
            p.notes.push(format!("{what} changed: today is a split day, so the money moves to the new split"));
        }
        for g in p.groups.iter_mut().filter(|g| found.groups.contains(&g.id) && !g.split_day) {
            g.split_day = true;
            p.notes.push(format!("the systems of {} changed: it splits its money again today", g.name));
        }
    }
    let account = if live { Some(live_venue(&state, &exchange_id, MarketType::Spot, 1.0)?) } else { None };
    let mut batch_notes = Vec::new();
    if let (true, Some(venue)) = (testnet, account.as_deref()) {
        testnet_prices(venue, &mut prices, quote, &mut batch_notes);
    }
    let amount = |p: &FundPrep| p.fund.get("amount").and_then(Value::as_f64).unwrap_or(0.0);
    // New money on a live account: its free cash above every owner's books and the starting funds' amounts,
    // split between the funds by their planned monthly deposits (by value when none plans one).
    let deposits: BTreeMap<String, f64> = match account.as_deref() {
        Some(venue) => {
            let free = free_balance(&venue.balances()?, quote);
            let books = {
                let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
                booked(&db, &exchange_id, quote)?
            };
            let starting: f64 = preps.iter().filter(|p| p.first).map(amount).sum();
            // New money is told apart only on an account the funds have to themselves, with nothing else mid-run:
            // another system's cash, or a run that has not written its books yet, would look like a deposit.
            let pool = fund_exec::pool_owner(&exchange_id, &settings.run_time, mode);
            let (shared, busy) = {
                let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
                (solo_on_account(&db, &exchange_id)?, unfinished_runs(&db, &exchange_id, &pool)?)
            };
            let new_cash = free - books - starting;
            if shared {
                batch_notes.push("a system trades on its own on this account: new money is not detected (give the funds an account of their own)".into());
            } else if busy {
                batch_notes.push("another run on this account has not finished: new money is looked for on the next run".into());
            }
            if new_cash >= MIN_MOVE && !shared && !busy {
                let funds: Vec<(String, f64, f64)> = preps
                    .iter()
                    .filter(|p| !p.first)
                    .map(|p| {
                        let mut missing = Vec::new();
                        let value: f64 = p.books.values().map(|h| fund_exec::book_value(h, &prices, quote, &mut missing)).sum();
                        (p.fund_id.clone(), p.fund.get("monthlyDeposit").and_then(Value::as_f64).unwrap_or(0.0), value)
                    })
                    .collect();
                if funds.is_empty() {
                    BTreeMap::new()
                } else {
                    fund_exec::share_deposit(new_cash, &funds)
                }
            } else {
                BTreeMap::new()
            }
        }
        None => BTreeMap::new(),
    };

    // Every fund's plan, then one pooled run for all of them.
    let mut slices = Vec::new();
    let mut fund_notes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut extras: BTreeMap<String, Value> = BTreeMap::new();
    let mut planned_ok: Vec<&FundPrep> = Vec::new();
    for p in &preps {
        let deposit = deposits.get(&p.fund_id).copied().unwrap_or(0.0);
        let needed = p.split_day || p.first || deposit >= MIN_MOVE || p.groups.iter().any(|g| g.split_day);
        let splits = if !needed {
            Ok((None, BTreeMap::new()))
        } else if p.groups.is_empty() {
            method_split(app, &p.fund_id, &p.fund, &p.members).map(|s| (Some(s), BTreeMap::new()))
        } else {
            group_splits(app, &p.fund_id, &p.fund, &p.groups).map(|(outer, inner)| (Some(outer), inner))
        };
        let (split, inner) = match splits {
            Ok(s) => s,
            Err(e) => {
                let r = batch_rows.iter().find(|r| r.system_id == p.row_id).expect("a prep comes from a row");
                fail(r, RunStatus::Failed, format!("the method's split: {e}"))?;
                continue;
            }
        };
        let input = FundInput {
            fund_id: p.book_id.clone(),
            label: p.name.clone(),
            slices: p.slices.clone(),
            split: split.clone(),
            split_day: p.split_day,
            capital: amount(p),
            deposit,
            groups: p
                .groups
                .iter()
                .map(|g| fund_exec::GroupInput { id: g.id.clone(), label: g.name.clone(), split: inner.get(&g.id).cloned(), split_day: g.split_day })
                .collect(),
        };
        let (plan, notes) = fund_exec::plan_fund(&p.books, &input, &prices, quote)?;
        slices.extend(plan);
        let mut all = p.notes.clone();
        all.extend(notes);
        fund_notes.insert(p.fund_id.clone(), all);
        let mut extra = json!({ "splitDay": p.split_day, "split": split, "deposit": deposit, "members": p.members });
        if !p.groups.is_empty() {
            extra["labels"] = json!(p.labels);
            extra["subFunds"] = json!(p
                .groups
                .iter()
                .map(|g| json!({ "id": g.id, "name": g.name, "splitDay": g.split_day, "split": inner.get(&g.id) }))
                .collect::<Vec<_>>());
        }
        extras.insert(p.fund_id.clone(), extra);
        planned_ok.push(p);
    }
    if planned_ok.is_empty() {
        return store.load_run(&day_id(row_id));
    }
    let mut batch = Batch {
        run_id: fund_exec::pool_run_id(&exchange_id, &settings.run_time, mode, &close.to_string()),
        pool: fund_exec::pool_owner(&exchange_id, &settings.run_time, mode),
        exchange_id: exchange_id.clone(),
        mode,
        quote: quote.to_string(),
        close: close.to_string(),
        armed: !live || planned_ok.iter().all(|p| batch_rows.iter().any(|r| r.system_id == p.row_id && r.armed)),
        armed_rows: if live { planned_ok.iter().map(|p| p.row_id.clone()).collect() } else { Vec::new() },
        // A slice without fresh data keeps what it holds (plan_fund); the others trade.
        data_fresh: true,
        prices,
        slices,
        // Each fund's slices as planned: a resumed batch trades this first plan, so its day records name these.
        signal: json!({ "funds": planned_ok.iter().map(|p| json!({ "id": p.fund_id, "name": p.name, "members": p.members })).collect::<Vec<_>>() }),
    };
    // Fund → the slices the first attempt planned (none known for an attempt from before they were kept).
    let mut traded: BTreeMap<String, Option<Vec<String>>> = BTreeMap::new();
    // A batch resumed after an earlier attempt trades its first plan. A fund turned off or disarmed since then would
    // still be traded by it: the batch stops for today. A fund that joined since starts tomorrow.
    if let Some(earlier) = store.load_run(&batch.run_id)?.filter(|r| !r.status.is_final()) {
        // It trades the first attempt's slices, so its records keep that plan's members, not today's planning's.
        traded = planned_members(&earlier.signal);
        batch.signal = json!({ "funds": earlier.signal.get("funds").cloned().unwrap_or_else(|| json!([])) });
        let then: BTreeSet<String> = earlier
            .signal
            .get("funds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|f| f.get("id").and_then(Value::as_str).map(String::from))
            .collect();
        let now: BTreeSet<String> = planned_ok.iter().map(|p| p.fund_id.clone()).collect();
        for p in &planned_ok {
            let r = batch_rows.iter().find(|r| r.system_id == p.row_id).expect("a prep comes from a row");
            if !then.is_subset(&now) {
                fail(r, RunStatus::GuardStopped, "a fund of this batch was turned off or disarmed after an earlier attempt: no more orders today".into())?;
            } else if !then.contains(&p.fund_id) {
                fail(r, RunStatus::GuardStopped, "joined after today's batch started: it trades from the next close".into())?;
            }
        }
        if !then.is_subset(&now) || planned_ok.iter().any(|p| !then.contains(&p.fund_id)) {
            planned_ok.retain(|p| then.contains(&p.fund_id) && then.is_subset(&now));
            if planned_ok.is_empty() {
                return store.load_run(&day_id(row_id));
            }
        }
    }
    // The batch trades for every fund in it: the strictest limits of their rows, the highest paper costs.
    let limits = batch_limits(&settings, batch_rows.iter().filter(|r| planned_ok.iter().any(|p| p.row_id == r.system_id)).map(|r| &r.settings));
    let engine = run_engine(&state, &limits);
    let outcome = match &account {
        Some(venue) => fund_exec::run_batch(&engine, &store, venue.as_ref(), &batch),
        None => {
            // Paper: one paper account per batch, like the shared live one. A fund's own paper account from
            // v1.1.19 moves into it; a starting fund puts its amount in.
            let paper = PaperVenue::new(
                public.as_ref(),
                &state.db,
                &batch.pool,
                &exchange_id,
                limits.paper_fee_pct / 100.0,
                limits.paper_slippage_pct / 100.0,
            );
            for p in &planned_ok {
                // Once per fund and paper account, whatever happens to the run after it.
                let key = format!("paper-funded:{}:{}", batch.pool, p.book_id);
                let funded = {
                    let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
                    db.query_row("SELECT EXISTS(SELECT 1 FROM execution_flags WHERE key = ?1)", params![key], |r| r.get::<_, bool>(0))
                        .map_err(|e| e.to_string())?
                };
                if !funded {
                    paper.absorb(&owner(&p.row_id))?;
                    if p.first {
                        paper.deposit(quote, amount(p))?;
                    }
                    let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
                    db.execute("INSERT OR REPLACE INTO execution_flags (key, value) VALUES (?1, ?2)", params![key, close.to_string()])
                        .map_err(|e| e.to_string())?;
                }
            }
            fund_exec::run_batch(&engine, &store, &paper, &batch)
        }
    };
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(why) => {
            // Nothing traded (the books did not match the account, a venue error): every fund says why, and the
            // scheduler tries again while the window is open.
            for p in &planned_ok {
                let r = batch_rows.iter().find(|r| r.system_id == p.row_id).expect("a prep comes from a row");
                fail(r, RunStatus::Failed, why.clone())?;
            }
            return store.load_run(&day_id(row_id));
        }
    };
    let mut mine = None;
    for p in &planned_ok {
        let mut notes = batch_notes.clone();
        notes.extend(fund_notes.remove(&p.fund_id).unwrap_or_default());
        if !live {
            notes.push("paper: new money is not simulated; the funds' amounts are the paper account".into());
        }
        let mut extra = extras.remove(&p.fund_id).unwrap_or(Value::Null);
        if let (Some(then), Some(object)) = (traded.get(&p.fund_id), extra.as_object_mut()) {
            match then {
                Some(members) => object.insert("members".into(), json!(members)),
                // Unknown: tomorrow tells joined slices by their money, as before.
                None => object.remove("members"),
            };
        }
        let record = fund_exec::day_record(&day_id(&p.row_id), &owner(&p.row_id), &p.book_id, &batch, &outcome, extra, notes);
        store.save_run(&record)?;
        // Every slice's target of the day under its own owner: a portfolio system reads its last target from
        // there tomorrow (`decide` → `portfolio_rebalance`), as it does when it trades alone.
        for slice in &p.slices {
            let owner_id = fund_exec::slice_owner(&p.book_id, &slice.member);
            store.save_run(&RunRecord {
                id: format!("manual-{owner_id}-{close}"),
                owner: owner_id,
                target: slice.target.clone(),
                signal: json!({ "poolRunId": outcome.record.id }),
                holdings_before: None,
                holdings_after: None,
                notes: Vec::new(),
                errors: Vec::new(),
                cost: 0.0,
                fees: 0.0,
                ..record.clone()
            })?;
        }
        if p.row_id == row_id {
            mine = Some(record);
        }
    }
    Ok(mine.or(store.load_run(&day_id(row_id))?))
}

/// A fund's books on an account: its systems', its cash, and any system's that left it (still holding money).
fn fund_books(conn: &Connection, fund_id: &str, exchange_id: &str, members: &[String]) -> Result<BTreeMap<String, Holdings>, String> {
    use crate::execution::fund::{slice_owner, CASH};
    let prefix = slice_owner(fund_id, "");
    let mut stmt = conn
        .prepare("SELECT owner, asset, qty FROM execution_holdings WHERE exchange_id = ?1 AND substr(owner, 1, length(?2)) = ?2")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![exchange_id, prefix], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?)))
        .map_err(|e| e.to_string())?;
    let mut out: BTreeMap<String, Holdings> = members.iter().map(String::as_str).chain([CASH]).map(|m| (m.to_string(), Holdings::new())).collect();
    for row in rows {
        let (owner_id, asset, qty) = row.map_err(|e| e.to_string())?;
        let member = owner_id.trim_start_matches(&prefix).to_string();
        // `fund:<id>:<member>` only: another fund whose id starts like this one's has a different prefix up to the colon.
        if !member.is_empty() && !member.contains(':') && qty.abs() > 1e-12 {
            out.entry(member).or_default().insert(asset, qty);
        }
    }
    Ok(out)
}

/// Whether a system trades on its own (Live) on this account.
fn solo_on_account(conn: &Connection, exchange_id: &str) -> Result<bool, String> {
    Ok(active_rows(conn)?
        .into_iter()
        .any(|r| !r.system_id.starts_with(FUND_PREFIX) && r.settings.exchange_id.as_deref() == Some(exchange_id) && r.settings.mode == ExecMode::Live))
}

/// Whether a run on this account (other than `pool`'s) is mid-way: its books are not written yet.
fn unfinished_runs(conn: &Connection, exchange_id: &str, pool: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM execution_runs WHERE exchange_id = ?1 AND owner != ?2 AND status IN ('running', 'interrupted'))",
        params![exchange_id, pool],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

/// A book moved to another owner on an account (when that owner has none yet; otherwise the old one goes).
fn move_books(conn: &Connection, exchange_id: &str, from: &str, to: &str) -> Result<(), String> {
    let count = |o: &str| -> Result<i64, String> {
        conn.query_row("SELECT COUNT(*) FROM execution_holdings WHERE exchange_id = ?1 AND owner = ?2", params![exchange_id, o], |r| r.get(0))
            .map_err(|e| e.to_string())
    };
    if count(from)? == 0 {
        return Ok(());
    }
    if count(to)? == 0 {
        conn.execute("UPDATE execution_holdings SET owner = ?3 WHERE exchange_id = ?1 AND owner = ?2", params![exchange_id, from, to])
    } else {
        conn.execute("DELETE FROM execution_holdings WHERE exchange_id = ?1 AND owner = ?2", params![exchange_id, from])
    }
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// Whether a system or fund has had a live run (day).
fn has_live_day(conn: &Connection, row_id: &str) -> Result<bool, String> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM execution_runs WHERE owner = ?1 AND mode = 'live')", params![owner(row_id)], |r| r.get(0))
        .map_err(|e| e.to_string())
}

/// The last close a fund's day ended done before `before`.
fn last_done_close(conn: &Connection, fund_owner: &str, before: &str) -> Result<Option<NaiveDate>, String> {
    let day: Option<String> = conn
        .query_row(
            "SELECT close_date FROM execution_runs WHERE owner = ?1 AND status = 'done' AND close_date IS NOT NULL AND close_date < ?2
             ORDER BY close_date DESC LIMIT 1",
            params![fund_owner, before],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(day.and_then(|d| NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok()))
}

/// A fund's books under its live names from v1.1.19's paper runs move to its paper names (or go, when those are
/// in use already), so its first live day starts from the fund's amount and the account, not from paper money.
fn move_paper_leftovers(conn: &Connection, fund_id: &str, exchange_id: &str) -> Result<(), String> {
    use crate::execution::fund::slice_owner;
    let live = slice_owner(fund_id, "");
    let paper = slice_owner(&format!("paper-{fund_id}"), "");
    let count = |prefix: &str| -> Result<i64, String> {
        conn.query_row(
            "SELECT COUNT(*) FROM execution_holdings WHERE exchange_id = ?1 AND substr(owner, 1, length(?2)) = ?2",
            params![exchange_id, prefix],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())
    };
    if count(&live)? == 0 {
        return Ok(());
    }
    if count(&paper)? == 0 {
        conn.execute(
            "UPDATE execution_holdings SET owner = ?3 || substr(owner, length(?2) + 1) WHERE exchange_id = ?1 AND substr(owner, 1, length(?2)) = ?2",
            params![exchange_id, live, paper],
        )
    } else {
        conn.execute("DELETE FROM execution_holdings WHERE exchange_id = ?1 AND substr(owner, 1, length(?2)) = ?2", params![exchange_id, live])
    }
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// The limits a batch trades with: the strictest order and turnover caps of its funds' rows, the highest paper
/// fee and slippage. Deterministic, whichever fund's run time started the batch.
fn batch_limits<'a>(first: &ManualSettings, rows: impl Iterator<Item = &'a ManualSettings>) -> ManualSettings {
    let mut out = first.clone();
    for s in rows {
        let min = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (x, y) => x.or(y),
        };
        out.max_order_value = min(out.max_order_value, s.max_order_value);
        out.daily_turnover_cap = min(out.daily_turnover_cap, s.daily_turnover_cap);
        out.paper_fee_pct = out.paper_fee_pct.max(s.paper_fee_pct);
        out.paper_slippage_pct = out.paper_slippage_pct.max(s.paper_slippage_pct);
    }
    out
}

/// A row's name for messages: the system's, or the fund's.
fn display_name(app: &AppHandle<Wry>, id: &str) -> String {
    match id.strip_prefix(FUND_PREFIX) {
        Some(fund_id) => qs_mod_systems::signals::fund(app, fund_id)
            .ok()
            .and_then(|f| f.get("name").and_then(Value::as_str).map(|n| format!("Fund {n}")))
            .unwrap_or_else(|| id.to_string()),
        None => qs_mod_systems::signals::systems(app).into_iter().find(|(s, _)| s == id).map(|(_, n)| n).unwrap_or_else(|| id.to_string()),
    }
}

/// A fund's arming rule: the system rule's mode, paper run and account checks, spot only, no member trading on
/// its own, and every member robust — or the user's own "I know a member is not robust".
fn fund_arming_checks(
    app: &AppHandle<Wry>,
    fund_id: &str,
    settings: &ManualSettings,
    paper_runs: i64,
    account: Result<String, String>,
    ack_not_robust: bool,
) -> Result<Vec<ArmCheck>, String> {
    let fund = qs_mod_systems::signals::fund(app, fund_id)?;
    let layout = fund_layout(app, fund_id, &fund)?;
    let members = layout.systems();
    let names: HashMap<String, String> = qs_mod_systems::signals::systems(app).into_iter().collect();
    let name = |m: &str| names.get(m).cloned().unwrap_or_else(|| m.to_string());
    let mut checks: Vec<ArmCheck> = arming_checks(settings, paper_runs, account, None, true, false)
        .into_iter()
        .filter(|c| c.name != "robustness")
        .collect();
    let check = |name: &str, ok: bool, detail: String| ArmCheck { name: name.into(), ok, detail };
    checks.push(check(
        "spot",
        settings.market_type() == MarketType::Spot,
        if settings.market_type() == MarketType::Spot { "spot".into() } else { "a fund trades on spot".into() },
    ));
    let (alone, subs_alone) = {
        let state = app.state::<AppState>();
        let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
        (members_trading_alone(&db, &members)?, sub_funds_trading_alone(&db, &layout.groups)?)
    };
    if let Some(parent) = qs_mod_systems::signals::parent_fund(app, fund_id) {
        let parent_name = parent.get("name").and_then(Value::as_str).unwrap_or("another fund");
        checks.push(check("sub-fund", false, format!("a sub-fund of {parent_name}: arm {parent_name}, which trades it")));
    }
    if layout.nested {
        let empty: Vec<String> = layout.groups.iter().filter(|g| g.keys.is_empty()).map(|g| g.name.clone()).collect();
        checks.push(check(
            "sub-funds",
            !layout.groups.is_empty() && empty.is_empty() && subs_alone.is_empty(),
            if layout.groups.is_empty() {
                "the fund has no sub-funds".into()
            } else if !empty.is_empty() {
                format!("{} ha(s) no systems", empty.join(", "))
            } else if subs_alone.is_empty() {
                format!("{} sub-fund(s), none trading on its own", layout.groups.len())
            } else {
                format!("{} trade(s) on their own: set their Execution to Off", subs_alone.join(", "))
            },
        ));
    }
    checks.push(check(
        "members",
        !members.is_empty() && alone.is_empty(),
        if members.is_empty() {
            "the fund has no systems".into()
        } else if alone.is_empty() {
            format!("{} system(s), none trading on its own", members.len())
        } else {
            format!("{} trade(s) on their own: set their Execution to Off", alone.iter().map(|m| name(m)).collect::<Vec<_>>().join(", "))
        },
    ));
    let weak: Vec<String> = members
        .iter()
        .filter(|m| {
            let key = qs_mod_systems::signals::run_config(app, m).ok().as_ref().and_then(portfolio_key);
            !robustness_verdict(&research_dir(), m, key.as_ref()).is_some_and(|v| v.robust)
        })
        .map(|m| name(m))
        .collect();
    checks.push(match (weak.is_empty(), ack_not_robust) {
        (true, _) => check("robustness", true, "every system is robust".into()),
        (false, true) => check("robustness", true, format!("{} not robust — armed with \"I know this system is not robust\"", weak.join(", "))),
        (false, false) => check(
            "robustness",
            false,
            format!("{} not robust (or no System Gauntlet verdict); tick \"I know this system is not robust\" to arm anyway", weak.join(", ")),
        ),
    });
    Ok(checks)
}

/// What a portfolio holds as shares at the run's prices, largest first:
/// "BTC 50 % · ETH 30 % · USD 20 %". Below 0.5 % (dust, rounding) is left out.
pub fn shares(holdings: &Holdings, prices: &BTreeMap<String, f64>, quote: &str) -> String {
    let mut values: Vec<(String, f64)> = holdings
        .iter()
        .filter(|(_, q)| **q > 0.0)
        .filter_map(|(a, q)| {
            let cash = a.eq_ignore_ascii_case(quote);
            let price = if cash { 1.0 } else { *prices.get(a)? };
            Some((if cash { USD.to_string() } else { a.clone() }, q * price))
        })
        .collect();
    let total: f64 = values.iter().map(|(_, v)| v).sum();
    if total <= 0.0 {
        return USD.into();
    }
    values.retain(|(_, v)| v / total >= 0.005);
    values.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    values.iter().map(|(a, v)| format!("{a} {:.0} %", v / total * 100.0)).collect::<Vec<_>>().join(" · ")
}

/// One line for a run: "LCES: BTC → ETH, 2 orders, fees 13.98$".
pub fn summary(name: &str, record: &RunRecord, orders: &[OrderRecord]) -> String {
    let portfolio = matches!(record.target, Target::Portfolio(_));
    let held = |h: &Option<Holdings>| -> String {
        if portfolio {
            return h.as_ref().map(|h| shares(h, &record.reference_prices, &record.quote)).unwrap_or_else(|| USD.into());
        }
        h.as_ref()
            .and_then(|h| {
                h.iter()
                    .filter(|(a, _)| !a.eq_ignore_ascii_case(&record.quote))
                    .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
                    .map(|(a, _)| a.clone())
            })
            .unwrap_or_else(|| USD.into())
    };
    let filled = orders.iter().filter(|o| o.filled().is_some()).count();
    match record.status {
        RunStatus::Done if filled == 0 => format!("{name}: holds {}, nothing to trade", held(&record.holdings_after)),
        RunStatus::Done => format!(
            "{name}: {} → {}, {filled} order{}, fees {:.2}$",
            held(&record.holdings_before),
            held(&record.holdings_after),
            if filled == 1 { "" } else { "s" },
            record.fees
        ),
        RunStatus::GuardStopped if record.errors.iter().any(|e| e.starts_with("data_fresh")) => format!(
            "{name}: skipped — {}. Still holding {}.",
            record.signal.get("freshness").and_then(|v| v.as_str()).unwrap_or("no fresh data"),
            held(&record.holdings_before)
        ),
        RunStatus::GuardStopped => format!("{name}: stopped by a guard — {}", record.errors.last().cloned().unwrap_or_default()),
        RunStatus::Partial => format!("{name}: partly done — {}", record.errors.last().cloned().unwrap_or_default()),
        _ => format!("{name}: error — {}", record.errors.last().cloned().unwrap_or_default()),
    }
}

fn notify(app: &AppHandle<Wry>, system_id: &str, record: &RunRecord, line: &str) {
    let _ = app.emit(
        RUN_EVENT,
        json!({ "systemId": system_id, "runId": record.id, "status": record.status, "summary": line }),
    );
    crate::logs::push_bot_log(app, if record.status == RunStatus::Done { "info" } else { "warn" }, format!("Manual · {line}"));
    toast_line(app, "QuantAlgo · Manual execution", line);
}

/// A Windows toast (§2.5): the WinRT wrapper tauri-plugin-notification uses.
#[cfg(windows)]
pub fn toast_line(app: &AppHandle<Wry>, title: &str, line: &str) {
    use tauri_winrt_notification::Toast;
    // A dev build has no registered AppUserModelID; it borrows PowerShell's
    // (the rule tauri-plugin-notification uses).
    let app_id = if cfg!(debug_assertions) { Toast::POWERSHELL_APP_ID.to_string() } else { app.config().identifier.clone() };
    if let Err(e) = Toast::new(&app_id).title(title).text1(line).show() {
        log::warn!(target: "algo", "the toast could not be shown: {e}");
    }
}

#[cfg(not(windows))]
pub fn toast_line(_app: &AppHandle<Wry>, _title: &str, _line: &str) {}

// ── the scheduler ───────────────────────────────────────────────────────────

fn wake_signal() -> &'static (Mutex<u64>, Condvar) {
    static WAKE: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();
    WAKE.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

/// Re-plan now (settings changed).
pub fn wake() {
    let (lock, cv) = wake_signal();
    if let Ok(mut n) = lock.lock() {
        *n += 1;
        cv.notify_all();
    }
}

fn finished(conn: &Connection, run_id: &str) -> bool {
    conn.query_row("SELECT status FROM execution_runs WHERE id = ?1", params![run_id], |r| r.get::<_, String>(0))
        .optional()
        .ok()
        .flatten()
        // A partial or failed run has not done what the signal said: it goes on
        // while its window is open (RunStatus::is_final).
        .is_some_and(|s| !matches!(s.as_str(), "running" | "interrupted" | "partial" | "failed"))
}

/// The status a run ended its last attempt with.
fn run_status(conn: &Connection, run_id: &str) -> Option<String> {
    conn.query_row("SELECT status FROM execution_runs WHERE id = ?1", params![run_id], |r| r.get::<_, String>(0))
        .optional()
        .ok()
        .flatten()
}

/// Sleep until the next due time (no polling), wake on settings changes,
/// run every system whose window is open and whose run is not finished.
pub fn start(app: AppHandle<Wry>) {
    std::thread::Builder::new()
        .name("manual-execution".into())
        .spawn(move || {
            let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
            let mut retry_at: HashMap<String, DateTime<Utc>> = HashMap::new();
            loop {
                let now = Utc::now();
                let rows = {
                    let state = app.state::<AppState>();
                    let db = match state.db.lock() {
                        Ok(db) => db,
                        Err(_) => return,
                    };
                    active_rows(&db).unwrap_or_default()
                };
                let mut next = now + ChronoDuration::hours(1);
                for row in rows {
                    let Ok(rt) = parse_run_time(&row.settings.run_time) else { continue };
                    next = next.min(next_due(now, rt));
                    let Some(close) = current_close(now, rt, row.settings.retry_hours) else { continue };
                    let id = run_id_in(&row.system_id, row.settings.mode, close);
                    let done = {
                        let state = app.state::<AppState>();
                        let db = state.db.lock().map(|db| finished(&db, &id));
                        db.unwrap_or(true)
                    };
                    if done {
                        continue;
                    }
                    if let Some(at) = retry_at.get(&id) {
                        if *at > now {
                            next = next.min(*at);
                            continue;
                        }
                    }
                    let busy = in_flight.lock().map(|mut f| !f.insert(row.system_id.clone())).unwrap_or(true);
                    if busy {
                        continue;
                    }
                    retry_at.insert(id.clone(), now + RETRY_EVERY);
                    next = next.min(now + RETRY_EVERY);
                    let (app2, flight, system_id) = (app.clone(), in_flight.clone(), row.system_id.clone());
                    let run = id.clone();
                    std::thread::spawn(move || {
                        // A run that keeps failing tells the user once, not every five minutes.
                        let before = {
                            let state = app2.state::<AppState>();
                            let status = state.db.lock().ok().and_then(|db| run_status(&db, &run));
                            status
                        };
                        let outcome = attempt(&app2, &system_id, close);
                        if let Ok(mut f) = flight.lock() {
                            f.remove(&system_id);
                        }
                        let name = display_name(&app2, &system_id);
                        match outcome {
                            Ok(Some(record)) => {
                                let orders = {
                                    let state = app2.state::<AppState>();
                                    SqliteStore { conn: &state.db }.orders(&record.id).unwrap_or_default()
                                };
                                if before.as_deref() != Some(record.status.as_str()) {
                                    notify(&app2, &system_id, &record, &summary(&name, &record, &orders));
                                }
                            }
                            Ok(None) => {}
                            Err(e) => {
                                log::warn!(target: "algo", "manual {system_id} {close}: {e}");
                                crate::logs::push_bot_log(&app2, "error", format!("Manual · {name}: {e} (retried in 5 minutes)"));
                            }
                        }
                        wake();
                    });
                }
                let (lock, cv) = wake_signal();
                let Ok(guard) = lock.lock() else { return };
                let seen = *guard;
                let wait = (next - Utc::now()).to_std().unwrap_or(Duration::from_secs(1)).max(Duration::from_secs(1));
                let _ = cv.wait_timeout_while(guard, wait, |n| *n == seen);
            }
        })
        .map(|_| ())
        .unwrap_or_else(|e| log::error!(target: "algo", "the manual execution scheduler did not start: {e}"));
}

// ── commands ────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct ManualView {
    pub system_id: String,
    pub settings: ManualSettings,
    pub armed: bool,
    pub armed_at: Option<String>,
    pub ack_not_robust: bool,
    /// UTC, RFC 3339; `None` while Off.
    pub next_run: Option<String>,
    pub paper_runs_done: i64,
    pub verdict: Option<Verdict>,
}

fn paper_runs_done(conn: &Connection, system_id: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM execution_runs WHERE owner IN (?1, ?2) AND mode = 'paper' AND status = 'done'",
        params![owner(system_id), owner_in(system_id, ExecMode::Paper)],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

fn view(conn: &Connection, system_id: &str, app: &AppHandle<Wry>) -> Result<ManualView, String> {
    let row = load_row(conn, system_id)?;
    let portfolio = qs_mod_systems::signals::run_config(app, system_id).ok().as_ref().and_then(portfolio_key);
    let settings = row.as_ref().map(|r| r.settings.clone()).unwrap_or_default();
    let next_run = (settings.mode != ExecMode::Off)
        .then(|| parse_run_time(&settings.run_time).ok())
        .flatten()
        .map(|rt| next_due(Utc::now(), rt).to_rfc3339());
    Ok(ManualView {
        system_id: system_id.to_string(),
        armed: row.as_ref().is_some_and(|r| r.armed),
        armed_at: row.as_ref().and_then(|r| r.armed_at.clone()),
        ack_not_robust: row.as_ref().is_some_and(|r| r.ack_not_robust),
        next_run,
        paper_runs_done: paper_runs_done(conn, system_id),
        verdict: robustness_verdict(&research_dir(), system_id, portfolio.as_ref()),
        settings,
    })
}

#[tauri::command(async, rename_all = "snake_case")]
pub(crate) fn manual_execution_get(system_id: String, state: State<'_, AppState>, app: AppHandle<Wry>) -> Result<ManualView, String> {
    let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
    view(&db, &system_id, &app)
}

#[tauri::command(async, rename_all = "snake_case")]
pub(crate) fn manual_execution_save(
    system_id: String,
    settings: ManualSettings,
    state: State<'_, AppState>,
    app: AppHandle<Wry>,
) -> Result<ManualView, String> {
    let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
    if let Some(id) = settings.exchange_id.as_deref().filter(|id| !id.is_empty()) {
        let (provider, _) = exchange_provider(&db, id)?;
        if !crate::venues::markets(&provider).contains(&settings.market_type()) {
            return Err(format!("This {provider} account cannot trade {}; perp is on Hyperliquid accounts.", settings.market));
        }
    }
    let cap = state.settings.lock().map(|s| s.perp_max_leverage).unwrap_or(crate::settings::DEFAULT_PERP_MAX_LEVERAGE);
    check_leverage(settings.leverage, cap)?;
    if settings.mode != ExecMode::Off {
        match system_id.strip_prefix(FUND_PREFIX) {
            Some(fund_id) => {
                if settings.market_type() != MarketType::Spot {
                    return Err("A fund trades on spot.".into());
                }
                let fund = qs_mod_systems::signals::fund(&app, fund_id)?;
                if let Some(id) = settings.exchange_id.as_deref() {
                    let whole: Vec<String> = active_rows(&db)?
                        .into_iter()
                        .filter(|r| !r.system_id.starts_with(FUND_PREFIX) && r.settings.exchange_id.as_deref() == Some(id) && r.settings.capital.kind != "fixed")
                        .map(|r| r.system_id)
                        .collect();
                    if !whole.is_empty() {
                        return Err(format!(
                            "{} trade(s) a share of this account's balance or the whole account: a fund cannot share it. Use another (sub-)account, or a fixed capital there.",
                            whole.join(", ")
                        ));
                    }
                }
                if let Some(parent) = qs_mod_systems::signals::parent_fund(&app, fund_id) {
                    let parent_name = parent.get("name").and_then(Value::as_str).unwrap_or("another fund");
                    return Err(format!("This fund is a sub-fund of {parent_name}, which trades it: set the Execution of {parent_name} instead."));
                }
                let layout = fund_layout(&app, fund_id, &fund)?;
                let alone = members_trading_alone(&db, &layout.systems())?;
                if !alone.is_empty() {
                    let names: HashMap<String, String> = qs_mod_systems::signals::systems(&app).into_iter().collect();
                    let alone: Vec<String> = alone.iter().map(|m| names.get(m).cloned().unwrap_or_else(|| m.clone())).collect();
                    return Err(format!(
                        "{} trade(s) on their own. A system trades by itself or through a fund, not both: set its Execution to Off first.",
                        alone.join(", ")
                    ));
                }
                let subs_alone = sub_funds_trading_alone(&db, &layout.groups)?;
                if !subs_alone.is_empty() {
                    return Err(format!(
                        "{} trade(s) on their own. A sub-fund trades through its fund, not by itself too: set its Execution to Off first.",
                        subs_alone.join(", ")
                    ));
                }
            }
            None => {
                if settings.capital.kind != "fixed" {
                    if let Some(id) = settings.exchange_id.as_deref() {
                        let funds_here = active_rows(&db)?
                            .into_iter()
                            .any(|r| r.system_id.starts_with(FUND_PREFIX) && r.settings.exchange_id.as_deref() == Some(id));
                        if funds_here {
                            return Err("A fund trades on this account: a share of the balance or the whole account would count the fund's money too. Use a fixed capital, or another (sub-)account.".into());
                        }
                    }
                }
                let funds = active_funds_holding(&app, &db, &system_id)?;
                if !funds.is_empty() {
                    return Err(format!(
                        "This system trades through the fund {}. A system trades by itself or through a fund, not both: set the fund's Execution to Off first.",
                        funds.join(", ")
                    ));
                }
            }
        }
    }
    save_settings(&db, &system_id, &settings)?;
    let out = view(&db, &system_id, &app);
    drop(db);
    wake();
    out
}

#[derive(Debug, Serialize)]
pub struct ArmCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Serialize)]
pub struct ArmResult {
    pub armed: bool,
    pub checks: Vec<ArmCheck>,
}

/// The arming rule (§2.3): a completed paper run, a working account and the
/// robustness verdict — or the user's own "I know this system is not
/// robust". Pure, so it is tested without a venue.
pub fn arming_checks(
    settings: &ManualSettings,
    paper_runs: i64,
    account: Result<String, String>,
    verdict: Option<&Verdict>,
    ack_not_robust: bool,
    portfolio: bool,
) -> Vec<ArmCheck> {
    let check = |name: &str, ok: bool, detail: String| ArmCheck { name: name.into(), ok, detail };
    // Portfolio mode trades on spot (card 791a9140). Listed only when it
    // refuses, so other systems' check lists stay as they were.
    let refused = (portfolio && settings.market_type() == MarketType::Perp)
        .then(|| check("portfolio", false, format!("cannot arm: {}", crate::execution::engine::PORTFOLIO_SPOT_ONLY)));
    refused.into_iter().chain([
        check("mode", settings.mode == ExecMode::Live, if settings.mode == ExecMode::Live { "Live".into() } else { "set the mode to Live first".into() }),
        check(
            "paper_run",
            paper_runs >= 1,
            if paper_runs >= 1 { format!("{paper_runs} completed paper run(s)") } else { "no completed paper run yet".into() },
        ),
        match account {
            Ok(detail) => check("account", true, detail),
            Err(e) => check("account", false, e),
        },
        match verdict {
            Some(v) if v.robust => check("robustness", true, format!("robust ({})", v.finished_at.get(..10).unwrap_or(""))),
            Some(v) if ack_not_robust => check("robustness", true, format!("{} — armed with \"I know this system is not robust\"", v.status)),
            Some(v) => check("robustness", false, format!("the System Gauntlet says {}; tick \"I know this system is not robust\" to arm anyway", v.status)),
            None if ack_not_robust => check("robustness", true, "no verdict — armed with \"I know this system is not robust\"".into()),
            None => check("robustness", false, "no System Gauntlet verdict yet; run it, or tick \"I know this system is not robust\"".into()),
        },
    ])
    .collect()
}

/// Arm Live. `external`: it lets the system trade real money from the next run.
#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn manual_execution_arm(
    system_id: String,
    ack_not_robust: Option<bool>,
    app: AppHandle<Wry>,
) -> Result<ArmResult, String> {
    let ack = ack_not_robust.unwrap_or(false);
    // Armed systems run where the data lives: never on a connected client.
    qs_core::server::executors_allowed()?;
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let (row, paper_runs) = {
            let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
            (load_row(&db, &system_id)?.ok_or("Save the Execution settings first.")?, paper_runs_done(&db, &system_id))
        };
        let exchange_id = row.settings.exchange_id.clone().unwrap_or_default();
        let account = live_venue(&state, &exchange_id, row.settings.market_type(), row.settings.leverage).and_then(|venue| {
            venue.ready()?;
            let balances = venue.balances()?;
            let quote = quote_for(&venue.label());
            // A Solana wallet must hold no more than its cap (PLAN-EXECUTION-VENUES §8).
            let creds = {
                let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
                crate::exchanges::load_credentials(&db, &exchange_id)?
            };
            let cap = crate::venues::wallet_cap_check(&creds)?.map(|c| format!(", {c}")).unwrap_or_default();
            Ok(format!("{}: {:.2} {quote} free{cap}", venue.label(), free_balance(&balances, quote)))
        });
        let checks = match system_id.strip_prefix(FUND_PREFIX) {
            Some(fund_id) => fund_arming_checks(&app, fund_id, &row.settings, paper_runs, account, ack)?,
            None => {
                // A portfolio system's verdict is its own portfolio config's (card 791a9140).
                let config = qs_mod_systems::signals::run_config(&app, &system_id).ok();
                let key = config.as_ref().and_then(portfolio_key);
                let verdict = robustness_verdict(&research_dir(), &system_id, key.as_ref());
                // An unreadable config does not block here: a portfolio run on perp refuses as well.
                let portfolio = key.is_some();
                arming_checks(&row.settings, paper_runs, account, verdict.as_ref(), ack, portfolio)
            }
        };
        let armed = checks.iter().all(|c| c.ok);
        if armed {
            let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
            // The checks above ran on the settings read before their venue calls: a Save meanwhile was not checked.
            let now = load_row(&db, &system_id)?;
            if now.map(|r| serde_json::to_value(&r.settings).ok()) != Some(serde_json::to_value(&row.settings).ok()) {
                return Err("The settings changed while they were being checked; arm again.".into());
            }
            set_armed(&db, &system_id, true, ack)?;
        }
        wake();
        Ok(ArmResult { armed, checks })
    })
    .await
    .map_err(|e| format!("Arming failed: {e}"))?
}

#[tauri::command(async, rename_all = "snake_case")]
pub(crate) fn manual_execution_disarm(system_id: String, state: State<'_, AppState>, app: AppHandle<Wry>) -> Result<ManualView, String> {
    let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
    set_armed(&db, &system_id, false, false)?;
    view(&db, &system_id, &app)
}

#[derive(Debug, Serialize)]
pub struct RunView {
    pub run: RunRecord,
    pub orders: Vec<OrderRecord>,
    pub summary: String,
}

/// A system's runs, newest first, with their orders. `read`.
#[tauri::command(async, rename_all = "snake_case")]
pub(crate) fn manual_execution_runs(
    system_id: String,
    limit: Option<u32>,
    state: State<'_, AppState>,
) -> Result<Vec<RunView>, String> {
    let ids: Vec<String> = {
        let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
        let mut stmt = db
            .prepare("SELECT id FROM execution_runs WHERE owner IN (?1, ?3) ORDER BY started_at DESC LIMIT ?2")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![owner(&system_id), limit.unwrap_or(60).min(500), owner_in(&system_id, ExecMode::Paper)], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?
    };
    let store = SqliteStore { conn: &state.db };
    ids.into_iter()
        .filter_map(|id| store.load_run(&id).ok().flatten())
        .map(|run| {
            let mut orders = store.orders(&run.id).unwrap_or_default();
            // A fund day's orders are its batch's pooled run's, shared with the other funds in it (execution::fund).
            if let Some(id) = run.signal.get("poolRunId").and_then(Value::as_str) {
                orders.extend(store.orders(id).unwrap_or_default());
            }
            let summary = summary(&system_id, &run, &orders);
            Ok(RunView { run, orders, summary })
        })
        .collect()
}

#[derive(Debug, Serialize)]
pub struct Coverage {
    pub venue: String,
    pub as_of: String,
    pub coins: Vec<String>,
    pub tradable: Vec<String>,
    pub missing: Vec<String>,
}

/// Which coins of today's universe the account's venue can trade (§2.3).
#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn manual_execution_coverage(system_id: String, exchange_id: String, app: AppHandle<Wry>) -> Result<Coverage, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let (provider, testnet, market) = {
            let state = app.state::<AppState>();
            let db = state.db.lock().map_err(|e| format!("Lock: {e}"))?;
            let (provider, testnet) = exchange_provider(&db, &exchange_id)?;
            let market = load_row(&db, &system_id)?.map(|r| r.settings.market_type()).unwrap_or(MarketType::Spot);
            (provider, testnet, market)
        };
        let config = qs_mod_systems::signals::run_config(&app, &system_id)?;
        let today = Utc::now().date_naive().to_string();
        let coins: Vec<String> = if config.get("mode").and_then(|v| v.as_str()) == Some("single_asset") {
            let pair = config.pointer("/singleAsset/pair").and_then(|v| v.as_str()).unwrap_or("");
            pair.split('/').next().filter(|b| !b.is_empty()).map(|b| vec![b.to_string()]).unwrap_or_default()
        } else {
            let universe = qs_mod_systems::signals::universe(&app, &today, config)?;
            universe
                .get("coins")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|c| c.get("symbol").and_then(|s| s.as_str())).map(String::from).collect())
                .unwrap_or_default()
        };
        let venue = crate::venues::public(&provider, testnet, market)?;
        let quote = quote_for(&provider);
        let listed: HashSet<String> = venue
            .instruments()?
            .into_iter()
            .filter(|i| i.quote().eq_ignore_ascii_case(quote))
            .map(|i| i.base().to_uppercase())
            .collect();
        let (tradable, missing): (Vec<String>, Vec<String>) = coins.iter().cloned().partition(|c| listed.contains(&c.to_uppercase()));
        Ok(Coverage { venue: venue.label(), as_of: today, coins, tradable, missing })
    })
    .await
    .map_err(|e| format!("Coverage failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resumed_batch_names_the_slices_its_first_plan_traded() {
        let signal = json!({ "funds": [
            { "id": "f", "name": "F", "members": ["a", "b"] },
            { "id": "p", "name": "P", "members": ["A/a", "B/c"] },
            { "id": "old", "name": "Old" },
        ], "slices": [] });
        let planned = planned_members(&signal);
        assert_eq!(planned["f"], Some(vec!["a".to_string(), "b".to_string()]));
        assert_eq!(planned["p"], Some(vec!["A/a".to_string(), "B/c".to_string()]));
        // A first attempt from before the members were kept: unknown, not empty.
        assert_eq!(planned["old"], None);
        assert!(planned_members(&json!({})).is_empty());
    }

    #[test]
    fn a_late_run_time_keeps_its_window_past_midnight() {
        let at = |s: &str| Utc.from_utc_datetime(&chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap());
        let rt = parse_run_time("23:45").unwrap();
        let d = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        assert_eq!(current_close(at("2026-12-08 23:50"), rt, 6), Some(d("2026-12-08")));
        // The window of the 8th's run ends at 00:15 on the 9th.
        assert_eq!(current_close(at("2026-12-09 00:05"), rt, 6), Some(d("2026-12-08")));
        assert_eq!(current_close(at("2026-12-09 00:20"), rt, 6), None);
        // An early run time is unchanged.
        let early = parse_run_time("00:15").unwrap();
        assert_eq!(current_close(at("2026-12-09 03:00"), early, 6), Some(d("2026-12-09")));
        assert_eq!(current_close(at("2026-12-09 07:00"), early, 6), None);
    }

    #[test]
    fn paper_and_live_never_share_books_or_runs() {
        let d = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        assert_eq!(owner_in("lces", ExecMode::Live), "system:lces");
        assert_eq!(owner_in("lces", ExecMode::Paper), "paper:system:lces");
        assert_eq!(run_id_in("lces", ExecMode::Live, d), "manual-lces-2026-12-08");
        assert_eq!(run_id_in("lces", ExecMode::Paper, d), "manual-paper-lces-2026-12-08");
    }

    #[test]
    fn leverage_and_the_guards_limits_are_part_of_what_arming_covers() {
        let armed = ManualSettings { market: "perp".into(), leverage: 1.0, ..ManualSettings::default() };
        for changed in [
            ManualSettings { leverage: 5.0, ..armed.clone() },
            ManualSettings { max_order_value: Some(10_000.0), ..armed.clone() },
            ManualSettings { daily_turnover_cap: Some(50_000.0), ..armed.clone() },
        ] {
            assert_ne!(changed.arming_key(), armed.arming_key());
        }
        assert_eq!(ManualSettings { run_time: "01:00".into(), ..armed.clone() }.arming_key(), armed.arming_key());
    }

    #[test]
    fn a_batch_trades_with_the_strictest_limits_of_its_funds() {
        let a = ManualSettings { max_order_value: Some(500.0), daily_turnover_cap: None, paper_fee_pct: 0.1, ..ManualSettings::default() };
        let b = ManualSettings { max_order_value: Some(300.0), daily_turnover_cap: Some(2_000.0), paper_slippage_pct: 0.2, ..ManualSettings::default() };
        let c = ManualSettings { max_order_value: None, paper_fee_pct: 0.15, ..ManualSettings::default() };
        let out = batch_limits(&a, [&a, &b, &c].into_iter());
        assert_eq!((out.max_order_value, out.daily_turnover_cap), (Some(300.0), Some(2_000.0)));
        assert_eq!((out.paper_fee_pct, out.paper_slippage_pct), (0.15, 0.2));
        // The same whichever fund started the batch.
        assert_eq!(batch_limits(&c, [&c, &b, &a].into_iter()).max_order_value, Some(300.0));
    }

    #[test]
    fn a_fund_rebalances_on_the_first_close_of_a_new_period() {
        let d = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        // A close judges the day before it: the close of 2026-12-02 is the first of December's days.
        assert!(fund_rebalances("monthly", d("2026-12-01"), d("2026-12-02")));
        assert!(!fund_rebalances("monthly", d("2026-12-02"), d("2026-12-03")));
        assert!(fund_rebalances("weekly", d("2026-12-07"), d("2026-12-08")), "Sunday to Monday");
        assert!(!fund_rebalances("weekly", d("2026-12-08"), d("2026-12-09")));
        assert!(fund_rebalances("quarterly", d("2026-12-31"), d("2027-01-02")));
        assert!(!fund_rebalances("quarterly", d("2026-11-30"), d("2026-12-02")));
        assert!(!fund_rebalances("never", d("2026-01-01"), d("2027-01-01")));
    }

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn the_run_is_due_after_the_close_and_waits_inside_its_window() {
        let rt = parse_run_time("00:15").unwrap();
        assert_eq!(due_at(d("2026-11-10"), rt), t("2026-11-10T00:15:00Z"));
        assert_eq!(window_end(d("2026-11-10"), rt, 6), t("2026-11-10T06:00:00Z"));
        assert_eq!(current_close(t("2026-11-10T00:14:59Z"), rt, 6), None, "not before the due time");
        assert_eq!(current_close(t("2026-11-10T00:15:00Z"), rt, 6), Some(d("2026-11-10")));
        assert_eq!(current_close(t("2026-11-10T05:59:00Z"), rt, 6), Some(d("2026-11-10")), "a late start still runs once");
        assert_eq!(current_close(t("2026-11-10T06:00:00Z"), rt, 6), None, "after the window the day is skipped");
        assert_eq!(next_due(t("2026-11-10T00:10:00Z"), rt), t("2026-11-10T00:15:00Z"));
        assert_eq!(next_due(t("2026-11-10T00:15:00Z"), rt), t("2026-11-11T00:15:00Z"));
        // A run time later than the retry hours still gets half an hour.
        let late = parse_run_time("07:00").unwrap();
        assert_eq!(window_end(d("2026-11-10"), late, 6), t("2026-11-10T07:30:00Z"));
        assert!(parse_run_time("25:00").is_err());
        assert_eq!(run_id("lces", d("2026-11-10")), "manual-lces-2026-11-10");
    }

    fn rotation(best: &str) -> Value {
        json!({"asOf": "2026-11-10", "best": best, "symbols": ["BTC", "ETH", "SOL", "USD"], "scores": {}})
    }

    #[test]
    fn the_signal_becomes_a_target() {
        let s = parse_signal(&rotation("ETH")).unwrap();
        assert_eq!(s.hold.as_deref(), Some("ETH"));
        assert_eq!(s.scored, vec!["BTC", "ETH", "SOL"]);
        let all = |_: &str| true;
        assert_eq!(target_for(&s, &all, false).0, Target::Hold("ETH".into()));
        assert_eq!(target_for(&parse_signal(&rotation("USD")).unwrap(), &all, false).0, Target::Flat);
        // Policy hold_usd: a pick the venue cannot trade is held as USD, flagged.
        let no_eth = |c: &str| c != "ETH";
        let (target, notes) = target_for(&s, &no_eth, false);
        assert_eq!(target, Target::Flat);
        assert!(notes[0].contains("backtest ≠ live"), "{notes:?}");
        // Single asset: long holds the base, short on spot holds cash.
        let single = |position: &str| {
            json!({"mode": "single_asset", "asOf": "2026-11-10", "symbols": ["BTC", "USDT"],
                   "singleAssetSignal": {"position": position, "close": 100000.0, "closedAt": "2026-11-10T00:00:00Z"}})
        };
        let s = parse_signal(&single("long")).unwrap();
        assert_eq!(target_for(&s, &all, false).0, Target::Hold("BTC".into()));
        let s = parse_signal(&single("short")).unwrap();
        let (target, notes) = target_for(&s, &all, false);
        assert_eq!(target, Target::Flat);
        assert!(notes[0].contains("long-only"));
        // On perp the same signal is a short (Venues 4/5).
        assert_eq!(target_for(&s, &all, true).0, Target::Short("BTC".into()));
        let none = |_: &str| false;
        assert_eq!(target_for(&s, &none, true).0, Target::Flat, "no perp for the coin: cash");
        assert!(parse_signal(&json!({"asOf": "2026-11-10", "best": null, "symbols": []})).is_err(), "no ranking");
    }

    #[test]
    fn late_hourly_candles_are_read_from_the_signal() {
        let mut live = rotation("ETH");
        assert!(path_missing(&live).is_empty(), "an engine that does not report them");
        live["pathMissing"] = json!(["SOL", "ETH"]);
        assert_eq!(path_missing(&live), vec!["SOL", "ETH"]);
        live["pathMissing"] = json!([]);
        assert!(path_missing(&live).is_empty());
        // The signal itself is unchanged by the field.
        assert_eq!(parse_signal(&live).unwrap().hold.as_deref(), Some("ETH"));
    }

    #[test]
    fn leverage_stays_under_the_cap_and_off_spot() {
        assert!(check_leverage(1.0, 3.0).is_ok());
        assert!(check_leverage(3.0, 3.0).is_ok());
        assert!(check_leverage(4.0, 3.0).unwrap_err().contains("cap of 3x"));
        assert!(check_leverage(5.0, 5.0).is_ok(), "the user raised the cap");
        assert!(check_leverage(1.5, 3.0).is_err());
        let s = ManualSettings::default();
        assert_eq!(s.leverage, 1.0, "1x is the default");
        assert!(ManualSettings { leverage: 2.0, ..s.clone() }.validate().is_err(), "spot is always 1x");
        assert!(ManualSettings { market: "perp".into(), leverage: 2.0, ..s.clone() }.validate().is_ok());
        assert!(ManualSettings { market: "perp".into(), leverage: 0.5, ..s }.validate().is_err());
    }

    #[test]
    fn a_run_never_trades_on_old_data() {
        let s = parse_signal(&rotation("ETH")).unwrap();
        let mut closes: HashMap<String, f64> = [("BTC".to_string(), 1.0), ("ETH".to_string(), 1.0)].into_iter().collect();
        let err = freshness(&s, d("2026-11-10"), &closes).unwrap_err();
        assert!(err.contains("2026-11-09") && err.contains("SOL"), "{err}");
        closes.insert("SOL".into(), 1.0);
        assert!(freshness(&s, d("2026-11-10"), &closes).is_ok());
        assert!(freshness(&s, d("2026-11-11"), &closes).unwrap_err().contains("as of 2026-11-10"), "yesterday's signal");
        let single = parse_signal(&json!({"mode": "single_asset", "asOf": "2026-11-10", "symbols": ["BTC", "USDT"],
            "singleAssetSignal": {"position": "long", "close": 1.0, "closedAt": "2026-11-09T00:00:00Z"}})).unwrap();
        assert!(freshness(&single, d("2026-11-10"), &HashMap::new()).is_err(), "the bar closed a day early");
        let single = parse_signal(&json!({"mode": "single_asset", "asOf": "2026-11-10", "symbols": ["BTC", "USDT"],
            "singleAssetSignal": {"position": "long", "close": 1.0, "closedAt": "2026-11-10T00:00:00+00:00Z"}})).unwrap();
        assert!(freshness(&single, d("2026-11-10"), &HashMap::new()).is_ok());
    }

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        conn
    }

    #[test]
    fn settings_are_checked_and_a_change_disarms_live() {
        let conn = db();
        let mut s = ManualSettings::default();
        save_settings(&conn, "lces", &s).unwrap();
        assert!(active_rows(&conn).unwrap().is_empty(), "Off is not scheduled");
        s.mode = ExecMode::Live;
        assert!(save_settings(&conn, "lces", &s).unwrap_err().contains("account"));
        s.exchange_id = Some("x1".into());
        save_settings(&conn, "lces", &s).unwrap();
        set_armed(&conn, "lces", true, true).unwrap();
        // Same arming fields: still armed.
        s.run_time = "00:30".into();
        assert!(save_settings(&conn, "lces", &s).unwrap().armed);
        // A new capital disarms.
        s.capital.value = 2_000.0;
        let row = save_settings(&conn, "lces", &s).unwrap();
        assert!(!row.armed && !row.ack_not_robust);
        assert_eq!(active_rows(&conn).unwrap().len(), 1);
        for bad in [
            ManualSettings { run_time: "24:61".into(), ..s.clone() },
            ManualSettings { retry_hours: 0, ..s.clone() },
            ManualSettings { capital: Capital { kind: "percent".into(), value: 150.0 }, ..s.clone() },
            ManualSettings { market: "futures".into(), ..s.clone() },
            ManualSettings { coverage_policy: "sometimes".into(), ..s.clone() },
            ManualSettings { restricted_symbols: vec!["SOL/USDT".into()], ..s.clone() },
        ] {
            assert!(bad.validate().is_err());
        }
        set_armed(&conn, "lces", true, false).unwrap();
        assert_eq!(disarm_all(&conn).unwrap(), 1);
        assert!(!load_row(&conn, "lces").unwrap().unwrap().armed);
    }

    #[test]
    fn restricted_coins_are_listed_per_system_for_the_backtest() {
        let conn = db();
        let mut s = ManualSettings { coverage_policy: "restrict".into(), restricted_symbols: vec!["hype".into(), "LEO".into(), "HYPE".into()], ..ManualSettings::default() };
        save_settings(&conn, "lces", &s).unwrap();
        s.coverage_policy = "hold_usd".into();
        save_settings(&conn, "sces", &s).unwrap();
        let map = restrictions(&conn).unwrap();
        assert_eq!(map.len(), 1, "only the restrict policy restricts");
        assert_eq!(map["lces"], vec!["HYPE", "LEO"]);
    }

    #[test]
    fn exactly_one_run_per_close_date() {
        let conn = db();
        assert!(!finished(&conn, "manual-lces-2026-11-10"));
        let rec_json = |status: &str| {
            conn.execute(
                "INSERT INTO execution_runs (id, owner, exchange_id, mode, close_date, status, started_at, record_json)
                 VALUES ('manual-lces-2026-11-10', 'system:lces', 'x', 'paper', '2026-11-10', ?1, 't', '{}')
                 ON CONFLICT(id) DO UPDATE SET status = excluded.status",
                params![status],
            )
            .unwrap();
        };
        rec_json("interrupted");
        assert!(!finished(&conn, "manual-lces-2026-11-10"), "an interrupted run resumes");
        rec_json("done");
        assert!(finished(&conn, "manual-lces-2026-11-10"));
        // The unique index refuses a second run of the same system and close date.
        let second = conn.execute(
            "INSERT INTO execution_runs (id, owner, exchange_id, mode, close_date, status, started_at, record_json)
             VALUES ('other-id', 'system:lces', 'x', 'paper', '2026-11-10', 'done', 't', '{}')",
            [],
        );
        assert!(second.is_err());
    }

    #[test]
    fn arming_needs_a_paper_run_an_account_and_a_verdict_or_the_tick() {
        let live = ManualSettings { mode: ExecMode::Live, exchange_id: Some("x".into()), ..ManualSettings::default() };
        let robust = Verdict { run_id: "r".into(), status: "robust".into(), robust: true, finished_at: "2026-11-04".into() };
        let fragile = Verdict { status: "not_robust".into(), robust: false, ..robust.clone() };
        let ok = |checks: &[ArmCheck]| checks.iter().all(|c| c.ok);
        assert!(ok(&arming_checks(&live, 1, Ok("ok".into()), Some(&robust), false, false)));
        assert!(!ok(&arming_checks(&live, 0, Ok("ok".into()), Some(&robust), false, false)), "no paper run");
        assert!(!ok(&arming_checks(&live, 1, Err("Bybit: Your api key has expired.".into()), Some(&robust), false, false)));
        assert!(!ok(&arming_checks(&live, 1, Ok("ok".into()), Some(&fragile), false, false)));
        assert!(ok(&arming_checks(&live, 1, Ok("ok".into()), Some(&fragile), true, false)), "the user's own tick");
        assert!(!ok(&arming_checks(&live, 1, Ok("ok".into()), None, false, false)));
        assert!(!ok(&arming_checks(&ManualSettings::default(), 1, Ok("ok".into()), Some(&robust), false, false)), "mode is not Live");
        // Portfolio mode arms on spot (card 791a9140) with no extra line; on perp it never arms,
        // not even with the "not robust" tick.
        let portfolio_spot = arming_checks(&live, 1, Ok("ok".into()), Some(&robust), false, true);
        assert!(ok(&portfolio_spot));
        assert!(!portfolio_spot.iter().any(|c| c.name == "portfolio"));
        let perp = ManualSettings { market: "perp".into(), ..live.clone() };
        let refused = arming_checks(&perp, 1, Ok("ok".into()), Some(&robust), true, true);
        assert!(!ok(&refused));
        assert!(refused.iter().any(|c| c.name == "portfolio" && !c.ok && c.detail.contains("spot only")), "{:?}", refused.iter().map(|c| &c.detail).collect::<Vec<_>>());
        assert!(ok(&arming_checks(&perp, 1, Ok("ok".into()), Some(&robust), false, false)), "single pick on perp as before");
        let plain = arming_checks(&live, 1, Ok("ok".into()), Some(&robust), false, false);
        assert_eq!(plain.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["mode", "paper_run", "account", "robustness"]);
    }

    #[test]
    fn portfolio_signals_carry_their_weights() {
        assert!(portfolio_on(&json!({"mode": "rotation", "portfolio": {"enabled": true}})));
        assert!(portfolio_on(&json!({"portfolio": {"enabled": true, "positions": 3}})), "rotation is the default mode");
        assert!(!portfolio_on(&json!({"portfolio": {"enabled": false}})));
        assert!(!portfolio_on(&json!({"mode": "single_asset", "portfolio": {"enabled": true}})), "the engine ignores it there");
        assert!(!portfolio_on(&json!({"mode": "rotation"})));
        let live = json!({"asOf": "2026-11-10", "best": "ETH", "symbols": ["ETH", "BTC", "USD"],
                          "portfolioTarget": {"ETH": 0.5, "BTC": 0.25, "USD": 0.25}});
        let s = parse_signal(&live).unwrap();
        assert_eq!(s.portfolio.unwrap(), [("BTC".to_string(), 0.25), ("ETH".into(), 0.5), ("USD".into(), 0.25)].into_iter().collect());
        assert_eq!(s.hold.as_deref(), Some("ETH"), "best keeps its single-pick meaning");
        assert!(parse_signal(&json!({"asOf": "2026-11-10", "symbols": ["ETH"], "portfolioTarget": {"ETH": 0.5}})).unwrap_err().contains("add up"));
        assert!(parse_signal(&json!({"asOf": "2026-11-10", "symbols": ["ETH"], "portfolioTarget": {"ETH": -1.0, "USD": 2.0}})).is_err());
        assert!(parse_signal(&json!({"asOf": "2026-11-10", "symbols": ["ETH"], "portfolioTarget": ["ETH"]})).is_err());
        assert!(parse_signal(&json!({"asOf": "2026-11-10", "symbols": ["ETH"], "best": "ETH"})).unwrap().portfolio.is_none());
    }

    #[test]
    fn portfolio_weights_trade_in_the_accounts_quote_and_untradable_shares_hold_it() {
        let w: BTreeMap<String, f64> = [("BTC", 0.4), ("HYPE", 0.2), ("USD", 0.4)].into_iter().map(|(a, w)| (a.to_string(), w)).collect();
        let (out, notes) = portfolio_weights(&w, "USDT", &|c: &str| c != "HYPE");
        assert_eq!(out.len(), 2);
        assert!((out["BTC"] - 0.4).abs() < 1e-12 && (out["USDT"] - 0.6).abs() < 1e-12, "{out:?}");
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("HYPE") && notes[0].contains("backtest ≠ live"), "{notes:?}");
        let (out, notes) = portfolio_weights(&w, "USDC", &|_| true);
        assert_eq!(out.keys().cloned().collect::<Vec<_>>(), ["BTC", "HYPE", "USDC"]);
        assert!(notes.is_empty());
    }

    #[test]
    fn a_portfolio_trades_when_its_assets_change_or_every_day_and_repairs_an_unfinished_run() {
        let target = |assets: &[(&str, f64)]| PortfolioTarget { weights: assets.iter().map(|(a, w)| (a.to_string(), *w)).collect(), rebalance: true };
        let run = |status: &str, t: Value| -> RunRecord {
            serde_json::from_value(json!({"id": "manual-p-2026-11-09", "owner": "system:p", "exchange_id": "x", "mode": "paper",
                "close_date": "2026-11-09", "status": status, "target": t, "quote": "USDT", "started_at": "t"})).unwrap()
        };
        let today = target(&[("BTC", 0.5), ("ETH", 0.3), ("USDT", 0.2)]);
        // The same assets with other weights: the weights drift, nothing trades.
        let same = run("done", json!({"kind": "portfolio", "asset": {"weights": {"BTC": 0.4, "ETH": 0.4, "USDT": 0.2}, "rebalance": true}}));
        let (go, why) = portfolio_rebalance(false, Some(&same), &today);
        assert!(!go, "{why}");
        assert!(why.contains("drift"), "{why}");
        // Every day under the daily rule.
        assert!(portfolio_rebalance(true, Some(&same), &today).0);
        // A coin joins or leaves, or the cash share goes: trade.
        let other = run("done", json!({"kind": "portfolio", "asset": {"weights": {"BTC": 0.5, "SOL": 0.3, "USDT": 0.2}, "rebalance": false}}));
        let (go, why) = portfolio_rebalance(false, Some(&other), &today);
        assert!(go && why.contains("SOL"), "{why}");
        assert!(portfolio_rebalance(false, Some(&same), &target(&[("BTC", 0.6), ("ETH", 0.4)])).0);
        // The first run, and the run after the single pick or USD.
        assert!(portfolio_rebalance(false, None, &today).0);
        assert!(portfolio_rebalance(false, Some(&run("done", json!({"kind": "hold", "asset": "BTC"}))), &today).0);
        assert!(!portfolio_rebalance(false, Some(&run("done", json!({"kind": "flat"}))), &target(&[("USDT", 1.0)])).0, "all cash stays all cash");
        // A run that did not finish leaves the account off its target: trade back.
        for status in ["partial", "failed", "guard_stopped", "interrupted"] {
            let (go, why) = portfolio_rebalance(false, Some(&run(status, json!({"kind": "portfolio", "asset": {"weights": {"BTC": 0.5, "ETH": 0.3, "USDT": 0.2}, "rebalance": true}}))), &today);
            assert!(go && why.contains(status), "{status}: {why}");
        }
    }

    #[test]
    fn the_portfolio_block_decides_which_verdict_counts() {
        let on = json!({"mode": "rotation", "portfolio": {"enabled": true, "positions": 2, "weighting": "equal", "notTrending": "withUsd", "rebalance": "onChange"}});
        let snake = json!({"portfolio": {"enabled": true, "positions": 2, "not_trending": "with_usd", "rebalance": "on_change"}});
        assert_eq!(portfolio_key(&on), portfolio_key(&snake), "defaults and spellings match");
        assert!(portfolio_key(&json!({"portfolio": {"enabled": true, "positions": 3}})) != portfolio_key(&on));
        assert!(portfolio_key(&json!({"portfolio": {"enabled": false, "positions": 2}})).is_none());
        assert!(!portfolio_rebalances_daily(&on));
        assert!(portfolio_rebalances_daily(&json!({"portfolio": {"enabled": true, "rebalance": "daily"}})));
    }

    #[test]
    fn the_newest_verdict_of_the_system_counts() {
        let dir = std::env::temp_dir().join(format!("qs-manual-verdict-{}", uuid::Uuid::new_v4()));
        let write_with = |id: &str, system: &str, finished: &str, verdict: Value, file: &str, config: Value| {
            let run = dir.join(id);
            std::fs::create_dir_all(&run).unwrap();
            std::fs::write(
                run.join("run.json"),
                json!({"id": id, "kind": "robustness", "status": "done", "system": {"id": system}, "finished_at": finished, "config": config}).to_string(),
            )
            .unwrap();
            let body = if file == "verdict.json" { verdict } else { json!({ "verdict": verdict }) };
            std::fs::write(run.join(file), body.to_string()).unwrap();
        };
        let single = json!({"mode": "rotation", "topN": 5});
        let write = |id: &str, system: &str, finished: &str, verdict: Value, file: &str| write_with(id, system, finished, verdict, file, single.clone());
        write("a", "lces", "2026-11-01T00:00:00Z", json!({"status": "robust", "robust": true}), "verdict.json");
        write("b", "lces", "2026-11-03T00:00:00Z", json!({"status": "not_robust", "robust": false}), "results.json");
        write("c", "other", "2026-11-04T00:00:00Z", json!({"status": "robust", "robust": true}), "verdict.json");
        let v = robustness_verdict(&dir, "lces", None).unwrap();
        assert_eq!((v.run_id.as_str(), v.robust), ("b", false));
        assert!(robustness_verdict(&dir, "none", None).is_none());

        // Portfolio mode (card 791a9140): only a Gauntlet of the same portfolio block counts, both ways.
        let portfolio = json!({"mode": "rotation", "portfolio": {"enabled": true, "positions": 2}});
        let key = portfolio_key(&portfolio);
        assert!(robustness_verdict(&dir, "lces", key.as_ref()).is_none(), "the single pick's verdict is not the portfolio's");
        write_with("d", "lces", "2026-11-05T00:00:00Z", json!({"status": "robust", "robust": true}), "verdict.json", portfolio.clone());
        assert_eq!(robustness_verdict(&dir, "lces", key.as_ref()).unwrap().run_id, "d");
        assert_eq!(robustness_verdict(&dir, "lces", None).unwrap().run_id, "b", "and the portfolio's is not the single pick's");
        let three = portfolio_key(&json!({"portfolio": {"enabled": true, "positions": 3}}));
        assert!(robustness_verdict(&dir, "lces", three.as_ref()).is_none(), "another number of positions is another system");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_reads_as_one_line() {
        let mut rec: RunRecord = serde_json::from_value(json!({
            "id": "manual-lces-2026-11-10", "owner": "system:lces", "exchange_id": "x", "mode": "paper",
            "status": "done", "target": {"kind": "hold", "asset": "ETH"}, "quote": "USDT",
            "holdings_before": {"BTC": 0.1}, "holdings_after": {"ETH": 2.49, "USDT": 3.0},
            "fees": 13.98, "started_at": "t"
        }))
        .unwrap();
        assert_eq!(summary("LCES", &rec, &[]), "LCES: holds ETH, nothing to trade");
        rec.status = RunStatus::GuardStopped;
        rec.errors = vec!["data_fresh: the signal is not from the candle that just closed".into()];
        rec.signal = json!({"freshness": "no 2026-11-09 candle yet for SOL"});
        assert_eq!(summary("LCES", &rec, &[]), "LCES: skipped — no 2026-11-09 candle yet for SOL. Still holding BTC.");
    }

    #[test]
    fn a_portfolio_run_reads_as_its_shares() {
        let rec: RunRecord = serde_json::from_value(json!({
            "id": "manual-p-2026-11-10", "owner": "system:p", "exchange_id": "x", "mode": "paper", "status": "done",
            "target": {"kind": "portfolio", "asset": {"weights": {"BTC": 0.5, "ETH": 0.3, "USDT": 0.2}, "rebalance": false}},
            "quote": "USDT", "reference_prices": {"BTC": 100000.0, "ETH": 4000.0, "USDT": 1.0},
            "holdings_before": {"BTC": 0.05, "ETH": 0.75, "USDT": 2000.0, "SOL": 0.001},
            "holdings_after": {"BTC": 0.05, "ETH": 0.75, "USDT": 2000.0, "SOL": 0.001},
            "started_at": "t"
        }))
        .unwrap();
        // SOL has no price in the run (dust from earlier) and stays out.
        assert_eq!(summary("P", &rec, &[]), "P: holds BTC 50 % · ETH 30 % · USD 20 %, nothing to trade");
        assert_eq!(shares(&Holdings::new(), &rec.reference_prices, "USDT"), "USD");
    }

    /// Paper end to end (card 791a9140): a real `live` result of a portfolio system → the
    /// signal → the account's weights → the engine on Binance's real public book through the
    /// paper venue. No keys, nothing is sent. The signal's prices are today's mids, as for a run
    /// a few minutes after the close (an old signal's closes would be months away from the book).
    /// `PORTFOLIO_LIVE_JSON=<live result> cargo test -p tauri-plugin-algo --lib -- --ignored live_paper_portfolio --nocapture`
    #[test]
    #[ignore = "reads a live result file and Binance's public order books"]
    fn live_paper_portfolio_from_a_live_result() {
        use crate::execution::cex::CexVenue;
        let path = std::env::var("PORTFOLIO_LIVE_JSON").expect("PORTFOLIO_LIVE_JSON names a live result with portfolioTarget");
        let live: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let signal = parse_signal(&live).unwrap();
        let wanted = signal.portfolio.clone().expect("the live result carries portfolioTarget");
        let market = CexVenue::new("binance", "", "", false).unwrap();
        let listed: HashSet<String> =
            market.instruments().unwrap().into_iter().filter(|i| i.quote() == "USDT").map(|i| i.base().to_uppercase()).collect();
        let (weights, notes) = portfolio_weights(&wanted, "USDT", &|c: &str| listed.contains(&c.to_uppercase()));
        let mut target = PortfolioTarget { weights, rebalance: true };
        let (rebalance, why) = portfolio_rebalance(false, None, &target);
        target.rebalance = rebalance;
        println!("signal as of {}: {wanted:?}\n  account weights {:?}\n  {why}; {notes:?}", signal.as_of, target.weights);
        let mut refs: BTreeMap<String, f64> = [("USDT".to_string(), 1.0)].into_iter().collect();
        for coin in target.weights.keys().filter(|c| *c != "USDT") {
            let mid = market.order_book(&market.instrument(&format!("{coin}/USDT")).unwrap()).unwrap().mid().unwrap();
            refs.insert(coin.clone(), mid);
        }
        let conn = Mutex::new(Connection::open_in_memory().unwrap());
        crate::db::init_db(&conn.lock().unwrap()).unwrap();
        let paper = PaperVenue::new(&market, &conn, "system:qa", "binance-paper", 0.001, 0.0005);
        paper.fund_if_empty("USDT", 10_000.0).unwrap();
        let req = RunRequest {
            run_id: "qa-portfolio".into(),
            owner: "system:qa".into(),
            exchange_id: "binance-paper".into(),
            mode: Mode::Paper,
            quote: "USDT".into(),
            target: Target::Portfolio(target.clone()),
            reference_prices: refs.clone(),
            data_fresh: true,
            armed: false,
            account_belongs: true,
            close_date: Some(signal.as_of.clone()),
            signal: json!({"portfolioTarget": wanted}),
            initial_capital: Some(10_000.0),
            initial_holdings: None,
            leverage: 1.0,
            armed_rows: Vec::new(),
        };
        let store = SqliteStore { conn: &conn };
        let rec = Engine::default().run(&store, &paper, &req).unwrap();
        let orders = store.orders("qa-portfolio").unwrap();
        for o in &orders {
            let r = o.report.as_ref().unwrap();
            println!("  {} {:?} {} {} at {} fee {:.4} {}", o.leg, o.side, r.filled_qty, o.instrument.filters.symbol, r.avg_price, r.fee_amount, r.fee_asset);
        }
        println!("  {}", summary("QA", &rec, &orders));
        println!("  fees {:.4}$ cost {:.4}$ status {:?} {:?}", rec.fees, rec.cost, rec.status, rec.errors);
        assert_eq!(rec.status, RunStatus::Done, "{:?}", rec.errors);
        let after = rec.holdings_after.clone().unwrap();
        let value = |a: &str, q: f64| q * refs.get(a).copied().unwrap_or(0.0);
        let total: f64 = after.iter().map(|(a, q)| value(a, *q)).sum();
        println!("  asset   Live Eval  held after");
        for (asset, w) in &target.weights {
            let got = value(asset, after.get(asset).copied().unwrap_or(0.0)) / total;
            println!("  {asset:<6} {:>8.2} % {:>9.2} %", w * 100.0, got * 100.0);
            // Fee 0.1 %, paper slippage 0.05 %, 0.1 % sizing room and lot steps.
            assert!((got - w).abs() < 0.005, "{asset}: {got} vs {w}");
        }
    }
}
