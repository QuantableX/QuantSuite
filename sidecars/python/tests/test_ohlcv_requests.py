"""The downloader does not ask the exchanges again for days none of them had (card 6ca6608d).

Measured 2026-11-17: a research run's preparation on complete data still made 300 + 662 requests, every run,
for about a dozen coins: holes no venue has (BCH around its 2018 fork, LUNA's 2022 collapse), a coin no venue
lists, a delisted coin's tail. Each such day is now noted when it was asked for and not delivered; a noted day
is not asked again for 30 days. Days younger than a week and loads with a failed request are never noted."""

import datetime as dt
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import pandas as pd

from rotation_lab.data.cache import Cache
from rotation_lab.data.ohlcv import CoinRef, OhlcvFetcher

DAY = 86_400_000
NOW = dt.datetime(2022, 3, 1, 12, tzinfo=dt.timezone.utc)


def venue(days, close=5.0, fail=False):
    """A stand-in exchange with candles on ``days`` only; ``fail``: every request raises."""
    rows = [[int(pd.Timestamp(d, tz="UTC").timestamp() * 1000), close, close, close, close, 1] for d in days]

    def fetch_ohlcv(pair, timeframe="1d", since=None, limit=1000):
        if fail:
            raise TimeoutError("venue did not answer")
        if since is None:
            return rows[-limit:]
        return [r for r in rows if r[0] >= since][:limit]

    exchange = Mock()
    exchange.fetch_ohlcv.side_effect = fetch_ohlcv
    return exchange


class AbsentDayTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.cache = Cache(Path(directory.name) / "cache.sqlite")
        self.addCleanup(lambda: self.cache._con.close())

    def fetcher(self, exchange):
        fetcher = OhlcvFetcher(self.cache, min_request_interval=0, ccxt_exchanges=("okx",))
        fetcher._ensure_exchange = Mock(return_value=exchange)
        fetcher._resolve_pairs = Mock(return_value=[("okx", "AAA/USDT")] if exchange is not None else [])
        fetcher._coingecko_id = Mock(return_value=None)
        fetcher._populate = Mock(wraps=fetcher._populate)
        return fetcher

    def get(self, fetcher, start, end, now=NOW):
        self.cache.ensure_confirmed_ohlcv("sym:AAA", "1d")
        with patch("rotation_lab.data.ohlcv.utc_now", return_value=now):
            frame = fetcher.get_series(CoinRef(None, "AAA"), start, end).frame
        return list(frame.index)

    def test_a_hole_no_exchange_has_is_asked_for_once(self):
        days = [d for d in pd.date_range("2021-01-01", "2021-12-31") if not dt.date(2021, 6, 10) <= d.date() <= dt.date(2021, 6, 14)]
        exchange = venue(days)
        fetcher = self.fetcher(exchange)
        first = self.get(fetcher, dt.date(2021, 1, 1), dt.date(2021, 12, 31))
        asked = exchange.fetch_ohlcv.call_count
        self.assertGreater(asked, 0)
        self.assertEqual(len(first), 365 - 5)
        # The next run: the five days are still missing, nobody is asked, the same candles come back.
        again = self.get(fetcher, dt.date(2021, 1, 1), dt.date(2021, 12, 31))
        self.assertEqual(again, first)
        self.assertEqual(exchange.fetch_ohlcv.call_count, asked)
        self.assertEqual(fetcher._populate.call_count, 1)
        # A new day after the noted span is asked for as before.
        self.get(fetcher, dt.date(2021, 1, 1), dt.date(2022, 1, 31))
        self.assertEqual(fetcher._populate.call_count, 2)

    def test_a_coin_no_exchange_lists_is_asked_again_after_30_days(self):
        fetcher = self.fetcher(None)
        self.assertEqual(self.get(fetcher, dt.date(2021, 1, 1), dt.date(2021, 12, 31)), [])
        self.get(fetcher, dt.date(2021, 1, 1), dt.date(2021, 12, 31))
        self.assertEqual(fetcher._populate.call_count, 1)
        self.get(fetcher, dt.date(2021, 1, 1), dt.date(2021, 12, 31), NOW + dt.timedelta(days=31))
        self.assertEqual(fetcher._populate.call_count, 2)

    def test_days_younger_than_a_week_are_asked_again_once_a_newer_day_closed(self):
        # The venue has nothing for the last three days up to yesterday (2022-02-28).
        exchange = venue(pd.date_range("2022-01-01", "2022-02-25"))
        fetcher = self.fetcher(exchange)
        self.get(fetcher, dt.date(2022, 1, 1), dt.date(2022, 2, 28))
        # Card 59e778a4 (2026-12-17): the same day nobody is asked again (before, every run walked the chain).
        self.get(fetcher, dt.date(2022, 1, 1), dt.date(2022, 2, 28), NOW + dt.timedelta(hours=11))
        self.assertEqual(fetcher._populate.call_count, 1)
        self.assertIsNone(self.cache.get_meta("ohlcv_absent_v1:sym:AAA"))
        # Once a newer day has closed (past the 15-minute grace), the young days are asked again.
        next_day = dt.datetime(2022, 3, 2, 0, 20, tzinfo=dt.timezone.utc)
        self.get(fetcher, dt.date(2022, 1, 1), dt.date(2022, 3, 1), next_day)
        self.assertEqual(fetcher._populate.call_count, 2)

    def test_a_day_closed_moments_ago_is_asked_on_every_run(self):
        # Ten minutes after midnight: yesterday's candle may still be on its way from the venue.
        exchange = venue(pd.date_range("2022-01-01", "2022-02-27"))
        fetcher = self.fetcher(exchange)
        moments = dt.datetime(2022, 3, 1, 0, 10, tzinfo=dt.timezone.utc)
        self.get(fetcher, dt.date(2022, 1, 1), dt.date(2022, 2, 28), moments)
        self.get(fetcher, dt.date(2022, 1, 1), dt.date(2022, 2, 28), moments)
        self.assertEqual(fetcher._populate.call_count, 2)

    def test_a_coin_no_exchange_lists_is_asked_once_a_day(self):
        fetcher = self.fetcher(None)
        self.assertEqual(self.get(fetcher, dt.date(2022, 1, 1), dt.date(2022, 2, 28)), [])
        self.get(fetcher, dt.date(2022, 1, 1), dt.date(2022, 2, 28), NOW + dt.timedelta(hours=5))
        self.assertEqual(fetcher._populate.call_count, 1)
        self.get(fetcher, dt.date(2022, 1, 1), dt.date(2022, 3, 1), NOW + dt.timedelta(days=1))
        self.assertEqual(fetcher._populate.call_count, 2)

    def test_nothing_is_noted_when_a_request_failed(self):
        exchange = venue(pd.date_range("2021-01-01", "2021-12-31"), fail=True)
        fetcher = self.fetcher(exchange)
        self.assertEqual(self.get(fetcher, dt.date(2021, 1, 1), dt.date(2021, 12, 31)), [])
        self.get(fetcher, dt.date(2021, 1, 1), dt.date(2021, 12, 31))
        self.assertEqual(fetcher._populate.call_count, 2)
        self.assertIsNone(self.cache.get_meta("ohlcv_absent_v1:sym:AAA"))

    def test_a_cache_that_cannot_be_written_keeps_no_note_and_still_answers(self):
        exchange = venue([d for d in pd.date_range("2021-01-01", "2021-12-31") if d.day != 15])
        fetcher = self.fetcher(exchange)
        with patch.object(self.cache, "set_meta", side_effect=OSError("read-only")):
            got = self.get(fetcher, dt.date(2021, 1, 1), dt.date(2021, 12, 31))
        self.assertEqual(len(got), 365 - 12)


