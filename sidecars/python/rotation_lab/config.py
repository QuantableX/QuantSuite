"""Run configuration dataclasses for RotationLab.

Mirrors the Pine indicator's inputs so that backtest results stay
comparable with the TradingView version, while adding the new
dynamic-universe knobs (top-N size, refresh cadence, data source).
"""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import date, timedelta
from enum import Enum
from pathlib import Path
from typing import Any, Literal
import re


class Cadence(str, Enum):
    """Bar resolution / rotation cadence.

    The intraday members (``1h`` / ``4h`` / ``12h``) drive both the candle
    resolution *and* the rotation step. The daily / weekly / monthly members
    keep the original behaviour: bars are daily candles and only the
    universe-refresh frequency changes. There is no minute cadence
    (user, 2026-09-23).
    """

    HOUR_1 = "1h"
    HOUR_4 = "4h"
    HOUR_12 = "12h"
    DAILY = "daily"
    WEEKLY = "weekly"
    MONTHLY = "monthly"

    @classmethod
    def _missing_(cls, value):
        raise ValueError(
            f"unsupported cadence {value!r} — use 1h, 4h, 12h, daily, weekly or monthly")

    @property
    def is_intraday(self) -> bool:
        return self in (Cadence.HOUR_1, Cadence.HOUR_4, Cadence.HOUR_12)

    @property
    def pandas_freq(self) -> str:
        return {
            "1h": "1h",
            "4h": "4h",
            "12h": "12h",
            "daily": "D",
            "weekly": "W-MON",
            "monthly": "MS",
        }[self.value]

    @property
    def ccxt_timeframe(self) -> str:
        """Candle resolution to fetch from the OHLCV provider.

        Intraday cadences fetch true intraday candles; daily / weekly /
        monthly keep rotating on **daily** candles (only their
        universe-refresh frequency differs), so they all map to ``1d``.
        """

        return {"1h": "1h", "4h": "4h", "12h": "12h"}.get(self.value, "1d")

    @property
    def bars_per_year(self) -> float:
        """Calendar bars per year, used to annualise Sharpe / Sortino.

        Daily / weekly / monthly run on daily bars and keep the original
        255 trading-day convention; intraday uses calendar bar counts.
        """

        return {
            "1h": 365.0 * 24.0,
            "4h": 365.0 * 6.0,
            "12h": 365.0 * 2.0,
        }.get(self.value, 255.0)


class RankingSource(str, Enum):
    CMC = "cmc"
    LOCAL = "local"
    AUTO = "auto"


class RankingResolution(str, Enum):
    """Which CoinMarketCap snapshot answers a date.

    ``weekly`` is the original behaviour: the Sunday on or before the date.
    ``daily`` takes the previous calendar day, the newest ranking that is
    complete before the date's own bar starts (today's never is). A config
    saved without the field is weekly, so stored systems keep their numbers.
    """

    WEEKLY = "weekly"
    DAILY = "daily"


SourceKind = Literal["open", "high", "low", "close", "hl2", "hlc3", "ohlc4"]


@dataclass(frozen=True)
class EmaCrossConfig:
    """Parameters for the 12/21 EMA band cross (QuantFolio's f_ema_cross).

    Signal is ``1`` when ``EMA(src, fast) >= EMA(src, slow)``, else ``0``.
    Defaults to the canonical 12 / 21 band.
    """

    src: SourceKind = "close"
    fast_length: int = 12
    slow_length: int = 21


TrendKind = Literal[
    "aroon",
    "dmi",
    "vortex",
    "tsi",
    "hull",
    "alma",
    "frama",
    "vidya",
    "regression",
    "median_mad",
    "bollinger_trend",
    "keltner_risk",
    "ichimoku",
    "rsi_trend",
    "stochastic_trend",
    "chandelier",
    "roc_trend",
    "efficiency_breakout",
    "bq_adaptive_envelope",
    "lyro_rmd",

    "supertrend", "donchian", "kama_band", "ema_atr", "dual_momentum",
    "defensive_trend", "bq_volatility_gate", "lyro_ha",
    "ema_cross", "kalman", "hmm", "wavelet", "hilbert", "vratio", "council",
    "sprt", "page", "bocpd", "fractal", "slopes", "extremes", "ordinal",
    # the forge round of 2026-09-07
    "imm", "ensemble", "mk", "bvc", "dc", "rkalman", "runs", "council2",
    # the forge round of 2026-09-08
    "dcl", "bretrace", "consensus", "rankbreak",
    # the third forge round of 2026-09-08
    "scale", "swing", "consensus2",
    "ensemble_original", "ensemble_wf", "council2_original", "scale_original", "robust",
    # the average of the ``IndicatorConfig.aggregate`` members' signals
    "aggregate",
]


