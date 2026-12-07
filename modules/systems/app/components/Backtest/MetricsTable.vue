<script setup lang="ts">
import { formatMoney } from '@quantsuite/core'
import type { BacktestResult, PerformanceMetrics, StrategyRun } from '#systems/types'
import { moneyOf, type Money, type MoneyPlan } from '#systems/utils/deposits'

/** `plan`: the system's start amount and monthly deposit, turned into money for every column. A fund's runs bring
 *  their own money (its simulation splits the deposits), so the fund passes none. */
const props = defineProps<{ result: BacktestResult; strategyOnly?: boolean; plan?: MoneyPlan }>()

type Fmt = 'mult' | 'pct' | 'ratio'
/** `mult` compares against 1.0 (break-even), `sign` against 0. */
type Tone = 'mult' | 'sign'

const rows: {
  key: keyof PerformanceMetrics
  label: string
  fmt: Fmt
  tone?: Tone
  highlight?: boolean
}[] = [
  { key: 'netReturnMultiplier', label: 'Net Return', fmt: 'mult', tone: 'mult', highlight: true },
  { key: 'maxDrawdownPct', label: 'Max Drawdown', fmt: 'pct' },
  { key: 'sharpe', label: 'Sharpe', fmt: 'ratio' },
  { key: 'sortino', label: 'Sortino', fmt: 'ratio' },
  { key: 'omega', label: 'Omega', fmt: 'ratio' },
  { key: 'meanAllPct', label: 'Mean Return', fmt: 'pct', tone: 'sign' },
  { key: 'stddevAllPct', label: 'Volatility', fmt: 'pct' },
  { key: 'cagrPct', label: 'CAGR', fmt: 'pct', tone: 'sign' },
]

interface Column {
  key: string
  label: string
  metrics: PerformanceMetrics
  strong?: boolean
  /** A trend key such as `dcl_opt`, set like the sidebar's chips. */
  kind?: boolean
  title?: string
  /** Null where it cannot be told: deposits planned but no month starts from the engine. */
  money: Money | null
}

/** Indicator runs go by their key, as the sidebar's Trend and Compare chips
 *  name them; EMA and aggregates keep the engine label with their settings. */
function isKeyed(run: StrategyRun): boolean {
  return !('fund' in props.result) && run.key !== 'ema_cross' && run.key !== 'aggregate'
}

const columns = computed<Column[]>(() => {
  const plan = props.plan
  const money = (curve: BacktestResult['equityStrategy'] | undefined, starts: StrategyRun['monthStarts']) =>
    plan && curve ? moneyOf(curve, starts, plan) : null
  if (props.strategyOnly) {
    return [{ key: 'strategy', label: 'Strategy', metrics: props.result.metricsStrategy, strong: true,
      money: money(props.result.equityStrategy, props.result.monthStarts) }]
  }

  // One column per trend signal, the configured indicator first and tinted;
  // a lone run keeps the plain "Strategy" heading.
  const runs = props.result.strategies ?? []
  const named = runs.length > 1 || !!props.result.skippedStrategies?.length
  const cols: Column[] = runs.map((run, i) => ({
    key: `strategy:${run.key}`,
    label: !named ? 'Strategy' : isKeyed(run) ? run.key : run.label,
    metrics: run.metricsStrategy,
    strong: i === 0,
    kind: named && isKeyed(run),
    title: run.label,
    money: run.money ?? money(run.equityStrategy, run.monthStarts),
  }))
  for (const [name, m] of Object.entries(props.result.metricsBenchmarks)) {
    // No month starts for a benchmark: its money shows without deposits only.
    cols.push({ key: `bench:${name}`, label: name, metrics: m, money: money(props.result.benchmarks[name], undefined) })
  }
  for (const [sym, m] of Object.entries(props.result.metricsBuyAndHold)) {
    cols.push({ key: `bh:${sym}`, label: `B&H ${sym}`, metrics: m,
      money: money(props.result.buyAndHold[sym], props.result.buyAndHoldMonthStarts?.[sym]) })
  }
  return cols
})

/** Every column starts with the same money; the first that can tell says how much. */
const putIn = computed(() => columns.value.find(c => c.money)?.money?.putIn ?? null)
/** The money at the end, deposits included, and that minus the money put in. */
const moneyRows: { key: 'value' | 'profit'; label: string }[] = [
  { key: 'value', label: 'Value' },
  { key: 'profit', label: 'Profit' },
]

function cash(c: Column, key: 'value' | 'profit'): number | null {
  if (!c.money) return null
  return key === 'value' ? c.money.value : c.money.value - c.money.putIn
}

function dollars(value: number | null, signed = false): string {
  if (value === null || !Number.isFinite(value)) return '—'
  return formatMoney(value, 'USD', { minimumFractionDigits: 2, maximumFractionDigits: 2, ...(signed ? { signDisplay: 'exceptZero' } : {}) })
}

function onTableWheel(event: WheelEvent) {
  // Preserve zoom and native horizontal trackpad / Shift-wheel gestures.
  if (event.ctrlKey || event.shiftKey || Math.abs(event.deltaX) >= Math.abs(event.deltaY)) return

  const container = event.currentTarget as HTMLElement
  const maxScroll = container.scrollWidth - container.clientWidth
  if (maxScroll <= 0) return

  const unit = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? container.clientWidth : 1
  const nextScroll = Math.max(0, Math.min(maxScroll, container.scrollLeft + event.deltaY * unit))
  // Keep wheel gestures inside the horizontal table, including at its edges.
  event.preventDefault()
  container.scrollLeft = nextScroll
}

