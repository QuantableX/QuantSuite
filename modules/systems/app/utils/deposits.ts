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

/**
 * What a curve made of the plan's money. Each deposit grows with the curve from the bar it arrives on, minus what
 * its entry fill cost (`keep`, from the engine: what the run held then); the % metrics stay the curve's own.
 * Null when there is no curve, or when deposits are planned but the engine sent no month starts (an older engine,
 * or a benchmark that has none).
 */
export function moneyOf(curve: EquityPoint[], starts: MonthStart[] | undefined, plan: MoneyPlan): Money | null {
  const first = curve[0]?.value
  const last = curve.at(-1)?.value
  if (first == null || last == null || !(first > 0)) return null
  const deposits = plan.monthly > 0 ? starts : []
  if (!deposits) return null
  const at = new Map(curve.map(point => [point.time, point.value]))
  let value = plan.start * last / first
  for (const start of deposits) {
    const then = at.get(start.time)
    const kept = plan.monthly * start.keep
    // A curve at zero holds nothing more to grow with: the money stays as it came.
    value += then != null && then > 0 ? kept * last / then : kept
  }
  return { putIn: plan.start + plan.monthly * deposits.length, value }
}
