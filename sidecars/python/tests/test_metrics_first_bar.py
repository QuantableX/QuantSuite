"""Metrics count a run's first bar when it already moved the money (review 2026-12-08)."""
import unittest

import pandas as pd

from rotation_lab.backtest.metrics import compute_metrics


class FirstBar(unittest.TestCase):
    def test_a_curve_that_starts_below_one_counts_its_first_bar(self):
        index = pd.date_range("2026-01-01", periods=4, freq="D")
        # Bar 0 paid the entry fee and fell 10 %: 0.899; then flat.
        m = compute_metrics(pd.Series([0.899, 0.899, 0.899, 0.899], index=index), 365)
        self.assertAlmostEqual(m.net_return_multiplier, 0.899, places=12)
        self.assertAlmostEqual(m.max_drawdown_pct, 10.1, places=9)

    def test_a_curve_that_starts_at_one_is_unchanged(self):
        index = pd.date_range("2026-01-01", periods=4, freq="D")
        curve = pd.Series([1.0, 1.1, 1.05, 1.2], index=index)
        a = compute_metrics(curve, 365)
        self.assertAlmostEqual(a.max_drawdown_pct, (1.1 - 1.05) / 1.1 * 100, places=9)
        self.assertAlmostEqual(a.net_return_multiplier, 1.2, places=12)


if __name__ == "__main__":
    unittest.main()
