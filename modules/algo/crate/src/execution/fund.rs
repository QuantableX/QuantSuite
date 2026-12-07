//! A fund trades its systems on one account (card f338e314).
//!
//! Every system's slice of the fund is an owner of its own on the account,
//! `fund:<fund>:<system>`, with its own books: each slice trades exactly what
//! its system trades, so the fund follows its backtest, where every member
//! pays its own fills. The fund's own cash (a split under 100 %) is one more
//! book, `fund:<fund>:cash`, that never trades.
//!
//! A day (`run_day`) is three steps on the same account, one engine run per
//! slice and close (so a retry resumes and a finished slice is never run
//! again):
//! 1. On a split day (the first run, or the fund's rebalance day) every slice
//!    above its share of the fund trades to its system's target scaled down to
//!    that share; the money it frees stays as cash in its books.
//! 2. That cash moves in the books to the slices below their share. No order:
//!    it is the same account.
//! 3. Every other slice trades to its system's target with all of its money.
//!
//! New money on the account (a deposit) is booked to the slices before that,
//! split like the method splits the day. Pure apart from the engine calls,
//! so it is tested with the mock venue.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::engine::{Engine, RunRequest};
use super::store::{Holdings, PortfolioTarget, RunRecord, RunStatus, RunStore, Target};
use super::venue::ExecutionVenue;
use crate::runtime::Mode;

/// The book of the fund's own cash.
pub const CASH: &str = "cash";
/// Book entries below this (in the quote) are rounding, not money to move.
pub const MIN_MOVE: f64 = 1.0;

pub fn slice_owner(fund_id: &str, member: &str) -> String {
    format!("fund:{fund_id}:{member}")
}

pub fn slice_run_id(fund_id: &str, member: &str, close: &str) -> String {
    format!("manual-fund:{fund_id}:{member}-{close}")
}

/// One system's day inside the fund: its own target from its live signal.
#[derive(Debug, Clone)]
pub struct SliceDay {
    pub member: String,
    pub target: Target,
    pub data_fresh: bool,
    pub signal: Value,
}

#[derive(Debug, Clone)]
pub struct FundDay {
    pub fund_id: String,
    pub close: String,
    pub exchange_id: String,
    pub mode: Mode,
    pub quote: String,
    pub armed: bool,
    pub slices: Vec<SliceDay>,
    /// Member → share of the fund the method gives it today. Needed on a split
    /// day and for a deposit; what is left of 1 is the fund's own cash.
    pub split: Option<BTreeMap<String, f64>>,
    /// A split day: the first run, or the fund's rebalance day.
    pub split_day: bool,
    /// The fund's amount, booked on the very first run.
    pub capital: f64,
    /// New money found on the account, booked by `split` before trading.
    pub deposit: f64,
    /// Every asset the books may hold, in the quote (the quote itself is 1).
    pub prices: BTreeMap<String, f64>,
}

#[derive(Debug)]
pub struct FundOutcome {
    pub status: RunStatus,
    pub slices: Vec<(String, RunRecord)>,
    pub notes: Vec<String>,
    /// The books before anything moved, and after the day, per member.
    pub before: BTreeMap<String, Holdings>,
    pub after: BTreeMap<String, Holdings>,
}

/// What a book is worth at `prices`; an asset without a price counts 0 and is named in `missing`.
pub fn book_value(holdings: &Holdings, prices: &BTreeMap<String, f64>, quote: &str, missing: &mut Vec<String>) -> f64 {
    holdings
        .iter()
        .map(|(asset, qty)| {
            if asset.eq_ignore_ascii_case(quote) {
                return *qty;
            }
            match prices.get(asset) {
                Some(p) => qty * p,
                None => {
                    if !missing.contains(asset) {
                        missing.push(asset.clone());
                    }
                    0.0
                }
            }
        })
        .sum()
}

/// A slice's target when it keeps only `keep` (0..1) of its money: the rest
/// stays as cash in its books, to be moved to the slices below their share.
pub fn scale_target(target: &Target, keep: f64, quote: &str) -> Target {
    let keep = keep.clamp(0.0, 1.0);
    let mut weights: BTreeMap<String, f64> = match target {
        Target::Hold(asset) => [(asset.clone(), keep)].into_iter().collect(),
        Target::Portfolio(p) => p
            .weights
            .iter()
            .filter(|(a, _)| !a.eq_ignore_ascii_case(quote))
            .map(|(a, w)| (a.clone(), w * keep))
            .collect(),
        // Flat (and a perp short, which a fund never trades) holds cash anyway.
        _ => BTreeMap::new(),
    };
    if weights.is_empty() {
        return Target::Flat;
    }
    let invested: f64 = weights.values().sum();
    weights.insert(quote.to_string(), (1.0 - invested).max(0.0));
    Target::Portfolio(PortfolioTarget { weights, rebalance: true })
}