@dataclass(frozen=True)
class IndicatorConfig:
    """Trend-signal bundle: the classic EMA cross, a Smithery indicator, or
    the aggregate of several.

    ``trend`` selects the pairwise signal engine. ``ema_cross`` is the
    original 12/21 band cross; the other kinds run the corresponding
    Smithery indicator (the suite's ``smithery`` package) at its
    defaults on the same A/B ratio series. Read current and historical
    evidence per timeframe from ``smithery.registry``. A USD gauntlet score
    does not certify performance on ratios or in a historical portfolio.

    ``aggregate`` runs every member on the same series and averages their
    ±1 signals (members still warming up do not vote): the pair is bullish
    while the average is above 0, bearish below 0, and holds its verdict at
    exactly 0. ``ema_cross`` may be a member and uses ``ema_cross``.

    ``params`` overrides Smithery parameters per indicator key —
    ``{key: {param: value}}`` — wherever that key runs in this config: the
    trend itself, aggregate members and compared runs. Keys without an
    entry run their registry version's parameters (the defaults of
    ``dcl_opt`` are the general version's).
    """

    trend: TrendKind = "ema_cross"
    ema_cross: EmaCrossConfig = field(default_factory=EmaCrossConfig)
    aggregate: tuple[TrendKind, ...] = ()
    params: dict[str, dict[str, Any]] = field(default_factory=dict)


@dataclass(frozen=True)
class TotalBreakoutConfig:
    """TOTAL-only breakout regime. Research option, not a drawdown guarantee."""

    trend: Literal['total_breakout'] = 'total_breakout'
    trend_length: int = 100
    entry_length: int = 5
    exit_length: int = 5

    def __post_init__(self):
        for name, minimum in [('trend_length',2),('entry_length',2),('exit_length',2)]:
            value = getattr(self,name)
            if not isinstance(value,int) or not minimum <= value <= 5000:
                raise ValueError(f'TOTAL breakout {name} must be an integer from {minimum} to 5000')


@dataclass(frozen=True)
class SingleAssetConfig:
    exchange: str = "coinbase"
    pair: str = "BTC/USD"
    timeframe: str = "1d"
    direction: str = "long_cash"

    def __post_init__(self):
        if not re.fullmatch(r"[a-z0-9]+", self.exchange):
            raise ValueError("Choose a supported exchange")
        if not re.fullmatch(r"[A-Z0-9][A-Z0-9._-]*/[A-Z0-9][A-Z0-9._-]*", self.pair):
            raise ValueError("Choose a spot pair such as BTC/USD")
        base, quote = self.pair.split("/")
        if base == quote:
            raise ValueError("Pair base and quote must differ")
        if self.timeframe not in ("1h", "4h", "1d"):
            raise ValueError("Single Asset supports 1h, 4h or 1d candles")
        if self.direction not in ("long_cash", "long_short"):
            raise ValueError("Choose Long/Cash or Long/Short")


@dataclass(frozen=True)
class PortfolioConfig:
    """Portfolio mode of a rotation system: several of the top-ranked coins at once, only those that trend.

    Each day the coins are ranked by the same pairwise score as the single pick (ties keep universe order)
    and the top ``positions`` take a slot (0 = all of Top N). A slot counts only if its coin's own vote
    against USD is positive; the other slots' share goes to USD (``with_usd``) or is spread over the
    trending slots (``without_usd``). No lower-ranked coin moves up. No trending slot, or a bearish
    market filter, means all USD. ``weighting`` splits the slots equally, by rank (K..1) or by score;
    ``rebalance`` trades back to the target only when the set of holdings changes (``on_change``) or
    every day (``daily``)."""

    positions: int = 0
    weighting: str = "equal"
    not_trending: str = "with_usd"
    rebalance: str = "on_change"

    def __post_init__(self):
        if not isinstance(self.positions, int) or isinstance(self.positions, bool) or self.positions < 0:
            raise ValueError("Portfolio positions must be 0 (all of Top N) or a positive whole number")
        if self.weighting not in ("equal", "rank", "score"):
            raise ValueError("Portfolio weighting must be equal, rank or score")
        if self.not_trending not in ("with_usd", "without_usd"):
            raise ValueError("Portfolio choice for coins that do not trend must be with USD or without USD")
        if self.rebalance not in ("on_change", "daily"):
            raise ValueError("Portfolio rebalancing must be on change or daily")


