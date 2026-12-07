//! A fund's days through the execution core on the mock spot venue (card
//! f338e314): the first split, a system switching coin, a split day that moves
//! money between slices, a deposit, and a day run twice.

use std::collections::BTreeMap;

use serde_json::json;

use super::engine::Engine;
use super::fund::{run_day, slice_owner, FundDay, SliceDay, CASH};
use super::portfolio_tests::{db, refs, MockSpot};
use super::store::{Holdings, RunStatus, RunStore, SqliteStore, Target};
use crate::runtime::Mode;

const ACCOUNT: &str = "acct-fund";

fn slice(member: &str, target: Target) -> SliceDay {
    SliceDay { member: member.into(), target, data_fresh: true, signal: json!({}) }
}

fn day(close: &str, slices: Vec<SliceDay>, split: Option<&[(&str, f64)]>, split_day: bool, deposit: f64) -> FundDay {
    FundDay {
        fund_id: "f".into(),
        close: close.into(),
        exchange_id: ACCOUNT.into(),
        mode: Mode::Live,
        quote: "USDT".into(),
        armed: true,
        slices,
        split: split.map(|s| s.iter().map(|(m, w)| (m.to_string(), *w)).collect()),
        split_day,
        capital: 1000.0,
        deposit,
        prices: refs(),
    }
}

fn value(h: &Holdings) -> f64 {
    let prices = refs();
    h.iter().map(|(a, q)| q * prices.get(a).copied().unwrap_or(0.0)).sum()
}

fn book(store: &SqliteStore, member: &str) -> Holdings {
    store.holdings(&slice_owner("f", member), ACCOUNT).unwrap()
}

#[test]
fn a_fund_splits_its_money_trades_each_slice_moves_money_and_books_a_deposit() {
    let conn = db();
    let store = SqliteStore { conn: &conn };
    let venue = MockSpot::new();
    venue.fund("USDT", 1000.0);
    let engine = Engine::default();

    // Day 1: 1,000 split 50/50; a holds SOL, b holds ETH.
    let out = run_day(&engine, &store, &venue, &day("2026-12-01", vec![slice("a", Target::Hold("SOL".into())), slice("b", Target::Hold("ETH".into()))], Some(&[("a", 0.5), ("b", 0.5)]), true, 0.0)).unwrap();
    assert_eq!(out.status, RunStatus::Done, "{:?}", out.slices.iter().map(|(_, r)| &r.errors).collect::<Vec<_>>());
    assert_eq!(venue.sent(), ["buy SOLUSDT", "buy ETHUSDT"]);
    let (a, b) = (book(&store, "a"), book(&store, "b"));
    assert!(a.contains_key("SOL") && b.contains_key("ETH"));
    assert!((value(&a) - 500.0).abs() < 2.0 && (value(&b) - 500.0).abs() < 2.0, "{a:?} {b:?}");

    // Day 2: a switches to ETH, b stays: only a trades, and b's book is untouched.
    let b_before = book(&store, "b");
    let out = run_day(&engine, &store, &venue, &day("2026-12-02", vec![slice("a", Target::Hold("ETH".into())), slice("b", Target::Hold("ETH".into()))], None, false, 0.0)).unwrap();
    assert_eq!(out.status, RunStatus::Done);
    assert_eq!(venue.sent()[2..], ["sell SOLUSDT", "buy ETHUSDT"]);
    assert_eq!(book(&store, "b"), b_before);

    // Day 3, a split day to 80/20: b keeps 20 %, its spare cash moves to a, a buys more ETH.
    let total = value(&book(&store, "a")) + value(&book(&store, "b"));
    let out = run_day(&engine, &store, &venue, &day("2026-12-03", vec![slice("a", Target::Hold("ETH".into())), slice("b", Target::Hold("ETH".into()))], Some(&[("a", 0.8), ("b", 0.2)]), true, 0.0)).unwrap();
    assert_eq!(out.status, RunStatus::Done, "{:?}", out.notes);
    assert!(out.notes.iter().any(|n| n.starts_with("b: keeps")), "{:?}", out.notes);
    let (a, b) = (book(&store, "a"), book(&store, "b"));
    assert!((value(&b) / total - 0.2).abs() < 0.01, "b holds {:.2} of {total:.2}", value(&b));
    assert!((value(&a) / total - 0.8).abs() < 0.01, "a holds {:.2} of {total:.2}", value(&a));
    assert!(a.get("USDT").copied().unwrap_or(0.0) < 1.0, "a invested what it got: {a:?}");

    // Day 4: 250 new on the account, split 50/50; both slices buy with it.
    venue.fund("USDT", 250.0);
    let before = value(&book(&store, "a")) + value(&book(&store, "b"));
    let out = run_day(&engine, &store, &venue, &day("2026-12-04", vec![slice("a", Target::Hold("ETH".into())), slice("b", Target::Hold("ETH".into()))], Some(&[("a", 0.5), ("b", 0.5)]), false, 250.0)).unwrap();
    assert_eq!(out.status, RunStatus::Done);
    let after = value(&book(&store, "a")) + value(&book(&store, "b"));
    assert!((after - before - 250.0).abs() < 1.0, "{before:.2} -> {after:.2}");
    assert!(book(&store, CASH).is_empty());

    // The same day again: every slice run is final, nothing more is sent.
    let sent = venue.sent().len();
    let again = run_day(&engine, &store, &venue, &day("2026-12-04", vec![slice("a", Target::Hold("ETH".into())), slice("b", Target::Hold("ETH".into()))], Some(&[("a", 0.5), ("b", 0.5)]), false, 0.0)).unwrap();
    assert_eq!(again.status, RunStatus::Done);
    assert_eq!(venue.sent().len(), sent);
}

#[test]
fn a_split_under_100_percent_keeps_the_rest_as_the_funds_cash() {
    let conn = db();
    let store = SqliteStore { conn: &conn };
    let venue = MockSpot::new();
    venue.fund("USDT", 1000.0);
    // An account of its own: tests run at the same time, and one account takes one run at a time.
    let mut d = day("2026-12-01", vec![slice("a", Target::Hold("BTC".into()))], Some(&[("a", 0.7)]), true, 0.0);
    d.exchange_id = "acct-fund-cash".into();
    let out = run_day(&Engine::default(), &store, &venue, &d).unwrap();
    assert_eq!(out.status, RunStatus::Done);
    let cash: BTreeMap<_, _> = store.holdings(&slice_owner("f", CASH), "acct-fund-cash").unwrap().into_iter().collect();
    assert_eq!(cash.get("USDT").copied(), Some(300.0));
    assert!((value(&store.holdings(&slice_owner("f", "a"), "acct-fund-cash").unwrap()) - 700.0).abs() < 2.0);
}

#[test]
fn the_first_run_needs_the_split() {
    let conn = db();
    let store = SqliteStore { conn: &conn };
    let venue = MockSpot::new();
    let err = run_day(&Engine::default(), &store, &venue, &day("2026-12-01", vec![slice("a", Target::Flat)], None, true, 0.0)).unwrap_err();
    assert!(err.contains("split"));
}
