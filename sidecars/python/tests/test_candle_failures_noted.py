"""A coin whose candles fail to load is named in the result, never dropped silently (review 2026-12-08)."""
import datetime as dt
import unittest
from types import SimpleNamespace
from unittest.mock import patch

import numpy as np
import pandas as pd

from rotation_lab.backtest.engine import BacktestEngine
from rotation_lab.backtest.universe import UniverseSnapshot, UniverseTimeline
from rotation_lab.config import Cadence, IndicatorConfig, RunConfig
from rotation_lab.data.ranking.base import RankedCoin

NOW = dt.datetime(2026, 9, 24, 14, 30, tzinfo=dt.timezone.utc)


class CandleFailuresAreNoted(unittest.TestCase):
    def test_the_failed_coin_is_named_in_the_notes(self):
        index = pd.date_range("2026-03-01", periods=200, freq="D")
        close = 100 + np.arange(len(index), dtype=float)
        data = pd.DataFrame({"open": close - 1, "high": close + 1, "low": close - 2, "close": close, "volume": 1.0}, index=index)
        config = RunConfig(top_n=2, start_date=index[0].date(), end_date=NOW.date(), cadence=Cadence.DAILY,
                           indicator=IndicatorConfig(trend="ema_cross"))
        coins = [RankedCoin(rank=1, cg_id=None, symbol="AAA", name="A", market_cap=2e9, price=100),
                 RankedCoin(rank=2, cg_id=None, symbol="BBB", name="B", market_cap=1e9, price=100)]
        timeline = UniverseTimeline([UniverseSnapshot(config.start_date, "test", coins)])

        def series(ref, *_):
            if ref.symbol == "BBB":
                raise RuntimeError("database is locked")
            return SimpleNamespace(frame=data.copy())

        with patch("rotation_lab.backtest.engine.utc_now", return_value=NOW), \
             patch("rotation_lab.backtest.engine.build_universe_timeline", return_value=timeline):
            result = BacktestEngine(registry=object(), ohlcv=SimpleNamespace(get_series=series)).run(config)
        self.assertTrue(any("candles failed to load" in n and "BBB" in n for n in result.notes), result.notes)


if __name__ == "__main__":
    unittest.main()
