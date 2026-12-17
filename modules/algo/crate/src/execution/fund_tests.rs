//! Funds on the mock spot venue (cards f338e314, 7ff3a616): two funds whose
//! moves cancel send no order, a first run buys only the net, a split day
//! trades only what the books cannot swap, and a batch run twice sends nothing more.

use std::collections::BTreeMap;

use serde_json::json;

use super::engine::Engine;
use super::fund::{group_cash, plan_fund, pool_owner, pool_run_id, run_batch, slice_owner, Batch, FundInput, GroupInput, PlannedSlice, SliceDay, CASH};
use super::portfolio_tests::{db, refs, MockSpot};
use super::store::{self, Holdings, RunStatus, RunStore, SqliteStore, Target};
use super::venue::ExecutionVenue;
use crate::runtime::Mode;

fn h(pairs: &[(&str, f64)]) -> Holdings {
    pairs.iter().map(|(a, q)| (a.to_string(), *q)).collect()
}

fn value(h: &Holdings) -> f64 {
    let prices = refs();
    h.iter().map(|(a, q)| q * prices.get(a).copied().unwrap_or(0.0)).sum()
}

fn fund(id: &str, slices: &[(&str, Target)], split: Option<&[(&str, f64)]>, split_day: bool) -> FundInput {
    FundInput {
        fund_id: id.into(),
        label: id.to_uppercase(),
        slices: slices.iter().map(|(m, t)| SliceDay { member: m.to_string(), label: m.to_string(), target: t.clone(), data_fresh: true }).collect(),
        split: split.map(|s| s.iter().map(|(m, w)| (m.to_string(), *w)).collect()),
        split_day,
        capital: 1000.0,
        deposit: 0.0,
        groups: Vec::new(),
    }
}

/// The books of a fund's members (and its sub-funds' cash) as the store has them.
fn books(store: &SqliteStore, account: &str, f: &FundInput) -> BTreeMap<String, Holdings> {
    f.slices
        .iter()
        .map(|s| s.member.clone())
        .chain([CASH.to_string()])
        .chain(f.groups.iter().map(|g| group_cash(&g.id)))
        .map(|m| {
            let book = store.holdings(&slice_owner(&f.fund_id, &m), account).unwrap();
            (m, book)
        })
        .collect()
}

fn batch(store: &SqliteStore, account: &str, close: &str, funds: &[FundInput]) -> Batch {
    let mut slices: Vec<PlannedSlice> = Vec::new();
    for f in funds {
        let (plan, _) = plan_fund(&books(store, account, f), f, &refs(), "USDT").unwrap();
        slices.extend(plan);
    }
    Batch {
        run_id: pool_run_id(account, "00:15", Mode::Live, close),
        pool: pool_owner(account, "00:15", Mode::Live),
        exchange_id: account.into(),
        mode: Mode::Live,
        quote: "USDT".into(),
        close: close.into(),
        armed: true,
        armed_rows: Vec::new(),
        data_fresh: true,
        prices: refs(),
        slices,
        signal: json!({}),
    }
}

fn book(store: &SqliteStore, account: &str, fund: &str, member: &str) -> Holdings {
    store.holdings(&slice_owner(fund, member), account).unwrap()
}

#[test]
fn two_funds_moving_opposite_ways_send_no_order() {
    let conn = db();
    let store = SqliteStore { conn: &conn };
    let venue = MockSpot::new();
    let acct = "acct-net";
    // Fund f's system a holds 1 SOL, fund g's system b holds 200 USDT, on one account.
    venue.fund("SOL", 1.0);
    venue.fund("USDT", 200.0);
    store.set_holdings(&slice_owner("f", "a"), acct, &h(&[("SOL", 1.0)])).unwrap();
    store.set_holdings(&slice_owner("g", "b"), acct, &h(&[("USDT", 200.0)])).unwrap();
    let f = fund("f", &[("a", Target::Flat)], None, false);
    let g = fund("g", &[("b", Target::Hold("SOL".into()))], None, false);
    let out = run_batch(&Engine::default(), &store, &venue, &batch(&store, acct, "2026-12-08", &[f, g])).unwrap();
    assert_eq!(out.record.status, RunStatus::Done, "{:?}", out.record.errors);
    assert!(venue.sent().is_empty(), "sent {:?}", venue.sent());
    assert_eq!(book(&store, acct, "f", "a"), h(&[("USDT", 200.0)]));
    assert_eq!(book(&store, acct, "g", "b"), h(&[("SOL", 1.0)]));
    assert!(store.holdings(&pool_owner(acct, "00:15", Mode::Live), acct).unwrap().is_empty(), "the pool is empty between runs");
}

