<script setup lang="ts">
import { ChevronRight, NotebookPen } from 'lucide-vue-next'
import { useAppStore } from '#systems/stores/app'
import { useSystemsStore } from '#systems/stores/systems'
import { useConfigStore } from '#systems/stores/config'
import { useLiveStore } from '#systems/stores/live'
import { useBacktestStore } from '#systems/stores/backtest'
import { useActiveView } from '#systems/composables/useActiveView'
import { aggregateName, useIndicatorOptions } from '#systems/composables/useIndicatorOptions'
import { sortByOptions } from '#systems/utils/indicatorOptions'
import { effectiveCadence, matchesMarket } from '#systems/utils/systemMode'
import { planOf } from '#systems/utils/deposits'
import { money } from '#systems/utils/funds'
import RobustnessPanel from '#systems/components/Layout/RobustnessPanel.vue'
import NotesDialog from '#systems/components/Layout/NotesDialog.vue'

const app = useAppStore()
const systems = useSystemsStore()
const config = useConfigStore()
const live = useLiveStore()
const backtest = useBacktestStore()
const { systemId, view } = useActiveView()

const system = computed(() => systems.byId(systemId.value))
const cfg = computed(() => config.get(systemId.value))
const plan = computed(() => planOf(cfg.value))
const trendLabel = computed(() => {
  const ind = cfg.value.indicator
  const trend = ind.trend ?? 'ema_cross'
  if (trend === 'ema_cross') return `EMA ${ind.emaCross.fastLength}/${ind.emaCross.slowLength}`
  if (trend === 'aggregate') return aggregateName((ind.aggregate ?? []).length)
  return trend
})
// The members read in the pickers' order, not the stored one: a list keeps the
// order of its last edit, so an aggregate and a comparison of the same
// indicators could otherwise disagree.
const { options, compareOptions } = useIndicatorOptions(() => cfg.value)
/** An aggregate's members, listed under its row like Compare's. */
const trendMembers = computed(() =>
  cfg.value.indicator.trend === 'aggregate' ? sortByOptions(cfg.value.indicator.aggregate ?? [], options.value) : [])
const compareChips = computed(() => sortByOptions(cfg.value.compareTrends ?? [], compareOptions.value))
const marketMembers = computed(() => {
  const ind = cfg.value.marketIndicator
  return cfg.value.marketFilter && ind?.trend === 'aggregate' ? sortByOptions(ind.aggregate ?? [], options.value) : []
})
const marketLabel = computed(() => {
  if (!cfg.value.marketFilter) return 'off'
  const ind = cfg.value.marketIndicator
  if (!ind) return 'Same as ranking'
  if (ind.trend === 'total_breakout') return 'Breakout'
  if (ind.trend === 'ema_cross') return `EMA ${ind.emaCross.fastLength}/${ind.emaCross.slowLength}`
  if (ind.trend === 'aggregate') return aggregateName(ind.aggregate.length)
  return ind.trend
})

type GroupKey = 'trend' | 'compare' | 'market'
interface Group { key: GroupKey; label: string; value: string; members: string[]; muted: boolean }
/** Rows with several values: the row counts them, a click lists them one per line. */
const groups = computed(() => {
  const rows: Group[] = [{ key: 'trend', label: 'Trend', value: trendLabel.value, members: trendMembers.value, muted: false }]
  if (view.value !== 'live' && cfg.value.compareTrends?.length) {
    rows.push({ key: 'compare', label: 'Compare', value: String(cfg.value.compareTrends.length), members: compareChips.value, muted: false })
  }
  if (cfg.value.mode !== 'single_asset') {
    rows.push({ key: 'market', label: 'TOTAL filter', value: marketLabel.value, members: marketMembers.value, muted: !cfg.value.marketFilter })
  }
  return rows
})
const open = reactive<Record<GroupKey, boolean>>({ trend: false, compare: false, market: false })
/** The saved settings once loaded: the robustness verdict is matched against them. */
const loadedCfg = computed(() => config.configBySystem[systemId.value] ?? null)
const engineRunning = computed(() => app.engineStatus.status === 'running')

const liveState = computed(() => live.stateFor(systemId.value))
const btState = computed(() => backtest.stateFor(systemId.value))
const liveResult = computed(() => liveState.value.result && matchesMarket(liveState.value.result, cfg.value) ? liveState.value.result : null)
// Keep actionable engine notes; the standard candle-close rule is already understood.
const notes = computed(() => (view.value === 'live' ? liveResult.value?.tracking?.notes ?? [] : btState.value.notes)
  .filter(note => note !== 'Only confirmed candle closes are included in this backtest.'))
