import type { EquityPoint, MonthStart } from '#systems/types'

/** A start amount and the same deposit on the first bar of every new month after the first bar. */
export interface MoneyPlan {
  start: number
  monthly: number
}

export interface Money {
  putIn: number
  value: number
}

export const DEFAULT_START_AMOUNT = 1000

/** The plan of a system's settings; configs saved before the money settings existed get the defaults. */
export function planOf(config: { startAmount?: number; monthlyDeposit?: number }): MoneyPlan {
  const start = Number(config.startAmount)
  const monthly = Number(config.monthlyDeposit)
  return {
    start: Number.isFinite(start) && start > 0 ? start : DEFAULT_START_AMOUNT,
    monthly: Number.isFinite(monthly) && monthly > 0 ? monthly : 0,
  }
}

/** The money on every bar: with the plan's deposits, without any (the start amount only), and what was put in. */
export interface MoneyPoint {
  time: string | number
  value: number
  putIn: number
  without: number
}

/**
 * The plan's money along a curve. Each deposit grows with the curve from the bar it arrives on, minus what its
 * entry fill cost (`keep`, from the engine: what the run held then); the % metrics stay the curve's own.
 * Null when there is no curve, or when deposits are planned but the engine sent no month starts (an older engine,
 * or a benchmark that has none).
 */
export function moneySeries(curve: EquityPoint[], starts: MonthStart[] | undefined, plan: MoneyPlan): MoneyPoint[] | null {
  const first = curve[0]?.value
  if (first == null || !(first > 0)) return null
  const deposits = plan.monthly > 0 ? starts : []
  if (!deposits) return null
  const keep = new Map(deposits.map(start => [start.time, start.keep]))
  const out: MoneyPoint[] = []
  let value = plan.start
  let putIn = plan.start
  let previous = first
  for (const point of curve) {
    // A curve at zero holds nothing more to grow with: the money stays as it is.
    if (out.length && previous > 0) value *= point.value / previous
    const kept = keep.get(point.time)
    if (kept != null && out.length) {
      value += plan.monthly * kept
      putIn += plan.monthly
    }
    out.push({ time: point.time, value, putIn, without: plan.start * point.value / first })
    previous = point.value
  }
  return out
}

/** The money at the curve's end: the last point of `moneySeries`. */
export function moneyOf(curve: EquityPoint[], starts: MonthStart[] | undefined, plan: MoneyPlan): Money | null {
  const last = moneySeries(curve, starts, plan)?.at(-1)
  return last ? { putIn: last.putIn, value: last.value } : null
}
