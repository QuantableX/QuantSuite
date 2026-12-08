//! The engine (PLAN-AUTO-EXECUTION §2.2): a target and an account in, the
//! target made true on the venue, everything recorded.
//!
//! 1. Lock the account (one run per account at a time).
//! 2. Load or start the run record; a finished run is never run again.
//! 3. Run-level guards (data freshness, kill switch, account, armed).
//! 4. Settle orders a crash left open: ask the venue by client id.
//! 5. Holdings: what the owner held when the run started plus every fill
//!    of this run, capped at what the venue really holds.
//! 6. Step until the target holds: the route for a switch (direct pair or
//!    through the quote asset), sells first, then the buy. Every order follows
//!    the signal whatever the price does: a market order, or on a venue without
//!    them an IOC order with a far worst price. It passes the order guards, is
//!    written before it is sent, and is booked after. A partial fill is retried
//!    up to three times, then the run stops and reports, and the scheduler
//!    tries the run again while its window is open. A direct order gets one
//!    attempt; what it leaves goes through the quote asset.
//! 7. Save holdings and the run record.
//!
//! Resuming is re-planning: the plan is "the difference between now and the
//! target", and "now" is rebuilt from the recorded fills, so a run that
//! crashed between two legs continues with the second leg — and an order
//! whose answer was lost is looked up, never sent twice.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use serde_json::Value;

use super::guards::{self, GuardConfig, OrderCheck, RunContext};
use super::route::{self, DirectMarket, RouteKind, SwitchInputs};
use super::store::{FillBooking, Holdings, OrderRecord, OrderState, PortfolioTarget, RunRecord, RunStatus, RunStore, Target};
use super::venue::{MARKET_DEPTHS, free_balance, ExecutionVenue, Instrument, OrderReport, OrderRequest, OrderStatus, Side};
use crate::runtime::Mode;

/// Partial fills: retries after the first attempt.
pub const MAX_RETRIES: usize = 3;
const MAX_STEPS: usize = 32;

/// What a run is asked to do.
#[derive(Debug, Clone)]
pub struct RunRequest {
    /// The caller's id: Manual uses one per (system, close date), so a
    /// second start the same day resumes or returns the finished run.
    pub run_id: String,
    /// `system:<id>` or `bot:<id>`.
    pub owner: String,
    pub exchange_id: String,
    pub mode: Mode,
    /// The account's quote asset (USDT on Binance / Bybit).
    pub quote: String,
    pub target: Target,
    /// USD per unit of every asset the run may touch (the signal's prices);
    /// the account quote counts as 1 when missing.
    pub reference_prices: BTreeMap<String, f64>,
    pub data_fresh: bool,
    pub armed: bool,
    pub account_belongs: bool,
    pub close_date: Option<String>,
    pub signal: Value,
    /// The quote capital an owner starts with when it holds nothing yet.
    pub initial_capital: Option<f64>,
    /// Or everything it starts with (a whole sub-account); wins over the capital.
    pub initial_holdings: Option<Holdings>,
    /// Perp: the position's leverage, already checked against the cap
    /// (Venues 4/5). 1 on spot.
    pub leverage: f64,
    /// Live: the Manual rows (a system, a batch's funds) whose arming the run
    /// trades on. Re-read before every order, like the kill switch: a Disarm
    /// during the run stops the legs not sent yet.
    pub armed_rows: Vec<String>,
}

/// A maintenance margin to assume when the venue does not tell one: the
/// highest Hyperliquid tier (assets with 3x max leverage).
pub const DEFAULT_MAINTENANCE_MARGIN: f64 = 1.0 / 6.0;

/// Why a portfolio target never runs on perp (card 791a9140): several
/// leveraged positions at once need their own margin and liquidation rules.
pub const PORTFOLIO_SPOT_ONLY: &str =
    "portfolio mode trades spot only; several perp positions at once are not built, so a portfolio system cannot run on perp";

/// One run per account at a time, across every caller in the process.
pub struct AccountLock(String);

fn locks() -> &'static Mutex<HashSet<String>> {
    static LOCKS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashSet::new()))
}

impl AccountLock {
    pub fn acquire(account: &str) -> Result<Self, String> {
        let mut held = locks().lock().map_err(|_| "account locks poisoned".to_string())?;
        if !held.insert(account.to_string()) {
            return Err(format!("Another run is trading on account {account} right now."));
        }
        Ok(Self(account.to_string()))
    }
}

impl Drop for AccountLock {
    fn drop(&mut self) {
        if let Ok(mut held) = locks().lock() {
            held.remove(&self.0);
        }
    }
}

#[derive(Debug, Clone)]
pub struct Engine {
    pub guards: GuardConfig,
    pub max_retries: usize,
}

impl Default for Engine {
    fn default() -> Self {
        Self { guards: GuardConfig::default(), max_retries: MAX_RETRIES }
    }
}

/// Why a run stopped before the target held.
struct Stop(RunStatus, String);

enum OrderOutcome {
    Report(OrderReport),
    /// The venue refused it; nothing executed.
    Refused(String),
    /// The size is below the venue's minimums.
    TooSmall,
}

pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// A run's part of its client order ids: 12 characters of a stable hash of
/// the whole run id (FNV-1a), so every run has ids of its own and a resumed
/// run makes the same ones again. The first 12 letters and digits of the run
/// id were used before (card 7ff3a616): "manuallces20" on every day of a
/// year, and the same on every day for a long system id, so a day's orders
/// overwrote an earlier day's in the store and a resumed run could not find
/// what it had sent.
fn compact(run_id: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in run_id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:012x}", hash & 0xffff_ffff_ffff)
}

/// The fill applied to holdings: what left and what came in.
pub fn apply_fill(holdings: &mut Holdings, inst: &Instrument, side: Side, r: &OrderReport) {
    if r.filled_qty <= 0.0 {
        return;
    }
    let base = inst.base().to_string();
    let quote = inst.quote().to_string();
    let add = |h: &mut Holdings, asset: &str, delta: f64| {
        let entry = h.entry(asset.to_string()).or_insert(0.0);
        *entry += delta;
        if entry.abs() < 1e-12 {
            h.remove(asset);
        }
    };
    match side {
        Side::Buy => {
            add(holdings, &base, r.base_received);
            add(holdings, &quote, -(r.quote_amount + r.fee_in(&quote)));
        }
        Side::Sell => {
            add(holdings, &base, -(r.filled_qty + r.fee_in(&base)));
            add(holdings, &quote, r.quote_amount - r.fee_in(&quote));
        }
    }
}

