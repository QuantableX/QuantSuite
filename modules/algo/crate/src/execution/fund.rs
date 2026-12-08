//! Funds trade their systems on shared accounts, netted (cards f338e314,
//! 7ff3a616).
//!
//! Every system's slice of a fund is an owner of its own on the account,
//! `fund:<fund>:<system>`, with its own books; the fund's own cash (a split
//! under 100 %) is one more book, `fund:<fund>:cash`, that never trades.
//!
//! Every fund on an account with the same run time and mode runs as one
//! batch (`run_batch`): the slices' books are added into one pool owner,
//! `pool:<exchange>`, the pool gets the sum of what every slice wants to hold
//! after the day, and the engine trades once, only the difference. One
//! slice going SOL -> cash while another goes cash -> SOL sends no order.
//! `allocate` then hands the result back to the books: what cancels out
//! between slices changes hands at the day's reference price, free; the
//! slices on the net side share what really filled and pay its fills and
//! fees. The books always add up to what the pool holds.
//!
//! The fund backtests stay as they are (every system pays its own fills):
//! live is at most as expensive. Pure apart from the engine call, so it is
//! tested with the mock venue.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::engine::{apply_fill, Engine, RunRequest};
use super::store::{Holdings, OrderRecord, PortfolioTarget, RunRecord, RunStatus, RunStore, Target};
use super::venue::{ExecutionVenue, Side};
use crate::runtime::Mode;

/// The book of a fund's own cash.
pub const CASH: &str = "cash";
/// Book entries below this (in the quote) are rounding, not money to move.
pub const MIN_MOVE: f64 = 1.0;

pub fn slice_owner(fund_id: &str, member: &str) -> String {
    format!("fund:{fund_id}:{member}")
}

/// The pool of one batch: an account, a run time and a mode. Paper and live, or two run times, never share one.
pub fn pool_owner(exchange_id: &str, run_time: &str, mode: Mode) -> String {
    format!("pool:{exchange_id}:{}:{}", run_time.replace(':', ""), mode.as_str())
}

