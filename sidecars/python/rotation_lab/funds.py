"""Funds: one amount split across several Manual systems, equally or by performance.

A fund reads each member's own net daily equity and never re-simulates a trade, so it inherits exactly what the member
does, its fees included. A split uses only closes up to the rebalance day and applies after that close. No orders: this
module plans and evaluates.
"""

from __future__ import annotations

import datetime as dt
import math
from dataclasses import dataclass, field

import numpy as np
import pandas as pd

METHODS = ("equal", "fixed", "profit", "sharpe", "sortino", "return_drawdown", "inverse_volatility", "kelly", "combined")
REBALANCES = ("never", "weekly", "monthly", "quarterly")
LOOKBACKS = (30, 90, 180, 365)
#: Methods that judge performance: a member losing money over the lookback gets nothing.
PERFORMANCE = ("profit", "sharpe", "sortino", "return_drawdown", "kelly", "combined")
#: Methods with a share of their own, which the cap leaves alone.
UNCAPPED = ("equal", "fixed")
#: The optimization windows of the robustness rule (docs/ROBUSTNESS.md).
ROBUSTNESS_WINDOWS = ((2020, 2022), (2023, 2025), (2021, 2024), (2024, 2026))
DAYS_PER_YEAR = 365


@dataclass(frozen=True)
class FundRule:
    method: str = "equal"
    lookback_days: int = 180
    rebalance: str = "monthly"
    cap_pct: float = 50.0
    kelly_fraction: float = 0.25
    fixed_pct: dict[str, float] = field(default_factory=dict)
    #: Cost of moving money, per side: every dollar leaving a member and every dollar entering one pays it.
    fee_rate: float = 0.0


@dataclass(frozen=True)
class MemberStats:
    """A member over the lookback. ``kelly`` is its full Kelly fraction."""
    profit: float
    sharpe: float
    sortino: float
    max_drawdown: float
    volatility: float
    kelly: float


