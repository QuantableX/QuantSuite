export type Theme = 'dark' | 'light' | 'system'

export type SystemId = string

export type SystemStatus = 'ready' | 'planned'

export interface SystemMeta {
  id: SystemId
  name: string
  short: string
  status: SystemStatus
  description: string
  icon?: string
}

export interface AppSettings {
  theme: Theme
  fontSize: number
  activeSystemId: SystemId
}

export type Cadence = '1h' | '4h' | '12h' | 'daily' | 'weekly' | 'monthly'
export type RankingSource = 'cmc' | 'local' | 'auto'
/** Which CMC snapshot answers a day: the Sunday on or before it, or the
 *  previous day. Configs saved without the field are weekly. */
export type RankingResolution = 'weekly' | 'daily'
export type PriceSource = 'open' | 'high' | 'low' | 'close' | 'hl2' | 'hlc3' | 'ohlc4'
export type SystemMode = 'rotation' | 'single_asset'
export interface SingleAssetConfig {
  exchange: string
  pair: string
  timeframe: '1h' | '4h' | '1d'
  direction: 'long_cash' | 'long_short'
}
export interface MarketContext {
  mode?: SystemMode
  singleAsset?: SingleAssetConfig | null
}

export interface EmaCrossConfig {
  src: PriceSource
  fastLength: number
  slowLength: number
}

/** Pairwise trend-signal engine. 'ema_cross' is the classic 12/21 band
 *  cross; the rest are Smithery indicators running at their
 *  gauntlet-certified defaults. One score per indicator — the worst of its
 *  1d / 4h / 1h tracks; certified on every track as of 2026-09-08:
 *  rankbreak, ensemble, scale, extremes, bocpd (smithery.registry). */
export type TrendKind =
  | 'aroon'
  | 'dmi'
  | 'vortex'
  | 'tsi'
  | 'hull'
  | 'alma'
  | 'frama'
  | 'vidya'
  | 'regression'
  | 'median_mad'
  | 'bollinger_trend'
  | 'keltner_risk'
  | 'ichimoku'
  | 'rsi_trend'
  | 'stochastic_trend'
  | 'chandelier'
  | 'roc_trend'
  | 'efficiency_breakout'
  | 'bq_adaptive_envelope'
  | 'lyro_rmd'
  | 'supertrend' | 'donchian' | 'kama_band' | 'ema_atr' | 'dual_momentum'
  | 'defensive_trend' | 'bq_volatility_gate' | 'lyro_ha'
  | 'ema_cross' | 'kalman' | 'hmm' | 'wavelet' | 'hilbert' | 'vratio' | 'council'
  | 'sprt' | 'page' | 'bocpd' | 'fractal' | 'slopes' | 'extremes' | 'ordinal'
  | 'imm' | 'ensemble' | 'mk' | 'bvc' | 'dc' | 'rkalman' | 'runs' | 'council2'
  | 'dcl' | 'bretrace' | 'consensus' | 'rankbreak'
  | 'scale' | 'swing' | 'consensus2'
  | 'ensemble_original' | 'ensemble_wf' | 'council2_original' | 'scale_original' | 'robust'
  /** The average of the `IndicatorConfig.aggregate` members' signals. */
  | 'aggregate'

export interface IndicatorConfig {
  trend: TrendKind
  emaCross: EmaCrossConfig
  /** Members of the `aggregate` trend: their ±1 signals are averaged, the
   *  pair is bullish above 0, bearish below 0, unchanged at exactly 0. */
  aggregate: TrendKind[]
  /** Parameter overrides per indicator key, applied wherever that key runs
   *  in this config (trend, members, compared runs, the TOTAL signal).
   *  Only values that differ from the version's own; absent = the version. */
  params?: Record<string, Record<string, unknown>>
}

/** A market-only regime; never participates in the coin ranking. */
export interface TotalBreakoutConfig {
  trend: 'total_breakout'
  trendLength: number
  entryLength: number
  exitLength: number
}