/// One pooled run per batch and close.
pub fn pool_run_id(exchange_id: &str, run_time: &str, mode: Mode, close: &str) -> String {
    format!("manual-{}-{close}", pool_owner(exchange_id, run_time, mode))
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

/// Money per member by `split` (missing members get nothing; the rest is the fund's cash, under `CASH`).
pub fn by_split(amount: f64, split: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    let mut out: BTreeMap<String, f64> = split.iter().map(|(m, s)| (m.clone(), amount * s.max(0.0))).collect();
    let used: f64 = out.values().sum();
    out.insert(CASH.into(), (amount - used).max(0.0));
    out
}

pub fn add_to(h: &mut Holdings, asset: &str, delta: f64) {
    let entry = h.entry(asset.to_string()).or_insert(0.0);
    *entry += delta;
    if entry.abs() < 1e-12 {
        h.remove(asset);
    }
}

/// What a slice wants to hold after the day: `value` spread by its target at `prices`. A portfolio that only drifts
/// (`rebalance: false`) keeps its book; an asset without a price is kept as it is.
pub fn wanted(book: &Holdings, value: f64, target: &Target, prices: &BTreeMap<String, f64>, quote: &str) -> Holdings {
    let weights: BTreeMap<String, f64> = match target {
        Target::Hold(asset) => [(asset.clone(), 1.0)].into_iter().collect(),
        Target::Portfolio(p) if p.rebalance => p.weights.clone(),
        Target::Portfolio(_) => return book.clone(),
        // Flat, and a short a fund never trades on spot: cash.
        _ => BTreeMap::new(),
    };
    let mut out = Holdings::new();
    let mut cash = value;
    for (asset, w) in weights.iter().filter(|(a, w)| **w > 0.0 && !a.eq_ignore_ascii_case(quote)) {
        match prices.get(asset).filter(|p| **p > 0.0) {
            Some(p) => {
                add_to(&mut out, asset, value * w / p);
                cash -= value * w;
            }
            None => {
                // Not priced today: what the book holds of it stays, the rest of its share stays cash.
                if let Some(q) = book.get(asset) {
                    add_to(&mut out, asset, *q);
                }
            }
        }
    }
    add_to(&mut out, quote, cash.max(0.0));
    out
}

/// One system's day inside a fund: its own target from its live signal.
#[derive(Debug, Clone)]
pub struct SliceDay {
    pub member: String,
    pub label: String,
    pub target: Target,
    pub data_fresh: bool,
}

/// One fund's part of a batch.
#[derive(Debug, Clone)]
pub struct FundInput {
    pub fund_id: String,
    pub label: String,
    pub slices: Vec<SliceDay>,
    /// Member → share of the fund the method gives it today (what is left of 1 is the fund's own cash). Needed on
    /// the first run, a split day and for a deposit.
    pub split: Option<BTreeMap<String, f64>>,
    /// The first run, or the fund's rebalance day.
    pub split_day: bool,
    /// The fund's amount, booked on its very first run.
    pub capital: f64,
    /// This fund's part of the new money found on the account.
    pub deposit: f64,
}

/// Whether the fund's systems changed since its books were made: a member without money (it joined) or money in
/// the book of a system that is no longer a member (it left). That day is a split day, so the money moves.
pub fn membership_changed(books: &BTreeMap<String, Holdings>, members: &[String], prices: &BTreeMap<String, f64>, quote: &str) -> bool {
    let value = |m: &str| books.get(m).map(|h| book_value(h, prices, quote, &mut Vec::new())).unwrap_or(0.0);
    let started = books.values().any(|h| !h.is_empty());
    let joined = members.iter().any(|m| value(m) < MIN_MOVE);
    let left = books.keys().filter(|m| m.as_str() != CASH && !members.contains(m)).any(|m| value(m) >= MIN_MOVE);
    started && (joined || left)
}

/// A fund's slices for a batch, from their books (member → book, the fund's cash under `CASH`): the first run's
/// capital and a deposit booked by the split, a split day's moves between the books, and what every slice wants.
pub fn plan_fund(
    books: &BTreeMap<String, Holdings>,
    input: &FundInput,
    prices: &BTreeMap<String, f64>,
    quote: &str,
) -> Result<(Vec<PlannedSlice>, Vec<String>), String> {
    let mut books = books.clone();
    for m in input.slices.iter().map(|s| s.member.as_str()).chain([CASH]) {
        books.entry(m.to_string()).or_default();
    }
    let mut notes = Vec::new();
    let first = books.values().all(|h| h.values().all(|x| x.abs() < 1e-12));
    let split = || input.split.as_ref().ok_or_else(|| format!("{}: the method's split is missing", input.label));
    if first {
        for (m, amount) in by_split(input.capital, split()?) {
            if let Some(h) = books.get_mut(&m) {
                add_to(h, quote, amount);
            }
        }
        notes.push(format!("first run: {:.2} {quote} split by the method", input.capital));
    }
    if input.deposit >= MIN_MOVE {
        for (m, amount) in by_split(input.deposit, split()?) {
            if let Some(h) = books.get_mut(&m) {
                add_to(h, quote, amount);
            }
        }
        notes.push(format!("deposit: {:.2} {quote} new money, split by the method", input.deposit));
    }
    let mut missing = Vec::new();
    let mut values: BTreeMap<String, f64> = books.iter().map(|(m, h)| (m.clone(), book_value(h, prices, quote, &mut missing))).collect();
    if !missing.is_empty() {
        notes.push(format!("no price for {}: counted as 0", missing.join(", ")));
    }
    if input.split_day && !first {
        let total: f64 = values.values().sum();
        let shares = by_split(total, split()?);
        // Every book, a system that left the fund included (its share is 0).
        for m in books.keys().cloned().collect::<Vec<_>>() {
            let want = shares.get(&m).copied().unwrap_or(0.0);
            let Some(h) = books.get_mut(&m) else { continue };
            let have = values.get(&m).copied().unwrap_or(0.0);
            if (want - have).abs() >= MIN_MOVE {
                // Cash moves in the books; the batch sells and buys what that changes.
                add_to(h, quote, want - have);
                values.insert(m.clone(), want);
                notes.push(format!("{m}: {:+.2} {quote} to its share (rebalance)", want - have));
            }
        }
    }
    let refreshed = first || input.split_day || input.deposit >= MIN_MOVE;
    let mut out = Vec::new();
    // A system no longer in the fund: on the split day its share is 0, so it sells everything to the others.
    for (m, book) in books.iter().filter(|(m, _)| m.as_str() != CASH && !input.slices.iter().any(|s| &s.member == *m)) {
        let want = if input.split_day { wanted(book, 0.0, &Target::Flat, prices, quote) } else { book.clone() };
        out.push(PlannedSlice { owner: slice_owner(&input.fund_id, m), label: format!("{} · {m} (left the fund)", input.label), before: book.clone(), wanted: want });
    }
    for s in &input.slices {
        let book = books[&s.member].clone();
        let target = match &s.target {
            Target::Portfolio(p) if refreshed && !p.rebalance => Target::Portfolio(PortfolioTarget { weights: p.weights.clone(), rebalance: true }),
            t => t.clone(),
        };
        let want = if s.data_fresh {
            wanted(&book, values[&s.member], &target, prices, quote)
        } else {
            notes.push(format!("{}: no fresh data, keeps what it holds", s.label));
            book.clone()
        };
        out.push(PlannedSlice { owner: slice_owner(&input.fund_id, &s.member), label: format!("{} · {}", input.label, s.label), before: book, wanted: want });
    }
    let cash = books[CASH].clone();
    let cash_value = values[CASH];
    out.push(PlannedSlice {
        owner: slice_owner(&input.fund_id, CASH),
        label: format!("{} · cash", input.label),
        wanted: wanted(&cash, cash_value, &Target::Flat, prices, quote),
        before: cash,
    });
    Ok((out, notes))
}

/// New money on a shared account, split between its funds: by their planned monthly deposits, or by their value
/// when none plans one.
pub fn share_deposit(amount: f64, funds: &[(String, f64, f64)]) -> BTreeMap<String, f64> {
    let planned: f64 = funds.iter().map(|(_, monthly, _)| monthly.max(0.0)).sum();
    let valued: f64 = funds.iter().map(|(_, _, value)| value.max(0.0)).sum();
    funds
        .iter()
        .map(|(id, monthly, value)| {
            let share = if planned > 0.0 {
                monthly.max(0.0) / planned
            } else if valued > 0.0 {
                value.max(0.0) / valued
            } else {
                1.0 / funds.len() as f64
            };
            (id.clone(), amount * share)
        })
        .collect()
}

/// One slice in a batch: its books before trading (capital, deposits and split moves already in) and what it wants.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedSlice {
    pub owner: String,
    /// "Fund name · system", for the pages.
    pub label: String,
    pub before: Holdings,
    pub wanted: Holdings,
}

