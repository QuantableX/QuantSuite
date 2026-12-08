//! Funds on the mock spot venue (cards f338e314, 7ff3a616): two funds whose
//! moves cancel send no order, a first run buys only the net, a split day
//! trades only what the books cannot swap, and a batch run twice sends nothing more.

use std::collections::BTreeMap;

use serde_json::json;

use super::engine::Engine;
use super::fund::{plan_fund, pool_owner, run_batch, slice_owner, Batch, FundInput, PlannedSlice, SliceDay, CASH};
use super::portfolio_tests::{db, refs, MockSpot};
use super::store::{Holdings, RunStatus, RunStore, SqliteStore, Target};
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
    }
}

/// The books of a fund's members as the store has them.
fn books(store: &SqliteStore, account: &str, f: &FundInput) -> BTreeMap<String, Holdings> {
    f.slices
        .iter()
        .map(|s| s.member.clone())
        .chain([CASH.to_string()])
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
        run_id: format!("manual-pool:{account}:0015-{close}"),
        exchange_id: account.into(),
        mode: Mode::Live,
        quote: "USDT".into(),
        close: close.into(),
        armed: true,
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
    assert!(store.holdings(&pool_owner(acct), acct).unwrap().is_empty(), "the pool is empty between runs");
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
