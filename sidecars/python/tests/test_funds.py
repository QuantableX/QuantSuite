"""Funds: the split methods (the card's worked example), the simulation and its guarantees."""
import unittest

import numpy as np
import pandas as pd

from rotation_lab import funds as f


def stats(profit, sharpe, drawdown, volatility):
    # The worked example estimates full Kelly as profit / volatility squared.
    return f.MemberStats(profit, sharpe, sharpe, drawdown, volatility, profit / volatility ** 2)


EXAMPLE = {
    "A": stats(0.80, 1.6, 0.30, 0.50),
    "B": stats(0.40, 1.2, 0.20, 0.33),
    "C": stats(0.20, 1.0, 0.15, 0.20),
    "D": stats(0.60, 1.0, 0.45, 0.60),
    "E": stats(-0.10, -0.2, 0.35, 0.50),
}
EXPECTED = {
    "equal": [100, 100, 100, 100, 100],
    "profit": [200, 100, 50, 150, 0],
    "sharpe": [167, 125, 104, 104, 0],
    "return_drawdown": [182, 136, 91, 91, 0],
    "inverse_volatility": [73, 111, 182, 61, 73],
    "kelly": [118, 136, 185, 61, 0],
    "combined": [159, 134, 116, 91, 0],
}


def curves(days=800, seed=1, drifts=(0.002, 0.001, -0.0005), start="2022-01-01"):
    rng = np.random.default_rng(seed)
    index = pd.date_range(start, periods=days, freq="D")
    return pd.DataFrame({f"m{i}": np.cumprod(1 + d + 0.02 * rng.standard_normal(days)) for i, d in enumerate(drifts)}, index=index)


class WorkedExample(unittest.TestCase):
    def test_the_cards_table(self):
        for method, dollars in EXPECTED.items():
            rule = f.FundRule(method=method, cap_pct=100)
            split = f.split_dollars(f.weights_from_stats(EXAMPLE, rule), 500)
            self.assertEqual([split[k] for k in "ABCDE"], dollars, method)

    def test_combined_points(self):
        raw = f._raw_weights(EXAMPLE, f.FundRule(method="combined"))
        self.assertEqual([raw[k] for k in "ABCD"], [13, 11, 9.5, 7.5])

    def test_kelly_scales_down_and_never_levers(self):
        weights = f.weights_from_stats(EXAMPLE, f.FundRule(method="kelly", cap_pct=100))
        self.assertAlmostEqual(sum(weights.values()), 1.0)


class Rules(unittest.TestCase):
    def test_fixed_shares_leave_the_rest_in_cash(self):
        rule = f.FundRule(method="fixed", fixed_pct={"A": 30, "B": 20})
        weights = f.weights_from_stats({"A": EXAMPLE["A"], "B": EXAMPLE["B"]}, rule)
        self.assertEqual(weights, {"A": 0.3, "B": 0.2})

    def test_kelly_below_100_percent_keeps_cash(self):
        small = {"A": f.MemberStats(0.1, 1, 1, 0.1, 0.5, 0.4), "B": f.MemberStats(0.1, 1, 1, 0.1, 0.5, 0.4)}
        weights = f.weights_from_stats(small, f.FundRule(method="kelly", kelly_fraction=0.25, cap_pct=100))
        self.assertAlmostEqual(sum(weights.values()), 0.2)
        doubled = f.weights_from_stats(small, f.FundRule(method="kelly", kelly_fraction=0.5, cap_pct=100))
        self.assertAlmostEqual(doubled["A"], 2 * weights["A"])

    def test_all_negative_holds_cash(self):
        losers = {k: f.MemberStats(-0.1, -1, -1, 0.2, 0.5, -0.4) for k in "AB"}
        for method in f.PERFORMANCE:
            self.assertEqual(sum(f.weights_from_stats(losers, f.FundRule(method=method)).values()), 0.0, method)

    def test_inverse_volatility_keeps_a_loser(self):
        weights = f.weights_from_stats(EXAMPLE, f.FundRule(method="inverse_volatility", cap_pct=100))
        self.assertGreater(weights["E"], 0)

    def test_the_cap_redistributes_and_rest_stays_in_cash(self):
        weights = f.weights_from_stats(EXAMPLE, f.FundRule(method="profit", cap_pct=35))
        self.assertAlmostEqual(weights["A"], 0.35)
        self.assertAlmostEqual(sum(weights.values()), 1.0)
        self.assertTrue(all(v <= 0.35 + 1e-9 for v in weights.values()))
        two = {"A": EXAMPLE["A"], "E": EXAMPLE["E"]}
        only_one = f.weights_from_stats(two, f.FundRule(method="profit", cap_pct=50))
        self.assertAlmostEqual(only_one["A"], 0.5)
        self.assertEqual(only_one["E"], 0.0)

    def test_equal_ignores_the_cap(self):
        self.assertEqual(f.weights_from_stats({"A": EXAMPLE["A"]}, f.FundRule(method="equal", cap_pct=50)), {"A": 1.0})

    def test_unknown_names_are_refused(self):
        with self.assertRaises(ValueError):
            f.weights_from_stats(EXAMPLE, f.FundRule(method="nope"))
        with self.assertRaises(ValueError):
            f.is_rebalance_day(pd.Timestamp("2026-01-02"), pd.Timestamp("2026-01-01"), "daily")

    def test_stats_from_returns(self):
        s = f.stats_of(np.array([0.1, -0.1, 0.1]))
        self.assertAlmostEqual(s.profit, 1.1 * 0.9 * 1.1 - 1)
        self.assertAlmostEqual(s.max_drawdown, 0.1)
        self.assertGreater(s.sharpe, 0)
        self.assertGreater(s.sortino, s.sharpe)