/// Each slice's books after the pooled run. Per asset: the slices on the side of the net change share what the pool
/// really traded (quantity and quote, fees included); the opposite side is matched in full inside the batch at the
/// reference price. What is left over (rounding, dust, fees paid in another asset) goes to the holders pro rata.
pub fn allocate(
    slices: &[PlannedSlice],
    pool_before: &Holdings,
    pool_after: &Holdings,
    flows: &BTreeMap<String, f64>,
    prices: &BTreeMap<String, f64>,
    quote: &str,
) -> BTreeMap<String, Holdings> {
    let mut out: BTreeMap<String, Holdings> = slices.iter().map(|s| (s.owner.clone(), s.before.clone())).collect();
    let mut assets: Vec<String> = slices.iter().flat_map(|s| s.before.keys().chain(s.wanted.keys()).cloned()).collect();
    assets.sort();
    assets.dedup();
    for asset in assets.iter().filter(|a| !a.eq_ignore_ascii_case(quote)) {
        let delta = |s: &PlannedSlice| s.wanted.get(asset).copied().unwrap_or(0.0) - s.before.get(asset).copied().unwrap_or(0.0);
        let buys: f64 = slices.iter().map(delta).filter(|d| *d > 0.0).sum();
        let sells: f64 = slices.iter().map(delta).filter(|d| *d < 0.0).map(f64::abs).sum();
        if buys <= 0.0 && sells <= 0.0 {
            continue;
        }
        let price = prices.get(asset).copied().unwrap_or(0.0);
        let matched = buys.min(sells);
        let traded = pool_after.get(asset).copied().unwrap_or(0.0) - pool_before.get(asset).copied().unwrap_or(0.0);
        let flow = flows.get(asset).copied().unwrap_or(0.0);
        let net_buy = buys >= sells;
        for s in slices {
            let d = delta(s);
            if d == 0.0 {
                continue;
            }
            let book = out.get_mut(&s.owner).expect("every slice has a book");
            let on_net_side = (d > 0.0) == net_buy;
            if !on_net_side {
                // Matched in full by the other side, at the reference price.
                add_to(book, asset, d);
                add_to(book, quote, -d * price);
                continue;
            }
            let side_total = if net_buy { buys } else { sells };
            let share = d.abs() / side_total;
            // Its part of the matched quantity, at the reference price ...
            let internal = matched * share * d.signum();
            add_to(book, asset, internal);
            add_to(book, quote, -internal * price);
            // ... and its part of what the venue really filled, with its quote and fees.
            let real = if net_buy { traded.max(0.0) } else { traded.min(0.0) };
            add_to(book, asset, real * share);
            // A fill the other way than the books asked for is nobody's on this side: the leftover pass shares it.
            if real != 0.0 {
                add_to(book, quote, flow * share);
            }
        }
    }
    // Leftovers per asset, pro rata to what each book holds of it (rounding, dust, fees in another asset).
    for asset in pool_after.keys().chain(pool_before.keys()).cloned().collect::<std::collections::BTreeSet<_>>() {
        let booked: f64 = out.values().map(|h| h.get(&asset).copied().unwrap_or(0.0)).sum();
        let rest = pool_after.get(&asset).copied().unwrap_or(0.0) - booked;
        if rest.abs() < 1e-12 {
            continue;
        }
        let holders: Vec<(String, f64)> =
            out.iter().map(|(o, h)| (o.clone(), h.get(&asset).copied().unwrap_or(0.0).max(0.0))).filter(|(_, q)| *q > 0.0).collect();
        let total: f64 = holders.iter().map(|(_, q)| q).sum();
        if total > 0.0 {
            for (o, q) in holders {
                add_to(out.get_mut(&o).unwrap(), &asset, rest * q / total);
            }
        } else if let Some(first) = slices.first() {
            add_to(out.get_mut(&first.owner).unwrap(), &asset, rest);
        }
    }
    out
}