/// Money per member by `split` (missing members get nothing; the rest is the fund's cash, under `CASH`).
pub fn by_split(amount: f64, split: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    let mut out: BTreeMap<String, f64> = split.iter().map(|(m, s)| (m.clone(), amount * s.max(0.0))).collect();
    let used: f64 = out.values().sum();
    out.insert(CASH.into(), (amount - used).max(0.0));
    out
}

/// Cash moves of a split day: from the books above their target (`spare` = what each can give, its cash) to the
/// books below it, in proportion to what each is short. Returns member → change of its cash.
pub fn transfers(spare: &BTreeMap<String, f64>, short: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    let give: f64 = spare.values().filter(|v| **v > 0.0).sum();
    let need: f64 = short.values().filter(|v| **v > 0.0).sum();
    let moved = give.min(need);
    let mut out = BTreeMap::new();
    if moved < MIN_MOVE {
        return out;
    }
    for (m, v) in spare.iter().filter(|(_, v)| **v > 0.0) {
        *out.entry(m.clone()).or_insert(0.0) -= moved * v / give;
    }
    for (m, v) in short.iter().filter(|(_, v)| **v > 0.0) {
        *out.entry(m.clone()).or_insert(0.0) += moved * v / need;
    }
    out
}

fn add_cash(h: &mut Holdings, quote: &str, delta: f64) {
    let entry = h.entry(quote.to_string()).or_insert(0.0);
    *entry += delta;
    if entry.abs() < 1e-9 {
        h.remove(quote);
    }
}

/// The worst of the slices' outcomes: a day is done when every slice is.
pub fn combined_status(statuses: impl IntoIterator<Item = RunStatus>) -> RunStatus {
    let rank = |s: RunStatus| match s {
        RunStatus::Done => 0,
        RunStatus::GuardStopped => 1,
        RunStatus::Partial => 2,
        RunStatus::Failed => 3,
        RunStatus::Running | RunStatus::Interrupted => 4,
    };
    statuses.into_iter().max_by_key(|s| rank(*s)).unwrap_or(RunStatus::Done)
}