#[test]
fn a_fund_buys_only_the_net_and_its_books_add_up_to_the_account() {
    let conn = db();
    let store = SqliteStore { conn: &conn };
    let venue = MockSpot::new();
    let acct = "acct-first";
    venue.fund("USDT", 1000.0);
    let engine = Engine::default();

    // Day 1: 1,000 split 50/50, a buys SOL, b buys ETH.
    let day1 = fund("f", &[("a", Target::Hold("SOL".into())), ("b", Target::Hold("ETH".into()))], Some(&[("a", 0.5), ("b", 0.5)]), true);
    let out = run_batch(&engine, &store, &venue, &batch(&store, acct, "2026-12-01", std::slice::from_ref(&day1))).unwrap();
    assert_eq!(out.record.status, RunStatus::Done, "{:?}", out.record.errors);
    let mut sent = venue.sent();
    sent.sort();
    assert_eq!(sent, ["buy ETHUSDT", "buy SOLUSDT"]);
    let (a, b) = (book(&store, acct, "f", "a"), book(&store, acct, "f", "b"));
    assert!((value(&a) - 500.0).abs() < 2.0 && (value(&b) - 500.0).abs() < 2.0, "{a:?} {b:?}");

    // Day 2, a split day to 80/20 with both on ETH: b's spare ETH goes to a in the books;
    // only SOL -> ETH for the rest reaches the venue.
    let day2 = fund("f", &[("a", Target::Hold("ETH".into())), ("b", Target::Hold("ETH".into()))], Some(&[("a", 0.8), ("b", 0.2)]), true);
    let total = value(&a) + value(&b);
    let out = run_batch(&engine, &store, &venue, &batch(&store, acct, "2026-12-02", std::slice::from_ref(&day2))).unwrap();
    assert_eq!(out.record.status, RunStatus::Done, "{:?}", out.record.errors);
    assert_eq!(venue.sent()[2..], ["sell SOLUSDT", "buy ETHUSDT"]);
    let (a, b) = (book(&store, acct, "f", "a"), book(&store, acct, "f", "b"));
    assert!((value(&a) / total - 0.8).abs() < 0.01 && (value(&b) / total - 0.2).abs() < 0.01, "{a:?} {b:?}");
    assert!(b.get("USDT").copied().unwrap_or(0.0).abs() < 0.5, "b's cash move is settled by its ETH: {b:?}");
    // The books add up to what the account holds.
    let account: BTreeMap<String, f64> = venue.balances().unwrap().into_iter().map(|b| (b.asset, b.free)).collect();
    for asset in ["ETH", "SOL", "USDT"] {
        let booked: f64 = [book(&store, acct, "f", "a"), book(&store, acct, "f", "b"), book(&store, acct, "f", CASH)]
            .iter()
            .map(|h| h.get(asset).copied().unwrap_or(0.0))
            .sum();
        assert!((booked - account.get(asset).copied().unwrap_or(0.0)).abs() < 1e-6, "{asset}: books {booked} vs account {account:?}");
    }

    // The same day again: the run is final, nothing more is sent and the books stay.
    let before = (venue.sent().len(), book(&store, acct, "f", "a"));
    let again = run_batch(&engine, &store, &venue, &batch(&store, acct, "2026-12-02", &[day2])).unwrap();
    assert_eq!(again.record.status, RunStatus::Done);
    assert_eq!((venue.sent().len(), book(&store, acct, "f", "a")), before);
}