export type MarketIndicatorConfig = IndicatorConfig | TotalBreakoutConfig

/** One row of the indicator pickers: a trend kind with its Smithery verdict
 *  on the score track of the current cadence. `score` is null for the EMA
 *  cross and for indicators without a verdict on that track. */
export interface IndicatorOption {
  value: TrendKind
  name: string
  score: number | null
  grade: string | null
  /** Provenance of the score ("1d certified", "1d reference", "research"). */
  tag?: string
  /** A base indicator's versions; the row's `value` is the one a click on
   *  the row picks (the cadence's own version, else General, else Standard). */
  versions?: IndicatorVersionOption[]
}

/** One version of a base indicator in the pickers (Standard, General,
 *  Optimized 1H / 4H / 1D), scored on the cadence's track. */
export interface IndicatorVersionOption {
  value: TrendKind
  role: string
  /** Chip text: S, G, 1H, 4H, 1D. */
  short: string
  label: string
  score: number | null
  grade: string | null
  tag?: string
  /** The version optimized for the cadence's track. */
  matches: boolean
}

export interface RunConfig {
  mode: SystemMode
  singleAsset: SingleAssetConfig
  topN: number
  excludeTopN: number
  cadence: Cadence
  startDate: string
  endDate: string
  /** Live tracking begins here; its end is always today. */
  liveStartDate: string
  /** Dollars the Backtest and Live Eval start with (default 1,000). Money only: no curve depends on it. */
  startAmount?: number
  /** Dollars added on the first bar of every new month (default 0). */
  monthlyDeposit?: number
  rankingSource: RankingSource
  rankingResolution: RankingResolution
  excludeStablecoins: boolean
  excludeWrapped: boolean
  includeUsd: boolean
  feeRate: number
  slippageRate: number
  minRequestInterval: number
  indicator: IndicatorConfig
  /** Further trend signals a backtest runs next to `indicator`, on the same
   *  universe and candles, so their curves and metrics sit side by side. */
  compareTrends: TrendKind[]
  /** Positions only while TOTAL is bullish, otherwise USD. */
  marketFilter: boolean
  /** Independent TOTAL signal. Null/missing preserves each run's own signal. */
  marketIndicator?: MarketIndicatorConfig | null
  /** Rotation only: several top-ranked coins at once. Missing or `enabled: false` = one holding. */
  portfolio?: PortfolioSettings | null
}

export type PortfolioWeighting = 'equal' | 'rank' | 'score'

/** Portfolio mode: the top `positions` coins by score take a slot (0 = all of Top N); only coins whose own
 *  vote against USD is positive hold theirs. A bearish market filter, or no trending coin, means all USD. */
export interface PortfolioSettings {
  enabled: boolean
  positions: number
  weighting: PortfolioWeighting
  /** A slot whose coin does not trend: its share stays in USD, or the trending coins share it. */
  notTrending: 'withUsd' | 'withoutUsd'
  /** Trade back to the target only when the set of holdings changes, or every day. */
  rebalance: 'onChange' | 'daily'
}

export interface EngineStatus {
  status: 'running' | 'stopped'
  pid?: number | null
}

export interface RankedCoin {
  rank: number
  cgId: string | null
  symbol: string
  name: string | null
  marketCap: number | null
  price: number | null
  excluded?: boolean
  score?: number | null
  hasData?: boolean
}

export interface LiveResult extends MarketContext {
  /** Absent only on engine processes predating live tracking. */
  tracking?: BacktestResult & { startDate: string; endDate: string }
  singleAssetSignal?: { signal: 'bullish' | 'bearish' | 'neutral'; position: 'long' | 'short' | 'cash'; close: number; closedAt: string }
  asOf: string
  provider: string
  universe: RankedCoin[]
  symbols: string[]
  scoreMatrix: (number | null)[][]
  scores: Record<string, number>
  best: string | null
  /** The higher filter as of `asOf`; `bullish` is null while it is off. */
  marketFilter?: { enabled: boolean; bullish: boolean | null }
  /** Portfolio mode: tomorrow's shares per symbol (USD = cash), in rank order. `best` stays the single pick. */
  portfolioTarget?: Record<string, number>
}