/// One fund day on `venue` (the fund's account, or its paper account).
pub fn run_day(engine: &Engine, store: &dyn RunStore, venue: &dyn ExecutionVenue, day: &FundDay) -> Result<FundOutcome, String> {
    let q = day.quote.as_str();
    let mut members: Vec<String> = day.slices.iter().map(|s| s.member.clone()).collect();
    members.push(CASH.into());
    let owner = |m: &str| slice_owner(&day.fund_id, m);
    let mut books: BTreeMap<String, Holdings> = BTreeMap::new();
    for m in &members {
        books.insert(m.clone(), store.holdings(&owner(m), &day.exchange_id)?);
    }
    let before = books.clone();
    let mut notes = Vec::new();
    let save = |m: &str, h: &Holdings| store.set_holdings(&owner(m), &day.exchange_id, h);

    // The very first run: the fund's amount, split by the method.
    let first = books.values().all(|h| h.values().all(|q| q.abs() < 1e-12));
    if first {
        let split = day.split.as_ref().ok_or("the first run needs the method's split")?;
        for (m, amount) in by_split(day.capital, split) {
            if let Some(h) = books.get_mut(&m) {
                add_cash(h, q, amount);
                save(&m, h)?;
            }
        }
        notes.push(format!("first run: {:.2} {q} split by the method", day.capital));
    }
    // New money on the account, split like the method splits today.
    if day.deposit >= MIN_MOVE {
        let split = day.split.as_ref().ok_or("a deposit needs the method's split")?;
        for (m, amount) in by_split(day.deposit, split) {
            if let Some(h) = books.get_mut(&m) {
                add_cash(h, q, amount);
                save(&m, h)?;
            }
        }
        notes.push(format!("deposit: {:.2} {q} new on the account, split by the method", day.deposit));
    }

    let mut missing = Vec::new();
    let values: BTreeMap<String, f64> = books.iter().map(|(m, h)| (m.clone(), book_value(h, &day.prices, q, &mut missing))).collect();
    if !missing.is_empty() {
        notes.push(format!("no price for {}: counted as 0 when splitting", missing.join(", ")));
    }
    let total: f64 = values.values().sum();
    let wanted: Option<BTreeMap<String, f64>> = match (&day.split, day.split_day && !first) {
        (Some(split), true) => Some(by_split(total, split)),
        _ => None,
    };
    let topped_up: Vec<String> = if day.deposit >= MIN_MOVE || first { members.clone() } else { Vec::new() };

    let mut slices: Vec<(String, RunRecord)> = Vec::new();
    let run = |slice: &SliceDay, target: Target| -> Result<RunRecord, String> {
        let req = RunRequest {
            run_id: slice_run_id(&day.fund_id, &slice.member, &day.close),
            owner: owner(&slice.member),
            exchange_id: day.exchange_id.clone(),
            mode: day.mode,
            quote: day.quote.clone(),
            target,
            reference_prices: day.prices.clone(),
            data_fresh: slice.data_fresh,
            armed: day.armed,
            account_belongs: true,
            close_date: Some(day.close.clone()),
            signal: slice.signal.clone(),
            initial_capital: None,
            initial_holdings: None,
            leverage: 1.0,
        };
        engine.run(store, venue, &req)
    };
    // A Portfolio slice that only drifts trades nothing, unless money came in or the split moves it.
    let own_target = |slice: &SliceDay, refreshed: bool| match &slice.target {
        Target::Portfolio(p) if refreshed && !p.rebalance => Target::Portfolio(PortfolioTarget { weights: p.weights.clone(), rebalance: true }),
        t => t.clone(),
    };

    // 1. Slices above their share keep only that share.
    let mut done = std::collections::BTreeSet::new();
    if let Some(wanted) = &wanted {
        for slice in &day.slices {
            let (value, want) = (values[&slice.member], wanted.get(&slice.member).copied().unwrap_or(0.0));
            if value - want >= MIN_MOVE && value > 0.0 {
                let record = run(slice, scale_target(&slice.target, want / value, q))?;
                notes.push(format!("{}: keeps {:.2} of {:.2} {q} (split day)", slice.member, want, value));
                slices.push((slice.member.clone(), record));
                done.insert(slice.member.clone());
            }
        }
        // 2. Their freed cash goes to the books below their share.
        for m in &members {
            books.insert(m.clone(), store.holdings(&owner(m), &day.exchange_id)?);
        }
        let mut missing = Vec::new();
        let mut spare = BTreeMap::new();
        let mut short = BTreeMap::new();
        for m in &members {
            let value = book_value(&books[m], &day.prices, q, &mut missing);
            let want = wanted.get(m).copied().unwrap_or(0.0);
            let cash = books[m].get(q).copied().unwrap_or(0.0).max(0.0);
            if value > want {
                spare.insert(m.clone(), (value - want).min(cash));
            } else {
                short.insert(m.clone(), want - value);
            }
        }
        for (m, delta) in transfers(&spare, &short) {
            if let Some(h) = books.get_mut(&m) {
                add_cash(h, q, delta);
                save(&m, h)?;
            }
            notes.push(format!("{m}: {delta:+.2} {q} moved in the books"));
        }
    }
    // 3. Everyone else trades to its system's target.
    for slice in day.slices.iter().filter(|s| !done.contains(&s.member)) {
        let refreshed = wanted.is_some() || topped_up.contains(&slice.member);
        let record = run(slice, own_target(slice, refreshed))?;
        slices.push((slice.member.clone(), record));
    }
    let mut after = BTreeMap::new();
    for m in &members {
        after.insert(m.clone(), store.holdings(&owner(m), &day.exchange_id)?);
    }
    let status = combined_status(slices.iter().map(|(_, r)| r.status));
    Ok(FundOutcome { status, slices, notes, before, after })
}