const notesSource = computed(() => view.value === 'live' ? 'From the live evaluation' : 'From the last backtest')

// The Notes button, pinned to the panel's bottom: the engine's notes and the user's own.
const notesOpen = ref(false)
</script>

<template>
  <div class="qs-context">
    <section class="qs-context__section">
      <span class="label">Strategy</span>
      <div class="qs-context__system">
        <span v-if="system?.short" class="qs-context__short">{{ system.short }}</span>
        <span class="qs-context__name" :title="system?.name">{{ system?.name }}</span>
      </div>
      <p class="qs-context__desc">{{ system?.description }}</p>
      <span class="qs-context__desc">{{ cfg.mode === 'single_asset' ? 'Single Asset' : 'Evaluation Rotation System' }}</span>
    </section>

    <RobustnessPanel v-if="systemId" :system-id="systemId" :config="loadedCfg" />

    <section class="qs-context__section">
      <span class="label">Engine</span>
      <div class="qs-context__row">
        <span>Status</span>
        <span :class="engineRunning ? 'qs-ok' : 'qs-muted'">{{ engineRunning ? 'running' : 'stopped' }}</span>
      </div>
      <div v-if="cfg.mode !== 'single_asset'" class="qs-context__row">
        <span>Ranking</span>
        <span class="mono">{{ cfg.rankingSource }} · {{ cfg.rankingResolution }}</span>
      </div>
      <template v-if="cfg.mode === 'single_asset'">
        <div class="qs-context__row"><span>Exchange</span><span>{{ cfg.singleAsset.exchange }}</span></div>
        <div class="qs-context__row"><span>Pair</span><span class="mono">{{ cfg.singleAsset.pair }}</span></div>
        <div class="qs-context__row"><span>Positions</span><span>{{ cfg.singleAsset.direction === 'long_short' ? 'Long/Short' : 'Long/Cash' }}</span></div>
      </template>
      <div v-for="group in groups" :key="group.key" class="qs-context__group">
        <button v-if="group.members.length" type="button" class="qs-context__row qs-context__toggle"
          :aria-expanded="open[group.key]" @click="open[group.key] = !open[group.key]">
          <span class="qs-context__toggle-label">
            {{ group.label }}
            <ChevronRight class="qs-context__chevron" :class="{ 'qs-context__chevron--open': open[group.key] }" :size="12" />
          </span>
          <span class="mono qs-context__value" :class="{ 'qs-muted': group.muted }" :title="group.value">{{ group.value }}</span>
        </button>
        <div v-else class="qs-context__row">
          <span>{{ group.label }}</span>
          <span class="mono qs-context__value" :class="{ 'qs-muted': group.muted }" :title="group.value">{{ group.value }}</span>
        </div>
        <ul v-if="group.members.length && open[group.key]" class="qs-context__members">
          <li v-for="kind in group.members" :key="kind" class="mono" :title="kind">{{ kind }}</li>
        </ul>
      </div>
    </section>

    <!-- Live context -->
    <section v-if="view === 'live'" class="qs-context__section">
      <span class="label">{{ cfg.mode === 'single_asset' ? 'Next position' : 'Best Asset' }}</span>
      <div v-if="liveResult?.best" class="qs-context__best">{{ liveResult.best }}</div>
      <p v-else class="qs-context__desc">Run a live evaluation to see the confirmed signal.</p>
      <div v-if="liveResult?.marketFilter?.enabled" class="qs-context__row">
        <span>TOTAL</span>
        <span :class="liveResult.marketFilter.bullish ? 'qs-ok' : 'qs-bad'">
          {{ liveResult.marketFilter.bullish ? 'bullish' : 'bearish · USD only' }}
        </span>
      </div>
    </section>

    <section v-if="view === 'live'" class="qs-context__section">
      <span class="label">Live Window</span>
      <div class="qs-context__row"><span>Start</span><span class="mono">{{ cfg.liveStartDate }}</span></div>
      <div class="qs-context__row"><span>End</span><span>Today (UTC)</span></div>
      <div class="qs-context__row"><span>{{ cfg.mode === 'single_asset' ? 'Timeframe' : 'Cadence' }}</span><span class="mono">{{ effectiveCadence(cfg) }}</span></div>
      <div class="qs-context__row"><span>Fee</span><span class="mono">{{ (cfg.feeRate * 100).toFixed(2) }}%</span></div>
      <div class="qs-context__row"><span>Start amount</span><span class="mono">{{ money(plan.start) }}</span></div>
      <div class="qs-context__row"><span>Monthly deposit</span><span class="mono">{{ money(plan.monthly) }}</span></div>
    </section>

    <!-- Backtest context -->
    <section v-if="view === 'backtest'" class="qs-context__section">
      <span class="label">Run Window</span>
      <div class="qs-context__row"><span>Start</span><span class="mono">{{ cfg.startDate }}</span></div>
      <div class="qs-context__row"><span>End</span><span class="mono">{{ cfg.endDate }}</span></div>
      <div class="qs-context__row"><span>{{ cfg.mode === 'single_asset' ? 'Timeframe' : 'Cadence' }}</span><span class="mono">{{ effectiveCadence(cfg) }}</span></div>
      <div class="qs-context__row"><span>Fee</span><span class="mono">{{ (cfg.feeRate * 100).toFixed(2) }}%</span></div>
      <div class="qs-context__row"><span>Start amount</span><span class="mono">{{ money(plan.start) }}</span></div>
      <div class="qs-context__row"><span>Monthly deposit</span><span class="mono">{{ money(plan.monthly) }}</span></div>
    </section>
  </div>
  <!-- A second root in the panel's scrolling body, pinned to its bottom. -->
  <div v-if="systemId" class="qs-context__footer">
    <button type="button" class="btn qs-context__notes" @click="notesOpen = true">
      <NotebookPen :size="14" aria-hidden="true" />
      <span>Notes</span>
      <span v-if="notes.length" class="qs-context__count" :aria-label="`${notes.length} from the engine`">{{ notes.length }}</span>
    </button>
    <NotesDialog v-if="notesOpen" :system-id="systemId" :name="system?.name ?? ''" :engine-notes="notes" :source="notesSource" @close="notesOpen = false" />
  </div>