export interface EquityPoint {
  // `YYYY-MM-DD` for daily bars, or a UNIX timestamp (seconds, UTC) for intraday.
  time: string | number
  value: number
}

export interface PerformanceMetrics {
  meanAllPct: number | null
  meanPosPct: number | null
  meanNegPct: number | null
  stddevAllPct: number | null
  stddevPosPct: number | null
  stddevNegPct: number | null
  sharpe: number | null
  sortino: number | null
  omega: number | null
  maxDrawdownPct: number | null
  netReturnMultiplier: number | null
  /** Absent from an engine process that predates it. */
  cagrPct?: number | null
}

/** One contiguous holding of a run. Both PnL values are null for cash. */
export interface HoldingTrade {
  symbol: string | null
  from: string | number
  to: string | number
  /** The holding's own return in %, net of its entry and exit fills. */
  tradePct: number | null
  /** Equity gained or lost in % of the starting capital; all rows add up
   *  to the run's net return. */
  equityPct: number | null
}

/** Where a monthly deposit lands, and the part of it left after buying into what the run holds there (1 in cash). */
export interface MonthStart {
  time: string | number
  keep: number
}

/** The rotation simulated with one trend signal. */
export interface StrategyRun {
  key: TrendKind
  /** Engine label: the Smithery class name, or `EMA 12/21`. */
  label: string
  equityStrategy: EquityPoint[]
  heldAsset: { time: string | number; symbol: string | null }[]
  /** Absent from an engine process that predates it. */
  trades?: HoldingTrade[]
  metricsStrategy: PerformanceMetrics
  forcedRotations: string[]
  /** Portfolio mode only: the shares held per bar (null before the first fill). */
  heldWeights?: HeldWeights[]
  /** Absent from an engine process that predates deposits. */
  monthStarts?: MonthStart[]
  /** A fund method's own money, deposits included, from the fund's simulation. */
  money?: { putIn: number; value: number } | null
}

/** Portfolio mode: the shares held on a bar, symbol → fraction of equity (USD = cash). */
export interface HeldWeights {
  time: string | number
  weights: Record<string, number> | null
}

export interface BacktestResult extends MarketContext {
  /** Successful runs in requested order. An empty array means all skipped.
   *  Absent only on legacy engines; scalar fields represent the configured
   *  primary and remain empty when it could not be evaluated. */
  strategies?: StrategyRun[]
  /** Variants that could not run with the available indicator data. */
  skippedStrategies?: { key: TrendKind; label: string; reason: string }[]
  equityStrategy: EquityPoint[]
  heldAsset: { time: string | number; symbol: string | null }[]
  /** Portfolio mode only: the primary run's shares per bar. */
  heldWeights?: HeldWeights[]
  /** The primary run's month starts. Absent from an engine process that predates deposits. */
  monthStarts?: MonthStart[]
  buyAndHold: Record<string, EquityPoint[]>
  buyAndHoldMonthStarts?: Record<string, MonthStart[]>
  benchmarks: Record<string, EquityPoint[]>
  metricsStrategy: PerformanceMetrics
  metricsBuyAndHold: Record<string, PerformanceMetrics>
  metricsBenchmarks: Record<string, PerformanceMetrics>
  metricLabels: string[]
  forcedRotations: string[]
  notes: string[]
  coins: RankedCoin[]
}

export type FundMethod = 'equal' | 'fixed' | 'profit' | 'sharpe' | 'sortino' | 'return_drawdown' | 'inverse_volatility' | 'kelly' | 'combined'
export type FundRebalance = 'never' | 'weekly' | 'monthly' | 'quarterly'

/** One amount split across several Manual systems: a portfolio of systems, which can trade them (Execution, `fund:<id>`).
 *  Or across sub-funds (card dbad98d5): other funds, one level deep; the fund splits between them by its own method,
 *  each sub-fund between its systems by its own. A sub-fund's amount, deposit and dates are unused while it is one. */