struct Exec<'a> {
    engine: &'a Engine,
    store: &'a dyn RunStore,
    venue: &'a dyn ExecutionVenue,
    req: &'a RunRequest,
    rec: RunRecord,
    orders: Vec<OrderRecord>,
    holdings: Holdings,
    fees: BTreeMap<String, f64>,
    /// Assets found too small to sell during this run.
    dusted: HashSet<String>,
    /// The direct order was refused or too small without reaching the venue.
    direct_skipped: bool,
    /// The venue trades perp: positions instead of balances, shorts allowed.
    perp: bool,
    /// Which `MARKET_DEPTHS` the venue accepts, on a venue without market orders.
    depth: usize,
    /// Orders from before this attempt at the run: only this attempt's count
    /// towards its retries.
    resumed_from: usize,
    /// Portfolio legs left out in this attempt: below the venue's minimum.
    skipped: HashSet<String>,
    /// Portfolio legs the venue refused in this attempt; the other legs go on.
    refused: Vec<String>,
}

impl Engine {
    pub fn new(guards: GuardConfig) -> Self {
        Self { guards, max_retries: MAX_RETRIES }
    }

    /// Make `req.target` true. Returns the run record (also on a guard stop or
    /// a venue failure); `Err` only when the record itself cannot be kept.
    pub fn run(&self, store: &dyn RunStore, venue: &dyn ExecutionVenue, req: &RunRequest) -> Result<RunRecord, String> {
        let _lock = AccountLock::acquire(&req.exchange_id)?;
        let t0 = Instant::now();
        let mut rec = match store.load_run(&req.run_id)? {
            Some(rec) if rec.status.is_final() => return Ok(rec),
            Some(mut rec) => {
                rec.notes.push(format!("resumed at {}", now_rfc3339()));
                rec
            }
            None => RunRecord {
                id: req.run_id.clone(),
                owner: req.owner.clone(),
                exchange_id: req.exchange_id.clone(),
                mode: req.mode.as_str().to_string(),
                close_date: req.close_date.clone(),
                status: RunStatus::Running,
                target: req.target.clone(),
                quote: req.quote.clone(),
                signal: req.signal.clone(),
                reference_prices: req.reference_prices.clone(),
                route: None,
                guards: Vec::new(),
                holdings_before: None,
                holdings_after: None,
                dust: Vec::new(),
                planned: None,
                notes: Vec::new(),
                errors: Vec::new(),
                cost: 0.0,
                fees: 0.0,
                started_at: now_rfc3339(),
                finished_at: None,
                timings: BTreeMap::new(),
            },
        };
        rec.status = RunStatus::Running;
        store.save_run(&rec)?;

        rec.guards = guards::run_guards(&RunContext {
            data_fresh: req.data_fresh,
            kill_switch: store.kill_switch()?,
            account_belongs: req.account_belongs,
            live: req.mode == Mode::Live,
            armed: req.armed,
        });
        if !guards::all_pass(&rec.guards) {
            let why = guards::first_failure(&rec.guards).unwrap_or_default();
            return Self::finish(store, rec, RunStatus::GuardStopped, Some(why), t0);
        }
        if let Err(e) = venue.ready() {
            return Self::finish(store, rec, RunStatus::Failed, Some(e), t0);
        }
        let caps = venue.capabilities();
        if !(caps.spot || caps.perp) || !caps.ioc_limit {
            let why = format!("{} cannot take IOC limit orders, which this engine sends", venue.label());
            return Self::finish(store, rec, RunStatus::Failed, Some(why), t0);
        }
        let perp = caps.perp && !caps.spot;
        if !perp && matches!(req.target, Target::Short(_)) {
            let why = format!("{} is spot: a short needs a perp market", venue.label());
            return Self::finish(store, rec, RunStatus::Failed, Some(why), t0);
        }
        if perp && matches!(req.target, Target::Portfolio(_)) {
            // A setting, not a venue hiccup: final, so it is not tried again all day.
            let why = format!("portfolio: {} — {PORTFOLIO_SPOT_ONLY}", venue.label());
            return Self::finish(store, rec, RunStatus::GuardStopped, Some(why), t0);
        }
        if !caps.client_order_ids {
            rec.notes.push(format!("{} has no client order ids: a lost answer cannot be looked up", venue.label()));
        }

        let orders = store.orders(&req.run_id)?;
        let resumed_from = orders.len();
        let mut x = Exec {
            engine: self,
            store,
            venue,
            req,
            rec,
            orders,
            holdings: Holdings::new(),
            fees: BTreeMap::new(),
            dusted: HashSet::new(),
            direct_skipped: false,
            perp,
            depth: 0,
            resumed_from,
            skipped: HashSet::new(),
            refused: Vec::new(),
        };
        let outcome = x.settle_open_orders().and_then(|()| x.init_holdings()).and_then(|()| x.drive());
        let Exec { mut rec, holdings, .. } = x;
        rec.timings.insert("total".into(), t0.elapsed().as_millis() as u64);
        let (status, why) = match outcome {
            Ok(()) => (RunStatus::Done, None),
            Err(Stop(status, why)) => (status, Some(why)),
        };
        if status != RunStatus::Interrupted {
            store.set_holdings(&req.owner, &req.exchange_id, &holdings)?;
            rec.holdings_after = Some(holdings);
        }
        Self::finish(store, rec, status, why, t0)
    }

    /// A run left Interrupted on an earlier day (its window passed with an
    /// order of unknown outcome): its orders are looked up on the venue and
    /// its fills reach the owner's books, without trading the rest of its
    /// stale plan. It ends Partial; one the venue still cannot answer for
    /// stays Interrupted and is asked again next time.
    pub fn settle(&self, store: &dyn RunStore, venue: &dyn ExecutionVenue, run_id: &str) -> Result<RunRecord, String> {
        let t0 = Instant::now();
        let mut rec = store.load_run(run_id)?.ok_or_else(|| format!("no run {run_id}"))?;
        if rec.status != RunStatus::Interrupted {
            return Ok(rec);
        }
        let _lock = AccountLock::acquire(&rec.exchange_id)?;
        let mode = Mode::parse(&rec.mode).ok_or_else(|| format!("run {run_id}: unknown mode {}", rec.mode))?;
        let req = RunRequest {
            run_id: rec.id.clone(),
            owner: rec.owner.clone(),
            exchange_id: rec.exchange_id.clone(),
            mode,
            quote: rec.quote.clone(),
            target: rec.target.clone(),
            reference_prices: rec.reference_prices.clone(),
            data_fresh: true,
            armed: true,
            account_belongs: true,
            close_date: rec.close_date.clone(),
            signal: rec.signal.clone(),
            initial_capital: None,
            initial_holdings: None,
            leverage: 1.0,
            armed_rows: Vec::new(),
        };
        rec.notes.push(format!(
            "settled at {} after its window: its orders were looked up and booked, the rest of its plan was not traded",
            now_rfc3339()
        ));
        let caps = venue.capabilities();
        let orders = store.orders(run_id)?;
        let resumed_from = orders.len();
        let mut x = Exec {
            engine: self,
            store,
            venue,
            req: &req,
            rec,
            orders,
            holdings: Holdings::new(),
            fees: BTreeMap::new(),
            dusted: HashSet::new(),
            direct_skipped: false,
            perp: caps.perp && !caps.spot,
            depth: 0,
            resumed_from,
            skipped: HashSet::new(),
            refused: Vec::new(),
        };
        let outcome = x.settle_open_orders().and_then(|()| x.init_holdings());
        let Exec { mut rec, holdings, .. } = x;
        let (status, why) = match outcome {
            Ok(()) => (RunStatus::Partial, None),
            Err(Stop(status, why)) => (status, Some(why)),
        };
        if status != RunStatus::Interrupted {
            store.set_holdings(&req.owner, &req.exchange_id, &holdings)?;
            rec.holdings_after = Some(holdings);
        }
        Self::finish(store, rec, status, why, t0)
    }