class Simulation(unittest.TestCase):
    def test_one_member_with_equal_and_no_rebalance_is_that_system(self):
        frame = curves(drifts=(0.001,))
        run = f.run_fund(frame, f.FundRule(method="equal", rebalance="never", fee_rate=0.001))
        expected = frame["m0"] / frame["m0"].iloc[0]
        self.assertTrue(np.allclose(run.equity.to_numpy(), expected.to_numpy(), rtol=1e-12, atol=0))
        self.assertEqual(run.cost, 0.0)

    def test_equal_without_rebalance_is_the_mean_of_the_curves(self):
        frame = curves()
        run = f.run_fund(frame, f.FundRule(method="equal", rebalance="never"))
        expected = (frame / frame.iloc[0]).mean(axis=1)
        self.assertTrue(np.allclose(run.equity.to_numpy(), expected.to_numpy()))

    def test_a_later_price_never_changes_an_earlier_split(self):
        frame = curves()
        rule = f.FundRule(method="sharpe", lookback_days=90, rebalance="monthly")
        whole = f.run_fund(frame, rule)
        changed = frame.copy()
        cut = len(frame) - 100
        changed.iloc[cut:] = changed.iloc[cut:] * 3.7
        other = f.run_fund(changed, rule)
        before = [r for r in whole.rebalances if r.day < frame.index[cut]]
        again = [r for r in other.rebalances if r.day < frame.index[cut]]
        self.assertTrue(before)
        self.assertEqual([r.values for r in before], [r.values for r in again])
        self.assertEqual(whole.equity.iloc[:cut].tolist(), other.equity.iloc[:cut].tolist())

    def test_a_split_decided_at_a_close_applies_after_it(self):
        index = pd.date_range("2024-01-30", periods=4, freq="D")  # the month turns at row 2
        frame = pd.DataFrame({"a": [1.0, 1.0, 2.0, 2.0], "b": [1.0, 1.0, 1.0, 2.0]}, index=index)
        run = f.run_fund(frame, f.FundRule(method="fixed", fixed_pct={"a": 50, "b": 50}, rebalance="monthly"))
        # Feb 1 closes at 1.5 for 50/50; b doubling on Feb 2 acts on the new split: 0.75 + 1.5 = 2.25.
        self.assertAlmostEqual(run.equity.iloc[2], 1.5)
        self.assertAlmostEqual(run.equity.iloc[3], 2.25)

    def test_moving_money_costs_fees(self):
        frame = curves()
        free = f.run_fund(frame, f.FundRule(method="fixed", fixed_pct={"m0": 50, "m1": 50}, rebalance="monthly"))
        paid = f.run_fund(frame, f.FundRule(method="fixed", fixed_pct={"m0": 50, "m1": 50}, rebalance="monthly", fee_rate=0.002))
        self.assertLess(paid.equity.iloc[-1], free.equity.iloc[-1])
        self.assertGreater(paid.cost, 0)

    def test_until_the_lookback_is_full_the_fund_is_equal(self):
        frame = curves()
        run = f.run_fund(frame, f.FundRule(method="sharpe", lookback_days=365, rebalance="monthly", cap_pct=100))
        early = run.rebalances[0]
        shares = np.array(list(early.values.values())) / sum(early.values.values())
        self.assertTrue(np.allclose(shares, 1 / 3))

    def test_a_negative_market_goes_to_cash_and_stays_flat(self):
        index = pd.date_range("2023-01-01", periods=400, freq="D")
        falling = pd.DataFrame({"a": 0.999 ** np.arange(400), "b": 0.998 ** np.arange(400)}, index=index)
        run = f.run_fund(falling, f.FundRule(method="profit", lookback_days=30, rebalance="monthly"))
        self.assertEqual(sum(run.target_weights.values()), 0.0)
        self.assertAlmostEqual(run.equity.iloc[-1], run.equity.iloc[-20])

    def test_a_late_start_feeds_the_lookback_only(self):
        frame = curves()
        start = frame.index[400]
        run = f.run_fund(frame, f.FundRule(method="sharpe", lookback_days=90, rebalance="never", cap_pct=100), start)
        self.assertEqual(run.equity.index[0], start)
        self.assertEqual(run.equity.iloc[0], 1.0)
        # m0 has the best drift: the opening split read the bars before the start.
        self.assertGreater(run.final_weights["m0"], 0)

    def test_the_common_window_names_the_member_that_limits_it(self):
        a = pd.Series(1.0, index=pd.date_range("2022-01-01", periods=100, freq="D"))
        b = pd.Series(1.0, index=pd.date_range("2022-02-01", periods=100, freq="D"))
        frame, limited = f.aligned_curves({"a": a, "b": b})
        self.assertEqual(frame.index[0], pd.Timestamp("2022-02-01"))
        self.assertEqual(limited, "b")

    def test_an_intraday_member_is_read_at_the_daily_close(self):
        hours = pd.date_range("2024-01-01", periods=48, freq="h", tz="UTC")
        daily = f.daily_curve(pd.Series(np.arange(48, dtype=float) + 1, index=hours))
        self.assertEqual(daily.tolist(), [24.0, 48.0])

    def test_next_rebalance_dates(self):
        import datetime as dt
        self.assertEqual(f.next_rebalance(dt.date(2026, 11, 6), "monthly"), dt.date(2026, 12, 1))
        self.assertEqual(f.next_rebalance(dt.date(2026, 12, 6), "monthly"), dt.date(2027, 1, 1))
        self.assertEqual(f.next_rebalance(dt.date(2026, 11, 6), "quarterly"), dt.date(2027, 1, 1))
        self.assertEqual(f.next_rebalance(dt.date(2026, 2, 6), "quarterly"), dt.date(2026, 4, 1))
        self.assertEqual(f.next_rebalance(dt.date(2026, 11, 6), "weekly"), dt.date(2026, 11, 9))
        self.assertIsNone(f.next_rebalance(dt.date(2026, 11, 6), "never"))