/// The parent record of a fund day, under the fund's own owner: what the
/// pages list, with each slice's run and status in `signal.slices`.
pub fn day_record(id: &str, owner: &str, day: &FundDay, outcome: &FundOutcome, started_at: String) -> RunRecord {
    let combine = |books: &BTreeMap<String, Holdings>| {
        let mut all = Holdings::new();
        for h in books.values() {
            for (a, q) in h {
                *all.entry(a.clone()).or_insert(0.0) += q;
            }
        }
        all
    };
    let fees = outcome.slices.iter().map(|(_, r)| r.fees).sum();
    let cost = outcome.slices.iter().map(|(_, r)| r.cost).sum();
    let mut notes = outcome.notes.clone();
    let mut errors = Vec::new();
    for (m, r) in &outcome.slices {
        notes.extend(r.notes.iter().map(|n| format!("{m}: {n}")));
        errors.extend(r.errors.iter().map(|e| format!("{m}: {e}")));
    }
    RunRecord {
        id: id.to_string(),
        owner: owner.to_string(),
        exchange_id: day.exchange_id.clone(),
        mode: day.mode.as_str().to_string(),
        close_date: Some(day.close.clone()),
        status: outcome.status,
        target: Target::Flat,
        quote: day.quote.clone(),
        signal: json!({
            "fund": day.fund_id,
            "splitDay": day.split_day,
            "split": day.split,
            "deposit": day.deposit,
            "slices": outcome.slices.iter().map(|(m, r)| json!({
                "member": m, "runId": r.id, "status": r.status.as_str(), "target": r.target,
            })).collect::<Vec<_>>(),
        }),
        reference_prices: day.prices.clone(),
        route: None,
        guards: Vec::new(),
        holdings_before: Some(combine(&outcome.before)),
        holdings_after: Some(combine(&outcome.after)),
        dust: Vec::new(),
        planned: None,
        notes,
        errors,
        cost,
        fees,
        started_at,
        finished_at: Some(super::engine::now_rfc3339()),
        timings: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(pairs: &[(&str, f64)]) -> BTreeMap<String, f64> {
        pairs.iter().map(|(m, s)| (m.to_string(), *s)).collect()
    }

    #[test]
    fn a_slice_that_keeps_part_of_its_money_holds_the_rest_as_cash() {
        let Target::Portfolio(p) = scale_target(&Target::Hold("SOL".into()), 0.6, "USDT") else { panic!() };
        assert_eq!(p.weights, split(&[("SOL", 0.6), ("USDT", 0.4)]));
        assert!(p.rebalance);
        let mixed = Target::Portfolio(PortfolioTarget { weights: split(&[("BTC", 0.5), ("ETH", 0.3), ("USDT", 0.2)]), rebalance: false });
        let Target::Portfolio(p) = scale_target(&mixed, 0.5, "USDT") else { panic!() };
        assert_eq!(p.weights, split(&[("BTC", 0.25), ("ETH", 0.15), ("USDT", 0.6)]));
        assert_eq!(scale_target(&Target::Flat, 0.5, "USDT"), Target::Flat);
    }

    #[test]
    fn the_split_books_the_rest_as_the_funds_own_cash() {
        let out = by_split(1000.0, &split(&[("a", 0.5), ("b", 0.3)]));
        assert_eq!(out, split(&[("a", 500.0), ("b", 300.0), (CASH, 200.0)]));
    }

    #[test]
    fn transfers_move_only_what_is_spare_in_proportion_to_what_is_short() {
        // a can give 120, c 30; b is short 100, d 50: 150 moves.
        let moves = transfers(&split(&[("a", 120.0), ("c", 30.0)]), &split(&[("b", 100.0), ("d", 50.0)]));
        assert_eq!(moves, split(&[("a", -120.0), ("b", 100.0), ("c", -30.0), ("d", 50.0)]));
        // Less to give than needed: each gets its part of what there is.
        let moves = transfers(&split(&[("a", 60.0)]), &split(&[("b", 100.0), ("d", 20.0)]));
        assert_eq!(moves, split(&[("a", -60.0), ("b", 50.0), ("d", 10.0)]));
        // Rounding moves nothing.
        assert!(transfers(&split(&[("a", 0.5)]), &split(&[("b", 0.5)])).is_empty());
    }

    #[test]
    fn a_day_is_as_good_as_its_worst_slice() {
        assert_eq!(combined_status([RunStatus::Done, RunStatus::Done]), RunStatus::Done);
        assert_eq!(combined_status([RunStatus::Done, RunStatus::Partial, RunStatus::GuardStopped]), RunStatus::Partial);
        assert_eq!(combined_status([RunStatus::Failed, RunStatus::Interrupted]), RunStatus::Interrupted);
    }

    #[test]
    fn book_value_names_what_it_cannot_price() {
        let h: Holdings = [("USDT".to_string(), 10.0), ("SOL".to_string(), 2.0), ("XYZ".to_string(), 5.0)].into_iter().collect();
        let mut missing = Vec::new();
        let v = book_value(&h, &split(&[("SOL", 100.0)]), "USDT", &mut missing);
        assert_eq!((v, missing), (210.0, vec!["XYZ".to_string()]));
    }
}