#[test]
fn a_fund_keeps_what_its_split_leaves_as_its_own_cash() {
    let conn = db();
    let store = SqliteStore { conn: &conn };
    let venue = MockSpot::new();
    let acct = "acct-cash";
    venue.fund("USDT", 1000.0);
    let f = fund("f", &[("a", Target::Hold("BTC".into()))], Some(&[("a", 0.7)]), true);
    let out = run_batch(&Engine::default(), &store, &venue, &batch(&store, acct, "2026-12-01", &[f])).unwrap();
    assert_eq!(out.record.status, RunStatus::Done);
    assert_eq!(book(&store, acct, "f", CASH), h(&[("USDT", 300.0)]));
    assert!((value(&book(&store, acct, "f", "a")) - 700.0).abs() < 2.0);
}

#[test]
fn a_system_that_left_the_fund_sells_to_the_others_and_its_book_empties() {
    let conn = db();
    let store = SqliteStore { conn: &conn };
    let venue = MockSpot::new();
    let acct = "acct-left";
    venue.fund("SOL", 1.0);
    venue.fund("ETH", 0.05);
    store.set_holdings(&slice_owner("f", "a"), acct, &h(&[("SOL", 1.0)])).unwrap();
    store.set_holdings(&slice_owner("f", "gone"), acct, &h(&[("ETH", 0.05)])).unwrap();
    let f = fund("f", &[("a", Target::Hold("SOL".into()))], Some(&[("a", 1.0)]), true);
    // The fund's books as attempt_fund reads them: its members', its cash and the one that left.
    let books: BTreeMap<String, Holdings> = [("a", h(&[("SOL", 1.0)])), ("gone", h(&[("ETH", 0.05)])), (CASH, Holdings::new())]
        .into_iter()
        .map(|(m, b)| (m.to_string(), b))
        .collect();
    let (slices, _) = plan_fund(&books, &f, &refs(), "USDT").unwrap();
    let mut b = batch(&store, acct, "2026-12-08", &[]);
    b.slices = slices;
    let out = run_batch(&Engine::default(), &store, &venue, &b).unwrap();
    assert_eq!(out.record.status, RunStatus::Done, "{:?}", out.record.errors);
    assert_eq!(venue.sent(), ["sell ETHUSDT", "buy SOLUSDT"]);
    let gone = book(&store, acct, "f", "gone");
    assert!(value(&gone).abs() < 1.0, "the leaver keeps at most rounding: {gone:?}");
    assert!((value(&book(&store, acct, "f", "a")) - 400.0).abs() < 2.0);
}

#[test]
fn paper_and_live_never_share_a_pool_and_neither_do_two_run_times() {
    let ids = [
        pool_run_id("acct", "00:15", Mode::Live, "2026-12-08"),
        pool_run_id("acct", "00:15", Mode::Paper, "2026-12-08"),
        pool_run_id("acct", "01:00", Mode::Live, "2026-12-08"),
    ];
    assert!(ids[0] != ids[1] && ids[0] != ids[2] && ids[1] != ids[2], "{ids:?}");
    assert_ne!(pool_owner("acct", "00:15", Mode::Live), pool_owner("acct", "00:15", Mode::Paper));
}

#[test]
fn books_above_what_the_account_holds_stop_the_batch_before_any_order() {
    let conn = db();
    let store = SqliteStore { conn: &conn };
    let venue = MockSpot::new();
    let acct = "acct-short";
    // The books say 2 SOL; the account holds 1 (a withdrawal, another bot, an open order).
    venue.fund("SOL", 1.0);
    store.set_holdings(&slice_owner("f", "a"), acct, &h(&[("SOL", 2.0)])).unwrap();
    let f = fund("f", &[("a", Target::Flat)], None, false);
    let err = run_batch(&Engine::default(), &store, &venue, &batch(&store, acct, "2026-12-08", &[f])).unwrap_err();
    assert!(err.contains("the funds' books"), "{err}");
    assert!(venue.sent().is_empty());
    assert_eq!(book(&store, acct, "f", "a"), h(&[("SOL", 2.0)]), "the books are not touched");
}