def five_percent_a_month():
    """One member making 5% in each month, flat on the first close of the next (the deposit day)."""
    days = pd.to_datetime(["2025-01-01", "2025-01-31", "2025-02-01", "2025-02-28", "2025-03-01", "2025-03-31"])
    return pd.DataFrame({"m": [1.0, 1.05, 1.05, 1.1025, 1.1025, 1.157625]}, index=days)


class Deposits(unittest.TestCase):
    def test_the_users_savings_plan_example(self):
        # 1,000$ start, +100$ on the 1st of every month, +5% a month: 1,050 / 1,207.50 / 1,372.88, 1,200 put in.
        run = f.run_fund(five_percent_a_month(), f.FundRule(method="equal", rebalance="never"), deposit=0.1)
        value, put_in = run.value * 1000, run.put_in * 1000
        self.assertAlmostEqual(value["2025-01-31"], 1050.00, places=6)
        self.assertAlmostEqual(value["2025-02-28"], 1207.50, places=6)
        self.assertAlmostEqual(value["2025-03-31"], 1372.875, places=6)
        np.testing.assert_allclose(put_in.to_numpy(), [1000, 1000, 1100, 1100, 1200, 1200], rtol=1e-12)
        # Deposits buy shares: the fund's own performance is still the member's.
        np.testing.assert_allclose(run.equity.to_numpy(), five_percent_a_month()["m"].to_numpy(), rtol=0, atol=1e-12)

    def test_no_deposit_changes_nothing(self):
        frame = curves()
        for rebalance in f.REBALANCES:
            for method in ("equal", "sharpe", "kelly"):
                rule = f.FundRule(method=method, rebalance=rebalance, fee_rate=0.002)
                plain, zero = f.run_fund(frame, rule), f.run_fund(frame, rule, deposit=0.0)
                self.assertTrue(plain.equity.equals(zero.equity))
                self.assertTrue(zero.value.equals(zero.equity))
                self.assertTrue((zero.put_in == 1.0).all())

    def test_entering_money_pays_the_fee(self):
        run = f.run_fund(five_percent_a_month(), f.FundRule(method="equal", rebalance="never", fee_rate=0.01), deposit=0.1)
        # Two deposits of 0.1, 1% of each lost on entry: the cost is counted and missing from the money.
        self.assertAlmostEqual(run.cost, 0.002, places=12)
        expected = ((1.05 + 0.099) * 1.05 + 0.099) * 1.05
        self.assertAlmostEqual(run.value.iloc[-1], expected, places=12)
        self.assertLess(run.equity.iloc[-1], five_percent_a_month()["m"].iloc[-1])

    def test_a_deposit_is_split_like_the_rule_splits_and_the_rest_stays_cash(self):
        frame = curves(days=70)
        rule = f.FundRule(method="fixed", rebalance="never", fixed_pct={"m0": 50, "m1": 20})
        run = f.run_fund(frame, rule, deposit=0.5)
        plain = f.run_fund(frame, rule)
        # 30% of every dollar is cash and stays cash: never put to work, never lost.
        self.assertAlmostEqual(run.put_in.iloc[-1], 1.0 + 0.5 * 2, places=12)  # Feb 1 and Mar 1
        cash_plain = plain.value.iloc[-1] * (1 - sum(plain.final_weights.values()))
        cash_run = run.value.iloc[-1] * (1 - sum(run.final_weights.values()))
        self.assertAlmostEqual(cash_run - cash_plain, 0.3 * 0.5 * 2, places=9)

    def test_on_a_rebalance_day_the_deposit_goes_in_through_the_rebalance(self):
        frame = curves(days=120)
        rule = f.FundRule(method="equal", rebalance="monthly", fee_rate=0.001)
        run = f.run_fund(frame, rule, deposit=0.2)
        first = run.rebalances[0]
        self.assertEqual(first.day, pd.Timestamp("2022-02-01"))
        # Right after it the fund holds equal parts of everything, the deposit included.
        parts = list(first.values.values())
        self.assertAlmostEqual(max(parts), min(parts), places=12)
        self.assertAlmostEqual(sum(parts) + first.cash, run.value["2022-02-01"], places=12)

    def test_live_deposits_start_after_the_live_day(self):
        frame = curves(days=200)
        run = f.run_fund(frame, f.FundRule(rebalance="never"), start=pd.Timestamp("2022-05-20"), deposit=0.1)
        self.assertEqual(run.put_in.index[0], pd.Timestamp("2022-05-20"))
        self.assertAlmostEqual(run.put_in.iloc[0], 1.0)
        self.assertAlmostEqual(run.put_in.iloc[-1], 1.0 + 0.1 * 2, places=12)  # Jun 1 and Jul 1


