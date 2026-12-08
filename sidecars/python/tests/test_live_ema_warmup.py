"""The live tracking replay warms its EMA cross up like the live signal (review 2026-12-08)."""
import datetime as dt
import unittest
from dataclasses import replace

from rotation_lab import rpc
from rotation_lab.backtest.engine import _fetch_start

RAW = {"topN": 4, "cadence": "daily", "indicator": {"trend": "ema_cross", "emaCross": {"fastLength": 12, "slowLength": 26, "src": "close"}},
       "startDate": "2026-06-01", "endDate": "2026-12-01"}


class LiveEmaWarmup(unittest.TestCase):
    def test_a_backtest_keeps_no_prefetch_for_the_ema_cross(self):
        cfg = rpc._build_config(RAW)
        self.assertEqual(cfg.warm_ema_bars, 0)
        self.assertEqual(_fetch_start(cfg), dt.date(2026, 6, 1))

    def test_the_live_replay_starts_warmed_up(self):
        cfg = rpc._build_config({**RAW, "warmEmaBars": 208})
        self.assertEqual(_fetch_start(cfg), dt.date(2026, 6, 1) - dt.timedelta(days=208))
        hourly = rpc._build_config({**RAW, "cadence": "1h", "warmEmaBars": 208})
        self.assertEqual(_fetch_start(hourly), dt.date(2026, 6, 1) - dt.timedelta(days=208 // 24 + 2))
        # Another indicator is not touched by it.
        self.assertEqual(_fetch_start(replace(cfg, warm_ema_bars=0)), dt.date(2026, 6, 1))


if __name__ == "__main__":
    unittest.main()