    fn finish(
        store: &dyn RunStore,
        mut rec: RunRecord,
        status: RunStatus,
        why: Option<String>,
        t0: Instant,
    ) -> Result<RunRecord, String> {
        rec.status = status;
        if let Some(why) = why {
            rec.errors.push(why);
        }
        if status != RunStatus::Interrupted {
            rec.finished_at = Some(now_rfc3339());
        }
        rec.timings.insert("total".into(), t0.elapsed().as_millis() as u64);
        store.save_run(&rec)?;
        Ok(rec)
    }
}

impl Exec<'_> {
    fn save(&self) -> Result<(), Stop> {
        self.store.save_run(&self.rec).map_err(|e| Stop(RunStatus::Failed, e))
    }

    /// An order whose outcome is not known yet: kept as Unknown (the resume asks the venue about it before anything
    /// else is sent) and the run stops as Interrupted.
    fn unresolved(&mut self, i: usize, report: Option<OrderReport>, why: String) -> Stop {
        self.orders[i].state = OrderState::Unknown;
        if report.is_some() {
            self.orders[i].report = report;
        }
        self.orders[i].updated_at = now_rfc3339();
        let _ = self.store.save_order(&self.orders[i], &self.req.exchange_id);
        Stop(RunStatus::Interrupted, why)
    }

    fn reference(&self, asset: &str) -> Option<f64> {
        self.req
            .reference_prices
            .get(asset)
            .copied()
            .or_else(|| asset.eq_ignore_ascii_case(&self.req.quote).then_some(1.0))
            .filter(|p| *p > 0.0)
    }

    /// The signal's price of the instrument's base in its quote.
    fn reference_for(&self, inst: &Instrument) -> Option<f64> {
        Some(self.reference(inst.base())? / self.reference(inst.quote())?)
    }

    fn quote_usd(&self, inst: &Instrument) -> Result<f64, Stop> {
        self.reference(inst.quote())
            .ok_or_else(|| Stop(RunStatus::Failed, format!("no reference price for {}", inst.quote())))
    }

    fn taker_fee(&mut self, inst: &Instrument) -> f64 {
        if let Some(fee) = self.fees.get(&inst.filters.symbol) {
            return *fee;
        }
        let fee = match self.venue.fee_schedule(inst) {
            Ok(schedule) if schedule.taker >= 0.0 => schedule.taker,
            Ok(_) | Err(_) => {
                self.rec.notes.push(format!(
                    "{}: fee tier unavailable, estimated at {:.2} %",
                    inst.pair(),
                    super::cex::DEFAULT_TAKER_FEE * 100.0
                ));
                super::cex::DEFAULT_TAKER_FEE
            }
        };
        self.fees.insert(inst.filters.symbol.clone(), fee);
        fee
    }

    fn instrument(&self, base: &str, quote: &str) -> Result<Instrument, Stop> {
        self.venue
            .instrument(&format!("{base}/{quote}"))
            .map_err(|e| Stop(RunStatus::Failed, format!("{base}/{quote}: {e}")))
    }

    fn settle_open_orders(&mut self) -> Result<(), Stop> {
        let mut changed = false;
        for i in 0..self.orders.len() {
            if !matches!(self.orders[i].state, OrderState::Sending | OrderState::Unknown) {
                continue;
            }
            let (inst, id) = (self.orders[i].instrument.clone(), self.orders[i].client_order_id.clone());
            match self.venue.query_by_client_id(&inst, &id) {
                Ok(Some(report)) if report.status == OrderStatus::Open => {
                    return Err(Stop(RunStatus::Interrupted, format!("order {id} is still open on the venue; asked again on the next attempt")));
                }
                Ok(Some(report)) => {
                    self.rec.notes.push(format!("{id}: found on the venue after a restart ({:?})", report.status));
                    self.orders[i].state = OrderState::Done;
                    self.orders[i].report = Some(report);
                    self.book(i);
                }
                Ok(None) => {
                    self.rec.notes.push(format!("{id}: never reached the venue; the step is planned again"));
                    self.orders[i].state = OrderState::NotSent;
                }
                Err(e) => {
                    return Err(Stop(
                        RunStatus::Interrupted,
                        format!("order {id} has an unknown outcome and the venue cannot be asked: {e}"),
                    ))
                }
            }
            self.orders[i].updated_at = now_rfc3339();
            self.store.save_order(&self.orders[i], &self.req.exchange_id).map_err(|e| Stop(RunStatus::Failed, e))?;
            changed = true;
        }
        if changed {
            self.save()?;
        }
        Ok(())
    }

    fn init_holdings(&mut self) -> Result<(), Stop> {
        let before = match self.rec.holdings_before.clone() {
            Some(before) => before,
            None => {
                let mut h = self
                    .store
                    .holdings(&self.req.owner, &self.req.exchange_id)
                    .map_err(|e| Stop(RunStatus::Failed, e))?;
                if h.is_empty() {
                    if let Some(start) = self.req.initial_holdings.clone() {
                        h = start;
                    } else if let Some(capital) = self.req.initial_capital.filter(|c| *c > 0.0) {
                        h.insert(self.req.quote.clone(), capital);
                    }
                }
                self.rec.holdings_before = Some(h.clone());
                self.save()?;
                h
            }
        };
        let mut holdings = before;
        for o in &self.orders {
            if let Some(r) = o.filled() {
                apply_fill(&mut holdings, &o.instrument, o.side, r);
            }
        }
        // Never more than the venue holds: other owners share the account.
        let t = Instant::now();
        let balances = self
            .venue
            .balances()
            .map_err(|e| Stop(RunStatus::Failed, format!("reading the balances: {e}")))?;
        let shorts: Vec<(String, f64)> = if self.perp {
            self.venue
                .positions()
                .map_err(|e| Stop(RunStatus::Failed, format!("reading the positions: {e}")))?
                .into_iter()
                .filter(|p| p.side == "short")
                .map(|p| (p.symbol, p.size))
                .collect()
        } else {
            Vec::new()
        };
        self.rec.timings.insert("balances".into(), t.elapsed().as_millis() as u64);
        let quote = self.req.quote.clone();
        for (asset, qty) in holdings.iter_mut() {
            if self.perp && asset.eq_ignore_ascii_case(&quote) {
                // On perp the books' cash is margin plus realised PnL, not
                // the venue's free balance (a short's proceeds stay books).
                continue;
            }
            if *qty < 0.0 {
                let short = shorts.iter().filter(|(s, _)| s.eq_ignore_ascii_case(asset)).map(|(_, q)| q).sum::<f64>();
                if -*qty > short + 1e-9 {
                    self.rec.notes.push(format!(
                        "{asset}: the system's books say short {}, the venue holds short {short}; using what the venue holds",
                        -*qty
                    ));
                    *qty = -short;
                }
                continue;
            }
            let on_venue = free_balance(&balances, asset);
            if *qty > on_venue + 1e-9 {
                self.rec.notes.push(format!(
                    "{asset}: the system's books say {qty}, the venue holds {on_venue}; using what the venue holds"
                ));
                *qty = on_venue.max(0.0);
            }
        }
        holdings.retain(|_, q| q.abs() > 1e-12);
        self.holdings = holdings;
        Ok(())
    }

    fn attempts(&self, leg: &str) -> usize {
        self.orders[self.resumed_from..].iter().filter(|o| o.leg == leg && o.state != OrderState::NotSent).count()
    }

    /// A leg whose last order filled completely is done: what is left of it
    /// is lot rounding or the sizing room, not worth another order.
    fn leg_filled(&self, leg: &str) -> bool {
        self.orders
            .iter()
            .rev()
            .find(|o| o.leg == leg && o.state != OrderState::NotSent)
            .and_then(|o| o.report.as_ref())
            .is_some_and(|r| r.status == OrderStatus::Filled)
    }

    fn direct_attempted(&self) -> bool {
        self.direct_skipped || self.orders.iter().any(|o| o.leg.starts_with("direct:"))
    }

    fn drive(&mut self) -> Result<(), Stop> {
        if self.perp {
            return self.drive_perp();
        }
        let quote = self.req.quote.clone();
        let target = match &self.req.target {
            Target::Flat => None,
            Target::Hold(asset) if asset.eq_ignore_ascii_case(&quote) => None,
            Target::Hold(asset) => Some(asset.clone()),
            Target::Short(_) => return Err(Stop(RunStatus::Failed, "a short needs a perp market".into())),
            Target::Portfolio(p) => {
                let p = p.clone();
                return self.drive_portfolio(&p);
            }
        };
        for _ in 0..MAX_STEPS {
            // What to sell: every asset the owner holds that is not the target.
            let mut sells: Vec<(String, f64, Instrument)> = Vec::new();
            let holdings: Vec<(String, f64)> = self.holdings.iter().map(|(a, q)| (a.clone(), *q)).collect();
            for (asset, qty) in holdings {
                if asset.eq_ignore_ascii_case(&quote)
                    || target.as_deref() == Some(asset.as_str())
                    || qty <= 0.0
                    || self.dusted.contains(&asset)
                    || self.leg_filled(&format!("sell:{asset}"))
                {
                    continue;
                }
                let inst = self.instrument(&asset, &quote)?;
                let q = inst.filters.round_qty_down(qty);
                // A coin no longer in today's signal (it left the ranking) is still sold: the venue's mid prices it.
                let price = self.value_price(&asset).unwrap_or(0.0);
                if inst.tradable(q, price) {
                    sells.push((asset, q, inst));
                } else {
                    let line = format!("{asset}: {qty} is below the venue's minimum and stays as dust");
                    if !self.rec.dust.contains(&line) {
                        self.rec.dust.push(line);
                    }
                }
            }
            // What to buy: the target with the owner's quote, when it clears the minimums.
            let buy = match &target {
                Some(t) if self.leg_filled(&format!("buy:{t}")) => None,
                Some(t) => {
                    let inst = self.instrument(t, &quote)?;
                    let cash = self.holdings.get(&quote).copied().unwrap_or(0.0);
                    let price = self.reference(t).unwrap_or(0.0);
                    let fee = self.taker_fee(&inst);
                    let qty = if price > 0.0 { inst.filters.round_qty_down(cash * (1.0 - fee) / (price * 1.006)) } else { 0.0 };
                    if inst.tradable(qty, price) {
                        Some((t.clone(), cash, inst))
                    } else {
                        None
                    }
                }
                None => None,
            };
            if sells.is_empty() && buy.is_none() {
                return Ok(());
            }

            // A switch X → T: the route is chosen once per run.
            if sells.len() == 1 && target.is_some() && !self.direct_attempted() {
                let (from, qty, from_inst) = sells[0].clone();
                let to = target.clone().unwrap_or_default();
                if self.rec.route.is_none() {
                    self.choose_route(&from, &to, qty, &from_inst)?;
                }
                let direct = self.rec.route.as_ref().filter(|r| r.chosen == RouteKind::Direct).and_then(|r| r.direct_pair.clone());
                if let Some(pair) = direct {
                    self.direct_leg(&from, &to, qty, &pair)?;
                    continue;
                }
            }

            if let Some((asset, qty, inst)) = sells.into_iter().next() {
                let leg = format!("sell:{asset}");
                self.leg_guard(&leg, &inst)?;
                let reference = self.reference_for(&inst);
                match self.execute(&leg, &inst, Side::Sell, qty, None, reference, false)? {
                    OrderOutcome::Refused(e) => return Err(Stop(RunStatus::Failed, format!("{leg}: the venue refused the order: {e}"))),
                    OrderOutcome::TooSmall => {
                        self.rec.dust.push(format!("{asset}: {qty} is below the venue's minimum at the current price and stays as dust"));
                        self.dusted.insert(asset);
                    }
                    OrderOutcome::Report(_) => {}
                }
                continue;
            }
            if let Some((asset, cash, inst)) = buy {
                let leg = format!("buy:{asset}");
                self.leg_guard(&leg, &inst)?;
                let reference = self.reference_for(&inst);
                match self.execute(&leg, &inst, Side::Buy, 0.0, Some(cash), reference, false)? {
                    OrderOutcome::Refused(e) => return Err(Stop(RunStatus::Failed, format!("{leg}: the venue refused the order: {e}"))),
                    OrderOutcome::TooSmall => return Ok(()),
                    OrderOutcome::Report(_) => {}
                }
                continue;
            }
        }
        Err(Stop(RunStatus::Failed, format!("the run did not settle after {MAX_STEPS} steps")))
    }

    /// The price an asset is valued at: the signal's, else the venue's mid
    /// (a coin that left the universe has no close in the signal).
    fn value_price(&mut self, asset: &str) -> Result<f64, Stop> {
        if let Some(p) = self.reference(asset) {
            return Ok(p);
        }
        let inst = self.instrument(asset, &self.req.quote.clone())?;
        let mid = self
            .venue
            .order_book(&inst)
            .ok()
            .and_then(|b| b.mid())
            .filter(|p| *p > 0.0)
            .ok_or_else(|| Stop(RunStatus::Failed, format!("no price for {asset}: not in the signal and no book on the venue")))?;
        let quote_usd = self.quote_usd(&inst)?;
        let line = format!("{asset}: not in the signal, valued at the venue's mid {mid}");
        if !self.rec.notes.contains(&line) {
            self.rec.notes.push(line);
        }
        Ok(mid * quote_usd)
    }

    fn is_cash(&self, asset: &str) -> bool {
        asset.eq_ignore_ascii_case(&self.req.quote) || asset.eq_ignore_ascii_case("USD")
    }

    /// The weights as quantities, from what the owner holds now at the
    /// signal's prices. Made once per run and kept in the record.
    fn plan_portfolio(&mut self, p: &PortfolioTarget) -> Result<BTreeMap<String, f64>, Stop> {
        let quote = self.req.quote.clone();
        let held: Vec<(String, f64)> = self.holdings.iter().map(|(a, q)| (a.clone(), *q)).collect();
        let mut equity = 0.0;
        for (asset, qty) in held {
            if self.is_cash(&asset) {
                equity += qty;
            } else if qty > 0.0 {
                equity += qty * self.value_price(&asset)?;
            }
        }
        let mut plan = BTreeMap::new();
        let mut parts = Vec::new();
        for (asset, w) in p.weights.iter().filter(|(_, w)| **w > 0.0) {
            if self.is_cash(asset) {
                *plan.entry(quote.clone()).or_insert(0.0) += w * equity;
                parts.push(format!("{quote} {:.1} %", w * 100.0));
                continue;
            }
            let price = self
                .reference(asset)
                .ok_or_else(|| Stop(RunStatus::Failed, format!("no reference price for {asset}, which the target holds")))?;
            plan.insert(asset.clone(), w * equity / price);
            parts.push(format!("{asset} {:.1} % = {:.8}", w * 100.0, w * equity / price));
        }
        self.rec.notes.push(format!("plan on {equity:.2} {quote} of equity: {}", parts.join(", ")));
        Ok(plan)
    }

    fn refuse(&mut self, leg: &str, why: &str) {
        self.rec.notes.push(format!("{leg}: the venue refused the order ({why}); the other legs go on"));
        self.refused.push(leg.to_string());
    }

    /// Portfolio mode (card 791a9140), spot only. The plan's quantities are
    /// made true: first every coin held above its plan is sold down (all of
    /// it when the plan has none), so the cash is there; then the coins
    /// below their plan are bought with the cash above the plan's own cash,
    /// shared by what each still needs when it is short. Only what has to
    /// move trades. An amount under the venue's minimum is skipped and
    /// noted, never rounded up. A leg the venue refuses is noted and the
    /// other legs go on; the run then ends `Failed` and is tried again while
    /// its window is open. Partial fills are retried like every leg.
    fn drive_portfolio(&mut self, p: &PortfolioTarget) -> Result<(), Stop> {
        if !p.rebalance {
            let line = "the same assets as after the last run: nothing trades, the weights drift with the prices (the backtest's rule)".to_string();
            if !self.rec.notes.contains(&line) {
                self.rec.notes.push(line);
            }
            return Ok(());
        }
        let quote = self.req.quote.clone();
        let plan = match self.rec.planned.clone() {
            Some(plan) => plan,
            None => {
                let plan = self.plan_portfolio(p)?;
                self.rec.planned = Some(plan.clone());
                self.save()?;
                plan
            }
        };
        let want = |asset: &str| plan.get(asset).copied().unwrap_or(0.0);
        // Every leg: the first attempt and its retries, sells and buys.
        let steps = (plan.len() + self.holdings.len() + 1) * 2 * (self.engine.max_retries + 2);
        let mut settled = false;
        for _ in 0..steps {
            // 1. Sells: every coin above its plan.
            let held: Vec<(String, f64)> =
                self.holdings.iter().filter(|(a, q)| !self.is_cash(a) && **q > 0.0).map(|(a, q)| (a.clone(), *q)).collect();
            let mut sell = None;
            for (asset, qty) in held {
                let leg = format!("sell:{asset}");
                let planned = want(&asset);
                if qty - planned <= 0.0
                    || self.dusted.contains(&asset)
                    || self.skipped.contains(&leg)
                    || self.refused.contains(&leg)
                    || self.leg_filled(&leg)
                {
                    continue;
                }
                let inst = self.instrument(&asset, &quote)?;
                let q = inst.filters.round_qty_down(if planned <= 0.0 { qty } else { qty - planned });
                let price = self.value_price(&asset)?;
                if inst.tradable(q, price) {
                    sell = Some((leg, asset, q, inst));
                    break;
                }
                if planned <= 0.0 {
                    self.rec.dust.push(format!("{asset}: {qty} is below the venue's minimum and stays as dust"));
                    self.dusted.insert(asset);
                } else {
                    self.rec.notes.push(format!("{asset}: selling {:.8} down to the plan is below the venue's minimum; left as it is", qty - planned));
                    self.skipped.insert(leg);
                }
            }
            if let Some((leg, asset, q, inst)) = sell {
                self.leg_guard(&leg, &inst)?;
                let reference = self.reference_for(&inst);
                match self.execute(&leg, &inst, Side::Sell, q, None, reference, false)? {
                    OrderOutcome::Refused(e) => self.refuse(&leg, &e),
                    OrderOutcome::TooSmall => {
                        self.rec.notes.push(format!("{asset}: {q} is below the venue's minimum at the current price; left as it is"));
                        self.skipped.insert(leg);
                    }
                    OrderOutcome::Report(_) => {}
                }
                continue;
            }

            // 2. Buys: what each coin still needs, in the quote.
            let mut needs: Vec<(String, f64)> = Vec::new();
            let planned_coins: Vec<(String, f64)> =
                plan.iter().filter(|(a, _)| !self.is_cash(a)).map(|(a, q)| (a.clone(), *q)).collect();
            for (asset, planned) in planned_coins {
                let leg = format!("buy:{asset}");
                if self.skipped.contains(&leg) || self.refused.contains(&leg) || self.leg_filled(&leg) {
                    continue;
                }
                let need = (planned - self.holdings.get(&asset).copied().unwrap_or(0.0)) * self.value_price(&asset)?;
                if need > 0.0 {
                    needs.push((asset, need));
                }
            }
            let Some((asset, need)) = needs.first().cloned() else {
                settled = true;
                break;
            };
            let total: f64 = needs.iter().map(|(_, n)| n).sum();
            let spendable = self.holdings.get(&quote).copied().unwrap_or(0.0) - want(&quote);
            if spendable <= 0.0 {
                let left: Vec<String> = needs.iter().map(|(a, n)| format!("{a} {n:.2}")).collect();
                self.rec.notes.push(format!("no cash above the plan's own {quote} for {}: left as it is", left.join(", ")));
                settled = true;
                break;
            }
            // Short of cash (fees, a sell that did not go through): every
            // coin gets the same share of what it needs.
            let spend = need * (spendable / total).min(1.0);
            let leg = format!("buy:{asset}");
            let inst = self.instrument(&asset, &quote)?;
            self.leg_guard(&leg, &inst)?;
            let reference = self.reference_for(&inst);
            match self.execute(&leg, &inst, Side::Buy, 0.0, Some(spend), reference, false)? {
                OrderOutcome::Refused(e) => self.refuse(&leg, &e),
                OrderOutcome::TooSmall => {
                    self.rec.notes.push(format!(
                        "{asset}: buying {spend:.2} {quote} up to the plan is below the venue's minimum; skipped, never rounded up"
                    ));
                    self.skipped.insert(leg);
                }
                OrderOutcome::Report(_) => {}
            }
        }
        if !settled {
            return Err(Stop(RunStatus::Failed, format!("the portfolio run did not settle after {steps} steps")));
        }
        if !self.refused.is_empty() {
            return Err(Stop(
                RunStatus::Failed,
                format!("the venue refused {}; the other legs went through", self.refused.join(", ")),
            ));
        }
        Ok(())
    }

    /// Perp (Venues 4/5): close every position that is not the target with
    /// reduce-only orders, then open the target — long or short — at the
    /// run's leverage on the owner's equity, after the liquidation guard.
    fn drive_perp(&mut self) -> Result<(), Stop> {
        let quote = self.req.quote.clone();
        let (want, dir) = match &self.req.target {
            Target::Flat => (None, 0.0),
            Target::Hold(a) if a.eq_ignore_ascii_case(&quote) => (None, 0.0),
            Target::Hold(a) => (Some(a.clone()), 1.0),
            Target::Short(a) => (Some(a.clone()), -1.0),
            Target::Portfolio(_) => return Err(Stop(RunStatus::Failed, PORTFOLIO_SPOT_ONLY.into())),
        };
        let leverage = self.req.leverage.max(1.0);
        for _ in 0..MAX_STEPS {
            // 1. What is held and not the target closes, reduce-only.
            let held: Vec<(String, f64)> = self
                .holdings
                .iter()
                .filter(|(a, q)| !a.eq_ignore_ascii_case(&quote) && q.abs() > 1e-12)
                .map(|(a, q)| (a.clone(), *q))
                .collect();
            let mut closing = None;
            for (asset, qty) in held {
                let keep = want.as_deref() == Some(asset.as_str()) && qty * dir > 0.0;
                let leg = format!("close:{asset}");
                if keep || self.dusted.contains(&asset) || self.leg_filled(&leg) {
                    continue;
                }
                let inst = self.instrument(&asset, &quote)?;
                let q = inst.filters.round_qty_down(qty.abs());
                // A position in a coin no longer in today's signal is still closed: the venue's mid prices it.
                let price = self.value_price(&asset).unwrap_or(0.0);
                if !inst.tradable(q, price) {
                    self.rec.dust.push(format!("{asset}: {} left below the venue's minimum stays open", qty));
                    self.dusted.insert(asset);
                    continue;
                }
                closing = Some((leg, inst, q, if qty > 0.0 { Side::Sell } else { Side::Buy }));
                break;
            }
            if let Some((leg, inst, q, side)) = closing {
                self.leg_guard(&leg, &inst)?;
                let reference = self.reference_for(&inst);
                match self.execute(&leg, &inst, side, q, None, reference, true)? {
                    OrderOutcome::Refused(e) => return Err(Stop(RunStatus::Failed, format!("{leg}: the venue refused the order: {e}"))),
                    OrderOutcome::TooSmall => {
                        self.dusted.insert(inst.base().to_string());
                    }
                    OrderOutcome::Report(_) => {}
                }
                continue;
            }
            // 2. The target, sized on the owner's equity × leverage.
            let Some(t) = want.clone() else { return Ok(()) };
            let leg = format!("open:{t}");
            if self.leg_filled(&leg) {
                return Ok(());
            }
            let inst = self.instrument(&t, &quote)?;
            let price = self
                .reference(&t)
                .ok_or_else(|| Stop(RunStatus::Failed, format!("no reference price for {t}")))?;
            let position = self.holdings.get(&t).copied().unwrap_or(0.0);
            let cash = self.holdings.get(&quote).copied().unwrap_or(0.0);
            let equity = cash + position * price;
            let fee = self.taker_fee(&inst);
            let target_qty = equity * leverage * (1.0 - fee) / (price * 1.006);
            let remaining = inst.filters.round_qty_down(target_qty - position.abs());
            if equity <= 0.0 || !inst.tradable(remaining, price) {
                return Ok(());
            }
            self.liquidation_guard(&inst, leverage, dir < 0.0)?;
            self.leg_guard(&leg, &inst)?;
            let side = if dir > 0.0 { Side::Buy } else { Side::Sell };
            let reference = self.reference_for(&inst);
            match self.execute(&leg, &inst, side, remaining, None, reference, false)? {
                OrderOutcome::Refused(e) => return Err(Stop(RunStatus::Failed, format!("{leg}: the venue refused the order: {e}"))),
                OrderOutcome::TooSmall => return Ok(()),
                OrderOutcome::Report(_) => {}
            }
        }
        Err(Stop(RunStatus::Failed, format!("the run did not settle after {MAX_STEPS} steps")))
    }

    /// Refuse a perp position that would open closer to its liquidation
    /// price than the user's limit (Venues 4/5).
    fn liquidation_guard(&mut self, inst: &Instrument, leverage: f64, short: bool) -> Result<(), Stop> {
        let mmr = self.venue.maintenance_margin(inst).unwrap_or(DEFAULT_MAINTENANCE_MARGIN);
        let distance = guards::liquidation_distance(leverage, mmr);
        let check = guards::liquidation_guard(&inst.pair(), distance, self.engine.guards.min_liquidation_distance);
        let ok = check.ok;
        let detail = check.detail.clone();
        if !self.rec.guards.iter().any(|g| g.name == check.name && g.detail == check.detail) {
            self.rec.guards.push(check);
        }
        if !ok {
            self.save()?;
            return Err(Stop(RunStatus::GuardStopped, format!("liquidation_distance: {detail}")));
        }
        if let Some(price) = self.reference(inst.base()) {
            let liq = guards::liquidation_price(price, leverage, mmr, short);
            let line = format!("{} {}x: liquidation near {liq:.4} ({:.1} % away)", inst.pair(), leverage, distance * 100.0);
            if !self.rec.notes.contains(&line) {
                self.rec.notes.push(line);
            }
        }
        Ok(())
    }

    /// Stop after the first attempt plus `max_retries` retries of a leg.
    fn leg_guard(&self, leg: &str, inst: &Instrument) -> Result<(), Stop> {
        if self.attempts(leg) > self.engine.max_retries {
            let left = self.holdings.get(inst.base()).copied().unwrap_or(0.0);
            return Err(Stop(
                RunStatus::Partial,
                format!(
                    "{leg}: still partly filled after {} retries ({} {} left; {} {} cash); stopped",
                    self.engine.max_retries,
                    left,
                    inst.base(),
                    self.holdings.get(inst.quote()).copied().unwrap_or(0.0),
                    inst.quote()
                ),
            ));
        }
        Ok(())
    }

    fn choose_route(&mut self, from: &str, to: &str, qty: f64, from_inst: &Instrument) -> Result<(), Stop> {
        let t = Instant::now();
        let to_inst = self.instrument(to, &self.req.quote.clone())?;
        let book = |inst: &Instrument| self.venue.order_book(inst).map_err(|e| Stop(RunStatus::Failed, format!("{}: {e}", inst.pair())));
        let from_book = book(from_inst)?;
        let to_book = book(&to_inst)?;
        let from_fee = self.taker_fee(from_inst);
        let to_fee = self.taker_fee(&to_inst);
        // A direct pair between the two, in either direction.
        let direct_inst = match self.venue.instruments() {
            Ok(all) => all.into_iter().find(|i| {
                (i.base().eq_ignore_ascii_case(from) && i.quote().eq_ignore_ascii_case(to))
                    || (i.base().eq_ignore_ascii_case(to) && i.quote().eq_ignore_ascii_case(from))
            }),
            Err(e) => {
                self.rec.notes.push(format!("instrument list unavailable ({e}); through the quote asset"));
                None
            }
        };
        let direct_book = match &direct_inst {
            Some(inst) => self.venue.order_book(inst).ok(),
            None => None,
        };
        let direct_fee = direct_inst.clone().map(|i| self.taker_fee(&i)).unwrap_or(0.0);
        let direct = match (&direct_inst, &direct_book) {
            (Some(inst), Some(b)) => Some(DirectMarket { instrument: inst.clone(), book: b, taker_fee: direct_fee }),
            _ => None,
        };
        let choice = route::choose(&SwitchInputs {
            from,
            to,
            qty_from: qty,
            from_book: &from_book,
            to_book: &to_book,
            from_fee,
            to_fee,
            direct,
        });
        self.rec.timings.insert("route".into(), t.elapsed().as_millis() as u64);
        self.rec.notes.push(format!("route {from} → {to}: {:?} ({})", choice.chosen, choice.reason));
        self.rec.route = Some(choice);
        self.save()
    }

    fn direct_leg(&mut self, from: &str, to: &str, qty_from: f64, pair: &str) -> Result<(), Stop> {
        let inst = self
            .venue
            .instrument(pair)
            .map_err(|e| Stop(RunStatus::Failed, format!("{pair}: {e}")))?;
        let leg = format!("direct:{from}>{to}");
        let reference = self.reference_for(&inst);
        let outcome = if inst.base().eq_ignore_ascii_case(from) {
            self.execute(&leg, &inst, Side::Sell, qty_from, None, reference, false)?
        } else {
            self.execute(&leg, &inst, Side::Buy, 0.0, Some(qty_from), reference, false)?
        };
        match outcome {
            OrderOutcome::Report(r) if r.status != OrderStatus::Filled => self
                .rec
                .notes
                .push(format!("{leg}: {:?}; the rest goes through {}", r.status, self.req.quote)),
            OrderOutcome::Refused(e) => {
                self.direct_skipped = true;
                self.rec.notes.push(format!("{leg}: refused ({e}); through {} instead", self.req.quote));
            }
            OrderOutcome::TooSmall => {
                self.direct_skipped = true;
                self.rec.notes.push(format!("{leg}: below the pair's minimum; through {}", self.req.quote));
            }
            OrderOutcome::Report(_) => {
                // Filled: what is left of `from` is the sizing room.
                let left = self.holdings.get(from).copied().unwrap_or(0.0);
                if left > 0.0 {
                    self.rec.dust.push(format!("{from}: {left} left from the direct order's sizing room"));
                }
                self.dusted.insert(from.to_string());
            }
        }
        Ok(())
    }

    /// One order from the signal, with no price limit: guards, write-ahead,
    /// send, settle, book. `spend` sizes a buy in the instrument's quote.
    #[allow(clippy::too_many_arguments)]
    fn execute(
        &mut self,
        leg: &str,
        inst: &Instrument,
        side: Side,
        qty: f64,
        spend: Option<f64>,
        reference: Option<f64>,
        reduce_only: bool,
    ) -> Result<OrderOutcome, Stop> {
        // "Stop all trading" during a run: the legs left are not sent (it never sells).
        if self.store.kill_switch().map_err(|e| Stop(RunStatus::Failed, e))? {
            return Err(Stop(
                RunStatus::GuardStopped,
                format!("kill_switch: Stop all trading was turned on during the run; {leg} and the legs after it were not sent"),
            ));
        }
        if self.req.mode == Mode::Live && !self.req.armed_rows.is_empty() {
            if let Some(row) = self.store.disarmed(&self.req.armed_rows).map_err(|e| Stop(RunStatus::Failed, e))? {
                return Err(Stop(
                    RunStatus::GuardStopped,
                    format!("armed: {row} was disarmed during the run; {leg} and the legs after it were not sent"),
                ));
            }
        }
        let t = Instant::now();
        let book = self
            .venue
            .order_book(inst)
            .map_err(|e| Stop(RunStatus::Failed, format!("{}: order book: {e}", inst.pair())))?;
        let best = match side {
            Side::Buy => book.best_ask().ok_or_else(|| Stop(RunStatus::Failed, format!("{}: no asks", inst.pair())))?,
            Side::Sell => book.best_bid().ok_or_else(|| Stop(RunStatus::Failed, format!("{}: no bids", inst.pair())))?,
        };
        let market_orders = self.venue.capabilities().market_orders;
        let limit = if market_orders { 0.0 } else { inst.market_worst_price(side, best, self.depth) };
        let fee = self.taker_fee(inst);
        // A buy is sized from the book, with 0.1 % room for a price move
        // between reading the book and the order arriving.
        let qty = match spend {
            Some(cash) => inst.filters.round_qty_down(book.walk_buy_quote(cash * (1.0 - fee) / 1.001, None).base),
            None => inst.filters.round_qty_down(qty),
        };
        if !inst.tradable(qty, best) {
            return Ok(OrderOutcome::TooSmall);
        }
        let quote_usd = self.quote_usd(inst)?;
        let mid = book.mid().unwrap_or(best);
        let value = qty * mid * quote_usd;
        let now = now_rfc3339();
        let day = now.get(..10).unwrap_or("").to_string();
        let turnover = self.store.turnover(&self.req.exchange_id, &day, self.req.mode.as_str()).map_err(|e| Stop(RunStatus::Failed, e))?;
        let pair = inst.pair();
        let checks = guards::order_guards(
            &self.engine.guards,
            &OrderCheck {
                pair: &pair,
                value,
                venue_price: mid,
                reference_price: reference,
                buying: side == Side::Buy,
                turnover_today: turnover,
            },
        );
        let passed = guards::all_pass(&checks);
        let why = guards::first_failure(&checks);
        self.rec.guards.extend(checks);
        if !passed {
            self.save()?;
            return Err(Stop(RunStatus::GuardStopped, why.unwrap_or_default()));
        }

        // Write-ahead: the order exists in our books before the venue sees it.
        let seq = self.orders.len() as u32 + 1;
        let client_order_id = format!("qs{}-{:02}", compact(&self.req.run_id), seq);
        let request = OrderRequest {
            market: true,
            client_order_id: client_order_id.clone(),
            instrument: inst.clone(),
            side,
            qty,
            limit_price: limit,
            reduce_only,
        };
        self.orders.push(OrderRecord {
            client_order_id: client_order_id.clone(),
            run_id: self.req.run_id.clone(),
            seq,
            leg: leg.to_string(),
            instrument: inst.clone(),
            side,
            qty,
            limit_price: limit,
            state: OrderState::Sending,
            report: None,
            error: None,
            value,
            quote_usd,
            sent_at: now.clone(),
            updated_at: now,
        });
        let i = self.orders.len() - 1;
        self.store.save_order(&self.orders[i], &self.req.exchange_id).map_err(|e| Stop(RunStatus::Failed, e))?;

        let mut venue_said_no = false;
        let outcome = match self.venue.place(&request) {
            // Still working on the venue (a swap not confirmed yet, an order not settled): neither filled nor
            // gone. Nothing more is sent until the next attempt has asked the venue about it.
            Ok(report) if report.status == OrderStatus::Open => {
                return Err(self.unresolved(i, Some(report), format!("{client_order_id}: still open on the venue; asked again on the next attempt")));
            }
            Ok(report) => {
                self.orders[i].state = OrderState::Done;
                self.orders[i].report = Some(report.clone());
                if report.status == OrderStatus::Rejected {
                    venue_said_no = true;
                    OrderOutcome::Refused(report.message.clone().unwrap_or_else(|| "rejected".into()))
                } else {
                    OrderOutcome::Report(report)
                }
            }
            // An error may still mean the order went through: ask.
            Err(e) => match self.venue.query_by_client_id(inst, &client_order_id) {
                Ok(Some(report)) if report.status == OrderStatus::Open => {
                    return Err(self.unresolved(i, Some(report), format!("{client_order_id}: the venue answered \"{e}\" and has the order still open; asked again on the next attempt")));
                }
                Ok(Some(report)) => {
                    self.rec.notes.push(format!("{client_order_id}: the venue answered \"{e}\" but has the order"));
                    self.orders[i].state = OrderState::Done;
                    self.orders[i].report = Some(report.clone());
                    OrderOutcome::Report(report)
                }
                // Not shown is not proof it never arrived: a venue can accept an order and show it seconds later
                // (Lighter says so itself). The next attempt asks again; only "not there" then lets it be sent anew.
                Ok(None) => {
                    self.orders[i].error = Some(format!("{e}; the venue does not show the order yet"));
                    return Err(self.unresolved(i, None, format!("{client_order_id}: the venue answered \"{e}\" and does not show the order yet; asked again before anything else is sent")));
                }
                Err(e2) => {
                    self.orders[i].state = OrderState::Unknown;
                    self.orders[i].error = Some(format!("{e}; asking failed too: {e2}"));
                    self.orders[i].updated_at = now_rfc3339();
                    let _ = self.store.save_order(&self.orders[i], &self.req.exchange_id);
                    return Err(Stop(
                        RunStatus::Interrupted,
                        format!("{client_order_id}: outcome unknown ({e}); the venue cannot be asked ({e2})"),
                    ));
                }
            },
        };
        self.orders[i].updated_at = now_rfc3339();
        self.store.save_order(&self.orders[i], &self.req.exchange_id).map_err(|e| Stop(RunStatus::Failed, e))?;
        if let (true, false, OrderOutcome::Refused(why)) = (venue_said_no, market_orders, &outcome) {
            if self.depth + 1 < MARKET_DEPTHS.len() {
                self.rec.notes.push(format!("{client_order_id}: refused at a worst price {:.0} % from the best ({why}); closer", MARKET_DEPTHS[self.depth] * 100.0));
                self.depth += 1;
                self.save()?;
                return self.execute(leg, inst, side, qty, spend, reference, reduce_only);
            }
        }
        if let OrderOutcome::Report(_) = outcome {
            self.book(i);
        }
        *self.rec.timings.entry("orders".into()).or_insert(0) += t.elapsed().as_millis() as u64;
        self.save()?;
        Ok(outcome)
    }

    /// Apply a fill to holdings, cost and the journal.
    fn book(&mut self, i: usize) {
        let o = self.orders[i].clone();
        let Some(r) = o.filled() else { return };
        apply_fill(&mut self.holdings, &o.instrument, o.side, r);
        let fee_usd = r.fee_quote * o.quote_usd;
        self.rec.fees += fee_usd;
        // Cost against the signal: fees plus the fill's distance from the reference.
        let slip_usd = match self.reference_for(&o.instrument) {
            Some(reference) => match o.side {
                Side::Buy => (r.avg_price - reference) * r.filled_qty * o.quote_usd,
                Side::Sell => (reference - r.avg_price) * r.filled_qty * o.quote_usd,
            },
            None => 0.0,
        };
        self.rec.cost += fee_usd + slip_usd;
        let at = now_rfc3339();
        if let Err(e) = self.store.book_fill(&FillBooking {
            run_id: &self.req.run_id,
            owner: &self.req.owner,
            exchange_id: &self.req.exchange_id,
            mode: self.req.mode.as_str(),
            account_quote: &self.req.quote,
            instrument: &o.instrument,
            side: o.side,
            report: r,
            quote_usd: o.quote_usd,
            at: &at,
        }) {
            self.rec.errors.push(format!("journal: {e}"));
        }
    }
}

#[cfg(test)]
mod client_id_tests {
    use super::compact;

    #[test]
    fn every_run_has_client_ids_of_its_own() {
        // The same system on two days, a long system id on two days, a fund's batch on two days.
        for (a, b) in [
            ("manual-lces-2026-12-01", "manual-lces-2026-12-02"),
            ("manual-6f1c2a9e-1d2b-4c3d-8e4f-123456789abc-2026-12-01", "manual-6f1c2a9e-1d2b-4c3d-8e4f-123456789abc-2026-12-02"),
            ("manual-pool:acct:0015-2026-12-01", "manual-pool:acct:0015-2026-12-02"),
        ] {
            assert_ne!(compact(a), compact(b), "{a} / {b}");
        }
        // Stable: a resumed run makes the same ids, on every machine and build.
        assert_eq!(compact("manual-lces-2026-12-01"), compact("manual-lces-2026-12-01"));
        assert_eq!(compact("manual-lces-2026-12-01").len(), 12);
        assert!(compact("x").chars().all(|c| c.is_ascii_hexdigit()));
    }
}
