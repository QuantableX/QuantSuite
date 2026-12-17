"""OHLCV fetcher with a CCXT exchange chain + CoinGecko fallback.

A coin in RotationLab is identified by its CoinGecko id (when known)
plus a symbol like ``BTC``. The fetcher resolves it to a trading pair
(e.g. ``BTC/USDT``) and pulls daily candles via CCXT, walking a chain of
exchanges — Binance first, then Bybit/OKX/Bitfinex/KuCoin/Gate — because
plenty of top-100 coins never list on Binance (LEO is a Bitfinex token,
HYPE trades on Bybit). Later exchanges are only contacted for coins the
earlier ones do not list.

If no exchange in the chain has the pair, we fall back to CoinGecko's
``/coins/{id}/market_chart`` and synthesise an "approx" OHLCV row from
the daily price points (high/low from the daily price array's min/max,
open from the previous close). That fallback is last-resort: the public
CoinGecko API only serves one year of history, so exchange candles are
strongly preferred for backtests.

Everything is cached by ``(coin_key, day)`` in SQLite.
"""

from __future__ import annotations

import datetime as dt
import json
import logging
import time
from dataclasses import dataclass

import pandas as pd
import requests

from .. import result_cache
from .cache import Cache, OhlcvBar, OhlcvRow, get_default_cache

log = logging.getLogger(__name__)

# Intraday timeframe → milliseconds per bar (used to advance the CCXT cursor).
_TF_MS: dict[str, int] = {
    "1d": 24 * 60 * 60 * 1000,
    "1h": 60 * 60 * 1000,
    "4h": 4 * 60 * 60 * 1000,
    "12h": 12 * 60 * 60 * 1000,
    # Fetched only as the path of 4h and 1h bars (smithery.ratio.PATH_OF); nothing trades or votes on it.
    "5m": 5 * 60 * 1000,
}

_CG_CHART_URL = "https://api.coingecko.com/api/v3/coins/{id}/market_chart"
_CG_MARKETS_URL = "https://api.coingecko.com/api/v3/coins/markets"
_CG_HEADERS = {
    "User-Agent": "RotationLab/0.1",
    "Accept": "application/json",
}

# How deep into the market-cap ranking to look when bridging a ticker to a
# CoinGecko id. 4 x 250 = top 1000, matching the largest top-N the UI allows,
# so no configurable universe can outrun the lookup. Pages are only fetched
# when a symbol is not already mapped in the local coin_map.
_CG_ID_PAGES = 4
_CG_ID_PER_PAGE = 250

# CoinGecko's public API caps market_chart history at one year; asking for
# more (including the old `days=max`) is rejected outright with HTTP 401
# error 10012, which is not a rate limit and never resolves by retrying.
_CG_MAX_FREE_DAYS = 365

# Meta key holding the earliest date any exchange has candles for a coin.
# v2 since 2026-11-08: v1 notes were often the first day of a venue's LATEST
# page (asked without `since`), not the listing (TON: 2026-01-09 instead of
# 2022), so every coin checks its history once more and v1 is ignored.
_HISTORY_FLOOR_KEY = "ohlcv_first_v2:{key}"
# Meta key of the days a coin's exchanges were asked for and did not have: holes (BCH around its 2018 fork,
# LUNA's 2022 collapse), a coin no venue lists, a delisted coin's tail. JSON [[first, last, asked_on], ...].
# Inside them nothing is asked again for _ABSENT_DAYS days, which every run did before (300 + 662 requests
# per research preparation on complete data, 2026-11-17). Days younger than _ABSENT_MIN_AGE days are never
# noted (a venue may still add them), and nothing is noted when a request of that load failed.
_ABSENT_KEY = "ohlcv_absent_v1:{key}"
_ABSENT_DAYS = 30
_ABSENT_MIN_AGE = 7
# Intraday (1h/4h/12h) counterparts. The earliest bar an exchange reported for a coin and timeframe when asked from
# before it (a coin listed mid-window has nothing earlier, ever), and the span the exchanges were last asked for
# without an error, JSON [first, last, asked_on]: holes inside it older than _ABSENT_MIN_AGE days (an outage, a
# maintenance hour) are not asked again for _ABSENT_DAYS days. Without them every 1h run fetched such coins whole.
_INTRADAY_FLOOR_KEY = "ohlcv_intraday_first_v1:{key}:{tf}"
_INTRADAY_ASKED_KEY = "ohlcv_intraday_asked_v1:{key}:{tf}"
_DAY_MS = 24 * 60 * 60 * 1000

# The finer candles behind the coin-vs-coin candle (smithery.ratio): the days one venue pair has already
# been asked for at one finer timeframe, "YYYY-MM-DD|YYYY-MM-DD". Inside them nothing is asked again: a
# candle a venue does not have stays missing. Only the newest days stay open until they are whole or this old.
_PATH_SPAN_KEY = "path_span:{tf}:{market}"
_PATH_SETTLE_DAYS = 3

# A coin's candles the exchanges were asked for and did not have although they had closed (a coin no venue
# lists, a delisted coin's newest days), JSON [first, last, closed]: bar opens (a day's midnight for daily
# candles), ``closed`` the newest candle that had been closed for _ASKED_GRACE when they were asked. Until a
# newer candle closes, nothing in [first, last] is asked again; a candle closed less than _ASKED_GRACE ago is
# always asked (a venue may still be publishing it). Before 2026-12-17 such young candles were asked on every
# run: a coin no venue lists (INNBCL) walked the whole exchange chain, 19 s of every LCES backtest.
_ASKED_KEY = "ohlcv_asked_v1:{key}:{tf}"
_ASKED_GRACE = dt.timedelta(minutes=15)


# USD-ish quote currencies, best first. Used as a preference ranking, not a
# filter on how a venue happens to spell its market ids.
_BINANCE_QUOTES = ("USDT", "USDC", "USD", "BUSD", "FDUSD", "TUSD", "DAI")
_QUOTE_RANK = {q: i for i, q in enumerate(_BINANCE_QUOTES)}

# Exchanges tried in order: Binance first, then the large venues for coins
# Binance does not list. Never Gate.io or MEXC (user, 2026-10-27): their thin
# early books produced gaps and prices that differ from the main venues, and
# indicators carried those quirks for years.
_EXCHANGE_CHAIN = ("binance", "bybit", "okx", "coinbase", "kucoin")

# Single Asset systems name their venue explicitly; these are the choices offered.
SINGLE_ASSET_EXCHANGES = ("coinbase", "kraken", "binance", "bybit", "okx", "bitget", "kucoin", "gate", "mexc",
                          "bitfinex", "htx")


@dataclass(frozen=True)
class CoinRef:
    cg_id: str | None
    symbol: str
    binance_symbol: str | None = None
    cache_key: str | None = None


@dataclass
class OhlcvSeries:
    coin_ref: CoinRef
    frame: pd.DataFrame  # indexed by date, columns: open, high, low, close, volume, source, approx

    @property
    def coin_key(self) -> str:
        return coin_key_for(self.coin_ref)


def coin_key_for(ref: CoinRef) -> str:
    if ref.cache_key:
        return ref.cache_key
    if ref.cg_id:
        return f"cg:{ref.cg_id}"
    return f"sym:{ref.symbol.upper()}"


def utc_now() -> dt.datetime:
    """One timezone-aware clock for candle confirmation."""
    return dt.datetime.now(dt.timezone.utc)


def market_of(source: str | None) -> tuple[str, str] | None:
    """The exchange and pair a saved candle came from (``ccxt:<exchange>:<pair>``), or None."""

    kind, _, rest = (source or "").partition(":")
    name, _, pair = rest.partition(":")
    return (name, pair) if kind == "ccxt" and name and pair else None


def market_key(name: str, pair: str) -> str:
    """The cache key of one venue pair's own candles (the key Single Asset systems use)."""

    return f"market:{name}:{pair}"


def saved_bars(cache: Cache, coin_key: str, start: dt.date, end: dt.date, timeframe: str = "1d") -> list[tuple[dt.datetime, str | None]]:
    """``(bar open, source)`` of a coin's saved bars of one timeframe in ``[start, end]``."""

    if timeframe == "1d":
        return [(dt.datetime.combine(row.day, dt.time.min), row.source) for row in cache.get_ohlcv_range(coin_key, start, end)]
    bars = cache.get_ohlcv_intraday_range(coin_key, timeframe, dt.datetime.combine(start, dt.time.min),
                                          dt.datetime.combine(end, dt.time.max))
    return [(bar.ts, bar.source) for bar in bars]