</template>

<style scoped>
.qs-context {
  display: flex;
  flex: 1 0 auto;
  flex-direction: column;
  padding: 18px 16px;
  gap: 18px;
}

/* The panel body scrolls; the Notes button stays at its bottom edge. */
.qs-context__footer {
  position: sticky;
  bottom: 0;
  z-index: 1;
  flex-shrink: 0;
  padding: 10px 16px;
  border-top: 1px solid var(--qss-border-subtle);
  background: var(--qss-module-chrome, var(--qss-bg-raised));
}

/* Centered like the rail's New strategy button. */
.qs-context__notes {
  width: 100%;
  height: 32px;
  justify-content: center;
  gap: 6px;
  padding: 0 14px;
  font-size: 11px;
}

.qs-context__count {
  min-width: 16px;
  padding: 0 5px;
  border-radius: 999px;
  background: var(--qs-bg-hover);
  font-size: 10px;
  line-height: 16px;
  font-variant-numeric: tabular-nums;
  color: var(--qs-text-secondary);
}

.qs-context__section {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.qs-context__system {
  display: flex;
  flex-direction: column;
  gap: 2px;
}

.qs-context__short {
  overflow-wrap: anywhere;
  font-weight: 700;
  font-size: 12px;
  color: var(--qs-accent);
}

.qs-context__name {
  font-size: 13px;
  color: var(--qs-text);
}

.qs-context__desc {
  margin: 0;
  font-size: 12px;
  color: var(--qs-text-muted);
  line-height: 1.5;
}

.qs-context__row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  font-size: 12px;
  color: var(--qs-text-secondary);
}

/* A label with several values: the row counts them, a click lists them. */
.qs-context__group {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.qs-context__toggle {
  width: 100%;
  padding: 0;
  border: 0;
  background: none;
  font-family: inherit;
  text-align: left;
  cursor: pointer;
}

.qs-context__toggle:hover {
  color: var(--qs-text);
}

.qs-context__toggle:focus-visible {
  outline: 1px solid var(--qs-accent);
  outline-offset: 2px;
  border-radius: 2px;
}

.qs-context__toggle-label {
  display: inline-flex;
  flex-shrink: 0;
  align-items: center;
  gap: 4px;
}

.qs-context__chevron {
  flex-shrink: 0;
  color: var(--qs-text-muted);
  transition: transform 120ms ease;
}

.qs-context__chevron--open {
  transform: rotate(90deg);
}

.qs-context__members {
  display: flex;
  flex-direction: column;
  margin: 0;
  padding: 0 0 0 8px;
  border-left: 1px solid var(--qs-border-subtle);
  list-style: none;
}

.qs-context__members li {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 11px;
  line-height: 20px;
  color: var(--qs-text-secondary);
}

.qs-context__value {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  text-align: right;
}

.qs-ok {
  color: var(--qs-success);
}

.qs-muted {
  color: var(--qs-text-muted);
}

.qs-bad {
  color: var(--qs-error);
}

.qs-context__best {
  font-size: 28px;
  font-weight: 700;
  letter-spacing: 0.02em;
  color: var(--qs-text);
}
</style>