/// Each slice's part of the fees the pool paid: per asset, the slices on the side of the net change share them by
/// how much each wanted to move (the matched part is free).
pub fn fee_shares(slices: &[PlannedSlice], orders: &[OrderRecord], quote: &str) -> BTreeMap<String, f64> {
    let mut fees: BTreeMap<String, f64> = BTreeMap::new();
    for o in orders {
        if let Some(r) = o.filled() {
            if o.instrument.quote().eq_ignore_ascii_case(quote) {
                *fees.entry(o.instrument.base().to_string()).or_insert(0.0) += r.fee_quote;
            }
        }
    }
    let mut out: BTreeMap<String, f64> = slices.iter().map(|s| (s.owner.clone(), 0.0)).collect();
    for (asset, fee) in fees {
        let delta = |s: &PlannedSlice| s.wanted.get(&asset).copied().unwrap_or(0.0) - s.before.get(&asset).copied().unwrap_or(0.0);
        let buys: f64 = slices.iter().map(delta).filter(|d| *d > 0.0).sum();
        let sells: f64 = slices.iter().map(delta).filter(|d| *d < 0.0).map(f64::abs).sum();
        let (net_buy, side) = (buys >= sells, buys.max(sells));
        if side <= 0.0 {
            continue;
        }
        for s in slices {
            let d = delta(s);
            if d != 0.0 && (d > 0.0) == net_buy {
                *out.entry(s.owner.clone()).or_insert(0.0) += fee * d.abs() / side;
            }
        }
    }
    out
}

/// The quote each asset brought into the pool through the run's fills, fees included (negative for buys).
pub fn flows(orders: &[OrderRecord], quote: &str) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    for o in orders {
        let Some(r) = o.filled() else { continue };
        if !o.instrument.quote().eq_ignore_ascii_case(quote) {
            continue;
        }
        let flow = match o.side {
            Side::Buy => -(r.quote_amount + r.fee_in(quote)),
            Side::Sell => r.quote_amount - r.fee_in(quote),
        };
        *out.entry(o.instrument.base().to_string()).or_insert(0.0) += flow;
    }
    out
}

#[derive(Debug, Clone)]
pub struct Batch {
    pub run_id: String,
    /// `pool_owner(..)` of the batch.
    pub pool: String,
    pub exchange_id: String,
    pub mode: Mode,
    pub quote: String,
    pub close: String,
    pub armed: bool,
    /// Live: the funds' Manual rows, re-read before every order (a Disarm during the run stops it).
    pub armed_rows: Vec<String>,
    pub data_fresh: bool,
    pub prices: BTreeMap<String, f64>,
    pub slices: Vec<PlannedSlice>,
    /// What the pages show about the batch (its funds).
    pub signal: Value,
}

#[derive(Debug)]
pub struct BatchOutcome {
    pub record: RunRecord,
    /// The slices the run traded for: the snapshot of its first attempt.
    pub slices: Vec<PlannedSlice>,
    pub after: BTreeMap<String, Holdings>,
    /// Owner → its part of the run's fees (in the quote).
    pub fees: BTreeMap<String, f64>,
}