class MonthStartsOfASystem(unittest.TestCase):
    """What the UI needs to put deposits into a system's own curve: where they land and what is left after the fill."""

    def test_a_deposit_pays_one_fill_in_a_coin_and_none_in_cash(self):
        from rotation_lab import rpc
        index = pd.date_range("2025-01-30", periods=35, freq="D", tz="UTC")
        equity = pd.Series(np.linspace(1, 2, len(index)), index=index)
        held = pd.Series(["BTC"] * 5 + ["USD"] * 30, index=index)  # in BTC on Feb 1, in USD on Mar 1
        cost = (1 - 0.001) * (1 - 0.0005)
        starts = rpc._month_starts(equity, rpc._invested_share(held, None, "USD"), cost)
        self.assertEqual([s["time"] for s in starts], ["2025-02-01", "2025-03-01"])
        self.assertAlmostEqual(starts[0]["keep"], cost, places=15)
        self.assertEqual(starts[1]["keep"], 1.0)

    def test_portfolio_weights_pay_for_the_invested_part_only(self):
        from rotation_lab import rpc
        index = pd.date_range("2025-01-31", periods=2, freq="D")
        equity = pd.Series([1.0, 1.1], index=index)
        weights = pd.Series([None, {"BTC": 0.25, "ETH": 0.25, "USD": 0.5}], index=index)
        starts = rpc._month_starts(equity, rpc._invested_share(None, weights, "USD"), 0.99)
        self.assertEqual(len(starts), 1)
        self.assertAlmostEqual(starts[0]["keep"], 1 - 0.5 * 0.01, places=15)

    def test_single_asset_cash_is_the_quote_and_a_short_is_a_position(self):
        from rotation_lab import rpc
        from rotation_lab.config import RunConfig, SingleAssetConfig
        cfg = RunConfig(mode="single_asset", single_asset=SingleAssetConfig(pair="ETH/BTC"))
        share = rpc._invested_share(pd.Series({"a": "BTC", "b": "Short ETH", "c": "ETH"}), None, rpc._cash_symbol(cfg))
        self.assertEqual([share("a"), share("b"), share("c"), share("missing")], [0.0, 1.0, 1.0, 0.0])


class MembersAndPositions(unittest.TestCase):
    """What each member holds inside the fund: its money every day, its coins, and the fund's positions from both."""

    def test_member_money_and_cash_add_up_to_the_fund_every_day(self):
        for rule in (f.FundRule(method="equal", rebalance="monthly", fee_rate=0.002),
                     f.FundRule(method="fixed", rebalance="never", fixed_pct={"m0": 50, "m1": 20}),
                     f.FundRule(method="sharpe", lookback_days=30, rebalance="weekly", fee_rate=0.001)):
            run = f.run_fund(curves(days=200), rule, deposit=0.1)
            total = run.member_values.sum(axis=1) + run.cash
            np.testing.assert_allclose(total.to_numpy(), run.value.to_numpy(), rtol=1e-12, err_msg=rule.method)

    def test_daily_holdings_read_the_last_bar_of_each_day_and_cash_when_nothing_is_held(self):
        index = pd.date_range("2025-01-01 00:00", periods=8, freq="6h", tz="UTC")
        held = pd.Series([None, "BTC", "BTC", "ETH", "ETH", "USD", float("nan"), "SOL"], index=index, dtype=object)
        days = f.daily_holdings(held, None, "USD")
        self.assertEqual(list(days.index), [pd.Timestamp("2025-01-01"), pd.Timestamp("2025-01-02")])
        self.assertEqual(days.iloc[0], {"ETH": 1.0})
        self.assertEqual(days.iloc[1], {"SOL": 1.0})
        weights = pd.Series([None, {"BTC": 0.6, "USD": 0.4}], index=pd.date_range("2025-01-01", periods=2, freq="D"))
        mixes = f.daily_holdings(pd.Series(["x", "y"], index=weights.index), weights, "USD")
        self.assertEqual(mixes.tolist(), [{"USD": 1.0}, {"BTC": 0.6, "USD": 0.4}])

    def test_positions_combine_the_members_and_keep_the_funds_own_cash(self):
        frame = curves(days=40, drifts=(0.002, 0.001))
        run = f.run_fund(frame, f.FundRule(method="fixed", rebalance="never", fixed_pct={"m0": 50, "m1": 30}))
        day = frame.index[-1]
        holdings = {"m0": pd.Series([{"SOL": 1.0}], index=[frame.index[0]]),
                    "m1": pd.Series([{"SOL": 0.5, "ETH": 0.25}], index=[frame.index[0]])}
        pos = f.positions_on(run, holdings, day)
        m0, m1 = run.member_values.loc[day, "m0"], run.member_values.loc[day, "m1"]
        self.assertAlmostEqual(pos["SOL"][0], m0 + 0.5 * m1, places=12)
        self.assertEqual(pos["SOL"][1], ["m0", "m1"])
        self.assertAlmostEqual(pos["ETH"][0], 0.25 * m1, places=12)
        # m1's unweighted quarter and the fund's 20% cash are USD; everything adds up to the fund.
        self.assertAlmostEqual(pos["USD"][0], 0.25 * m1 + 0.2, places=12)
        self.assertAlmostEqual(sum(v for v, _ in pos.values()), run.value.loc[day], places=12)

    def test_positions_history_starts_a_row_when_a_member_switches(self):
        frame = curves(days=10, drifts=(0.002, 0.001))
        run = f.run_fund(frame, f.FundRule(method="equal", rebalance="never"))
        days = frame.index
        holdings = {"m0": pd.Series([{"BTC": 1.0}, {"ETH": 1.0}], index=[days[0], days[4]]),
                    "m1": pd.Series([{"USD": 1.0}], index=[days[0]])}
        rows = f.positions_history(run, holdings)
        self.assertEqual([(r["from"], r["to"]) for r in rows], [(days[4], days[9]), (days[0], days[3])])
        self.assertEqual(set(rows[0]["shares"]), {"ETH", "USD"})
        self.assertAlmostEqual(sum(rows[1]["shares"].values()), 1.0, places=12)


