<script setup lang="ts">
import type { BacktestResult } from '#systems/types'
import { moneySeries, type MoneyPlan } from '#systems/utils/deposits'
import SystemsBacktestEquityChart from '#systems/components/Backtest/EquityChart.vue'
import SystemsBacktestMetricsTable from '#systems/components/Backtest/MetricsTable.vue'
import SystemsBacktestForcedRotations from '#systems/components/Backtest/ForcedRotations.vue'

const props = defineProps<{ result: BacktestResult; emptyMessage?: string; plan?: MoneyPlan }>()
/** The primary run's money for the chart's Money view. */
const money = computed(() => props.plan ? moneySeries(props.result.equityStrategy, props.result.monthStarts, props.plan) : null)
const hasCurve = computed(() => props.result.strategies?.some(run => run.equityStrategy.length) ?? !!props.result.equityStrategy.length)
</script>

<template>
  <div class="qs-results">
    <SystemsBacktestEquityChart v-if="hasCurve" :result="result" :money="money" class="qs-results__chart" />
    <div v-else class="card qs-results__chart qs-results__empty">{{ emptyMessage ?? 'No equity data in this window.' }}</div>
    <div class="qs-results__grid">
      <slot name="overview"><SystemsBacktestMetricsTable :result="result" :plan="plan" /></slot>
      <SystemsBacktestForcedRotations :result="result" />
    </div>
  </div>
</template>

<style scoped>
/* Both views share a flexible details row. Reserve room for all eight metric
   rows and the horizontal scrollbar; the chart takes the remaining height. */
.qs-results { container: result-panels / inline-size; display: flex; flex-direction: column; flex: 1; min-height: 0; gap: var(--qss-gap); }
.qs-results__chart { flex: 1 1 0; min-height: clamp(180px, calc(100% - 272px), 230px); }
.qs-results__grid { flex: 0 1 312px; min-height: 260px; display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--qss-gap); }
.qs-results__grid > * { min-width: 0; min-height: 0; overflow: auto; }
.qs-results__empty { display: flex; align-items: center; justify-content: center; padding: var(--qss-panel-pad); font-size: var(--qss-text-section); color: var(--qs-text-muted); }
@container result-panels (max-width: 620px) {
  .qs-results__grid { grid-template-columns: 1fr; grid-template-rows: repeat(2, minmax(260px, 1fr)); flex: 0 0 660px; }
}
</style>