/// One pooled run: every slice's books into the pool, the engine to the sum of what they want, the result back to
/// the books. Resumable: the first attempt's snapshot stays in the run's record and every attempt allocates from it.
pub fn run_batch(engine: &Engine, store: &dyn RunStore, venue: &dyn ExecutionVenue, batch: &Batch) -> Result<BatchOutcome, String> {
    let q = batch.quote.as_str();
    let pool = batch.pool.clone();
    let existing = store.load_run(&batch.run_id)?;
    let slices: Vec<PlannedSlice> = match existing.as_ref().and_then(|r| r.signal.get("slices").cloned()) {
        Some(snapshot) => serde_json::from_value(snapshot).map_err(|e| format!("the batch snapshot: {e}"))?,
        None => batch.slices.clone(),
    };
    let mut pool_before = Holdings::new();
    let mut want = Holdings::new();
    for s in &slices {
        for (a, x) in &s.before {
            add_to(&mut pool_before, a, *x);
        }
        for (a, x) in &s.wanted {
            add_to(&mut want, a, *x);
        }
    }
    let mut prices = batch.prices.clone();
    for asset in want.keys().chain(pool_before.keys()) {
        if !prices.contains_key(asset) && !asset.eq_ignore_ascii_case(q) {
            if let Some(mid) = venue.instrument(&format!("{asset}/{q}")).and_then(|i| venue.order_book(&i)).ok().and_then(|b| b.mid()) {
                prices.insert(asset.clone(), mid);
            }
        }
    }
    // A coin without any price cannot be planned: the slices keep it, outside the pool, and say so.
    let unpriced: Vec<String> = pool_before
        .keys()
        .chain(want.keys())
        .filter(|a| !a.eq_ignore_ascii_case(q) && !prices.get(*a).is_some_and(|p| *p > 0.0))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let without = |h: &Holdings| -> Holdings { h.iter().filter(|(a, _)| !unpriced.contains(a)).map(|(a, x)| (a.clone(), *x)).collect() };
    let kept: BTreeMap<String, Holdings> = slices
        .iter()
        .map(|s| (s.owner.clone(), s.before.iter().filter(|(a, _)| unpriced.contains(a)).map(|(a, x)| (a.clone(), *x)).collect()))
        .collect();
    let slices: Vec<PlannedSlice> = slices
        .iter()
        .map(|s| PlannedSlice { owner: s.owner.clone(), label: s.label.clone(), before: without(&s.before), wanted: without(&s.wanted) })
        .collect();
    let pool_before = without(&pool_before);
    let want = without(&want);
    // A first attempt, or one that stopped before the engine read its books: the pool gets them now. The account
    // must hold at least what the books say, or the books are wrong (a withdrawal, another bot, an open order):
    // trading on them would move money that is not the funds'.
    let started = existing.as_ref().is_some_and(|r| r.holdings_before.is_some());
    if !started {
        let balances = venue.balances()?;
        for (asset, booked) in &pool_before {
            let free = balances.iter().filter(|b| b.asset.eq_ignore_ascii_case(asset)).map(|b| b.free).sum::<f64>();
            if *booked > free + (booked.abs() * 1e-6).max(1e-9) {
                return Err(format!(
                    "the account holds {free} {asset} free, the funds' books {booked}: a withdrawal, another bot or an open order. \
                     Nothing traded; it is tried again while the run's window is open"
                ));
            }
        }
        store.set_holdings(&pool, &batch.exchange_id, &pool_before)?;
    }
    let mut missing = Vec::new();
    let total = book_value(&want, &prices, q, &mut missing);
    let weights: BTreeMap<String, f64> = if total > 0.0 {
        want.iter()
            .map(|(a, x)| (a.clone(), if a.eq_ignore_ascii_case(q) { *x } else { x * prices.get(a).copied().unwrap_or(0.0) } / total))
            .filter(|(_, w)| *w > 0.0)
            .collect()
    } else {
        [(q.to_string(), 1.0)].into_iter().collect()
    };
    let mut signal = batch.signal.clone();
    if let Some(object) = signal.as_object_mut() {
        object.insert("slices".into(), serde_json::to_value(&slices).map_err(|e| e.to_string())?);
        if !unpriced.is_empty() {
            object.insert("unpriced".into(), json!(unpriced));
        }
    }
    let req = RunRequest {
        run_id: batch.run_id.clone(),
        owner: pool.clone(),
        exchange_id: batch.exchange_id.clone(),
        mode: batch.mode,
        quote: batch.quote.clone(),
        target: Target::Portfolio(PortfolioTarget { weights, rebalance: true }),
        reference_prices: prices.clone(),
        data_fresh: batch.data_fresh,
        armed: batch.armed,
        account_belongs: true,
        close_date: Some(batch.close.clone()),
        signal,
        initial_capital: None,
        initial_holdings: None,
        leverage: 1.0,
        armed_rows: batch.armed_rows.clone(),
    };
    let record = engine.run(store, venue, &req)?;
    let orders = store.orders(&record.id)?;
    let filled = orders.iter().any(|o| o.filled().is_some());
    // The pool is only the sum of the books while it trades.
    store.set_holdings(&pool, &batch.exchange_id, &Holdings::new())?;
    let books_now = || -> Result<BTreeMap<String, Holdings>, String> {
        slices.iter().map(|s| Ok((s.owner.clone(), store.holdings(&s.owner, &batch.exchange_id)?))).collect()
    };
    // Cut off mid-run: the books wait for the resume, which allocates from the same snapshot. Stopped before any
    // fill (Stop all trading, not armed, a guard): nothing moves, not even between the books.
    if record.status == RunStatus::Interrupted || (!filled && record.status == RunStatus::GuardStopped) {
        let after = books_now()?;
        return Ok(BatchOutcome { record, slices, after, fees: BTreeMap::new() });
    }
    // What the pool holds now: its books before the run and every fill since.
    let before = record.holdings_before.clone().unwrap_or_else(|| pool_before.clone());
    let mut pool_after = before.clone();
    for o in &orders {
        if let Some(r) = o.filled() {
            apply_fill(&mut pool_after, &o.instrument, o.side, r);
        }
    }
    let mut after = allocate(&slices, &before, &pool_after, &flows(&orders, q), &prices, q);
    for (owner, h) in after.iter_mut() {
        for (asset, x) in kept.get(owner).into_iter().flatten() {
            add_to(h, asset, *x);
        }
    }
    let fees = fee_shares(&slices, &orders, q);
    for (owner, h) in &after {
        store.set_holdings(owner, &batch.exchange_id, h)?;
    }
    Ok(BatchOutcome { record, slices, after, fees })
}

