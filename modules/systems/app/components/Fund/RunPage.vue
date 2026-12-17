<script setup lang="ts">
/** A fund's Backtest and Live pages: the same layout as a system's, with the fund's details beside its metrics. */
import { useFundsStore, type FundMode } from '#systems/stores/funds'
import { FUND_METHODS, usesPerformance } from '#systems/utils/funds'
import { useActiveView } from '#systems/composables/useActiveView'
import SystemsBacktestEquityChart from '#systems/components/Backtest/EquityChart.vue'
import SystemsBacktestMetricsTable from '#systems/components/Backtest/MetricsTable.vue'
import SystemsFundDetails from '#systems/components/Fund/Details.vue'
import type { Fund, FundMethod } from '#systems/types'

const props = defineProps<{ mode: FundMode }>()
const funds = useFundsStore()
const { fundId } = useActiveView()
const fund = computed(() => funds.byId(fundId.value))
/** A sub-fund runs by itself here, with its fund's money and dates. */
const parent = computed(() => funds.parentOf(fundId.value))
const state = computed(() => funds.stateFor(fundId.value, props.mode))
const result = computed(() => state.value.result)
const title = computed(() => props.mode === 'live' ? 'Live' : 'Backtest')
const hasCurve = computed(() => result.value?.strategies?.some(run => run.equityStrategy.length) ?? false)
const saveError = ref<string | null>(null)

function run() {
  if (fund.value) void funds.run(fund.value.id, props.mode)
}
/** Changing the rule here persists at once, like a system's Backtest pickers. The members do not run again. */
async function change(patch: Partial<Fund>) {
  if (!fund.value) return
  saveError.value = null
  try {
    await funds.save({ ...fund.value, ...patch })
    if (result.value) run()
  } catch (e) {
    saveError.value = String(e)
  }
}
onMounted(() => { void funds.load() })
</script>

<template>
  <div v-if="fund" class="qs-fund-run">
    <header class="qs-fund-run__head">
      <h1 class="qs-fund-run__title">{{ title }}</h1>
      <div class="qs-fund-run__controls">
        <label class="qs-fund-run__control"><span class="label">Method</span>
          <select class="select" :value="fund.method" :disabled="state.isRunning" @change="change({ method: ($event.target as HTMLSelectElement).value as FundMethod })">
            <option v-for="m in FUND_METHODS" :key="m.id" :value="m.id" :disabled="m.id === 'fixed' && !Object.keys(fund.fixedPct).length">{{ m.label }}</option>
          </select>
        </label>
        <label v-if="usesPerformance(fund.method)" class="qs-fund-run__control"><span class="label">Lookback</span>
          <select class="select" :value="fund.lookbackDays" :disabled="state.isRunning" @change="change({ lookbackDays: Number(($event.target as HTMLSelectElement).value) })">
            <option v-for="d in [30, 90, 180, 365]" :key="d" :value="d">{{ d }} days</option>
          </select>
        </label>
        <button class="btn btn-primary" :disabled="state.isRunning" @click="run">
          {{ state.isRunning ? (funds.runningKey === `${fund.id}:${mode}` ? 'Running…' : 'Queued…') : mode === 'live' ? 'Update' : 'Run Backtest' }}
        </button>
      </div>
    </header>

    <!-- The same track as a system's Backtest: a thin full-width bar, the step under it. -->
    <div v-if="state.isRunning" class="qs-fund-run__status">
      <div class="qs-fund-run__bar" role="progressbar" aria-label="Fund progress" :aria-valuenow="Math.round(state.progressValue * 100)" :aria-valuemin="0" :aria-valuemax="100">
        <div class="qs-fund-run__fill" :style="{ width: `${Math.round(state.progressValue * 100)}%` }" />
      </div>
      <span class="qs-fund-run__progress" role="status">{{ state.progressLabel || 'Working…' }}</span>
    </div>
    <p v-if="parent" class="qs-fund-run__note">
      {{ fund.name }} by itself, with the money and dates of <NuxtLink :to="`/algo/manual/funds/${parent.id}/${mode}`">{{ parent.name }}</NuxtLink>.
      Inside {{ parent.name }} it gets the part {{ parent.name }}'s method gives it.
    </p>
    <p v-if="state.error" class="qs-fund-run__error" role="alert">{{ state.error }}</p>
    <p v-if="saveError" class="qs-fund-run__error" role="alert">{{ saveError }}</p>

    <div v-if="result" class="qs-fund-run__results">
      <SystemsBacktestEquityChart v-if="hasCurve" :result="result" :money="result.fund.moneyCurve ?? null" class="qs-fund-run__chart" />
      <div v-else class="card qs-fund-run__chart qs-fund-run__empty">No equity data in this window.</div>
      <div class="qs-fund-run__grid">
        <SystemsBacktestMetricsTable :result="result" />
        <SystemsFundDetails :result="result" />
      </div>
    </div>
    <div v-else-if="!state.isRunning" class="qs-fund-run__empty card">
      {{ mode === 'live' ? 'Update to see today\'s split and how the fund has done since its live start.' : funds.holdsSubFunds(fund) ? 'Run a backtest to compare every split method between the sub-funds with Equal, and each sub-fund by itself.' : 'Run a backtest to compare every split method with Equal.' }}
    </div>
  </div>
  <div v-else-if="funds.loaded" class="qs-fund-run__empty card">This fund no longer exists.</div>