@dataclass(frozen=True)
class RunConfig:
    """Top-level configuration for a single backtest or live evaluation."""

    top_n: int = 5
    # Number of highest-ranked coins to *exclude* from the universe before
    # evaluation. ``top_n`` still counts these excluded coins, so the
    # evaluated cohort is ranks ``exclude_top_n + 1 .. top_n``. LCES leaves
    # this at 0 (draws the top of the ranking); SCES sets it (e.g. 5 with
    # top_n=10 → ranks 6..10, the small-cap slice).
    exclude_top_n: int = 0
    # Coin symbols dropped from every day's ranked universe — Manual
    # execution's "restrict the universe to tradable coins" (PLAN-AUTO-
    # EXECUTION §2.3). Applied the same way in backtests, the live signal
    # and its tracking replay, so backtest = live. The universe shrinks; it
    # is not refilled from lower ranks. The market filter's TOTAL index
    # still reads the whole top-N market.
    exclude_symbols: tuple[str, ...] = ()
    cadence: Cadence = Cadence.DAILY
    start_date: date = field(default_factory=lambda: date.today() - timedelta(days=365 * 3))
    end_date: date = field(default_factory=date.today)
    ranking_source: RankingSource = RankingSource.AUTO
    ranking_resolution: RankingResolution = RankingResolution.WEEKLY
    exclude_stablecoins: bool = True
    exclude_wrapped: bool = True
    indicator: IndicatorConfig = field(default_factory=IndicatorConfig)
    # Further trend signals a backtest runs next to ``indicator`` — same
    # universe, same candles, one rotation simulation each — so their
    # equity curves and metrics sit side by side in one result. Live
    # evaluation ignores it. ``ema_cross`` here uses ``indicator.ema_cross``.
    compare_trends: tuple[TrendKind, ...] = ()
    # The higher filter: positions only while TOTAL — the market-cap-weighted
    # index of the ranked top-N (``backtest.market``) — is bullish by the
    # selected market indicator; otherwise USD. Applies to backtests and live.
    market_filter: bool = False
    # None preserves the original behavior: each strategy gates itself.
    # A separate bundle changes only TOTAL, never the pairwise coin ranking.
    market_indicator: IndicatorConfig | TotalBreakoutConfig | None = None
    # Allow USD ("cash") to compete with crypto assets; mirrors Pine.
    include_usd: bool = True
    # Trading costs, as fractions per side (0.001 = 0.1%). An asset
    # switch (A -> B) sells to USD then buys, so it pays each cost twice.
    fee_rate: float = 0.001
    slippage_rate: float = 0.0
    # Polite request throttling (seconds between calls to a given host).
    min_request_interval: float = 1.2
    mode: str = "rotation"
    single_asset: SingleAssetConfig = field(default_factory=SingleAssetConfig)
    # None = portfolio mode off: one holding, exactly the original engine.
    portfolio: PortfolioConfig | None = None
    #: Live tracking only: the EMA cross warmed up over this many bars before ``start_date``, as the live signal is.
    #: Backtests keep 0 (no pre-fetch), so their results stay comparable with the Pine version.
    warm_ema_bars: int = 0

    def __post_init__(self):
        if self.mode not in ("rotation", "single_asset"):
            raise ValueError(f"Unknown manual system mode: {self.mode}")
        if self.portfolio is not None:
            if self.mode != "rotation":
                raise ValueError("Portfolio mode is for rotation systems only")
            if self.portfolio.positions > self.top_n:
                raise ValueError(f"Portfolio positions ({self.portfolio.positions}) cannot exceed Top N ({self.top_n})")

    @property
    def bar_cadence(self) -> Cadence:
        if self.mode == "single_asset":
            return Cadence("daily" if self.single_asset.timeframe == "1d" else self.single_asset.timeframe)
        return self.cadence


def default_cache_path() -> Path:
    """Return a per-user cache database path.

    Lives next to the package by default so the tool is self-contained
    when running from the repo checkout. Users can override via
    ``ROTATION_LAB_CACHE`` env var.
    """

    import os

    env = os.environ.get("ROTATION_LAB_CACHE")
    if env:
        return Path(env)
    return Path(__file__).resolve().parent.parent / "_cache" / "rotation_lab.sqlite"