export interface Fund {
  id: string
  name: string
  amount: number
  /** Dollars added on the first close of every new month; split like the method splits that day. */
  monthlyDeposit: number
  /** Its systems; empty for a fund of sub-funds. */
  members: string[]
  /** Its sub-funds (fund ids, in order). Absent for a fund of systems. */
  subFunds?: string[]
  method: FundMethod
  lookbackDays: number
  rebalance: FundRebalance
  capPct: number
  kellyFraction: number
  fixedPct: Record<string, number>
  /** `YYYY-MM-DD`: the Live page holds money from here. */
  liveStartDate: string
  /** `YYYY-MM-DD`: the Backtest's window. A fund saved before it existed has none: its systems keep their own. */
  startDate?: string
  endDate?: string
}

/** The fund's coins at one close, across all its systems. `heldBy` names the systems; the fund's own cash has none. */
export interface FundPosition {
  symbol: string
  value: number
  share: number
  heldBy: string[]
}

export interface FundCheck {
  cagr: number | null
  equalCagr: number | null
  maxDrawdown: number | null
  equalMaxDrawdown: number | null
  beatsEqual: boolean | null
}

export interface FundDetails {
  method: FundMethod
  windowStart: string
  windowEnd: string
  limitedBy: string | null
  live: boolean
  startDate: string
  amount: number
  /** Absent from an engine process that predates deposits. */
  monthlyDeposit?: number
  putIn?: number
  /** The chosen method's money per close: with deposits, put in, and the same fund without any deposit. */
  moneyCurve?: { time: string; value: number; putIn: number; without: number }[]
  /** At the window's last close, largest first. */
  positions?: FundPosition[]
  /** Newest first: a row whenever a system's holdings change; shares at the row's first close. */
  positionsHistory?: { from: string; to: string; shares: Record<string, number> }[]
  value: number
  cash: number
  cost: number
  nextRebalance: string | null
  /** Its systems, or for a fund of sub-funds its sub-funds (their money, their share of the fund). */
  members: { id: string; name: string; heldDollars: number; targetDollars: number; targetShare: number }[]
  /** A fund of sub-funds: each sub-fund with its own rule and its systems (`targetShare`: of the sub-fund). */
  subFunds?: FundSubDetails[]
  /** `scope`: the sub-funds that moved money between their own systems that day; empty when the whole fund rebalanced. */
  rebalances: { date: string; cash: number; cost: number; values: Record<string, number>; scope?: string[] }[]
  correlation: { ids: string[]; names: string[]; matrix: (number | null)[][] }
  robustness: {
    lookbacks: (FundCheck & { lookbackDays: number })[]
    windows: (FundCheck & { window: string })[]
    beatsEqualEverywhere: boolean
    monteCarlo: { cagr_p5: number | null; cagr_p50: number | null; dd_p50: number | null; dd_p95: number | null; loss_1y: number | null; loss_3y: number | null; failed: boolean } | null
  }
}

export interface FundSubDetails {
  id: string
  name: string
  method: FundMethod
  rebalance: FundRebalance
  nextRebalance: string | null
  heldDollars: number
  targetDollars: number
  targetShare: number
  members: { id: string; key: string; name: string; heldDollars: number; targetDollars: number; targetShare: number }[]
}

export type FundResult = BacktestResult & { fund: FundDetails }

export interface CacheStats {
  path: string
  sizeBytes: number
  rankings: number
  ohlcv: number
  coins: number
}

/** The daily CMC ranking archive and its background download. */
export interface RankingArchiveStatus {
  running: boolean
  total: number
  done: number
  stored: number
  failed: number
  current: string | null
  error: string | null
  cancelled: boolean
  coverage: {
    start: string
    end: string
    days: number
    totalDays: number
    missingDays: number
    firstDay: string | null
    lastDay: string | null
  }
}

export type EngineView = 'settings' | 'live' | 'backtest' | 'execution'