class FundWindowThroughTheRpc(unittest.TestCase):
    """The backtest window: members run a year earlier for the lookback; the fund holds money from the start."""

    def run_fund_rpc(self, params):
        from unittest.mock import patch
        from rotation_lab import rpc
        seen = []
        index = pd.date_range("2023-01-01", "2025-06-30", freq="D")

        def member(raw, label, progress):
            seen.append(dict(raw))
            lo = pd.Timestamp(raw.get("startDate", "2023-01-01"))
            hi = pd.Timestamp(raw.get("endDate", "2025-06-30"))
            days = index[(index >= lo) & (index <= hi)]
            curve = pd.Series(np.cumprod(np.full(len(days), 1.001 if label == "A" else 1.0005)), index=days)
            return curve, pd.Series([{"BTC" if label == "A" else "ETH": 1.0}], index=days[:1])

        with patch.object(rpc, "_member_curve", side_effect=member):
            out = rpc._method_fund({"members": [{"id": "a", "name": "A", "config": {}}, {"id": "b", "name": "B", "config": {}}],
                                    "amount": 1000, "monthlyDeposit": 100, "rule": {"method": "equal", "rebalance": "monthly"},
                                    **params})
        return out, seen

    def test_members_get_a_year_before_the_start_and_the_fund_starts_on_it(self):
        out, seen = self.run_fund_rpc({"startDate": "2024-03-01", "endDate": "2025-02-28"})
        self.assertEqual({r["startDate"] for r in seen}, {"2023-03-02"})
        self.assertEqual({r["endDate"] for r in seen}, {"2025-02-28"})
        fund = out["fund"]
        self.assertEqual((fund["windowStart"], fund["windowEnd"]), ("2024-03-01", "2025-02-28"))
        money = fund["moneyCurve"]
        self.assertEqual((money[0]["time"], money[0]["value"], money[0]["putIn"]), ("2024-03-01", 1000.0, 1000.0))
        self.assertAlmostEqual(money[-1]["putIn"], 1000 + 100 * 11, places=6)
        self.assertLess(money[-1]["without"], money[-1]["value"])
        self.assertEqual([p["symbol"] for p in fund["positions"]], ["BTC", "ETH"])
        self.assertEqual(fund["positions"][0]["heldBy"], ["A"])
        self.assertAlmostEqual(sum(p["value"] for p in fund["positions"]), fund["value"], places=6)
        self.assertEqual(fund["positionsHistory"][0]["from"], "2024-03-01")

    def test_a_fund_without_a_window_keeps_the_members_own(self):
        out, seen = self.run_fund_rpc({})
        self.assertTrue(all("startDate" not in r for r in seen))
        self.assertEqual(out["fund"]["windowStart"], "2023-01-01")

    def test_an_end_before_the_start_is_refused(self):
        with self.assertRaises(ValueError):
            self.run_fund_rpc({"startDate": "2024-03-01", "endDate": "2024-03-01"})


