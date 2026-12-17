"""Saved results of unchanged runs (card 6c2ab607, 2026-12-17).

A repeat of Dynamic LCES #1 took 31-34 s with every candle saved. An identical run now answers from the saved
result; any change of settings, code or data, a new candle, a failed request or another process writing during
the run means computing again."""

import datetime as dt
import os
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

import pandas as pd

from rotation_lab import result_cache, rpc
from rotation_lab.data.cache import DATA_GEN_KEY, DATA_ID_KEY, Cache, OhlcvBar, OhlcvRow, RankingRow

# 12:00 UTC: twelve hours after the newest daily close, well past the grace.
NOON = dt.datetime(2026, 12, 17, 12, 0, tzinfo=dt.timezone.utc)
PARAMS = {"config": {"cadence": "daily", "mode": "rotation", "topN": 5, "endDate": "2026-12-17"}}


def rows(key="sym:A", days=3, start=dt.date(2024, 1, 1)):
    return [OhlcvRow(key, start + dt.timedelta(days=i), 1, 1, 1, 1, 1, "ccxt:x:A/USDT", False) for i in range(days)]


class Base(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = Path(folder.name) / "rotation_lab.sqlite"
        self.cache = Cache(self.path)
        self.addCleanup(lambda: self.cache._con and self.cache._con.close())
        self.enterContext(patch.dict(os.environ, {"ROTATION_LAB_CACHE": str(self.path),
                                                  "ROTATION_LAB_RESULT_CACHE": "1"}))
        self.clock = self.enterContext(patch.object(result_cache, "utc_now", return_value=NOON))

    def run_once(self, params=PARAMS, method="backtest"):
        return result_cache.Run(method, params, cache=self.cache)


class DataGenerationTests(Base):
    def test_every_changed_row_raises_it_and_the_writer_knows_its_own_share(self):
        start = self.cache.data_generation()
        self.cache.insert_missing_ohlcv(rows())
        self.cache.insert_missing_ohlcv(rows())  # already saved: ignored, no change
        self.cache.upsert_ohlcv(rows(days=2))   # replaced: two changes
        self.cache.upsert_ohlcv_intraday([OhlcvBar("sym:A", "1h", dt.datetime(2024, 1, 1, h), 1, 1, 1, 1, 1, "x", False)
                                          for h in range(4)])
        self.cache.upsert_ranking([RankingRow("cmc", dt.date(2024, 1, 1), 1, None, "A", None, 1.0, 1.0, dt.datetime(2024, 1, 2))])
        self.assertEqual(self.cache.data_generation() - start, 3 + 2 + 4 + 1)
        self.assertEqual(self.cache.data_changes, 10)
        other = Cache(self.path)
        other.insert_missing_ohlcv(rows("sym:B"))
        other._con.close()
        self.assertEqual(self.cache.data_generation() - start, 13)
        self.assertEqual(self.cache.data_changes, 10)
        self.cache.set_meta("anything", "1")  # bookkeeping is not data
        self.assertEqual(self.cache.data_generation() - start, 13)

    def test_clearing_the_cache_keeps_the_generation_and_the_files_name(self):
        self.cache.insert_missing_ohlcv(rows())
        before, identity = self.cache.data_generation(), self.cache.data_identity()
        self.assertTrue(identity)
        with patch.object(rpc, "get_default_cache", return_value=self.cache):
            rpc._method_clear_cache({"scope": "all"})
        self.assertGreater(self.cache.data_generation(), before)
        self.assertEqual(self.cache.data_identity(), identity)
        self.assertIsNotNone(self.cache.get_meta(DATA_GEN_KEY))
        self.assertIsNotNone(self.cache.get_meta(DATA_ID_KEY))


class KeepAndFindTests(Base):
    def test_an_identical_run_finds_the_result_and_any_change_does_not(self):
        first = self.run_once()
        self.assertIsNone(first.saved())
        self.assertTrue(first.keep({"notes": [], "value": 1.5}))
        self.assertEqual(self.run_once().saved()[0], {"notes": [], "value": 1.5})
        self.assertIsNone(self.run_once({**PARAMS, "config": {**PARAMS["config"], "topN": 10}}).saved())
        self.assertIsNone(self.run_once(method="fund").saved())
        self.cache.insert_missing_ohlcv(rows())  # new data
        self.assertIsNone(self.run_once().saved())

    def test_a_newly_closed_candle_and_other_code_are_misses(self):
        self.run_once().keep({"value": 1})
        self.clock.return_value = NOON + dt.timedelta(days=1)
        self.assertIsNone(self.run_once().saved())
        self.clock.return_value = NOON
        self.assertIsNotNone(self.run_once().saved())
        with patch.object(result_cache, "_code", "other code"):
            self.assertIsNone(self.run_once().saved())

    def test_an_hourly_system_is_new_every_hour(self):
        hourly = {"config": {"cadence": "1h"}}
        self.assertFalse(self.run_once(hourly).keep({"value": 1}))  # 12:00: the 11:00 candle closed just now
        self.clock.return_value = NOON + dt.timedelta(minutes=30)
        self.assertTrue(self.run_once(hourly).keep({"value": 1}))
        self.clock.return_value = NOON + dt.timedelta(minutes=50)
        self.assertIsNotNone(self.run_once(hourly).saved())
        self.clock.return_value = NOON + dt.timedelta(hours=1, minutes=20)
        self.assertIsNone(self.run_once(hourly).saved())

    def test_binary_results_keep_pandas_objects_exactly(self):
        curve = pd.Series([1.0, 1.1, 0.3333333333333333], index=pd.date_range("2024-01-01", periods=3))
        self.run_once(method="member").keep((curve, {"A": 1.0}), binary=True)
        found, _ = self.run_once(method="member").saved(binary=True)
        pd.testing.assert_series_equal(found[0], curve)

    def test_nothing_is_saved_off_or_on_a_read_only_or_unnamed_cache(self):
        with patch.dict(os.environ, {"ROTATION_LAB_RESULT_CACHE": "0"}):
            self.assertFalse(self.run_once().keep({"value": 1}))
        with patch.dict(os.environ, {"ROTATION_LAB_CACHE": ""}):
            self.assertFalse(self.run_once().keep({"value": 1}))
        with patch.object(self.cache, "read_only", True):
            self.assertFalse(self.run_once().keep({"value": 1}))
        self.assertFalse(any((self.path.parent / "results").glob("*.gz")))


class WhenNotToKeepTests(Base):
    def test_a_run_that_saw_a_failed_request(self):
        run = self.run_once()
        result_cache.trouble("a candle request failed")
        self.assertFalse(run.keep({"value": 1}))
        self.assertTrue(self.run_once().keep({"value": 1}))

    def test_a_run_during_which_another_process_wrote(self):
        run = self.run_once()
        self.cache.insert_missing_ohlcv(rows())  # its own top-up: fine
        other = Cache(self.path)
        other.insert_missing_ohlcv(rows("sym:B"))
        other._con.close()
        self.assertEqual(run.why_not(), "another process changed the data")
        own = self.run_once()
        self.cache.insert_missing_ohlcv(rows("sym:C"))
        self.assertTrue(own.keep({"value": 1}))
        self.assertIsNotNone(self.run_once().saved())

    def test_right_after_a_close_and_across_one(self):
        self.clock.return_value = NOON.replace(hour=0, minute=10)
        self.assertEqual(self.run_once().why_not(), "the newest candle closed only moments ago")
        self.clock.return_value = NOON.replace(hour=23, minute=59)
        run = self.run_once()
        self.clock.return_value = NOON + dt.timedelta(hours=12, minutes=30)
        self.assertEqual(run.why_not(), "a candle closed during the run")


class RpcTests(Base):
    def test_a_repeat_backtest_answers_from_the_saved_result_with_a_note(self):
        payload = {"notes": ["Only confirmed candle closes are included in this backtest."], "equity": [1.0, float("nan")],
                   "day": dt.date(2026, 12, 16)}
        seen = []
        with patch.object(rpc, "get_default_cache", return_value=self.cache), \
             patch.object(rpc, "_compute_backtest", return_value=payload) as compute:
            first = rpc._method_backtest(PARAMS, progress_callback=lambda *a: seen.append(a))
            again = rpc._method_backtest(PARAMS, progress_callback=lambda *a: seen.append(a))
            other = rpc._method_backtest({"config": {**PARAMS["config"], "topN": 6}}, progress_callback=lambda *a: None)
        self.assertIs(first, payload)
        self.assertEqual(compute.call_count, 2)
        self.assertIs(other, payload)
        # What the wire gets is the same, apart from the note.
        self.assertEqual(again["equity"], [1.0, None])
        self.assertEqual(again["day"], "2026-12-16")
        self.assertEqual(again["notes"][0], payload["notes"][0])
        self.assertIn("Saved result of an identical run", again["notes"][1])
        self.assertEqual(seen[-1], ("Saved result of an identical run", 1.0))

    def test_fund_members_are_found_across_processes(self):
        curve = pd.Series([1.0, 1.2], index=pd.date_range("2024-01-01", periods=2))
        holdings = pd.Series(["BTC", "USD"], index=curve.index)
        engine_runs = []

        class Engine:
            def __init__(self, **_):
                pass

            def run(self, cfg, progress=None):
                engine_runs.append(cfg)
                return type("R", (), {"equity_strategy": curve, "held_asset": holdings, "held_weights": None,
                                      "notes": []})()

        raw = {"cadence": "daily", "startDate": "2024-01-01", "endDate": "2026-12-17", "startAmount": 1000}
        with patch.object(rpc, "get_default_cache", return_value=self.cache), \
             patch.object(rpc, "BacktestEngine", Engine), patch.object(rpc, "RankingRegistry"), \
             patch.object(rpc, "OhlcvFetcher"), patch.object(rpc, "_build_config", return_value=rpc._build_config({})), \
             patch.object(rpc.funds, "daily_holdings", return_value=holdings):
            rpc._MEMBER_CURVES.clear()
            first = rpc._member_curve(raw, "A", lambda *a: None)
            rpc._MEMBER_CURVES.clear()  # a new process
            again = rpc._member_curve({**raw, "startAmount": 5}, "A", lambda *a: None)
        self.assertEqual(len(engine_runs), 1)
        pd.testing.assert_series_equal(again[0], first[0])


class PruneTests(Base):
    def test_old_files_and_all_but_the_newest_go(self):
        folder = self.path.parent / "results"
        folder.mkdir()
        now = time.time()
        for i in range(result_cache.KEEP + 5):
            path = folder / f"backtest-{i}.json.gz"
            path.write_bytes(b"x")
            os.utime(path, (now - i, now - i))
        stale = folder / "backtest-old.json.gz"
        stale.write_bytes(b"x")
        os.utime(stale, (now - 3 * 86400, now - 3 * 86400))
        result_cache.prune(folder, now)
        left = sorted(folder.glob("*.gz"))
        self.assertEqual(len(left), result_cache.KEEP)
        self.assertFalse(stale.exists())
        self.assertEqual(result_cache.clear(self.path), result_cache.KEEP)


if __name__ == "__main__":
    unittest.main()