</template>

<style scoped>
.qs-fund-run { container: fund-run / inline-size; display: flex; flex-direction: column; gap: var(--qss-gap); height: 100%; min-height: 0; }
.qs-fund-run__head { flex-shrink: 0; display: flex; align-items: flex-end; justify-content: space-between; flex-wrap: wrap; gap: var(--qss-gap); min-width: 0; }
.qs-fund-run__title { margin: 0; font-size: var(--qss-text-title); font-weight: 600; letter-spacing: -.01em; }
.qs-fund-run__controls { display: flex; align-items: flex-end; flex-wrap: wrap; gap: var(--qss-gap-tight); min-width: 0; }
.qs-fund-run__control { display: flex; flex-direction: column; min-width: 130px; }
.qs-fund-run__status { flex: 0 0 26px; height: 26px; display: flex; flex-direction: column; gap: 4px; min-width: 0; font-size: 12px; line-height: 18px; color: var(--qs-text-secondary); }
.qs-fund-run__bar { flex: 0 0 4px; width: 100%; height: 4px; border-radius: 999px; background: var(--qs-bg-card); overflow: hidden; }
.qs-fund-run__fill { height: 100%; background: var(--qs-accent); transition: width 200ms ease; }
.qs-fund-run__progress { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.qs-fund-run__error { flex-shrink: 0; margin: 0; color: var(--qs-error); font-size: var(--qss-text-label); overflow-wrap: anywhere; }
.qs-fund-run__note { flex-shrink: 0; margin: 0; color: var(--qs-text-secondary); font-size: var(--qss-text-label); overflow-wrap: anywhere; }
.qs-fund-run__note a { color: var(--qs-accent); }
.qs-fund-run__results { flex: 1; min-height: 0; display: flex; flex-direction: column; gap: var(--qss-gap); }
.qs-fund-run__chart { flex: 1 1 0; min-height: clamp(180px, calc(100% - 272px), 230px); }
.qs-fund-run__grid { flex: 0 1 312px; min-height: 260px; display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--qss-gap); }
.qs-fund-run__grid > * { min-width: 0; min-height: 0; overflow: auto; }
.qs-fund-run__empty { flex: 1; display: flex; align-items: center; justify-content: center; padding: var(--qss-panel-pad); font-size: var(--qss-text-label); color: var(--qs-text-muted); text-align: center; }
@container fund-run (max-width: 620px) {
  .qs-fund-run__grid { grid-template-columns: 1fr; grid-template-rows: repeat(2, minmax(260px, 1fr)); flex: 0 0 540px; }
  .qs-fund-run__results { overflow-y: auto; }
}
</style>