/// The day record of one fund in a batch, under the fund's own owner: what the pages list.
pub fn day_record(id: &str, owner: &str, fund_id: &str, batch: &Batch, outcome: &BatchOutcome, extra: Value, notes: Vec<String>) -> RunRecord {
    let prefix = format!("fund:{fund_id}:");
    let q = batch.quote.as_str();
    let mut missing = Vec::new();
    let mine: Vec<&PlannedSlice> = outcome.slices.iter().filter(|s| s.owner.starts_with(&prefix)).collect();
    let mut before = Holdings::new();
    let mut after = Holdings::new();
    let rows: Vec<Value> = mine
        .iter()
        .map(|s| {
            let now = outcome.after.get(&s.owner).cloned().unwrap_or_default();
            for (a, x) in &s.before {
                add_to(&mut before, a, *x);
            }
            for (a, x) in &now {
                add_to(&mut after, a, *x);
            }
            json!({
                "member": s.owner.trim_start_matches(&prefix),
                "before": book_value(&s.before, &batch.prices, q, &mut missing),
                "after": book_value(&now, &batch.prices, q, &mut missing),
                "holds": now,
            })
        })
        .collect();
    let mut signal = json!({ "fund": fund_id, "poolRunId": outcome.record.id, "slices": rows, "batch": batch.signal });
    if let (Some(object), Some(more)) = (signal.as_object_mut(), extra.as_object()) {
        object.extend(more.clone());
    }
    let fees: f64 = mine.iter().map(|s| outcome.fees.get(&s.owner).copied().unwrap_or(0.0)).sum();
    let others = outcome.slices.len() - mine.len();
    let mut notes = notes;
    if others > 0 {
        notes.push(format!("netted with {others} slice(s) of other funds on this account"));
    }
    RunRecord {
        id: id.to_string(),
        owner: owner.to_string(),
        exchange_id: batch.exchange_id.clone(),
        mode: batch.mode.as_str().to_string(),
        close_date: Some(batch.close.clone()),
        status: outcome.record.status,
        target: Target::Flat,
        quote: batch.quote.clone(),
        signal,
        reference_prices: batch.prices.clone(),
        route: None,
        guards: outcome.record.guards.clone(),
        holdings_before: Some(before),
        holdings_after: Some(after),
        dust: outcome.record.dust.clone(),
        planned: None,
        notes,
        errors: outcome.record.errors.clone(),
        // This fund's part of the pooled run's fees, and of its cost in the same proportion.
        cost: if outcome.record.fees > 0.0 { outcome.record.cost * fees / outcome.record.fees } else { 0.0 },
        fees,
        started_at: outcome.record.started_at.clone(),
        finished_at: outcome.record.finished_at.clone(),
        timings: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(pairs: &[(&str, f64)]) -> Holdings {
        pairs.iter().map(|(a, q)| (a.to_string(), *q)).collect()
    }

    fn prices() -> BTreeMap<String, f64> {
        h(&[("SOL", 200.0), ("ETH", 4000.0)])
    }

    fn slice(owner: &str, before: &[(&str, f64)], wanted: &[(&str, f64)]) -> PlannedSlice {
        PlannedSlice { owner: owner.into(), label: owner.into(), before: h(before), wanted: h(wanted) }
    }

    fn sum(books: &BTreeMap<String, Holdings>) -> Holdings {
        let mut out = Holdings::new();
        for b in books.values() {
            for (a, q) in b {
                add_to(&mut out, a, *q);
            }
        }
        out
    }

    #[test]
    fn a_slice_wants_its_value_spread_by_its_target() {
        let book = h(&[("USDT", 100.0), ("SOL", 1.0)]);
        assert_eq!(wanted(&book, 300.0, &Target::Hold("ETH".into()), &prices(), "USDT"), h(&[("ETH", 0.075)]));
        assert_eq!(wanted(&book, 300.0, &Target::Flat, &prices(), "USDT"), h(&[("USDT", 300.0)]));
        let mix = Target::Portfolio(PortfolioTarget { weights: h(&[("SOL", 0.5), ("USDT", 0.5)]), rebalance: true });
        assert_eq!(wanted(&book, 300.0, &mix, &prices(), "USDT"), h(&[("SOL", 0.75), ("USDT", 150.0)]));
        let drift = Target::Portfolio(PortfolioTarget { weights: h(&[("SOL", 1.0)]), rebalance: false });
        assert_eq!(wanted(&book, 300.0, &drift, &prices(), "USDT"), book);
        // Not priced: kept, and its share stays cash.
        assert_eq!(wanted(&h(&[("XYZ", 5.0)]), 100.0, &Target::Hold("XYZ".into()), &prices(), "USDT"), h(&[("XYZ", 5.0), ("USDT", 100.0)]));
    }

    #[test]
    fn opposite_moves_cancel_and_change_hands_at_the_reference_price() {
        // a: SOL -> cash, b: cash -> SOL. The pool trades nothing.
        let slices = [slice("a", &[("SOL", 1.0)], &[("USDT", 200.0)]), slice("b", &[("USDT", 200.0)], &[("SOL", 1.0)])];
        let pool = h(&[("SOL", 1.0), ("USDT", 200.0)]);
        let out = allocate(&slices, &pool, &pool, &BTreeMap::new(), &prices(), "USDT");
        assert_eq!(out["a"], h(&[("USDT", 200.0)]));
        assert_eq!(out["b"], h(&[("SOL", 1.0)]));
    }

    #[test]
    fn the_net_side_shares_the_real_fills_and_pays_the_fees() {
        // a sells 1 SOL, b and c buy 1 and 2: 1 matched, 2 bought on the venue at 201 with 0.40 fees.
        let slices = [
            slice("a", &[("SOL", 1.0)], &[("USDT", 200.0)]),
            slice("b", &[("USDT", 200.0)], &[("SOL", 1.0)]),
            slice("c", &[("USDT", 400.0)], &[("SOL", 2.0)]),
        ];
        let before = h(&[("SOL", 1.0), ("USDT", 600.0)]);
        let after = h(&[("SOL", 3.0), ("USDT", 600.0 - 402.0 - 0.40)]);
        let flows = h(&[("SOL", -402.40)]);
        let out = allocate(&slices, &before, &after, &flows, &prices(), "USDT");
        // a is matched in full at 200, free.
        assert_eq!(out["a"], h(&[("USDT", 200.0)]));
        // b and c get 1/3 and 2/3 of the 1 matched SOL at 200 and of the 2 bought SOL at the real cost.
        assert!((out["b"]["SOL"] - 1.0).abs() < 1e-12 && (out["c"]["SOL"] - 2.0).abs() < 1e-12);
        assert!((out["b"]["USDT"] - (200.0 - 200.0 / 3.0 - 402.40 / 3.0)).abs() < 1e-9);
        assert!((out["c"]["USDT"] - (400.0 - 400.0 / 3.0 - 2.0 * 402.40 / 3.0)).abs() < 1e-9);
        let total = sum(&out);
        assert!((total["SOL"] - after["SOL"]).abs() < 1e-12 && (total["USDT"] - after["USDT"]).abs() < 1e-9);
    }

    #[test]
    fn a_partial_fill_leaves_the_buyers_cash_in_proportion() {
        // b wants 2 SOL, a sells 1: 1 matched, only 0.5 of the other 1 fills.
        let slices = [slice("a", &[("SOL", 1.0)], &[("USDT", 200.0)]), slice("b", &[("USDT", 400.0)], &[("SOL", 2.0)])];
        let before = h(&[("SOL", 1.0), ("USDT", 400.0)]);
        let after = h(&[("SOL", 1.5), ("USDT", 299.9)]);
        let out = allocate(&slices, &before, &after, &h(&[("SOL", -100.1)]), &prices(), "USDT");
        assert_eq!(out["a"], h(&[("USDT", 200.0)]));
        assert!((out["b"]["SOL"] - 1.5).abs() < 1e-12);
        assert!((out["b"]["USDT"] - 99.9).abs() < 1e-9);
    }

    #[test]
    fn leftovers_go_to_the_holders_so_the_books_add_up() {
        // The venue left 0.001 SOL of dust the plan did not expect.
        let slices = [slice("a", &[("SOL", 1.0)], &[("USDT", 200.0)]), slice("b", &[("SOL", 1.0)], &[("SOL", 1.0)])];
        let before = h(&[("SOL", 2.0)]);
        let after = h(&[("SOL", 1.001), ("USDT", 199.6)]);
        let out = allocate(&slices, &before, &after, &h(&[("SOL", 199.6)]), &prices(), "USDT");
        let total = sum(&out);
        assert!((total["SOL"] - 1.001).abs() < 1e-12 && (total["USDT"] - 199.6).abs() < 1e-9);
        assert!((out["a"]["USDT"] - 199.6).abs() < 1e-9, "a pays its own sell: {:?}", out["a"]);
    }

    #[test]
    fn new_money_goes_by_planned_deposits_else_by_value() {
        let funds = [("f".to_string(), 100.0, 1000.0), ("g".to_string(), 300.0, 500.0)];
        assert_eq!(share_deposit(400.0, &funds), h(&[("f", 100.0), ("g", 300.0)]));
        let none = [("f".to_string(), 0.0, 1000.0), ("g".to_string(), 0.0, 3000.0)];
        assert_eq!(share_deposit(400.0, &none), h(&[("f", 100.0), ("g", 300.0)]));
    }

    #[test]
    fn a_split_day_moves_cash_in_the_books_to_each_share() {
        let books: BTreeMap<String, Holdings> =
            [("a".to_string(), h(&[("SOL", 2.5)])), ("b".to_string(), h(&[("ETH", 0.125)]))].into_iter().collect();
        let input = FundInput {
            fund_id: "f".into(),
            label: "F".into(),
            slices: vec![
                SliceDay { member: "a".into(), label: "A".into(), target: Target::Hold("ETH".into()), data_fresh: true },
                SliceDay { member: "b".into(), label: "B".into(), target: Target::Hold("ETH".into()), data_fresh: true },
            ],
            split: Some(h(&[("a", 0.8), ("b", 0.2)])),
            split_day: true,
            capital: 1000.0,
            deposit: 0.0,
        };
        let (plan, _) = plan_fund(&books, &input, &prices(), "USDT").unwrap();
        assert_eq!(plan[0].before, h(&[("SOL", 2.5), ("USDT", 300.0)]));
        assert_eq!(plan[0].wanted, h(&[("ETH", 0.2)]));
        assert_eq!(plan[1].before, h(&[("ETH", 0.125), ("USDT", -300.0)]));
        assert_eq!(plan[1].wanted, h(&[("ETH", 0.05)]));
        assert_eq!(plan[2].owner, "fund:f:cash");
    }

    #[test]
    fn a_member_that_joined_or_left_makes_a_split_day() {
        let books = |pairs: &[(&str, Holdings)]| pairs.iter().map(|(m, h)| (m.to_string(), h.clone())).collect::<BTreeMap<_, _>>();
        let members = |m: &[&str]| m.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let a = h(&[("SOL", 1.0)]);
        // Nothing booked yet: the first run, not a change.
        assert!(!membership_changed(&books(&[("a", Holdings::new())]), &members(&["a"]), &prices(), "USDT"));
        assert!(!membership_changed(&books(&[("a", a.clone()), (CASH, Holdings::new())]), &members(&["a"]), &prices(), "USDT"));
        // b joined without money; c left with money; a left with only rounding.
        assert!(membership_changed(&books(&[("a", a.clone()), ("b", Holdings::new())]), &members(&["a", "b"]), &prices(), "USDT"));
        assert!(membership_changed(&books(&[("a", a.clone()), ("c", h(&[("ETH", 0.01)]))]), &members(&["a"]), &prices(), "USDT"));
        assert!(!membership_changed(&books(&[("a", a.clone()), ("c", h(&[("USDT", 0.2)]))]), &members(&["a"]), &prices(), "USDT"));
    }

    #[test]
    fn a_system_that_left_sells_everything_to_the_others_on_the_split_day() {
        let books: BTreeMap<String, Holdings> =
            [("a".to_string(), h(&[("SOL", 1.0)])), ("gone".to_string(), h(&[("ETH", 0.05)]))].into_iter().collect();
        let input = FundInput {
            fund_id: "f".into(),
            label: "F".into(),
            slices: vec![SliceDay { member: "a".into(), label: "A".into(), target: Target::Hold("SOL".into()), data_fresh: true }],
            split: Some(h(&[("a", 1.0)])),
            split_day: true,
            capital: 0.0,
            deposit: 0.0,
        };
        let (plan, _) = plan_fund(&books, &input, &prices(), "USDT").unwrap();
        let gone = plan.iter().find(|s| s.owner == "fund:f:gone").unwrap();
        // Its 200 $ of ETH: -200 cash in its book, nothing wanted, so its ETH is sold to the others ...
        assert_eq!(gone.before, h(&[("ETH", 0.05), ("USDT", -200.0)]));
        assert!(gone.wanted.is_empty());
        // ... and a gets the 200 $ and wants it in SOL.
        let a = plan.iter().find(|s| s.owner == "fund:f:a").unwrap();
        assert_eq!(a.before, h(&[("SOL", 1.0), ("USDT", 200.0)]));
        assert_eq!(a.wanted, h(&[("SOL", 2.0)]));
    }

    #[test]
    fn only_the_net_side_pays_the_fees() {
        use super::super::venue::{OrderReport, OrderStatus};
        // a sells 1 SOL, b buys 3: the venue buys 2, fees 0.40 — all b's.
        let slices = [slice("a", &[("SOL", 1.0)], &[("USDT", 200.0)]), slice("b", &[("USDT", 600.0)], &[("SOL", 3.0)])];
        let order = OrderRecord {
            client_order_id: "c".into(),
            run_id: "r".into(),
            seq: 1,
            leg: "buy:SOL".into(),
            instrument: super::super::route::tests::inst("SOL", "USDT", 0.01, 0.00001),
            side: Side::Buy,
            qty: 2.0,
            limit_price: 0.0,
            state: super::super::store::OrderState::Done,
            report: Some(OrderReport {
                client_order_id: "c".into(),
                venue_order_id: "v".into(),
                status: OrderStatus::Filled,
                filled_qty: 2.0,
                base_received: 2.0,
                avg_price: 201.0,
                quote_amount: 402.0,
                fee_asset: "USDT".into(),
                fee_amount: 0.40,
                fee_quote: 0.40,
                fee_estimated: false,
                message: None,
            }),
            error: None,
            value: 402.0,
            quote_usd: 1.0,
            sent_at: String::new(),
            updated_at: String::new(),
        };
        let fees = fee_shares(&slices, &[order], "USDT");
        assert_eq!(fees["a"], 0.0);
        assert!((fees["b"] - 0.40).abs() < 1e-12);
    }

    #[test]
    fn the_split_books_the_rest_as_the_funds_own_cash() {
        let out = by_split(1000.0, &h(&[("a", 0.5), ("b", 0.3)]));
        assert_eq!(out, h(&[("a", 500.0), ("b", 300.0), (CASH, 200.0)]));
    }
}