class Robustness(unittest.TestCase):
    def test_every_lookback_and_window_is_compared_with_equal(self):
        frame = curves(days=2400, start="2020-01-01")
        report = f.robustness(frame, f.FundRule(method="sharpe", rebalance="monthly"))
        self.assertEqual([r["lookbackDays"] for r in report["lookbacks"]], list(f.LOOKBACKS))
        self.assertEqual([r["window"] for r in report["windows"]], ["2020-2022", "2023-2025", "2021-2024", "2024-2026"])
        self.assertTrue(all(r["beatsEqual"] is not None for r in report["lookbacks"]))

    def test_equal_is_the_baseline_and_not_compared_with_itself(self):
        report = f.robustness(curves(days=800), f.FundRule(method="equal"))
        self.assertTrue(all(r["beatsEqual"] is None for r in report["lookbacks"]))

    def test_a_window_outside_the_history_is_marked_not_faked(self):
        frame = curves(days=500, start="2024-01-01")
        report = f.robustness(frame, f.FundRule(method="sharpe"))
        early = next(r for r in report["windows"] if r["window"] == "2020-2022")
        self.assertIsNone(early["beatsEqual"])


class SubFunds(unittest.TestCase):
    """A fund of sub-funds (card dbad98d5): the fund splits between its sub-funds, each sub-fund between its systems."""

    def two(self, days=900, inner=("equal", "never"), fee=0.0, seed=3):
        frame = curves(days=days, seed=seed, drifts=(0.002, 0.001, -0.0005, 0.0015, 0.0, 0.0008))
        a = frame[["m0", "m1", "m2"]]
        b = frame[["m3", "m4", "m5"]]
        method, rebalance = inner
        subs = [f.SubFund("A", a, f.FundRule(method=method, rebalance=rebalance, fee_rate=fee)),
                f.SubFund("B", b, f.FundRule(method=method, rebalance=rebalance, fee_rate=fee))]
        return frame, f.fund_tree(subs)

    def assertSameRun(self, nested, flat):
        np.testing.assert_allclose(nested.equity.to_numpy(), flat.equity.to_numpy(), rtol=0, atol=1e-12)
        np.testing.assert_allclose(nested.value.to_numpy(), flat.value.to_numpy(), rtol=0, atol=1e-12)
        np.testing.assert_allclose(nested.put_in.to_numpy(), flat.put_in.to_numpy(), rtol=0, atol=1e-12)
        self.assertAlmostEqual(nested.cost, flat.cost, places=12)

    def test_equal_on_both_levels_without_rebalancing_is_one_flat_fund_of_all_systems(self):
        frame, tree = self.two(fee=0.002)
        start = frame.index[200]
        nested = f.run_nested(tree, f.FundRule(method="equal", rebalance="never"), start, deposit=0.1)
        flat = f.run_fund(frame, f.FundRule(method="equal", rebalance="never", fee_rate=0.002), start, deposit=0.1)
        self.assertSameRun(nested, flat)
        slices = nested.member_values.rename(columns=lambda k: k.split("/", 1)[1])[list(frame.columns)]
        np.testing.assert_allclose(slices.to_numpy(), flat.member_values.to_numpy(), rtol=0, atol=1e-12)

    def test_equal_on_both_levels_rebalancing_monthly_is_one_flat_fund_too(self):
        frame, tree = self.two(inner=("equal", "monthly"), fee=0.002)
        nested = f.run_nested(tree, f.FundRule(method="equal", rebalance="monthly"), frame.index[100], deposit=0.05)
        flat = f.run_fund(frame, f.FundRule(method="equal", rebalance="monthly", fee_rate=0.002), frame.index[100], deposit=0.05)
        self.assertSameRun(nested, flat)
        self.assertEqual(len(nested.rebalances), len(flat.rebalances))
        self.assertTrue(all(r.scope == () for r in nested.rebalances))

    def test_one_sub_fund_is_that_sub_fund_by_itself(self):
        frame = curves(days=900, seed=5)
        rule = f.FundRule(method="sharpe", lookback_days=90, rebalance="monthly", cap_pct=60, fee_rate=0.001)
        tree = f.fund_tree([f.SubFund("only", frame, rule)])
        nested = f.run_nested(tree, f.FundRule(method="equal", rebalance="quarterly"), frame.index[300], deposit=0.1)
        alone = f.run_fund(frame, rule, frame.index[300], deposit=0.1)
        self.assertSameRun(nested, alone)

    def test_the_funds_rebalance_keeps_the_mix_of_a_sub_fund_that_does_not_rebalance(self):
        frame, tree = self.two(inner=("equal", "never"))
        run = f.run_nested(tree, f.FundRule(method="fixed", fixed_pct={"A": 70, "B": 30}, rebalance="monthly"), frame.index[0])
        day = run.rebalances[3].day
        at = run.member_values.index.get_loc(day)
        before, after = run.member_values.iloc[at - 1], run.member_values.iloc[at]
        r = frame.pct_change().fillna(0.0).iloc[at]
        grown = np.array([before[f"A/{k}"] * (1 + r[k]) for k in ("m0", "m1", "m2")])
        a = [k for k in before.index if k.startswith("A/")]
        ratio_before = grown / grown.sum()
        ratio_after = after[a].to_numpy() / after[a].to_numpy().sum()
        np.testing.assert_allclose(ratio_after, ratio_before, rtol=0, atol=1e-12)
        total = run.member_values.iloc[at].sum() + run.cash.iloc[at]
        self.assertAlmostEqual(run.sub_values.iloc[at]["A"] / total, 0.7, places=12)

    def test_a_sub_funds_own_rebalance_moves_money_between_its_systems_only(self):
        frame = curves(days=400, seed=8, drifts=(0.003, -0.001, 0.002, 0.0))
        subs = [f.SubFund("A", frame[["m0", "m1"]], f.FundRule(method="equal", rebalance="monthly")),
                f.SubFund("B", frame[["m2", "m3"]], f.FundRule(method="equal", rebalance="never"))]
        run = f.run_nested(f.fund_tree(subs), f.FundRule(method="equal", rebalance="never"), frame.index[0])
        b = run.sub_values["B"].to_numpy()
        expected = 0.25 * frame["m2"].to_numpy() / frame["m2"].iloc[0] + 0.25 * frame["m3"].to_numpy() / frame["m3"].iloc[0]
        np.testing.assert_allclose(b, expected, rtol=1e-12)
        self.assertTrue(run.rebalances and all(r.scope == ("A",) for r in run.rebalances))
        for r in run.rebalances:
            values = run.member_values.loc[r.day]
            self.assertAlmostEqual(values["A/m0"], values["A/m1"], places=12)

    def test_the_money_always_adds_up(self):
        frame, tree = self.two(inner=("sharpe", "weekly"), fee=0.003)
        rule = f.FundRule(method="kelly", lookback_days=90, rebalance="monthly", kelly_fraction=0.5)
        run = f.run_nested(tree, rule, frame.index[150], deposit=0.2)
        whole = run.member_values.sum(axis=1) + run.cash
        np.testing.assert_allclose(whole.to_numpy(), run.value.to_numpy(), rtol=1e-12)
        subs = run.sub_values.sum(axis=1) + run.fund_cash
        np.testing.assert_allclose(subs.to_numpy(), run.value.to_numpy(), rtol=1e-12)
        self.assertGreater(run.cost, 0)
        self.assertAlmostEqual(sum(run.final_weights.values()) + run.fund_cash.iloc[-1] / run.value.iloc[-1], 1.0, places=12)

    def test_a_deposit_goes_by_the_funds_split_then_by_each_sub_funds(self):
        frame, tree = self.two()
        rule = f.FundRule(method="fixed", fixed_pct={"A": 60, "B": 20}, rebalance="never")
        start = frame.index[10]
        run = f.run_nested(tree, rule, start, deposit=0.5)
        plain = f.run_nested(tree, rule, start)
        day = next(d for d, p in run.put_in.items() if p > 1.0)
        at = run.member_values.index.get_loc(day)
        extra = run.member_values.iloc[at] - plain.member_values.iloc[at] * (run.value.iloc[at - 1] / plain.value.iloc[at - 1])
        for k in ("A/m0", "A/m1", "A/m2"):
            self.assertAlmostEqual(extra[k], 0.5 * 0.6 / 3, places=12)
        for k in ("B/m3", "B/m4", "B/m5"):
            self.assertAlmostEqual(extra[k], 0.5 * 0.2 / 3, places=12)
        self.assertAlmostEqual(run.fund_cash.iloc[at] - plain.fund_cash.iloc[at] * (run.value.iloc[at - 1] / plain.value.iloc[at - 1]), 0.5 * 0.2, places=12)

    def test_the_same_system_in_two_sub_funds_keeps_two_slices(self):
        frame = curves(days=300, seed=2)
        subs = [f.SubFund("A", frame[["m0", "m1"]], f.FundRule()), f.SubFund("B", frame[["m0", "m2"]], f.FundRule())]
        run = f.run_nested(f.fund_tree(subs), f.FundRule(method="equal", rebalance="never"))
        self.assertEqual(list(run.member_values.columns), ["A/m0", "A/m1", "B/m0", "B/m2"])
        self.assertAlmostEqual(run.member_values.iloc[0]["A/m0"], 0.25, places=12)
        self.assertAlmostEqual(run.member_values.iloc[0]["B/m0"], 0.25, places=12)

    def test_the_funds_method_judges_each_sub_fund_by_its_own_curve(self):
        frame = curves(days=800, seed=4, drifts=(0.003, 0.002, -0.002, -0.001))
        subs = [f.SubFund("up", frame[["m0", "m1"]], f.FundRule(rebalance="never")),
                f.SubFund("down", frame[["m2", "m3"]], f.FundRule(rebalance="never"))]
        tree = f.fund_tree(subs)
        run = f.run_nested(tree, f.FundRule(method="profit", lookback_days=180, rebalance="monthly", cap_pct=100), frame.index[400])
        self.assertEqual(run.target_weights, f.split_on(tree.alone.pct_change().fillna(0.0), len(frame) - 1,
                                                        f.FundRule(method="profit", lookback_days=180, cap_pct=100)))
        self.assertGreater(run.target_weights["up"], run.target_weights["down"])
        self.assertEqual(set(run.sub_targets), {"up", "down"})
        self.assertAlmostEqual(sum(run.sub_targets["up"].values()), 1.0, places=12)

    def test_a_window_ends_where_it_is_cut(self):
        frame, tree = self.two()
        end = frame.index[500]
        cut = f.run_nested(tree, f.FundRule(method="sharpe", rebalance="monthly"), frame.index[100], end=end)
        self.assertEqual(cut.equity.index[-1], end)
        report = f.robustness(tree.alone, f.FundRule(method="sharpe", rebalance="monthly"), f.nested_runner(tree))
        self.assertEqual([r["lookbackDays"] for r in report["lookbacks"]], list(f.LOOKBACKS))

    def test_positions_read_the_slices(self):
        frame, tree = self.two(days=60)
        run = f.run_nested(tree, f.FundRule(method="equal", rebalance="never"))
        holdings = {k: pd.Series([{"BTC": 1.0}], index=[frame.index[0]]) for k in run.member_values.columns}
        coins = f.positions_on(run, holdings, frame.index[-1])
        self.assertAlmostEqual(coins["BTC"][0], run.value.iloc[-1], places=12)
        self.assertEqual(len(coins["BTC"][1]), 6)

    def test_a_sub_fund_off_the_calendar_is_refused(self):
        frame = curves(days=100)
        with self.assertRaises(ValueError):
            f.fund_tree([f.SubFund("A", frame[["m0"]], f.FundRule()), f.SubFund("B", frame[["m1"]].iloc[5:], f.FundRule())])
        with self.assertRaises(ValueError):
            f.fund_tree([])