#[test]
fn a_retry_after_the_venue_failed_reads_the_books_again_and_trades() {
    let conn = db();
    let store = SqliteStore { conn: &conn };
    let venue = MockSpot::new();
    let acct = "acct-retry";
    venue.fund("USDT", 200.0);
    store.set_holdings(&slice_owner("f", "a"), acct, &h(&[("USDT", 200.0)])).unwrap();
    let f = fund("f", &[("a", Target::Hold("SOL".into()))], None, false);
    let b = batch(&store, acct, "2026-12-08", &[f]);
    // The first attempt failed at `venue.ready()`: a record without books before, and the pool book cleared.
    let first = Engine::default();
    let mut failed = store::RunRecord {
        id: b.run_id.clone(),
        owner: b.pool.clone(),
        exchange_id: acct.into(),
        mode: "live".into(),
        close_date: Some("2026-12-08".into()),
        status: RunStatus::Failed,
        target: Target::Flat,
        quote: "USDT".into(),
        signal: json!({ "slices": b.slices }),
        reference_prices: refs(),
        route: None,
        guards: Vec::new(),
        holdings_before: None,
        holdings_after: None,
        dust: Vec::new(),
        planned: None,
        notes: Vec::new(),
        errors: vec!["venue not ready".into()],
        cost: 0.0,
        fees: 0.0,
        started_at: String::new(),
        finished_at: None,
        timings: BTreeMap::new(),
    };
    failed.signal["funds"] = json!([]);
    store.save_run(&failed).unwrap();
    let out = run_batch(&first, &store, &venue, &b).unwrap();
    assert_eq!(out.record.status, RunStatus::Done, "{:?}", out.record.errors);
    assert_eq!(venue.sent(), ["buy SOLUSDT"]);
    assert!((value(&book(&store, acct, "f", "a")) - 200.0).abs() < 1.0);
    assert!(book(&store, acct, "f", "a").contains_key("SOL"));
}

#[test]
fn a_coin_without_a_price_stays_with_its_slice_and_the_rest_trades() {
    let conn = db();
    let store = SqliteStore { conn: &conn };
    let venue = MockSpot::new();
    let acct = "acct-unpriced";
    // XYZ is not listed: no reference price and no book to read one from.
    venue.fund("XYZ", 5.0);
    venue.fund("USDT", 200.0);
    store.set_holdings(&slice_owner("f", "a"), acct, &h(&[("XYZ", 5.0), ("USDT", 200.0)])).unwrap();
    let f = fund("f", &[("a", Target::Hold("SOL".into()))], None, false);
    let out = run_batch(&Engine::default(), &store, &venue, &batch(&store, acct, "2026-12-08", &[f])).unwrap();
    assert_eq!(out.record.status, RunStatus::Done, "{:?}", out.record.errors);
    assert_eq!(venue.sent(), ["buy SOLUSDT"]);
    let a = book(&store, acct, "f", "a");
    assert_eq!(a.get("XYZ").copied(), Some(5.0), "{a:?}");
    assert!(a.contains_key("SOL"));
}

#[test]
fn stop_all_trading_moves_nothing_not_even_between_the_books() {
    let conn = db();
    let store = SqliteStore { conn: &conn };
    let venue = MockSpot::new();
    let acct = "acct-kill";
    venue.fund("SOL", 1.0);
    venue.fund("USDT", 200.0);
    store.set_holdings(&slice_owner("f", "a"), acct, &h(&[("SOL", 1.0)])).unwrap();
    store.set_holdings(&slice_owner("g", "b"), acct, &h(&[("USDT", 200.0)])).unwrap();
    store::set_kill_switch(&conn.lock().unwrap(), true).unwrap();
    let f = fund("f", &[("a", Target::Flat)], None, false);
    let g = fund("g", &[("b", Target::Hold("SOL".into()))], None, false);
    let out = run_batch(&Engine::default(), &store, &venue, &batch(&store, acct, "2026-12-08", &[f, g])).unwrap();
    assert_eq!(out.record.status, RunStatus::GuardStopped);
    assert!(venue.sent().is_empty());
    assert_eq!(book(&store, acct, "f", "a"), h(&[("SOL", 1.0)]));
    assert_eq!(book(&store, acct, "g", "b"), h(&[("USDT", 200.0)]));
}