function fmt(value: number | null | undefined, kind: Fmt): string {
  if (value === null || value === undefined || Number.isNaN(value)) return '—'
  if (kind === 'mult') return `${value.toFixed(2)}×`
  if (kind === 'pct') return `${value.toFixed(2)}%`
  return value.toFixed(2)
}

function tone(value: number | null | undefined, kind?: Tone): string {
  if (!kind || value === null || value === undefined || Number.isNaN(value)) return ''
  const pivot = kind === 'mult' ? 1 : 0
  if (value > pivot) return 'qs-metrics__val--up'
  if (value < pivot) return 'qs-metrics__val--down'
  return ''
}
</script>

<template>
  <div class="card qs-metrics">
    <div class="qs-metrics__head">
      <h3 class="qs-metrics__title">Performance Metrics</h3>
      <span v-if="putIn !== null" class="qs-metrics__putin">Put in <b class="mono">{{ dollars(putIn) }}</b></span>
    </div>
    <div class="qs-metrics__scroll" @wheel="onTableWheel">
      <table class="qs-metrics__table">
        <thead>
          <tr>
            <th class="qs-metrics__rowlabel" />
            <th
              v-for="c in columns"
              :key="c.key"
              class="qs-metrics__col"
              :class="{ 'qs-metrics__col--strong': c.strong, 'qs-metrics__col--kind mono': c.kind }"
              :title="c.title"
            >
              {{ c.label }}
            </th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="row in rows" :key="row.key" :class="{ 'qs-metrics__row--highlight': row.highlight }">
            <th class="qs-metrics__rowlabel">{{ row.label }}</th>
            <td
              v-for="c in columns"
              :key="`${row.key}-${c.key}`"
              class="qs-metrics__val mono"
              :class="[{ 'qs-metrics__val--strong': c.strong }, tone(c.metrics[row.key], row.tone)]"
            >
              {{ fmt(c.metrics[row.key], row.fmt) }}
            </td>
          </tr>
          <template v-if="putIn !== null">
            <tr v-for="row in moneyRows" :key="row.key">
              <th class="qs-metrics__rowlabel">{{ row.label }}</th>
              <td
                v-for="c in columns"
                :key="`${row.key}-${c.key}`"
                class="qs-metrics__val mono"
                :class="[{ 'qs-metrics__val--strong': c.strong }, row.key === 'profit' ? tone(cash(c, 'profit'), 'sign') : '']"
              >
                {{ dollars(cash(c, row.key), row.key === 'profit') }}
              </td>
            </tr>
          </template>
        </tbody>
      </table>
    </div>
  </div>
</template>

<style scoped>
.qs-metrics {
  display: flex;
  flex-direction: column;
  min-height: 0;
  padding: var(--qss-panel-pad);
}

.qs-metrics__head {
  flex-shrink: 0;
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: var(--qss-gap);
  margin: 0 0 var(--qss-gap-tight);
  min-width: 0;
}

.qs-metrics__title {
  margin: 0;
  font-size: var(--qss-text-section);
  font-weight: 600;
}

.qs-metrics__putin {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: var(--qss-text-label);
  color: var(--qs-text-muted);
}

.qs-metrics__putin b {
  margin-left: 4px;
  font-weight: 500;
  color: var(--qs-text);
}

.qs-metrics__scroll {
  flex: 1;
  min-height: 0;
  overflow-x: auto;
  overflow-y: hidden;
  overscroll-behavior: contain;
}

.qs-metrics__table {
  width: 100%;
  height: 100%;
  border-collapse: collapse;
  font-size: var(--qss-text-label);
  font-variant-numeric: tabular-nums;
  /* Ten rows with the money: they still fit the 260px a small window leaves; with room to spare they spread out. */
  line-height: 18px;
}

.qs-metrics__col,
.qs-metrics__rowlabel {
  padding: 0 10px;
  text-align: right;
  color: var(--qs-text-secondary);
  font-weight: 500;
  white-space: nowrap;
}

.qs-metrics__col {
  font-size: var(--qss-text-meta);
  font-weight: 500;
  border-bottom: 1px solid var(--qs-border);
}

.qs-metrics__rowlabel {
  text-align: left;
  position: sticky;
  left: 0;
  z-index: 1;
  background: var(--qss-bg-raised);
}

/* The strategy column is what every other column is read against, so it gets a
   standing tint instead of relying on weight alone. */
.qs-metrics__col--strong,
.qs-metrics__val--strong {
  color: var(--qs-text);
  background: color-mix(in srgb, var(--qs-accent) 10%, transparent);
}

.qs-metrics__val {
  padding: 0 10px;
  text-align: right;
  color: var(--qs-text-secondary);
  border-top: 1px solid var(--qs-border-subtle);
}

.qs-metrics__table tbody tr:hover .qs-metrics__val {
  background: var(--qs-bg-hover);
}

.qs-metrics__table tbody tr:hover .qs-metrics__val--strong {
  background: color-mix(in srgb, var(--qs-accent) 10%, var(--qs-bg-hover));
}

.qs-metrics__val--up {
  color: var(--qs-success);
}

.qs-metrics__val--down {
  color: var(--qs-error);
}

.qs-metrics__row--highlight .qs-metrics__val,
.qs-metrics__row--highlight .qs-metrics__rowlabel {
  font-weight: 600;
}

.qs-metrics__row--highlight .qs-metrics__rowlabel {
  color: var(--qs-text);
}
</style>
