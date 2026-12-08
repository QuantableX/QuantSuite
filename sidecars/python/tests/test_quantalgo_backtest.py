"""QuantAlgo's local backtest: when a market order fills, and how its Sharpe is annualised (review 2026-12-08)."""
import datetime as dt
import math
import unittest

from quantalgo.backtest_engine import BacktestConfig, BacktestEngine, _epoch_seconds
from quantalgo.strategy import Strategy


def candles(n, step_hours, opens, closes):
    start = dt.datetime(2026, 1, 1, tzinfo=dt.timezone.utc)
    return [
        {"time": (start + dt.timedelta(hours=step_hours * i)).isoformat(), "open": o, "high": max(o, c) * 1.01,
         "low": min(o, c) * 0.99, "close": c, "volume": 1.0}
        for i, (o, c) in enumerate(zip(opens[:n], closes[:n]))
    ]


class BuyOnce(Strategy):
    """Buys one unit at the close of the first candle, as a market order."""

    def on_candle(self, candle):
        if len(self._candle_history) == 1:
            self.buy("BTC/USDT", 1.0)


class MarketOrderFill(unittest.TestCase):
    def test_an_order_placed_at_a_close_fills_at_the_next_open(self):
        # The next candle opens at 101 and closes at 120: the entry is 101 (+ slippage), not 120.
        data = candles(3, 24, opens=[100, 101, 120], closes=[100, 120, 121])
        engine = BacktestEngine(BuyOnce(), data, BacktestConfig(slippage_pct=0.0, commission_pct=0.0))
        engine.run()
        entries = [p.entry_price for p in engine.positions.values()] + [t.get("entry_price") for t in engine.trades]
        self.assertIn(101.0, entries, entries)


class SharpeAnnualisation(unittest.TestCase):
    def test_hourly_candles_are_annualised_by_their_own_spacing(self):
        data = candles(10, 1, opens=[100] * 10, closes=[100] * 10)
        engine = BacktestEngine(Strategy(), data)
        self.assertAlmostEqual(engine._bars_per_year(), 365.25 * 24, places=6)
        daily = BacktestEngine(Strategy(), candles(10, 24, opens=[100] * 10, closes=[100] * 10))
        self.assertAlmostEqual(daily._bars_per_year(), 365.25, places=6)
        self.assertAlmostEqual(math.sqrt(engine._bars_per_year() / daily._bars_per_year()), math.sqrt(24), places=9)

    def test_candle_times_in_any_of_their_forms(self):
        self.assertEqual(_epoch_seconds(1_700_000_000_000), 1_700_000_000.0)
        self.assertEqual(_epoch_seconds("1700000000"), 1_700_000_000.0)
        self.assertEqual(_epoch_seconds("2023-11-14T22:13:20Z"), 1_700_000_000.0)
        self.assertIsNone(_epoch_seconds("not a time"))


if __name__ == "__main__":
    unittest.main()