class SubFundsThroughTheRpc(unittest.TestCase):
    """A fund of sub-funds as the store sends it: ``subFunds`` with their systems and rules."""

    def run_rpc(self, params):
        from unittest.mock import patch
        from rotation_lab import rpc
        index = pd.date_range("2023-01-01", "2025-06-30", freq="D")
        speed = {"A": 1.001, "B": 1.0005, "C": 1.0008}
        coin = {"A": "BTC", "B": "ETH", "C": "SOL"}
        seen = []

        def member(raw, label, progress):
            seen.append(label)
            lo = pd.Timestamp(raw.get("startDate", "2023-01-01"))
            hi = pd.Timestamp(raw.get("endDate", "2025-06-30"))
            days = index[(index >= lo) & (index <= hi)]
            return pd.Series(np.cumprod(np.full(len(days), speed[label])), index=days), pd.Series([{coin[label]: 1.0}], index=days[:1])

        base = {
            "members": [],
            "subFunds": [
                {"id": "s1", "name": "LCES", "members": [{"id": "a", "name": "A", "config": {}}, {"id": "b", "name": "B", "config": {}}],
                 "rule": {"method": "equal", "rebalance": "never"}},
                {"id": "s2", "name": "SCES", "members": [{"id": "c", "name": "C", "config": {}}, {"id": "a", "name": "A", "config": {}}],
                 "rule": {"method": "equal", "rebalance": "monthly"}},
            ],
            "amount": 1000, "monthlyDeposit": 200, "rule": {"method": "equal", "rebalance": "never"},
            "startDate": "2024-03-01", "endDate": "2025-02-28",
        }
        base.update(params)
        with patch.object(rpc, "_member_curve", side_effect=member):
            return rpc._method_fund(base), seen

    def test_the_fund_reports_its_sub_funds_and_their_systems(self):
        out, seen = self.run_rpc({})
        fund = out["fund"]
        self.assertEqual(seen, ["A", "B", "C", "A"])
        self.assertEqual([m["name"] for m in fund["members"]], ["LCES", "SCES"])
        self.assertEqual([s["name"] for s in fund["subFunds"]], ["LCES", "SCES"])
        self.assertEqual([m["key"] for m in fund["subFunds"][1]["members"]], ["s2/c", "s2/a"])
        self.assertAlmostEqual(sum(m["targetShare"] for m in fund["members"]), 1.0, places=12)
        self.assertAlmostEqual(sum(s["heldDollars"] for s in fund["subFunds"]) + fund["cash"], fund["value"], places=6)
        for sub in fund["subFunds"]:
            self.assertAlmostEqual(sum(m["heldDollars"] for m in sub["members"]), sub["heldDollars"], places=6)
        self.assertEqual(fund["subFunds"][1]["nextRebalance"], "2025-03-01")
        self.assertEqual(set(out["benchmarks"]), {"LCES", "SCES"})
        self.assertEqual(set(out["metricsBenchmarks"]), {"LCES", "SCES"})
        self.assertEqual(out["benchmarks"]["LCES"][0], {"time": "2024-03-01", "value": 1.0})
        btc = next(p for p in fund["positions"] if p["symbol"] == "BTC")
        self.assertEqual(btc["heldBy"], ["A"])
        self.assertAlmostEqual(sum(p["value"] for p in fund["positions"]), fund["value"], places=6)
        self.assertAlmostEqual(fund["moneyCurve"][-1]["putIn"], 1000 + 200 * 11, places=6)
        self.assertEqual(fund["correlation"]["names"], ["LCES", "SCES"])
        self.assertTrue(all("scope" in r for r in fund["rebalances"]))
        self.assertTrue(any(r["scope"] == ["SCES"] for r in fund["rebalances"]))

    def test_an_empty_fund_or_sub_fund_is_refused_by_name(self):
        with self.assertRaisesRegex(ValueError, "no sub-funds left"):
            self.run_rpc({"subFunds": []})
        with self.assertRaisesRegex(ValueError, "LCES has no systems left"):
            self.run_rpc({"subFunds": [{"id": "s1", "name": "LCES", "members": [], "rule": {}}]})


if __name__ == "__main__":
    unittest.main()