class TopUpTests(unittest.TestCase):
    """Card 59e778a4 (2026-12-17): a new day asks the coin's own exchange for the new days only.

    Measured on the app's cache: one new day made every coin re-download its whole window, mostly from all five
    exchanges (1,872 requests, 9 of a backtest's 9.4 minutes)."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.cache = Cache(Path(directory.name) / "cache.sqlite")
        self.addCleanup(lambda: self.cache._con.close())

    def fetcher(self, exchanges):
        fetcher = OhlcvFetcher(self.cache, min_request_interval=0, ccxt_exchanges=tuple(exchanges))
        fetcher._ensure_exchange = Mock(side_effect=lambda name=None: exchanges[name])
        fetcher._resolve_pairs = Mock(return_value=[(name, "AAA/USDT") for name in exchanges])
        fetcher._coingecko_id = Mock(return_value=None)
        return fetcher

    def get(self, fetcher, start, end, now):
        self.cache.ensure_confirmed_ohlcv("sym:AAA", "1d")
        with patch("rotation_lab.data.ohlcv.utc_now", return_value=now):
            return fetcher.get_series(CoinRef(None, "AAA"), start, end).frame

    def test_a_new_day_is_one_request_to_the_coins_own_exchange_and_the_same_candles(self):
        # The coin lists on okx in 2021-03; the window starts earlier (a warm-up), so the old whole-window
        # fetch never spanned it and walked every exchange each new day.
        days = pd.date_range("2021-03-01", "2022-03-31")
        okx, kucoin = venue(days, close=5.0), venue(days, close=7.0)
        fetcher = self.fetcher({"okx": okx, "kucoin": kucoin})
        first = self.get(fetcher, dt.date(2021, 1, 1), dt.date(2022, 2, 27), NOW - dt.timedelta(days=1))
        self.assertEqual(first.index[-1], pd.Timestamp("2022-02-27"))
        okx.fetch_ohlcv.reset_mock()
        kucoin.fetch_ohlcv.reset_mock()
        frame = self.get(fetcher, dt.date(2021, 1, 1), dt.date(2022, 2, 28), NOW)
        self.assertEqual(okx.fetch_ohlcv.call_count, 1)
        self.assertEqual(okx.fetch_ohlcv.call_args.kwargs["since"], int(pd.Timestamp("2022-02-28", tz="UTC").timestamp() * 1000))
        kucoin.fetch_ohlcv.assert_not_called()
        self.assertEqual(frame.index[-1], pd.Timestamp("2022-02-28"))
        self.assertTrue((frame["source"] == "ccxt:okx:AAA/USDT").all())
        self.assertEqual(frame.loc[pd.Timestamp("2022-02-28"), "close"], 5.0)
        pd.testing.assert_frame_equal(frame.iloc[:-1], first)  # saved days unchanged
        # The next run the same day asks nobody.
        self.get(fetcher, dt.date(2021, 1, 1), dt.date(2022, 2, 28), NOW + dt.timedelta(hours=1))
        self.assertEqual(okx.fetch_ohlcv.call_count, 1)

    def test_days_before_the_coins_first_candle_do_not_turn_a_new_day_into_a_chain_walk(self):
        # BTC, ETH, XRP, BNB, DOGE, SOL on the app's cache: their days before the listing were never noted absent
        # (a request of every load failed somewhere), so each new day walked all five exchanges.
        days = pd.date_range("2021-03-01", "2022-03-31")
        okx, kucoin = venue(days, close=5.0), venue(days, close=7.0)
        fetcher = self.fetcher({"okx": okx, "kucoin": kucoin})
        self.get(fetcher, dt.date(2021, 1, 1), dt.date(2022, 2, 27), NOW - dt.timedelta(days=1))
        self.assertEqual(self.cache.get_meta("ohlcv_first_v2:sym:AAA"), "2021-03-01")
        with self.cache._conn() as con:
            con.execute("DELETE FROM meta WHERE key LIKE 'ohlcv_absent_v1:%'")
        self.assertIsNone(self.cache.get_meta("ohlcv_absent_v1:sym:AAA"))
        okx.fetch_ohlcv.reset_mock()
        kucoin.fetch_ohlcv.reset_mock()
        frame = self.get(fetcher, dt.date(2021, 1, 1), dt.date(2022, 2, 28), NOW)
        self.assertEqual(frame.index[-1], pd.Timestamp("2022-02-28"))
        self.assertEqual(okx.fetch_ohlcv.call_count, 1)
        kucoin.fetch_ohlcv.assert_not_called()
        # The days before the listing are noted now (the top-up had no failed request).
        self.assertIsNotNone(self.cache.get_meta("ohlcv_absent_v1:sym:AAA"))

    def test_when_the_own_exchange_stopped_the_chain_fills_the_new_days_as_before(self):
        okx = venue(pd.date_range("2021-03-01", "2022-02-27"), close=5.0)    # delisted on okx after 02-27
        kucoin = venue(pd.date_range("2021-03-01", "2022-03-31"), close=7.0)
        fetcher = self.fetcher({"okx": okx, "kucoin": kucoin})
        self.get(fetcher, dt.date(2021, 1, 1), dt.date(2022, 2, 27), NOW - dt.timedelta(days=1))
        frame = self.get(fetcher, dt.date(2021, 1, 1), dt.date(2022, 2, 28), NOW)
        self.assertEqual(frame.loc[pd.Timestamp("2022-02-28"), "source"], "ccxt:kucoin:AAA/USDT")
        self.assertEqual(frame.loc[pd.Timestamp("2022-02-27"), "source"], "ccxt:okx:AAA/USDT")  # saved days stay

    def test_a_hole_before_the_new_day_still_takes_the_whole_window(self):
        # A day the coin's exchange skipped three days before the new one: not a top-up.
        okx = venue([d for d in pd.date_range("2021-03-01", "2022-03-31") if d != pd.Timestamp("2022-02-25")])
        fetcher = self.fetcher({"okx": okx})
        fetcher._populate = Mock(wraps=fetcher._populate)
        self.get(fetcher, dt.date(2021, 1, 1), dt.date(2022, 2, 27), NOW - dt.timedelta(days=1))
        self.get(fetcher, dt.date(2021, 1, 1), dt.date(2022, 2, 28), NOW)
        self.assertIsNone(fetcher._populate.call_args_list[-1].kwargs.get("tail"))


def hourly_venue(first, last):
    """A stand-in exchange with 1h candles from ``first`` to ``last``."""
    rows = [[int(ts.timestamp() * 1000), 5.0, 5.0, 5.0, 5.0, 1] for ts in pd.date_range(first, last, freq="h", tz="UTC")]
    exchange = Mock()
    exchange.fetch_ohlcv.side_effect = lambda pair, timeframe="1h", since=None, limit=1000: \
        [r for r in rows if since is None or r[0] >= since][:limit]
    return exchange


def at(text):
    return pd.Timestamp(text, tz="UTC").to_pydatetime()


class IntradayTopUpTests(unittest.TestCase):
    """Card 59e778a4: the 1h/4h/12h rotation candles and Single Asset candles take the same top-up."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.cache = Cache(Path(directory.name) / "cache.sqlite")
        self.addCleanup(lambda: self.cache._con.close())

    def fetcher(self, exchanges):
        fetcher = OhlcvFetcher(self.cache, min_request_interval=0, ccxt_exchanges=tuple(exchanges))
        fetcher._ensure_exchange = Mock(side_effect=lambda name=None: exchanges[name])
        fetcher._resolve_pairs = Mock(return_value=[(name, "AAA/USDT") for name in exchanges])
        return fetcher

    def get(self, fetcher, now):
        with patch("rotation_lab.data.ohlcv.utc_now", return_value=at(now)):
            return fetcher.get_series(CoinRef(None, "AAA"), dt.date(2022, 2, 1), dt.date(2022, 2, 10), "1h").frame

    def test_new_hours_are_one_request_to_the_venue_of_the_newest_bar(self):
        okx, kucoin = hourly_venue("2022-01-01", "2022-03-31"), hourly_venue("2022-01-01", "2022-03-31")
        fetcher = self.fetcher({"okx": okx, "kucoin": kucoin})
        self.assertEqual(self.get(fetcher, "2022-02-10 12:30").index[-1], pd.Timestamp("2022-02-10 11:00"))
        okx.fetch_ohlcv.reset_mock()
        frame = self.get(fetcher, "2022-02-10 15:30")
        self.assertEqual(frame.index[-1], pd.Timestamp("2022-02-10 14:00"))
        self.assertEqual(len(frame), 9 * 24 + 15)
        self.assertEqual(okx.fetch_ohlcv.call_count, 1)
        self.assertEqual(okx.fetch_ohlcv.call_args.kwargs["since"], int(pd.Timestamp("2022-02-10", tz="UTC").timestamp() * 1000))
        kucoin.fetch_ohlcv.assert_not_called()
        self.get(fetcher, "2022-02-10 15:50")
        self.assertEqual(okx.fetch_ohlcv.call_count, 1)

    def test_a_delisted_coins_missing_hours_are_asked_once_per_closed_bar(self):
        okx, kucoin = hourly_venue("2022-01-01", "2022-02-08 23:00"), hourly_venue("2022-01-01", "2022-02-08 23:00")
        fetcher = self.fetcher({"okx": okx, "kucoin": kucoin})
        self.get(fetcher, "2022-02-10 12:30")
        asked = okx.fetch_ohlcv.call_count + kucoin.fetch_ohlcv.call_count
        self.get(fetcher, "2022-02-10 12:50")       # no newer bar has closed: nobody is asked
        self.assertEqual(okx.fetch_ohlcv.call_count + kucoin.fetch_ohlcv.call_count, asked)
        self.get(fetcher, "2022-02-10 13:05")       # 12:00 closed five minutes ago: asked again
        self.assertGreater(okx.fetch_ohlcv.call_count + kucoin.fetch_ohlcv.call_count, asked)

    def test_single_asset_asks_for_the_new_bars_only(self):
        venue_rows = [[int(ts.timestamp() * 1000), 100, 120, 90, 110, 10]
                      for ts in pd.date_range("2026-09-01", "2026-09-30", tz="UTC")]
        exchange = Mock(timeframes={"1d": "1d"})
        exchange.fetch_ohlcv.side_effect = lambda pair, timeframe, since, limit: [r for r in venue_rows if r[0] >= since][:limit]
        fetcher = OhlcvFetcher(self.cache, min_request_interval=0)
        fetcher._ensure_exchange = Mock(return_value=exchange)
        fetcher._markets = {"coinbase": {"BTC/USD": {"symbol": "BTC/USD", "spot": True, "active": True}}}
        with patch("rotation_lab.data.ohlcv.utc_now", return_value=at("2026-09-10 12:00")):
            fetcher.get_pair_series("coinbase", "BTC/USD", dt.date(2026, 9, 1), dt.date(2026, 9, 10))
        exchange.fetch_ohlcv.reset_mock()
        with patch("rotation_lab.data.ohlcv.utc_now", return_value=at("2026-09-12 12:00")):
            frame = fetcher.get_pair_series("coinbase", "BTC/USD", dt.date(2026, 9, 1), dt.date(2026, 9, 12)).frame
        self.assertEqual(list(frame.index), list(pd.date_range("2026-09-01", "2026-09-11")))
        self.assertEqual(exchange.fetch_ohlcv.call_count, 1)
        self.assertEqual(exchange.fetch_ohlcv.call_args.kwargs["since"], int(pd.Timestamp("2026-09-09", tz="UTC").timestamp() * 1000))


if __name__ == "__main__":
    unittest.main()