def paths_from_bars(cache: Cache, bars: list[tuple[dt.datetime, str | None]], timeframe: str = "1d") -> pd.DataFrame:
    """Per saved bar of a coin, the closes of the finer candles inside it (``path_01`` ..), from the cache alone.

    Which finer candles is ``smithery.ratio.PATH_OF``. They come from the venue
    and pair the bar's own candle came from, so the path ends at that candle's
    close. Bars without all of them, and bars whose candle did not come from
    an exchange, are left out."""

    from smithery.ratio import PATH_OF, path_names, paths_from_fine

    fine, steps = PATH_OF[timeframe]
    step = pd.Timedelta(milliseconds=_TF_MS[fine])
    reach = pd.Timedelta(milliseconds=_TF_MS[timeframe]) - step
    opens_by_market: dict[tuple[str, str], list[dt.datetime]] = {}
    for opened, source in bars:
        market = market_of(source)
        if market:
            opens_by_market.setdefault(market, []).append(opened)
    parts = []
    for (name, pair), opens in opens_by_market.items():
        closes = cache.get_intraday_closes(market_key(name, pair), fine, min(opens), (pd.Timestamp(max(opens)) + reach).to_pydatetime())
        if not closes:
            continue
        series = pd.Series([c for _, c in closes], index=pd.to_datetime([t for t, _ in closes]), dtype=float)
        block = paths_from_fine(pd.DatetimeIndex(pd.to_datetime(sorted(opens))), series, steps, step)
        parts.append(block.dropna(how="any"))
    if not parts:
        return pd.DataFrame(columns=path_names(steps), index=pd.DatetimeIndex([]), dtype=float)
    out = pd.concat(parts).sort_index()
    return out[~out.index.duplicated(keep="first")]


def confirmed_frame(frame: pd.DataFrame, timeframe: str, as_of: dt.datetime) -> pd.DataFrame:
    """Exclude a forming bar before any backtest signal or valuation.

    Frame timestamps are UTC bar opens (daily frames use date labels).
    The fetcher additionally checks raw exchange timestamps before daily
    normalization, so non-midnight daily candles cannot enter prematurely.
    """
    if frame.empty:
        return frame
    duration = pd.Timedelta(days=1) if timeframe == "1d" else pd.Timedelta(milliseconds=_TF_MS[timeframe])
    closes = pd.to_datetime(frame.index, utc=True) + duration
    return frame.loc[closes <= pd.Timestamp(as_of)]


class CoinGeckoIdResolver:
    """Bridges a ticker symbol to a real CoinGecko coin id.

    Rankings scraped from CoinMarketCap carry no CoinGecko id at all (see
    ``CmcSnapshotProvider``, which stores its own slug under a ``cmc:``
    prefix instead). Without this bridge ``CoinRef.cg_id`` is always None
    on the CMC path, the CoinGecko OHLCV fallback can never fire, and any
    coin that Binance does not list ends up with no data whatsoever.

    Resolution order: the local ``coin_map`` table first, then one pass
    over CoinGecko's market-cap-ordered listing (highest cap wins when
    several coins share a ticker), which is persisted back into
    ``coin_map`` so later runs answer from SQLite.
    """

    def __init__(
        self,
        cache: Cache,
        session: requests.Session,
        throttle: "callable[[], None] | None" = None,
        *,
        timeout: float = 20.0,
    ) -> None:
        self.cache = cache
        self._session = session
        self._throttle = throttle
        self._timeout = timeout
        # Per-process memo, including negative hits, so a run with many
        # unlisted coins does not re-query for each one.
        self._memo: dict[str, str | None] = {}
        self._listing_loaded = False
        self.failed = False  # the listing could not be read (rate limit, network)

    def resolve(self, symbol: str | None) -> str | None:
        if not symbol:
            return None
        sym = symbol.upper()
        if sym in self._memo:
            return self._memo[sym]

        found = self.cache.lookup_cg_id_by_symbol(sym)
        if found:
            self._memo[sym] = found
            return found

        if not self._listing_loaded:
            self._load_listing()
            found = self.cache.lookup_cg_id_by_symbol(sym)

        self._memo[sym] = found
        if not found:
            log.info("No CoinGecko id found for symbol %s", sym)
        return found

    def _load_listing(self) -> None:
        """Fetch the market-cap-ordered coin listing once per process."""

        self._listing_loaded = True
        seen: set[str] = set()
        for page in range(1, _CG_ID_PAGES + 1):
            if self._throttle:
                self._throttle()
            try:
                r = self._session.get(
                    _CG_MARKETS_URL,
                    params={
                        "vs_currency": "usd",
                        "order": "market_cap_desc",
                        "per_page": _CG_ID_PER_PAGE,
                        "page": page,
                    },
                    headers=_CG_HEADERS,
                    timeout=self._timeout,
                )
                if r.status_code == 429:
                    log.warning("CoinGecko rate-limited the id listing (page %s)", page)
                    self.failed = True
                    result_cache.trouble("CoinGecko id listing rate-limited")
                    return
                r.raise_for_status()
                entries = r.json() or []
            except Exception as exc:  # noqa: BLE001
                log.warning("CoinGecko id listing failed (page %s): %s", page, exc)
                self.failed = True
                result_cache.trouble("CoinGecko id listing failed")
                return
            if not entries:
                return
            page_rows: list[dict] = []
            for entry in entries:
                cg_id = entry.get("id")
                sym = (entry.get("symbol") or "").upper()
                if not cg_id or not sym or sym in seen:
                    continue
                # Ordered by market cap, so the first entry for a ticker is
                # the one a top-N ranking actually means.
                seen.add(sym)
                page_rows.append(
                    {"cg_id": cg_id, "symbol": sym, "name": entry.get("name") or None}
                )
            # One transaction per page instead of one per coin.
            self.cache.upsert_coin_map_many(page_rows)