#[test]
fn a_fund_of_sub_funds_trades_both_levels_netted_and_its_books_add_up() {
    let conn = db();
    let store = SqliteStore { conn: &conn };
    let venue = MockSpot::new();
    let acct = "acct-subfunds";
    venue.fund("USDT", 1000.0);
    let engine = Engine::default();
    let map = |pairs: &[(&str, f64)]| pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect::<BTreeMap<_, _>>();
    let slice = |m: &str, coin: &str| SliceDay { member: m.into(), label: m.into(), target: Target::Hold(coin.into()), data_fresh: true };
    // Sub-fund A: a (SOL) and b (ETH), 50/50; sub-fund B: c (SOL) alone. Neither rebalances by itself here.
    let day = |split: &[(&str, f64)]| FundInput {
        fund_id: "p".into(),
        label: "P".into(),
        slices: vec![slice("A/a", "SOL"), slice("A/b", "ETH"), slice("B/c", "SOL")],
        split: Some(map(split)),
        split_day: true,
        capital: 1000.0,
        deposit: 0.0,
        groups: vec![
            GroupInput { id: "A".into(), label: "A".into(), split: Some(map(&[("A/a", 0.5), ("A/b", 0.5)])), split_day: false },
            GroupInput { id: "B".into(), label: "B".into(), split: Some(map(&[("B/c", 1.0)])), split_day: false },
        ],
    };

    // Day 1: 1,000 by both splits. A/a's 250 and B/c's 500 in SOL go out as one order; A/b's 250 buy ETH.
    let out = run_batch(&engine, &store, &venue, &batch(&store, acct, "2026-12-01", &[day(&[("A", 0.5), ("B", 0.5)])])).unwrap();
    assert_eq!(out.record.status, RunStatus::Done, "{:?}", out.record.errors);
    let mut sent = venue.sent();
    sent.sort();
    assert_eq!(sent, ["buy ETHUSDT", "buy SOLUSDT"]);
    let worth = |m: &str| value(&book(&store, acct, "p", m));
    assert!((worth("A/a") - 250.0).abs() < 2.0 && (worth("A/b") - 250.0).abs() < 2.0 && (worth("B/c") - 500.0).abs() < 3.0);

    // Day 2: the fund splits 80/20. A keeps its own 1:1 mix with 80 %, B gives back: B's spare SOL is A/a's in the
    // books, only the rest is sold, and A/b's ETH is bought.
    let total = worth("A/a") + worth("A/b") + worth("B/c");
    let out = run_batch(&engine, &store, &venue, &batch(&store, acct, "2026-12-02", &[day(&[("A", 0.8), ("B", 0.2)])])).unwrap();
    assert_eq!(out.record.status, RunStatus::Done, "{:?}", out.record.errors);
    assert_eq!(venue.sent()[2..], ["sell SOLUSDT", "buy ETHUSDT"]);
    assert!(((worth("A/a") + worth("A/b")) / total - 0.8).abs() < 0.01, "A has {} of {total}", worth("A/a") + worth("A/b"));
    assert!((worth("A/a") / worth("A/b") - 1.0).abs() < 0.02, "A keeps its mix");
    assert!((worth("B/c") / total - 0.2).abs() < 0.01);
    // The books add up to what the account holds.
    let account: BTreeMap<String, f64> = venue.balances().unwrap().into_iter().map(|b| (b.asset, b.free)).collect();
    let owners = ["A/a", "A/b", "B/c", CASH, "A/cash", "B/cash"];
    for asset in ["ETH", "SOL", "USDT"] {
        let booked: f64 = owners.iter().map(|m| book(&store, acct, "p", m).get(asset).copied().unwrap_or(0.0)).sum();
        assert!((booked - account.get(asset).copied().unwrap_or(0.0)).abs() < 1e-6, "{asset}: books {booked} vs account {account:?}");
    }
}