def stats_of(returns: np.ndarray) -> MemberStats:
    """The figures a method reads, from a member's daily simple returns."""
    r = np.asarray(returns, dtype=float)
    if not len(r):
        return MemberStats(0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
    curve = np.cumprod(1 + r)
    peak = np.maximum.accumulate(np.concatenate(([1.0], curve)))[1:]
    mean, std = float(r.mean()), float(r.std())
    downside = float(np.sqrt(np.mean(np.minimum(r, 0.0) ** 2)))
    year = math.sqrt(DAYS_PER_YEAR)
    return MemberStats(
        profit=float(curve[-1] - 1),
        sharpe=mean / std * year if std > 0 else 0.0,
        sortino=mean / downside * year if downside > 0 else 0.0,
        max_drawdown=float(((peak - curve) / peak).max()),
        volatility=std * year,
        kelly=mean / (std * std) if std > 0 else 0.0,
    )


def _rank_points(values: dict[str, float], high_is_good: bool) -> dict[str, float]:
    """The best gets as many points as there are members, the worst one; ties share."""
    ordered = sorted(values, key=lambda k: values[k], reverse=not high_is_good)
    points: dict[str, float] = {}
    i = 0
    while i < len(ordered):
        j = i
        while j + 1 < len(ordered) and values[ordered[j + 1]] == values[ordered[i]]:
            j += 1
        for k in ordered[i:j + 1]:
            points[k] = (i + 1 + j + 1) / 2
        i = j + 1
    return points


def _raw_weights(stats: dict[str, MemberStats], rule: FundRule) -> dict[str, float]:
    method = rule.method
    if method == "profit":
        return {k: s.profit for k, s in stats.items()}
    if method == "sharpe":
        return {k: s.sharpe for k, s in stats.items()}
    if method == "sortino":
        return {k: s.sortino for k, s in stats.items()}
    if method == "return_drawdown":
        return {k: s.profit / s.max_drawdown if s.max_drawdown > 0 else 0.0 for k, s in stats.items()}
    if method == "inverse_volatility":
        return {k: 1 / s.volatility if s.volatility > 0 else 0.0 for k, s in stats.items()}
    if method == "kelly":
        return {k: s.kelly * rule.kelly_fraction for k, s in stats.items()}
    if method == "combined":
        profit = _rank_points({k: s.profit for k, s in stats.items()}, True)
        sharpe = _rank_points({k: s.sharpe for k, s in stats.items()}, True)
        drawdown = _rank_points({k: s.max_drawdown for k, s in stats.items()}, False)
        return {k: profit[k] + sharpe[k] + drawdown[k] for k in stats}
    raise ValueError(f"Unknown fund method {method!r}.")


def _capped(weights: dict[str, float], cap: float) -> dict[str, float]:
    """No member above ``cap``: what is cut goes to the others by their share, or stays in cash when nobody can take it."""
    out = dict(weights)
    for _ in range(len(out) + 1):
        over = [k for k, v in out.items() if v > cap + 1e-12]
        if not over:
            break
        spare = sum(out[k] - cap for k in over)
        for k in over:
            out[k] = cap
        takers = {k: v for k, v in out.items() if 0 < v < cap - 1e-12}
        total = sum(takers.values())
        if total <= 0:
            break
        for k, v in takers.items():
            out[k] = v + spare * v / total
    return out


def weights_from_stats(stats: dict[str, MemberStats], rule: FundRule) -> dict[str, float]:
    """Each member's share of the fund, summing to at most 1; the rest is cash."""
    if rule.method not in METHODS:
        raise ValueError(f"Unknown fund method {rule.method!r}.")
    if not stats:
        return {}
    if rule.method == "equal":
        return {k: 1 / len(stats) for k in stats}
    if rule.method == "fixed":
        return {k: max(float(rule.fixed_pct.get(k, 0.0)), 0.0) / 100 for k in stats}
    raw = _raw_weights(stats, rule)
    if rule.method in PERFORMANCE:
        raw = {k: v if stats[k].profit > 0 and v > 0 else 0.0 for k, v in raw.items()}
    raw = {k: max(v, 0.0) for k, v in raw.items()}
    total = sum(raw.values())
    if total <= 0:
        return {k: 0.0 for k in stats}
    # Kelly below 100% in total keeps the rest in cash; above it, never leverage.
    scale = 1.0 if rule.method == "kelly" and total <= 1 else 1 / total
    weights = {k: v * scale for k, v in raw.items()}
    return _capped(weights, rule.cap_pct / 100) if rule.cap_pct < 100 else weights


def split_dollars(weights: dict[str, float], amount: float) -> dict[str, int]:
    """Whole dollars that add up exactly: the largest remainders get the leftover dollars."""
    raw = {k: amount * v for k, v in weights.items()}
    out = {k: math.floor(v + 1e-9) for k, v in raw.items()}
    left = round(sum(raw.values())) - sum(out.values())
    for k in sorted(raw, key=lambda k: raw[k] - out[k], reverse=True)[:max(left, 0)]:
        out[k] += 1
    return out


def daily_curve(equity: pd.Series) -> pd.Series:
    """A member's equity at each UTC daily close. An intraday member is read at its last bar of the day."""
    series = equity.dropna().astype(float)
    if series.empty:
        return series
    index = pd.DatetimeIndex(series.index)
    if index.tz is not None:
        index = index.tz_convert("UTC").tz_localize(None)
    series = pd.Series(series.to_numpy(), index=index)
    return series.groupby(series.index.normalize()).last()


def aligned_curves(curves: dict[str, pd.Series]) -> tuple[pd.DataFrame, str | None]:
    """The members' common window, and the member whose late start limits it."""
    daily = {k: daily_curve(c) for k, c in curves.items()}
    usable = {k: c for k, c in daily.items() if len(c)}
    if not usable:
        return pd.DataFrame(), None
    frame = pd.DataFrame(usable).sort_index().dropna()
    starts = {k: c.index[0] for k, c in usable.items()}
    latest = max(starts.values())
    limited = [k for k, s in starts.items() if s == latest]
    return frame, (limited[0] if len(limited) < len(starts) else None)


def is_rebalance_day(day: pd.Timestamp, previous: pd.Timestamp | None, rebalance: str) -> bool:
    """The first close of a new week, month or quarter."""
    if previous is None or rebalance == "never":
        return False
    if rebalance == "weekly":
        return day.isocalendar()[:2] != previous.isocalendar()[:2]
    if rebalance == "monthly":
        return (day.year, day.month) != (previous.year, previous.month)
    if rebalance == "quarterly":
        return (day.year, day.quarter) != (previous.year, previous.quarter)
    raise ValueError(f"Unknown rebalance period {rebalance!r}.")


def next_rebalance(day: dt.date, rebalance: str) -> dt.date | None:
    """The day of the next planned rebalance after ``day``, None when the fund never rebalances."""
    if rebalance == "never":
        return None
    if rebalance == "weekly":
        return day + dt.timedelta(days=7 - day.weekday())
    if rebalance == "monthly":
        return dt.date(day.year + day.month // 12, day.month % 12 + 1, 1)
    quarter_month = ((day.month - 1) // 3 + 1) * 3 + 1
    return dt.date(day.year + (quarter_month - 1) // 12, (quarter_month - 1) % 12 + 1, 1)


def split_on(returns: pd.DataFrame, at: int, rule: FundRule) -> dict[str, float]:
    """The split decided at the close of row ``at``, from that close and the lookback before it only."""
    members = list(returns.columns)
    if rule.method in UNCAPPED:
        return weights_from_stats({k: MemberStats(0, 0, 0, 0, 0, 0) for k in members}, rule)
    if at + 1 < rule.lookback_days:
        return weights_from_stats({k: MemberStats(0, 0, 0, 0, 0, 0) for k in members}, FundRule(method="equal"))
    window = returns.iloc[at + 1 - rule.lookback_days:at + 1].to_numpy()
    stats = {k: stats_of(window[:, i]) for i, k in enumerate(members)}
    return weights_from_stats(stats, rule)


@dataclass(frozen=True)
class Rebalance:
    day: pd.Timestamp
    values: dict[str, float]
    cash: float
    cost: float
    #: In a fund of sub-funds: the sub-funds that moved money between their own systems that day, none when the whole
    #: fund rebalanced (its sub-funds too, each by its own rule).
    scope: tuple[str, ...] = ()


@dataclass(frozen=True)
class FundRun:
    equity: pd.Series          # fund performance per 1 of amount: deposits buy shares, so they do not move it
    rebalances: list[Rebalance]
    final_weights: dict[str, float]    # what the fund holds after the last close
    target_weights: dict[str, float]   # what the rule would split into at the last close
    cost: float                # total cost of moving money, per 1 of amount
    #: The money in the fund and the money put in so far, per 1 of amount. Without deposits ``value`` is ``equity``.
    value: pd.Series = field(default_factory=lambda: pd.Series(dtype=float))
    put_in: pd.Series = field(default_factory=lambda: pd.Series(dtype=float))
    #: Each member's money after every close (columns = members), and the fund's own cash, per 1 of amount.
    member_values: pd.DataFrame = field(default_factory=pd.DataFrame)
    cash: pd.Series = field(default_factory=lambda: pd.Series(dtype=float))


def is_month_start(day: pd.Timestamp, previous: pd.Timestamp) -> bool:
    """The first close of a new month: the day a monthly deposit arrives."""
    return (day.year, day.month) != (previous.year, previous.month)


def run_fund(curves: pd.DataFrame, rule: FundRule, start: pd.Timestamp | None = None, deposit: float = 0.0) -> FundRun:
    """The fund over ``curves`` (aligned daily member equity). From ``start`` on it holds money; bars before it only
    feed the lookback. Fees of moving money are charged when it moves.

    ``deposit`` (per 1 of amount) arrives at the first close of every month after the first day and is split like the
    rule splits on that day; money entering a member pays the fee like any moved dollar. On a rebalance day it goes in
    through the rebalance. Deposits buy fund shares at the day's value, so ``equity`` stays the fund's own performance
    and ``value`` holds the money."""
    empty = pd.Series(dtype=float)
    if curves.empty:
        return FundRun(empty, [], {}, {}, 0.0, empty, empty)
    members = list(curves.columns)
    returns = curves.pct_change().fillna(0.0)
    days = curves.index
    first = 0 if start is None else int(days.searchsorted(pd.Timestamp(start)))
    if first >= len(days):
        return FundRun(empty, [], {}, {}, 0.0, empty, empty)
    # The first split comes from the bars before the fund's first day; none means Equal.
    opening = split_on(returns, first - 1, rule) if first > 0 else split_on(returns, -1, rule)
    held = np.array([opening[k] for k in members])
    cash = 1.0 - float(held.sum())
    values, rebalances = [1.0], []
    money, paid = [1.0], [1.0]
    member_rows, cash_rows = [held.copy()], [cash]
    units, put_in = 1.0, 1.0
    spent = 0.0
    columns = returns.to_numpy()
    for t in range(first + 1, len(days)):
        held = held * (1 + columns[t])
        total = float(held.sum()) + cash
        arrives = deposit > 0 and is_month_start(days[t], days[t - 1])
        if arrives:
            if total > 0:
                units += deposit * units / total
            cash += deposit
            total += deposit
            put_in += deposit
        if is_rebalance_day(days[t], days[t - 1], rule.rebalance):
            target = split_on(returns, t, rule)
            wanted = np.array([target[k] for k in members]) * total
            moved = float(np.abs(wanted - held).sum())
            cost = moved * rule.fee_rate
            total -= cost
            spent += cost
            held = np.array([target[k] for k in members]) * total
            cash = total - float(held.sum())
            rebalances.append(Rebalance(days[t], dict(zip(members, held.tolist())), cash, cost))
        elif arrives:
            target = split_on(returns, t, rule)
            share = np.array([target[k] for k in members])
            invested = deposit * float(share.sum())
            cost = invested * rule.fee_rate
            total -= cost
            spent += cost
            held = held + share * deposit * (1 - rule.fee_rate)
            cash -= invested
        values.append(total / units)
        money.append(total)
        paid.append(put_in)
        member_rows.append(held.copy())
        cash_rows.append(cash)
    last_total = float(held.sum()) + cash
    final = {k: float(v) / last_total for k, v in zip(members, held)} if last_total > 0 else {k: 0.0 for k in members}
    index = days[first:]
    return FundRun(pd.Series(values, index=index, name="fund"), rebalances, final, split_on(returns, len(days) - 1, rule),
                   spent, pd.Series(money, index=index, name="value"), pd.Series(paid, index=index, name="put_in"),
                   pd.DataFrame(member_rows, index=index, columns=members), pd.Series(cash_rows, index=index, name="cash"))


def daily_holdings(held: pd.Series, weights: pd.Series | None, cash: str) -> pd.Series:
    """What a member holds at each UTC daily close, as {symbol: share of its money}: its portfolio weights, else its
    one holding. Holding nothing is holding its cash: USD, or a Single Asset pair's quote."""
    source = weights if weights is not None else held
    mixes = []
    for value in source.to_numpy(dtype=object):
        if weights is not None:
            mix = {str(k): float(v) for k, v in value.items() if float(v) > 0} if isinstance(value, dict) and value else {}
        else:
            mix = {} if value is None or (isinstance(value, float) and math.isnan(value)) else {str(value): 1.0}
        mixes.append(mix or {cash: 1.0})
    index = pd.DatetimeIndex(source.index)
    if index.tz is not None:
        index = index.tz_convert("UTC").tz_localize(None)
    days = index.normalize()
    last = ~days.duplicated(keep="last")
    return pd.Series([m for m, keep in zip(mixes, last) if keep], index=days[last], dtype=object)


def mix_on(holdings: pd.Series, day: pd.Timestamp) -> dict[str, float]:
    """A member's holdings at the close of ``day``: its last close on or before it (nothing known = nothing held)."""
    at = int(holdings.index.searchsorted(day, side="right")) - 1
    return holdings.iloc[at] if at >= 0 else {}


def positions_on(run: FundRun, holdings: dict[str, pd.Series], day: pd.Timestamp, cash: str = "USD") -> dict[str, tuple[float, list[str]]]:
    """The fund's coins at the close of ``day``: symbol -> (money per 1 of amount, the members holding it). The fund's
    own cash (a split under 100%) is ``cash`` held by no member."""
    out: dict[str, tuple[float, list[str]]] = {}

    def add(symbol: str, money: float, member: str | None) -> None:
        if money <= 1e-12:
            return
        value, members = out.get(symbol, (0.0, []))
        out[symbol] = (value + money, members + ([member] if member and member not in members else []))

    for member, money in run.member_values.loc[day].items():
        for symbol, share in mix_on(holdings[member], day).items():
            add(symbol, float(money) * share, member)
        rest = float(money) * (1 - sum(mix_on(holdings[member], day).values()))
        add(cash, rest, member)
    add(cash, float(run.cash.loc[day]), None)
    return out


def positions_history(run: FundRun, holdings: dict[str, pd.Series], cash: str = "USD") -> list[dict]:
    """The fund's positions over time, newest first: a new row whenever a member's set of holdings changes or a member
    gains or loses its money. Each row has the shares at its first close."""
    rows: list[dict] = []
    previous = None
    for day in run.member_values.index:
        values = run.member_values.loc[day]
        key = tuple(sorted((m, tuple(sorted(mix_on(holdings[m], day)))) for m, v in values.items() if v > 1e-12))
        if key != previous:
            positions = positions_on(run, holdings, day, cash)
            total = sum(v for v, _ in positions.values())
            shares = {s: v / total for s, (v, _) in sorted(positions.items(), key=lambda item: -item[1][0])} if total > 0 else {}
            rows.append({"from": day, "to": day, "shares": shares})
            previous = key
        else:
            rows[-1]["to"] = day
    return rows[::-1]


def correlation(curves: pd.DataFrame) -> pd.DataFrame:
    """Between the members' daily returns."""
    return curves.pct_change().dropna().corr()


def cagr(equity: pd.Series) -> float | None:
    if len(equity) < 2 or equity.iloc[0] <= 0 or equity.iloc[-1] <= 0:
        return None
    years = (equity.index[-1] - equity.index[0]).days / 365.25
    return float((equity.iloc[-1] / equity.iloc[0]) ** (1 / years) - 1) if years > 0 else None


def max_drawdown(equity: pd.Series) -> float | None:
    if equity.empty:
        return None
    peak = equity.cummax()
    return float(((peak - equity) / peak).max())


def robustness(curves: pd.DataFrame, rule: FundRule, run=None) -> dict:
    """The chosen method against Equal: at every lookback, and over the rule's windows. Weighting is itself an
    optimization, so a result that only holds at one lookback or in one window says so here.

    ``run(frame, rule, start)`` simulates the fund over ``frame`` (``curves`` up to a window's end): ``run_fund`` by
    default; a fund of sub-funds passes its own (``run_nested``), with its sub-funds' own curves as ``curves``."""
    run = run or run_fund
    equal = FundRule(method="equal", rebalance=rule.rebalance, fee_rate=rule.fee_rate)

    def compare(run_rule, start=None, end=None):
        frame = curves if end is None else curves.loc[:end]
        mine, base = run(frame, run_rule, start), run(frame, equal, start)
        a, b = cagr(mine.equity), cagr(base.equity)
        return {"cagr": a, "equalCagr": b, "maxDrawdown": max_drawdown(mine.equity), "equalMaxDrawdown": max_drawdown(base.equity),
                "beatsEqual": None if a is None or b is None or rule.method == "equal" else a > b}

    lookbacks = []
    for days in LOOKBACKS:
        changed = FundRule(rule.method, days, rule.rebalance, rule.cap_pct, rule.kelly_fraction, rule.fixed_pct, rule.fee_rate)
        lookbacks.append({"lookbackDays": days, **compare(changed)})
    windows = []
    for first, last in ROBUSTNESS_WINDOWS:
        start, end = pd.Timestamp(first, 1, 1), pd.Timestamp(last, 12, 31)
        if curves.index[0] > start + pd.Timedelta(days=90) or curves.index[-1] < end - pd.Timedelta(days=366):
            windows.append({"window": f"{first}-{last}", "cagr": None, "equalCagr": None, "maxDrawdown": None,
                            "equalMaxDrawdown": None, "beatsEqual": None})
            continue
        windows.append({"window": f"{first}-{last}", **compare(rule, start, end)})
    return {"lookbacks": lookbacks, "windows": windows,
            "beatsEqualEverywhere": all(row["beatsEqual"] for row in lookbacks + windows if row["beatsEqual"] is not None)}


# ── Sub-funds (card dbad98d5) ────────────────────────────────────────────────
#
# A fund can hold sub-funds instead of systems: one level, fund -> sub-funds -> systems. The fund splits its amount
# and its monthly deposits between its sub-funds by its own rule; each sub-fund splits its part between its systems by
# its own. The fund's rule judges each sub-fund by that sub-fund's own performance (``FundTree.alone``: the sub-fund
# by itself, without deposits). Each level rebalances by its own period: the fund's rebalance moves money between
# sub-funds and keeps each sub-fund's own mix (unless that sub-fund rebalances the same day); a sub-fund's rebalance
# moves money between its own systems only.


def member_key(sub: str, system: str) -> str:
    """A system's slice inside a sub-fund. The same system may sit in two sub-funds, each with its own money."""
    return f"{sub}/{system}"


@dataclass(frozen=True)
class SubFund:
    """A sub-fund: its systems' aligned daily equity (columns = system ids) and its own rule (fee = its systems')."""
    id: str
    curves: pd.DataFrame
    rule: FundRule


@dataclass(frozen=True)
class FundTree:
    """A fund's sub-funds over one calendar, and each sub-fund's own equity on it (columns = sub-fund ids)."""
    subs: tuple[SubFund, ...]
    alone: pd.DataFrame


def fund_tree(subs: list[SubFund]) -> FundTree:
    """The sub-funds of a fund. Every sub-fund's curves must share one calendar (``aligned_curves`` over all systems)."""
    if not subs:
        raise ValueError("A fund of sub-funds needs at least one sub-fund.")
    index = subs[0].curves.index
    for sub in subs:
        if sub.curves.empty or not sub.curves.index.equals(index):
            raise ValueError(f"The sub-fund {sub.id} has no curves on the fund's calendar.")
    alone = pd.DataFrame({sub.id: run_fund(sub.curves, sub.rule).equity for sub in subs}, index=index)
    return FundTree(tuple(subs), alone)


@dataclass(frozen=True)
class NestedRun:
    """A fund of sub-funds over its window, per 1 of amount. Named like ``FundRun`` where it means the same, so the
    positions and the result rows read both: ``member_values`` has a column per slice (``member_key``) and ``cash``
    is all the cash, the fund's own and its sub-funds'. ``final_weights`` and ``target_weights`` are per sub-fund."""
    equity: pd.Series
    rebalances: list[Rebalance]
    final_weights: dict[str, float]
    target_weights: dict[str, float]
    cost: float
    value: pd.Series
    put_in: pd.Series
    member_values: pd.DataFrame
    cash: pd.Series
    #: Each sub-fund's money after every close (its systems and its own cash).
    sub_values: pd.DataFrame
    #: The fund's own cash (its split between sub-funds under 100%).
    fund_cash: pd.Series
    #: Per sub-fund, each system's share of that sub-fund after the last close, and its split at the last close.
    sub_final: dict[str, dict[str, float]]
    sub_targets: dict[str, dict[str, float]]


def run_nested(tree: FundTree, rule: FundRule, start: pd.Timestamp | None = None, deposit: float = 0.0,
               end: pd.Timestamp | None = None) -> NestedRun:
    """The fund over its sub-funds, through ``end`` (the whole calendar by default). As ``run_fund``: from ``start``
    on it holds money, the bars before only feed the lookbacks; ``deposit`` (per 1 of amount) arrives at the first
    close of every month and buys fund shares, so ``equity`` stays the fund's own performance.

    A deposit goes to the sub-funds by the fund's split that day and inside each by its split that day. On the fund's
    rebalance day each sub-fund is set to its share of the fund: one that rebalances too takes its own split, the
    others keep their mix (a deposit that day enters by the splits first). On a sub-fund's own rebalance day only its
    systems move. Every dollar entering or leaving a system pays its sub-fund's fee, once."""
    alone = tree.alone if end is None else tree.alone.loc[:end]
    empty = pd.Series(dtype=float)
    nothing = NestedRun(empty, [], {}, {}, 0.0, empty, empty, pd.DataFrame(), empty, pd.DataFrame(), empty, {}, {})
    if alone.empty:
        return nothing
    days = alone.index
    subs = tree.subs
    ids = [sub.id for sub in subs]
    systems = [list(sub.curves.columns) for sub in subs]
    fees = [sub.rule.fee_rate for sub in subs]
    outer = alone.pct_change().fillna(0.0)
    inner = [sub.curves.loc[:days[-1]].pct_change().fillna(0.0) for sub in subs]
    grow = [frame.to_numpy() for frame in inner]
    first = 0 if start is None else int(days.searchsorted(pd.Timestamp(start)))
    if first >= len(days):
        return nothing

    def outer_split(at: int) -> dict[str, float]:
        return split_on(outer, at, rule)

    def inner_split(i: int, at: int) -> np.ndarray:
        split = split_on(inner[i], at, subs[i].rule)
        return np.array([split[k] for k in systems[i]])

    # The opening split comes from the bars before the first day; none means each rule's opening split.
    at = first - 1 if first > 0 else -1
    shares = outer_split(at)
    held = [inner_split(i, at) * shares[sid] for i, sid in enumerate(ids)]
    sub_cash = [shares[sid] - float(h.sum()) for sid, h in zip(ids, held)]
    cash = 1.0 - sum(shares[sid] for sid in ids)

    keys = [member_key(sid, k) for i, sid in enumerate(ids) for k in systems[i]]
    member_rows, sub_rows, cash_rows, all_cash_rows = [], [], [], []

    def record() -> None:
        member_rows.append(np.concatenate(held) if held else np.array([]))
        sub_rows.append([float(h.sum()) + c for h, c in zip(held, sub_cash)])
        cash_rows.append(cash)
        all_cash_rows.append(cash + sum(sub_cash))

    record()
    values, money, paid = [1.0], [1.0], [1.0]
    units, put_in, spent = 1.0, 1.0, 0.0
    rebalances: list[Rebalance] = []
    for t in range(first + 1, len(days)):
        held = [h * (1 + g[t]) for h, g in zip(held, grow)]
        total = sum(float(h.sum()) for h in held) + sum(sub_cash) + cash
        arrives = deposit > 0 and is_month_start(days[t], days[t - 1])
        if arrives:
            if total > 0:
                units += deposit * units / total
            put_in += deposit
        outer_move = is_rebalance_day(days[t], days[t - 1], rule.rebalance)
        inner_move = [is_rebalance_day(days[t], days[t - 1], sub.rule.rebalance) for sub in subs]
        splits: dict[int, np.ndarray] = {}

        def split_of(i: int) -> np.ndarray:
            if i not in splits:
                splits[i] = inner_split(i, t)
            return splits[i]

        day_cost = 0.0
        if outer_move:
            shares = outer_split(t)
            before = [h.copy() for h in held]
            if arrives:
                # The deposit enters each sub-fund by the splits first; the rebalance then moves what it has to.
                for i, sid in enumerate(ids):
                    part = deposit * shares[sid]
                    split = split_of(i)
                    held[i] = held[i] + split * part
                    sub_cash[i] += part - float(split.sum()) * part
                cash += deposit - sum(deposit * shares[sid] for sid in ids)
            have = [float(h.sum()) + c for h, c in zip(held, sub_cash)]

            def wanted(whole: float) -> list[np.ndarray]:
                out = []
                for i, sid in enumerate(ids):
                    part = shares[sid] * whole
                    if inner_move[i] or have[i] <= 1e-15:
                        out.append(split_of(i) * part)
                    else:
                        out.append(held[i] * (part / have[i]))
                return out

            whole = sum(have) + cash
            day_cost = sum(fee * float(np.abs(w - b).sum()) for fee, w, b in zip(fees, wanted(whole), before))
            whole -= day_cost
            targets = wanted(whole)
            for i, sid in enumerate(ids):
                part = shares[sid] * whole
                sub_cash[i] = part - float(targets[i].sum())
            held = targets
            cash = whole - sum(shares[sid] * whole for sid in ids)
            rebalances.append(Rebalance(days[t], {sid: float(h.sum()) + c for sid, h, c in zip(ids, held, sub_cash)},
                                        cash + sum(sub_cash), day_cost))
        else:
            if arrives:
                shares = outer_split(t)
                cash += deposit
                for i, sid in enumerate(ids):
                    part = deposit * shares[sid]
                    cash -= part
                    if inner_move[i]:
                        sub_cash[i] += part  # its rebalance below takes it in
                        continue
                    split = split_of(i)
                    invested = part * float(split.sum())
                    day_cost += invested * fees[i]
                    held[i] = held[i] + split * part * (1 - fees[i])
                    sub_cash[i] += part - invested
            moved = []
            for i, sid in enumerate(ids):
                if not inner_move[i]:
                    continue
                inside = float(held[i].sum()) + sub_cash[i]
                split = split_of(i)
                cost = float(np.abs(split * inside - held[i]).sum()) * fees[i]
                inside -= cost
                day_cost += cost
                held[i] = split * inside
                sub_cash[i] = inside - float(held[i].sum())
                moved.append(sid)
            if moved:
                rebalances.append(Rebalance(days[t], {sid: float(h.sum()) + c for sid, h, c in zip(ids, held, sub_cash)},
                                            cash + sum(sub_cash), day_cost, tuple(moved)))
        spent += day_cost
        total = sum(float(h.sum()) for h in held) + sum(sub_cash) + cash
        values.append(total / units)
        money.append(total)
        paid.append(put_in)
        record()

    index = days[first:]
    last = sum(float(h.sum()) for h in held) + sum(sub_cash) + cash
    sub_totals = {sid: float(h.sum()) + c for sid, h, c in zip(ids, held, sub_cash)}
    final = {sid: v / last for sid, v in sub_totals.items()} if last > 0 else {sid: 0.0 for sid in ids}
    sub_final = {
        sid: ({k: float(v) / sub_totals[sid] for k, v in zip(systems[i], held[i])} if sub_totals[sid] > 0 else {k: 0.0 for k in systems[i]})
        for i, sid in enumerate(ids)
    }
    lastrow = len(days) - 1
    sub_targets = {sid: dict(zip(systems[i], inner_split(i, lastrow).tolist())) for i, sid in enumerate(ids)}
    return NestedRun(
        equity=pd.Series(values, index=index, name="fund"),
        rebalances=rebalances,
        final_weights=final,
        target_weights=outer_split(lastrow),
        cost=spent,
        value=pd.Series(money, index=index, name="value"),
        put_in=pd.Series(paid, index=index, name="put_in"),
        member_values=pd.DataFrame(member_rows, index=index, columns=keys),
        cash=pd.Series(all_cash_rows, index=index, name="cash"),
        sub_values=pd.DataFrame(sub_rows, index=index, columns=ids),
        fund_cash=pd.Series(cash_rows, index=index, name="fund_cash"),
        sub_final=sub_final,
        sub_targets=sub_targets,
    )


def nested_runner(tree: FundTree):
    """``robustness``'s ``run`` for a fund of sub-funds: its curves are ``tree.alone``, cut at a window's end."""
    def run(frame: pd.DataFrame, rule: FundRule, start=None):
        return run_nested(tree, rule, start, end=frame.index[-1] if len(frame) else None)
    return run