class OhlcvFetcher:
    """Resolves OHLCV for arbitrary coin references."""

    def __init__(
        self,
        cache: Cache | None = None,
        *,
        min_request_interval: float = 1.2,
        ccxt_exchange: str = "binance",
        ccxt_exchanges: "tuple[str, ...] | None" = None,
    ) -> None:
        self.cache = cache or get_default_cache()
        self.min_request_interval = min_request_interval
        self._last_request_ts: float = 0.0
        # Primary exchange first, then the rest of the chain. Later exchanges
        # are only ever contacted for coins the earlier ones do not list.
        names = ccxt_exchanges or (ccxt_exchange,) + tuple(
            e for e in _EXCHANGE_CHAIN if e != ccxt_exchange
        )
        self._exchange_names: tuple[str, ...] = tuple(names)
        self._exchange_name = self._exchange_names[0]
        self._exchanges: dict[str, object] = {}
        self._markets: dict[str, dict] = {}
        # Requests that failed (network, rate limit, an exchange that did not load): a load with a failure
        # notes no absent days, so the next run asks again.
        self._fetch_errors = 0
        # Daily candles inside a requested window that a venue had but had not closed yet (a venue whose day
        # ends at 16:00 UTC): such a day is not noted as asked (_ASKED_KEY), it is asked again after its close.
        self._open_candles = 0
        self._markets_failed: set[str] = set()
        self._market_index_cache: dict[tuple[str, bool], dict[str, dict[str, str]]] = {}
        self._renames: dict[str, set[str]] | None = None
        self._session = requests.Session()
        self._id_resolver = CoinGeckoIdResolver(
            self.cache, self._session, self._throttle_cg
        )

    # ------------------------------------------------------------------ #

    @property
    def _fetch_errors(self) -> int:
        return getattr(self, "_errors", 0)

    @_fetch_errors.setter
    def _fetch_errors(self, value: int) -> None:
        # Every increment is a failed request: a run that saw one keeps no saved result (rotation_lab.result_cache).
        if value > getattr(self, "_errors", 0):
            result_cache.trouble("a candle request failed")
        self._errors = value

    def pair_markets(self, exchange: str) -> list[str]:
        """Public spot markets only; no account or execution permissions."""
        if exchange not in SINGLE_ASSET_EXCHANGES:
            raise ValueError(f"Unsupported exchange: {exchange}")
        ex = self._ensure_exchange(exchange)
        markets = self._markets.get(exchange, {})
        if ex is None or not markets:
            raise ValueError(f"Could not load {exchange} markets; retry the connection")
        return sorted({m.get("symbol", symbol) for symbol, m in markets.items()
                       if m.get("spot") and m.get("active") is not False
                       and "/" in m.get("symbol", symbol) and ":" not in m.get("symbol", symbol)})

    def get_pair_series(self, exchange: str, pair: str, start: dt.date, end: dt.date,
                        timeframe: str = "1d") -> OhlcvSeries:
        """Exact venue/pair candles, isolated from rotation's USD proxy cache."""
        if pair not in self.pair_markets(exchange):
            raise ValueError(f"{pair} is not an available spot pair on {exchange}")
        if timeframe not in ("1h", "4h", "1d"):
            raise ValueError("Single Asset supports 1h, 4h or 1d candles")
        ex = self._ensure_exchange(exchange)
        if getattr(ex, "timeframes", None) and timeframe not in ex.timeframes:
            raise ValueError(f"{exchange} does not provide {timeframe} candles")
        ref = CoinRef(None, pair, cache_key=f"market:{exchange}:{pair}")
        delta = pd.Timedelta(milliseconds=_TF_MS[timeframe])
        upper = min(pd.Timestamp(end + dt.timedelta(days=1)), pd.Timestamp(utc_now()).tz_localize(None))
        freq = "D" if timeframe == "1d" else timeframe
        last_open = upper.floor(freq) - delta
        first = dt.datetime.combine(start, dt.time.min)
        if last_open < first:
            return OhlcvSeries(ref, _bars_to_frame([]))
        cached = self.cache.get_ohlcv_intraday_range(ref.cache_key, timeframe, first, last_open.to_pydatetime())
        expected = set(pd.date_range(first, last_open, freq=freq))
        missing = expected - {pd.Timestamp(b.ts) for b in cached}
        if missing:
            bars = None
            newest = max(b.ts for b in cached) if cached else None
            if newest is not None and min(missing) > pd.Timestamp(newest):
                # Only bars after the newest saved one are missing: the venue is asked for just those. Before
                # 2026-12-17 every newly closed bar re-downloaded the whole window.
                tail = [b for b in self._fetch_ccxt_intraday_one(exchange, pair, ref, newest.date(), end, timeframe,
                                                                strict=True) if b.ts > newest]
                if missing <= {pd.Timestamp(b.ts) for b in tail}:
                    bars = tail
            if bars is None:
                bars = self._fetch_ccxt_intraday_one(exchange, pair, ref, start, end, timeframe, strict=True)
            # This path never substitutes a quote, exchange, or CoinGecko data.
            self.cache.upsert_ohlcv_intraday(bars)
            cached = self.cache.get_ohlcv_intraday_range(ref.cache_key, timeframe, first, last_open.to_pydatetime())
        return OhlcvSeries(ref, _bars_to_frame(cached))

    def get_series(
        self,
        ref: CoinRef,
        start: dt.date,
        end: dt.date,
        timeframe: str = "1d",
    ) -> OhlcvSeries:
        if timeframe != "1d":
            return self._get_series_intraday(ref, start, end, timeframe)
        # Today's daily candle cannot be confirmed yet. Do not make it a
        # permanent cache miss that re-fetches the entire history each run.
        end = min(end, utc_now().date() - dt.timedelta(days=1))
        if end < start:
            return OhlcvSeries(coin_ref=ref, frame=_rows_to_frame([]))
        key = coin_key_for(ref)
        self.cache.ensure_confirmed_ohlcv(key, timeframe)
        cached_rows = self.cache.get_ohlcv_range(key, start, end)
        settled_days = {r.day for r in cached_rows}

        expected_days = set(_business_days_between(start, end))
        missing = expected_days - settled_days
        if missing:
            missing -= self._absent_days(key)
        if missing and self._asked_lately(key, timeframe, _midnight(min(missing)), _midnight(max(missing))):
            missing = set()
        if missing and not self._skip_fetch(key, missing, settled_days, end):
            errors, open_candles = self._fetch_errors, self._open_candles
            # Only days after the newest saved one missing (a new day since the last run): a top-up. Days before
            # the coin's first candle on any exchange (``_skip_fetch``'s floor) never come, so they do not count:
            # BTC, ETH, XRP, BNB, DOGE and SOL kept such days un-noted and walked the chain on every new day.
            floor = self._history_floor(key)
            newer = {d for d in missing if floor is None or d >= floor}
            tail = newer if settled_days and newer and min(newer) > max(settled_days) else None
            self._populate(ref, start, end, tail=tail)
            cached_rows = self.cache.get_ohlcv_range(key, start, end)
            if self._fetch_errors == errors and not self._markets_failed and not self._id_resolver.failed:
                left = missing - {r.day for r in cached_rows}
                self._note_absent(key, left)
                if left and self._open_candles == open_candles:
                    self._note_asked(key, timeframe, _midnight(min(left)), _midnight(max(left)))

        df = _rows_to_frame(cached_rows)
        return OhlcvSeries(coin_ref=ref, frame=df)

    def get_path(self, ref: CoinRef, start: dt.date, end: dt.date, timeframe: str = "1d") -> pd.DataFrame:
        """The path of a coin's saved bars in ``[start, end]`` (``paths_from_bars``), fetching the finer
        candles it has not asked for yet.

        Call it after ``get_series`` for the same window and timeframe: the
        finer candles follow the saved bars, venue by venue. A venue that
        cannot be reached leaves its bars without a path for this run; they
        are asked again."""

        from smithery.ratio import PATH_OF

        if timeframe not in PATH_OF:
            raise ValueError(f"no path is defined for {timeframe} bars")
        if timeframe == "1d":
            end = min(end, utc_now().date() - dt.timedelta(days=1))
        if end < start:
            return paths_from_bars(self.cache, [], timeframe)
        bars = saved_bars(self.cache, coin_key_for(ref), start, end, timeframe)
        spans: dict[tuple[str, str], tuple[dt.date, dt.date]] = {}
        for opened, source in bars:
            market = market_of(source)
            if market:
                day = opened.date()
                lo, hi = spans.get(market, (day, day))
                spans[market] = (min(lo, day), max(hi, day))
        fine = PATH_OF[timeframe][0]
        for (name, pair), (first, last) in spans.items():
            try:
                self._ensure_fine(name, pair, fine, first, last)
            except Exception as exc:  # noqa: BLE001 - the run goes on with the stand-in candle and says so
                log.info("%s candles of %s on %s not fetched: %s", fine, pair, name, exc)
        return paths_from_bars(self.cache, bars, timeframe)

    def _ensure_fine(self, name: str, pair: str, fine: str, first: dt.date, last: dt.date) -> None:
        """Candles of one venue pair at the finer timeframe ``fine`` for the days ``[first, last]``, fetching
        only days not asked for yet."""

        meta_key = _PATH_SPAN_KEY.format(tf=fine, market=f"{name}:{pair}")
        have: tuple[dt.date, dt.date] | None = None
        raw = self.cache.get_meta(meta_key)
        if raw:
            try:
                lo, hi = (dt.date.fromisoformat(part) for part in raw.split("|"))
                have = (lo, hi)
            except ValueError:
                have = None
        day = dt.timedelta(days=1)
        todo = [(first, last)] if have is None else [
            window for window in ((first, have[0] - day), (have[1] + day, last)) if window[0] <= window[1]]
        if not todo:
            return
        key = market_key(name, pair)
        ref = CoinRef(None, pair, cache_key=key)
        for lo, hi in todo:
            bars = self._fetch_ccxt_intraday_one(name, pair, ref, lo, hi, fine, strict=True)
            # Several venues answer nothing when asked from before their first candle, and a coin's first
            # day rarely begins at midnight: ask again from the following days before giving up.
            later = lo
            while not bars and later < min(hi, lo + 3 * day):
                later += day
                bars = self._fetch_ccxt_intraday_one(name, pair, ref, later, hi, fine, strict=True)
            if not bars:
                # Some markets keep finer candles for a shorter time than daily ones and answer nothing
                # from before that time: fetch from the first day they answer from.
                first_day = self._first_answering_day(name, pair, ref, later, hi, fine)
                if first_day is not None:
                    bars = self._fetch_ccxt_intraday_one(name, pair, ref, first_day, hi, fine, strict=True)
            if bars:
                self.cache.upsert_ohlcv_intraday(bars)
        lo = first if have is None else min(first, have[0])
        hi = last if have is None else max(last, have[1])
        whole = _DAY_MS // _TF_MS[fine]

        def count(a: dt.date, b: dt.date) -> int:
            return self.cache.intraday_bar_count(key, fine, dt.datetime.combine(a, dt.time.min), dt.datetime.combine(b, dt.time.max))

        if have is None and not count(lo, hi):
            return  # the venue gave nothing at all: nothing is noted, so it is asked again
        # A new day's last candles can lag behind its bar: it stays open until it is whole or old.
        fresh = utc_now().date() - dt.timedelta(days=_PATH_SETTLE_DAYS)
        while hi >= max(lo, fresh) and count(hi, hi) < whole:
            hi -= day
        if hi >= lo:
            self.cache.set_meta(meta_key, f"{lo.isoformat()}|{hi.isoformat()}")

    def _first_answering_day(self, name: str, pair: str, ref: CoinRef, lo: dt.date, hi: dt.date, fine: str) -> dt.date | None:
        """The earliest day after ``lo`` from which the exchange answers with ``fine`` candles, or None when it
        has none up to ``hi``.

        ``lo`` is a day it answered nothing from. A market that keeps finer candles for a shorter time than
        daily ones answers nothing from before that time and everything from after it, so the first day is
        found by halving the window: about a dozen one-day requests for several years."""

        day = dt.timedelta(days=1)

        def answers(start: dt.date) -> bool:
            return bool(self._fetch_ccxt_intraday_one(name, pair, ref, start, min(start + day, hi), fine, strict=True))

        last = hi - day if hi - day > lo else hi
        if last <= lo or not answers(last):
            return None
        nothing, some = lo, last
        while (some - nothing).days > 1:
            middle = nothing + dt.timedelta(days=(some - nothing).days // 2)
            if answers(middle):
                some = middle
            else:
                nothing = middle
        return some

    def _absent_days(self, key: str) -> set[dt.date]:
        """Days the coin's exchanges did not have when asked in the last ``_ABSENT_DAYS`` days."""
        raw = self.cache.get_meta(_ABSENT_KEY.format(key=key))
        if not raw:
            return set()
        fresh = utc_now().date() - dt.timedelta(days=_ABSENT_DAYS)
        days: set[dt.date] = set()
        try:
            for first, last, asked in json.loads(raw):
                if dt.date.fromisoformat(asked) >= fresh:
                    days.update(_business_days_between(dt.date.fromisoformat(first), dt.date.fromisoformat(last)))
        except (TypeError, ValueError):
            return set()
        return days

    def _note_absent(self, key: str, days: set[dt.date]) -> None:
        """Note ``days`` (asked for, not delivered, no request failed) as absent today; younger days never."""
        today = utc_now().date()
        newest = today - dt.timedelta(days=_ABSENT_MIN_AGE)
        days = {d for d in days if d <= newest}
        if not days:
            return
        meta_key = _ABSENT_KEY.format(key=key)
        asked: dict[dt.date, dt.date] = {}
        fresh = today - dt.timedelta(days=_ABSENT_DAYS)
        try:
            for first, last, on in json.loads(self.cache.get_meta(meta_key) or "[]"):
                on = dt.date.fromisoformat(on)
                if on >= fresh:
                    for d in _business_days_between(dt.date.fromisoformat(first), dt.date.fromisoformat(last)):
                        asked[d] = on
        except (TypeError, ValueError):
            asked = {}
        asked.update({d: today for d in days})
        ranges: list[list[str]] = []
        for d in sorted(asked):
            if ranges and ranges[-1][2] == asked[d].isoformat() \
                    and dt.date.fromisoformat(ranges[-1][1]) + dt.timedelta(days=1) == d:
                ranges[-1][1] = d.isoformat()
            else:
                ranges.append([d.isoformat(), d.isoformat(), asked[d].isoformat()])
        try:
            self.cache.set_meta(meta_key, json.dumps(ranges))
        except Exception as exc:  # noqa: BLE001 - a read-only cache (a frozen research set) keeps no note
            log.info("Absent days of %s not noted: %s", key, exc)

    def _skip_fetch(
        self,
        key: str,
        missing: set[dt.date],
        cached_days: set[dt.date],
        end: dt.date,
    ) -> bool:
        """True when every absent day predates the coin's first ever candle.

        A coin that listed mid-window can never have candles for the days
        before it existed, so those days stay "missing" forever and would
        otherwise make every single run re-walk the whole exchange chain.

        The cut-off is not inferred from what happens to be cached — that
        would let a 180-day Live run convince a later 3-year backtest that
        no deeper history exists. It is only ever the earliest date an
        exchange actually reported for this coin (see `_note_history_floor`),
        and the cached series must also be current and hole-free: anything
        absent in the middle or at the end is a real gap and still fetches.
        """

        if not cached_days:
            return False
        if max(cached_days) < min(end, dt.date.today()) - dt.timedelta(days=2):
            return False
        floor = self._history_floor(key)
        if floor is None:
            return False
        return all(d < floor for d in missing)

    def _history_floor(self, key: str) -> dt.date | None:
        """The earliest day an exchange reported candles for the coin (``_note_history_floor``), if noted."""
        raw = self.cache.get_meta(_HISTORY_FLOOR_KEY.format(key=key))
        try:
            return dt.date.fromisoformat(raw) if raw else None
        except ValueError:
            return None

    def _graced_close(self, tf: str) -> dt.datetime:
        """Open (naive UTC) of the newest ``tf`` candle that has been closed for at least ``_ASKED_GRACE``."""
        moment = pd.Timestamp(utc_now().replace(tzinfo=None) - _ASKED_GRACE)
        return (moment.floor("D" if tf == "1d" else tf) - pd.Timedelta(milliseconds=_TF_MS[tf])).to_pydatetime()

    def _asked_lately(self, key: str, tf: str, first: dt.datetime, last: dt.datetime) -> bool:
        """Whether the candles ``first``..``last`` were asked for and not delivered since the newest candle
        that is past its grace closed (``_ASKED_KEY``)."""
        try:
            lo, hi, closed = json.loads(self.cache.get_meta(_ASKED_KEY.format(key=key, tf=tf)) or "null")
            return (dt.datetime.fromisoformat(closed) == self._graced_close(tf)
                    and dt.datetime.fromisoformat(lo) <= first and dt.datetime.fromisoformat(hi) >= last)
        except (TypeError, ValueError):
            return False

    def _note_asked(self, key: str, tf: str, first: dt.datetime, last: dt.datetime) -> None:
        """Note the candles ``first``..``last`` (asked for, not delivered, no request failed) as asked, up to the
        newest one past its grace: a candle that closed only moments ago is asked again."""
        closed = self._graced_close(tf)
        last = min(last, closed)
        if last < first:
            return
        try:
            self.cache.set_meta(_ASKED_KEY.format(key=key, tf=tf),
                                json.dumps([first.isoformat(), last.isoformat(), closed.isoformat()]))
        except Exception as exc:  # noqa: BLE001 - a read-only cache (a frozen research set) keeps no note
            log.info("Asked candles of %s not noted: %s", key, exc)

    def _note_history_floor(self, key: str, requested_start: dt.date, first_day: dt.date) -> None:
        """Record that an exchange has nothing before ``first_day``.

        Only called for exchange candles: CoinGecko's one-year window is an
        API restriction, not a fact about the coin, and must never be
        mistaken for a listing date.
        """

        if first_day <= requested_start:
            return
        meta_key = _HISTORY_FLOOR_KEY.format(key=key)
        prev = self.cache.get_meta(meta_key)
        if prev:
            try:
                if dt.date.fromisoformat(prev) <= first_day:
                    return
            except ValueError:
                pass
        self.cache.set_meta(meta_key, first_day.isoformat())

    # ------------------------------------------------------------------ #

    def _populate(
        self,
        ref: CoinRef,
        start: dt.date,
        end: dt.date,
        tail: set[dt.date] | None = None,
    ) -> None:
        # A coin keeps the exchange its saved candles came from: new days come
        # from that venue first, the chain only fills days it does not have,
        # and a saved day is never rewritten. Taking whichever venue spans the
        # window and replacing every day switched coins between exchanges
        # whenever a run asked for a longer warm-up.
        rows: list[OhlcvRow] = []
        pinned = self._pinned_pair(coin_key_for(ref))
        if pinned and tail:
            # ``tail``: the missing days, all after the newest saved one. That venue is asked for just those;
            # when it delivers every one, they are the candles the whole window below would have saved (its
            # days win over the chain's). Before 2026-12-17 one new day re-downloaded every coin's whole
            # window, mostly from every exchange in the chain: 1,872 requests, 9 of a backtest's 9.4 minutes.
            rows = self._fetch_ccxt_one(*pinned, ref, min(tail), end)
            if tail <= {r.day for r in rows}:
                self.cache.insert_missing_ohlcv(rows)
                return
            rows = []
        if pinned:
            rows = self._fetch_ccxt_one(*pinned, ref, start, end)
        if not self._spans(rows, start, end):
            # 1) try the CCXT exchange chain
            try:
                chain = self._fetch_ccxt(ref, start, end)
            except Exception as exc:  # noqa: BLE001
                log.info("CCXT fetch failed for %s: %s", ref.symbol, exc)
                self._fetch_errors += 1
                chain = []
            have = {r.day for r in rows}
            rows += [r for r in chain if r.day not in have]

        if rows:
            # The best exchange's earliest candle is a fact about the coin:
            # remember it so later runs stop hunting for history that no
            # exchange has.
            self._note_history_floor(
                coin_key_for(ref), start, min(r.day for r in rows)
            )

        if not rows:
            # 2) fallback: CoinGecko market chart (approx OHLC). The id is
            #    resolved from the ticker when the ranking provider did not
            #    supply one, which is always the case on the CMC path.
            cg_id = self._coingecko_id(ref)
            if cg_id:
                try:
                    rows = self._fetch_coingecko(ref, start, end, cg_id)
                except Exception as exc:  # noqa: BLE001
                    self._fetch_errors += 1
                    log.warning(
                        "CoinGecko OHLCV fallback failed for %s (%s): %s",
                        ref.symbol, cg_id, exc
                    )

        # Fetchers return confirmed candles only. A partial close must never
        # become an immutable historical row after the next clock boundary.
        if rows:
            self.cache.insert_missing_ohlcv(rows)

    def _pinned_pair(self, coin_key: str) -> tuple[str, str] | None:
        """The exchange and pair of the coin's newest saved candle, if it came from one."""
        source = self.cache.latest_ohlcv_source(coin_key) or ""
        kind, _, rest = source.partition(":")
        name, _, pair = rest.partition(":")
        return (name, pair) if kind == "ccxt" and name and pair else None

    @staticmethod
    def _spans(rows: list[OhlcvRow], start: dt.date, end: dt.date) -> bool:
        """Whether candles cover a window (three days of slack at either end, as the chain uses)."""
        if not rows:
            return False
        days = [r.day for r in rows]
        return (min(days) <= start + dt.timedelta(days=3)
                and max(days) >= min(end, dt.date.today()) - dt.timedelta(days=3))

    # --------------------------- intraday ------------------------------- #

    def _get_series_intraday(
        self,
        ref: CoinRef,
        start: dt.date,
        end: dt.date,
        tf: str,
    ) -> OhlcvSeries:
        """Resolve intraday (1h/4h/12h) candles via the CCXT chain only.

        CoinGecko's free tier can't serve reliable intraday OHLC, so coins
        that no exchange in the chain lists simply return an empty frame at
        intraday resolution (the engine notes the gap and skips them).
        """

        key = coin_key_for(ref)
        start_dt = dt.datetime.combine(start, dt.time.min)
        bar_ms = _TF_MS[tf]
        bar_delta = dt.timedelta(milliseconds=bar_ms)
        upper = min(dt.datetime.combine(end + dt.timedelta(days=1), dt.time.min),
                    utc_now().replace(tzinfo=None))
        end_dt = pd.Timestamp(upper).floor(tf).to_pydatetime() - bar_delta
        if end_dt < start_dt:
            return OhlcvSeries(coin_ref=ref, frame=_bars_to_frame([]))
        self.cache.ensure_confirmed_ohlcv(key, tf)
        lo, hi = self.cache.intraday_coverage(key, tf)
        # Fetch when the cache doesn't already span the requested window. A coin listed after the window's start
        # spans it from its first bar on, once an exchange has said so.
        floor = self._intraday_floor(key, tf)
        want_lo = max(start_dt, floor) if floor else start_dt
        needs_fetch = (
            lo is None
            or hi is None
            or lo > want_lo
            or hi < end_dt
        )
        # The newest saved bar when only the bars after it are missing (bars closed since the last run).
        tail_from: dt.datetime | None = None
        if not needs_fetch:
            # Spanning is not the same as covering: fetching Jan-Feb and
            # then May-Jun leaves coverage Jan-Jun with a hole in the
            # middle that MIN/MAX cannot see. Count the bars in the part
            # of the window the cache claims, and refetch if any are gone,
            # unless the exchanges were already asked for them lately
            # (their own holes); the recent days are always asked again.
            needs_fetch = self._holes_to_ask(key, tf, max(lo, start_dt), min(hi, end_dt), bar_ms)
        elif lo is not None and hi is not None and lo <= want_lo <= hi < end_dt \
                and not self._holes_to_ask(key, tf, max(lo, start_dt), hi, bar_ms):
            tail_from = hi
        # The newest bars (or all of a coin no venue lists) asked for since the newest bar past its grace closed.
        if needs_fetch and lo is None and self._asked_lately(key, tf, start_dt, end_dt):
            needs_fetch = False
        if needs_fetch and tail_from is not None and self._asked_lately(key, tf, tail_from + bar_delta, end_dt):
            needs_fetch = False
        if needs_fetch:
            errors = self._fetch_errors
            if tail_from is None or not self._top_up_intraday(ref, key, tf, tail_from, end, end_dt):
                try:
                    bars = self._fetch_ccxt_intraday(ref, start, end, tf)
                except Exception as exc:  # noqa: BLE001
                    log.warning("CCXT intraday fetch failed for %s (%s): %s", ref.symbol, tf, exc)
                    self._fetch_errors += 1
                    bars = []
                if bars:
                    self.cache.upsert_ohlcv_intraday(bars)
                if self._fetch_errors == errors and not self._markets_failed:
                    if bars:
                        self._note_intraday_floor(key, tf, start_dt, min(b.ts for b in bars))
                    self._note_intraday_asked(key, tf, start_dt, end_dt)
            if self._fetch_errors == errors and not self._markets_failed:
                lo, hi = self.cache.intraday_coverage(key, tf)
                if hi is None:
                    self._note_asked(key, tf, start_dt, end_dt)
                elif hi < end_dt:
                    self._note_asked(key, tf, max(hi + bar_delta, start_dt), end_dt)

        cached = self.cache.get_ohlcv_intraday_range(key, tf, start_dt, end_dt)
        return OhlcvSeries(coin_ref=ref, frame=_bars_to_frame(cached))

    def _holes_to_ask(self, key: str, tf: str, inner_lo: dt.datetime, inner_hi: dt.datetime, bar_ms: int) -> bool:
        """Whether bars are missing from ``inner_lo``..``inner_hi`` that the exchanges should be asked for: older
        holes they were already asked for lately are their own; the recent days are always asked again."""
        needs_fetch = self._missing_bars(key, tf, inner_lo, inner_hi, bar_ms)
        if needs_fetch:
            recent = (utc_now().replace(tzinfo=None) - dt.timedelta(days=_ABSENT_MIN_AGE)).replace(minute=0, second=0, microsecond=0)
            if recent > inner_lo and self._intraday_asked(key, tf, inner_lo, min(recent, inner_hi)):
                needs_fetch = recent <= inner_hi and self._missing_bars(key, tf, recent, inner_hi, bar_ms)
        return needs_fetch

    def _top_up_intraday(self, ref: CoinRef, key: str, tf: str, newest: dt.datetime, end: dt.date,
                         end_dt: dt.datetime) -> bool:
        """Save the bars after ``newest`` from the venue pair of the newest saved bar; True when it delivered every
        bar up to ``end_dt`` (otherwise nothing is saved and the whole window is fetched as before). A coin's
        newest bars thus come from the venue its history came from, as its daily candles do. Before 2026-12-17
        every newly closed bar re-downloaded the whole window from the exchange chain."""
        saved = self.cache.get_ohlcv_intraday_range(key, tf, newest, newest)
        market = market_of(saved[0].source) if saved else None
        if not market:
            return False
        bars = [b for b in self._fetch_ccxt_intraday_one(market[0], market[1], ref, newest.date(), end, tf)
                if newest < b.ts <= end_dt]
        bar = dt.timedelta(milliseconds=_TF_MS[tf])
        if len({b.ts for b in bars}) < (end_dt - newest) // bar:
            return False
        self.cache.upsert_ohlcv_intraday(bars)
        return True

    def _missing_bars(self, key: str, tf: str, lo: dt.datetime, hi: dt.datetime, bar_ms: int) -> bool:
        """Whether the cache lacks any bar from ``lo`` to ``hi``."""
        if hi < lo:
            return False
        expected = int((hi - lo).total_seconds() * 1000 // bar_ms) + 1
        return self.cache.intraday_bar_count(key, tf, lo, hi) < expected

    def _intraday_floor(self, key: str, tf: str) -> dt.datetime | None:
        raw = self.cache.get_meta(_INTRADAY_FLOOR_KEY.format(key=key, tf=tf))
        try:
            return dt.datetime.fromisoformat(raw) if raw else None
        except ValueError:
            return None

    def _note_intraday_floor(self, key: str, tf: str, asked_from: dt.datetime, first: dt.datetime) -> None:
        """An exchange asked from ``asked_from`` had nothing before ``first`` (exchange candles only)."""
        if first <= asked_from:
            return
        known = self._intraday_floor(key, tf)
        if known is None or first < known:
            self.cache.set_meta(_INTRADAY_FLOOR_KEY.format(key=key, tf=tf), first.isoformat())

    def _intraday_asked(self, key: str, tf: str, lo: dt.datetime, hi: dt.datetime) -> bool:
        """Whether ``lo``..``hi`` lies in a span the exchanges were asked for without an error lately."""
        try:
            first, last, on = json.loads(self.cache.get_meta(_INTRADAY_ASKED_KEY.format(key=key, tf=tf)) or "null")
            fresh = dt.date.fromisoformat(on) >= utc_now().date() - dt.timedelta(days=_ABSENT_DAYS)
            return fresh and dt.datetime.fromisoformat(first) <= lo and dt.datetime.fromisoformat(last) >= hi
        except (TypeError, ValueError):
            return False

    def _note_intraday_asked(self, key: str, tf: str, lo: dt.datetime, hi: dt.datetime) -> None:
        """Note ``lo``..``hi`` as asked today, joined with an overlapping fresh span (which keeps its older date)."""
        meta_key = _INTRADAY_ASKED_KEY.format(key=key, tf=tf)
        today = utc_now().date()
        on = today
        try:
            first, last, prev_on = json.loads(self.cache.get_meta(meta_key) or "null")
            first, last, prev_on = dt.datetime.fromisoformat(first), dt.datetime.fromisoformat(last), dt.date.fromisoformat(prev_on)
            if prev_on >= today - dt.timedelta(days=_ABSENT_DAYS) and first <= hi and last >= lo:
                lo, hi, on = min(lo, first), max(hi, last), prev_on
        except (TypeError, ValueError):
            pass
        self.cache.set_meta(meta_key, json.dumps([lo.isoformat(), hi.isoformat(), on.isoformat()]))

    def _fetch_ccxt_intraday(
        self,
        ref: CoinRef,
        start: dt.date,
        end: dt.date,
        tf: str,
    ) -> list[OhlcvBar]:
        # Same delisted-stub hazard as the daily path: prefer the candidate
        # whose candles actually reach the end of the window.
        target_end = min(end, dt.date.today())
        best: tuple[str, str, list[OhlcvBar]] | None = None
        best_last: dt.datetime | None = None

        for name, pair in self._resolve_pairs(ref):
            bars = self._fetch_ccxt_intraday_one(name, pair, ref, start, end, tf)
            if not bars:
                continue
            last_ts = max(b.ts for b in bars)
            if best_last is None or last_ts > best_last:
                best, best_last = (name, pair, bars), last_ts
            if last_ts.date() >= target_end - dt.timedelta(days=3):
                break

        if best is None:
            return []
        name, pair, bars = best
        if ref.cg_id and name == self._exchange_name:
            self.cache.upsert_coin_map(
                cg_id=ref.cg_id, symbol=ref.symbol, binance_symbol=pair
            )
        return bars

    def _fetch_ccxt_intraday_one(
        self,
        name: str,
        pair: str,
        ref: CoinRef,
        start: dt.date,
        end: dt.date,
        tf: str,
        *,
        strict: bool = False,
    ) -> list[OhlcvBar]:
        ex = self._ensure_exchange(name)
        if ex is None:
            return []

        since_ms = int(
            dt.datetime.combine(start, dt.time.min).replace(tzinfo=dt.timezone.utc).timestamp() * 1000
        )
        end_ms = int(
            dt.datetime.combine(end, dt.time.max).replace(tzinfo=dt.timezone.utc).timestamp() * 1000
        )
        bar_ms = _TF_MS.get(tf, 60 * 60 * 1000)
        confirmed_ms = int(utc_now().timestamp() * 1000)
        end_ms = min(end_ms, confirmed_ms - bar_ms)
        if since_ms > end_ms:
            return []

        coin_key = coin_key_for(ref)
        out: list[OhlcvBar] = []
        cursor = since_ms
        # Years of hourly bars fit in a few hundred pages even on venues
        # that cap responses at 300. Never silently truncate.
        page_limit = 5000
        for _ in range(page_limit):
            try:
                batch = ex.fetch_ohlcv(pair, timeframe=tf, since=cursor, limit=1000)
            except Exception as exc:  # noqa: BLE001
                log.info("CCXT fetch_ohlcv error %s @ %s: %s", pair, cursor, exc)
                # Counted: a history cut short by an error is never taken for the exchange's whole (no memo).
                self._fetch_errors += 1
                if strict:
                    raise RuntimeError(f"Could not fetch complete {tf} history for {pair} on {name}: {exc}") from exc
                break
            if not batch:
                break
            for ts_ms, o, h, l, c, v in batch:
                if ts_ms > end_ms:
                    break
                if ts_ms < since_ms or ts_ms + bar_ms > confirmed_ms:
                    continue
                ts = dt.datetime.utcfromtimestamp(ts_ms / 1000)
                out.append(
                    OhlcvBar(
                        coin_key=coin_key, tf=tf, ts=ts,
                        open=float(o) if o is not None else None,
                        high=float(h) if h is not None else None,
                        low=float(l) if l is not None else None,
                        close=float(c) if c is not None else None,
                        volume=float(v) if v is not None else None,
                        source=f"ccxt:{name}:{pair}",
                        approx=False,
                    )
                )
            last_ts = batch[-1][0]
            if last_ts >= end_ms or last_ts == cursor:
                break
            cursor = last_ts + bar_ms
        else:
            raise RuntimeError(f"{name} {pair} {tf}: page limit reached before the requested end; history is incomplete")
        return out

    # ----------------------------- CCXT --------------------------------- #

    def _ensure_exchange(self, name: str | None = None):
        """Lazily construct an exchange client and load its markets."""

        name = name or self._exchange_name
        if name not in self._exchanges:
            import ccxt

            try:
                cls = getattr(ccxt, name)
            except AttributeError:
                log.warning("Unknown CCXT exchange %r; skipping", name)
                self._exchanges[name] = None
                self._markets[name] = {}
                return None
            ex = cls({"enableRateLimit": True, "timeout": 20000})
            try:
                self._markets[name] = ex.load_markets()
            except Exception as exc:  # noqa: BLE001
                log.warning("CCXT load_markets failed for %s: %s", name, exc)
                self._markets[name] = {}
                self._markets_failed.add(name)
                result_cache.trouble(f"{name} markets did not load")
            self._exchanges[name] = ex
        return self._exchanges[name]

    def _market_index(self, name: str, active: bool = True) -> dict[str, dict[str, str]]:
        """``base -> {"spot": market, "swap": market}`` for one exchange.

        Built from CCXT's market metadata rather than by guessing market id
        strings: venues spell things differently (``XMR/USDT:USDT`` for a
        perpetual, odd quote assets, inactive leftovers), and matching on
        ``base``/``quote``/``spot`` is the part that stays true everywhere.
        ``active=False`` indexes only the markets the venue marks inactive.
        """

        cached = self._market_index_cache.get((name, active))
        if cached is not None:
            return cached

        self._ensure_exchange(name)
        markets = self._markets.get(name) or {}
        index: dict[str, dict[str, str]] = {}
        best_rank: dict[tuple[str, str], int] = {}
        for market in markets.values():
            if not isinstance(market, dict) or (market.get("active") is False) == active:
                continue
            base = (market.get("base") or "").upper()
            quote = (market.get("quote") or "").upper()
            symbol = market.get("symbol")
            if not base or not symbol or quote not in _QUOTE_RANK:
                continue
            kind = "spot" if market.get("spot") else "swap" if market.get("swap") else None
            if kind is None:
                continue
            rank = _QUOTE_RANK[quote]
            if best_rank.get((base, kind), 99) <= rank:
                continue
            best_rank[(base, kind)] = rank
            index.setdefault(base, {})[kind] = symbol

        self._market_index_cache[(name, active)] = index
        return index

    def _pair_on(self, name: str, ref: CoinRef, kind: str, ticker: str | None = None,
                 active: bool = True) -> str | None:
        """The best ``kind`` ("spot"/"swap") market of ``ticker`` (the coin's own by default) on one exchange."""

        ticker = (ticker or ref.symbol).upper()
        if kind == "spot" and active and name == self._exchange_name and ref.binance_symbol \
                and ticker == ref.symbol.upper():
            return ref.binance_symbol
        return self._market_index(name, active).get(ticker, {}).get(kind)

    def _renamed(self, symbol: str) -> set[str]:
        """The coin's other tickers (renames found in the saved rankings), read once per fetcher."""

        if self._renames is None:
            try:
                renames = self.cache.ticker_renames()
            except Exception as exc:  # noqa: BLE001 — a stand-in cache or an old file: no renames
                log.info("No ticker renames: %s", exc)
                renames = {}
            self._renames = renames if isinstance(renames, dict) else {}
        return set(self._renames.get(symbol.upper(), ()))

    def _resolve_pairs(self, ref: CoinRef):
        """Yield ``(exchange, pair)`` candidates in priority order.

        Spot markets across the whole chain come first; perpetual swaps are
        only offered once no venue has spot at all (newer tokens often list
        a perp before a spot book, and a perp's daily closes track spot far
        more closely than a synthesised CoinGecko approximation does).

        Within each kind the coin's own ticker comes first, then the tickers
        it was renamed from or to (exchanges list TON only as GRAM since
        2026, with its whole history). Markets a venue marks inactive come
        last of all: they are history only (Binance TON/USDT ended at the
        rename), and the caller prefers whatever reaches further forward.

        A generator on purpose: each exchange's ``load_markets`` only runs
        when the consumer actually asks for the next candidate, so the
        common case (a coin listed on Binance) still costs exactly one
        market load and never touches the rest of the chain.
        """

        def tickers():
            yield ref.symbol.upper()
            yield from sorted(self._renamed(ref.symbol))

        seen: set[tuple[str, str]] = set()
        for active in (True, False):
            for kind in ("spot", "swap"):
                for ticker in tickers():
                    for name in self._exchange_names:
                        pair = self._pair_on(name, ref, kind, ticker, active)
                        if pair and (name, pair) not in seen:
                            seen.add((name, pair))
                            yield name, pair

    def _fetch_ccxt(
        self,
        ref: CoinRef,
        start: dt.date,
        end: dt.date,
    ) -> list[OhlcvRow]:
        """Daily candles from whichever exchange in the chain covers best.

        Not simply "the first one that returns anything": exchanges keep
        delisted pairs in ``load_markets`` (Binance still lists XMR/USDT
        years after pulling it), so the first hit can be a stale stub that
        ends mid-window. Candidates are ranked by how far their history
        reaches, and the walk stops as soon as one spans the whole window.
        """

        target_end = min(end, dt.date.today())
        best: tuple[str, str, list[OhlcvRow]] | None = None
        best_score: tuple | None = None
        fetched: list[tuple[tuple, bool, list[OhlcvRow]]] = []

        for name, pair in self._resolve_pairs(ref):
            rows = self._fetch_ccxt_one(name, pair, ref, start, end)
            if not rows:
                continue
            days = [r.day for r in rows]
            first_day, last_day = min(days), max(days)
            # Reaching further forward wins; then spot over a perpetual (a
            # perp listed before the spot book is no price to buy the coin
            # at); then starting earlier; then sheer bar count as a tie-break.
            spot = ":" not in pair
            score = (last_day, spot, -first_day.toordinal(), len(rows))
            fetched.append((score, spot, rows))
            if best_score is None or score > best_score:
                best, best_score = (name, pair, rows), score
            spans_window = (
                first_day <= start + dt.timedelta(days=3)
                and last_day >= target_end - dt.timedelta(days=3)
            )
            if spans_window:
                break

        if best is None:
            return []
        name, pair, rows = best
        if name != self._exchange_name:
            log.info(
                "%s: %s bars from %s (%s), not on %s",
                ref.symbol, len(rows), name, pair, self._exchange_name,
            )
        # Only the primary exchange's pair belongs in the coin_map column,
        # which is Binance-specific by schema.
        if ref.cg_id and name == self._exchange_name:
            self.cache.upsert_coin_map(
                cg_id=ref.cg_id, symbol=ref.symbol, binance_symbol=pair
            )
        # Days before the chosen venue's first candle come from the other
        # venues already fetched, best first: a coin that moved venue keeps
        # its older history (XMR: KuCoin from 2020-02, Binance before). Spot
        # only from spot: a perpetual trading before the spot listing (FIL
        # in 2020) is not a price anyone could buy the coin at.
        first, spot = min(r.day for r in rows), ":" not in pair
        older: dict[dt.date, OhlcvRow] = {}
        for _score, other_spot, other in sorted(fetched, key=lambda item: item[0], reverse=True):
            if other_spot != spot:
                continue
            for r in other:
                if r.day < first and r.day not in older:
                    older[r.day] = r
        return sorted(older.values(), key=lambda r: r.day) + rows

    def _fetch_ccxt_one(
        self,
        name: str,
        pair: str,
        ref: CoinRef,
        start: dt.date,
        end: dt.date,
    ) -> list[OhlcvRow]:
        ex = self._ensure_exchange(name)
        if ex is None:
            return []

        since_ms = int(
            dt.datetime.combine(start, dt.time.min).replace(tzinfo=dt.timezone.utc).timestamp() * 1000
        )
        end_ms = int(
            dt.datetime.combine(end, dt.time.max).replace(tzinfo=dt.timezone.utc).timestamp() * 1000
        )

        coin_key = coin_key_for(ref)
        out: list[OhlcvRow] = []
        confirmed_ms = int(utc_now().timestamp() * 1000)
        cursor, batch = self._first_page(ex, name, pair, since_ms)
        # Paginate (exchanges return up to ~1000 candles per call).
        for _ in range(50):
            if not batch:
                break
            for ts_ms, o, h, l, c, v in batch:
                if ts_ms > end_ms or ts_ms < since_ms:
                    continue
                # Check the actual exchange bar open BEFORE reducing it to
                # a date: some daily venues start at 16:00 UTC, not 00:00.
                if ts_ms + 24 * 60 * 60 * 1000 > confirmed_ms:
                    self._open_candles += 1
                    continue
                day = dt.datetime.utcfromtimestamp(ts_ms / 1000).date()
                out.append(
                    OhlcvRow(
                        coin_key=coin_key, day=day,
                        open=float(o) if o is not None else None,
                        high=float(h) if h is not None else None,
                        low=float(l) if l is not None else None,
                        close=float(c) if c is not None else None,
                        volume=float(v) if v is not None else None,
                        source=f"ccxt:{name}:{pair}",
                        approx=False,
                    )
                )
            last_ts = batch[-1][0]
            if last_ts >= end_ms or last_ts == cursor:
                break
            cursor = last_ts + _DAY_MS
            try:
                batch = ex.fetch_ohlcv(pair, timeframe="1d", since=cursor, limit=1000)
            except Exception as exc:  # noqa: BLE001
                log.info("CCXT fetch_ohlcv error %s@%s %s: %s", pair, name, cursor, exc)
                self._fetch_errors += 1
                break
        return out

    def _first_page(self, ex, name: str, pair: str, since_ms: int) -> tuple[int, list]:
        """``(since, page)``: the venue's first page of daily candles at or after ``since_ms``; ``(since_ms, [])`` if none.

        Binance clamps ``since`` to the listing, but several venues answer
        nothing for days before it, and asked without ``since`` they return
        their LATEST page (Coinbase 300 candles, OKX 100), whose first day is
        not the listing. Taking that page once made TON look listed on
        2026-01-09 and hid its history for good. So the earliest ``since``
        that answers is found by bisection between the request and the latest
        page: about a dozen calls, once per coin. A failed call gives up on
        this venue rather than keep a page that may not be the first.
        """

        def fetch(since=None):
            try:
                kwargs = {} if since is None else {"since": since}
                return ex.fetch_ohlcv(pair, timeframe="1d", limit=1000, **kwargs)
            except Exception as exc:  # noqa: BLE001
                log.info("CCXT fetch_ohlcv error %s@%s %s: %s", pair, name, since, exc)
                self._fetch_errors += 1
                return None

        batch = fetch(since_ms)
        if batch:
            return since_ms, batch
        latest = fetch() if batch is not None else None
        if not latest or latest[0][0] <= since_ms:
            return since_ms, []
        lo, hi, found = since_ms, int(latest[0][0]), latest
        while hi - lo > _DAY_MS:
            mid = lo + max(_DAY_MS, (hi - lo) // 2 // _DAY_MS * _DAY_MS)
            page = fetch(mid)
            if page is None:
                return since_ms, []
            if page:
                hi, found = mid, page
            else:
                lo = mid
        return hi, found

    # ----------------------------- CoinGecko ---------------------------- #

    def _throttle_cg(self) -> None:
        gap = time.monotonic() - self._last_request_ts
        if gap < self.min_request_interval:
            time.sleep(self.min_request_interval - gap)
        self._last_request_ts = time.monotonic()

    def _coingecko_id(self, ref: CoinRef) -> str | None:
        """The CoinGecko id to fetch this ref with, resolving by ticker.

        ``cmc:``-prefixed values are CoinMarketCap slugs, not CoinGecko
        ids, so they are treated as absent.
        """

        if ref.cg_id and not ref.cg_id.startswith("cmc:"):
            return ref.cg_id
        return self._id_resolver.resolve(ref.symbol)

    def _fetch_coingecko(
        self,
        ref: CoinRef,
        start: dt.date,
        end: dt.date,
        cg_id: str | None = None,
    ) -> list[OhlcvRow]:
        # Rows stay keyed by `coin_key_for(ref)` even when the id was
        # resolved here, so the cache lookup in get_series still matches.
        cg_id = cg_id or ref.cg_id
        assert cg_id
        self._throttle_cg()
        # `interval=daily` is paid-tier since 2024 -> drop it; the endpoint
        # returns daily granularity on its own for ranges > 90 days. The
        # window counts back from *today* (not `end`), and one year is all
        # the public API will serve — beyond that the coin simply starts
        # later than the requested window.
        span_days = max((dt.date.today() - start).days + 2, 1)
        days = min(span_days, _CG_MAX_FREE_DAYS)
        if span_days > _CG_MAX_FREE_DAYS:
            log.info(
                "CoinGecko history for %s truncated to %s days (public API limit)",
                ref.symbol, _CG_MAX_FREE_DAYS,
            )
        params = {"vs_currency": "usd", "days": str(days)}
        url = _CG_CHART_URL.format(id=cg_id)

        # A 429 used to drop the coin outright, which is indistinguishable
        # from "this coin has no data" downstream. Back off and retry once.
        r = None
        for attempt in range(2):
            r = self._session.get(
                url, params=params, headers=_CG_HEADERS, timeout=20,
            )
            if r.status_code != 429:
                break
            wait = float(r.headers.get("Retry-After") or 8)
            if attempt == 0:
                log.info(
                    "CoinGecko rate-limited %s; retrying in %.0fs", ref.symbol, wait
                )
                time.sleep(wait)
            else:
                log.warning(
                    "CoinGecko still rate-limited for %s; giving up this run",
                    ref.symbol,
                )
                self._fetch_errors += 1
                time.sleep(wait)
                return []
        assert r is not None
        r.raise_for_status()
        data = r.json()
        prices = data.get("prices") or []
        volumes = data.get("total_volumes") or []
        vol_lookup: dict[dt.date, float] = {}
        for ts_ms, vol in volumes:
            day = dt.datetime.utcfromtimestamp(ts_ms / 1000).date()
            try:
                vol_lookup[day] = float(vol)
            except (TypeError, ValueError):
                continue

        # Group prices by day (daily endpoint should already be daily,
        # but be defensive).
        per_day: dict[dt.date, list[float]] = {}
        for ts_ms, price in prices:
            day = dt.datetime.utcfromtimestamp(ts_ms / 1000).date()
            try:
                per_day.setdefault(day, []).append(float(price))
            except (TypeError, ValueError):
                continue

        coin_key = coin_key_for(ref)
        rows: list[OhlcvRow] = []
        prev_close: float | None = None
        today = utc_now().date()
        for day in sorted(per_day):
            if day >= today:
                continue
            if day < start or day > end:
                # still emit close to satisfy "open = prev close" continuity
                last = per_day[day][-1]
                prev_close = last
                continue
            samples = per_day[day]
            close = samples[-1]
            high = max(samples)
            low = min(samples)
            open_ = prev_close if prev_close is not None else samples[0]
            rows.append(
                OhlcvRow(
                    coin_key=coin_key, day=day,
                    open=open_, high=high, low=low, close=close,
                    volume=vol_lookup.get(day),
                    source="coingecko", approx=True,
                )
            )
            prev_close = close
        return rows


# ------------------------------ helpers --------------------------------- #


def _midnight(day: dt.date) -> dt.datetime:
    """The open of a daily candle (naive UTC)."""

    return dt.datetime.combine(day, dt.time.min)


def _business_days_between(start: dt.date, end: dt.date) -> list[dt.date]:
    """Daily crypto markets, so just all calendar days inclusive."""

    if end < start:
        return []
    out = []
    d = start
    while d <= end:
        out.append(d)
        d += dt.timedelta(days=1)
    return out


def _rows_to_frame(rows: list[OhlcvRow]) -> pd.DataFrame:
    if not rows:
        return pd.DataFrame(columns=["open", "high", "low", "close", "volume", "source", "approx"])
    df = pd.DataFrame(
        [
            {
                "day": r.day, "open": r.open, "high": r.high, "low": r.low,
                "close": r.close, "volume": r.volume, "source": r.source,
                "approx": r.approx,
            }
            for r in rows
        ]
    )
    df["day"] = pd.to_datetime(df["day"])
    df = df.sort_values("day").set_index("day")
    return df


def _bars_to_frame(bars: list[OhlcvBar]) -> pd.DataFrame:
    if not bars:
        return pd.DataFrame(columns=["open", "high", "low", "close", "volume", "source", "approx"])
    df = pd.DataFrame(
        [
            {
                "ts": b.ts, "open": b.open, "high": b.high, "low": b.low,
                "close": b.close, "volume": b.volume, "source": b.source,
                "approx": b.approx,
            }
            for b in bars
        ]
    )
    df["ts"] = pd.to_datetime(df["ts"])
    df = df.sort_values("ts").set_index("ts")
    return df
