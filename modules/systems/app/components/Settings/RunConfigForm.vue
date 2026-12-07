<script setup lang="ts">
import { paramDiff, paramProblems, type ParamValues } from '@quantsuite/ui'
import type { SmitheryCatalogEntry } from '@quantsuite/core'
import { useConfigStore } from '#systems/stores/config'
import { liveToday } from '#systems/utils/liveTracking'
import { DEFAULT_START_AMOUNT } from '#systems/utils/deposits'
import { useIndicatorOptions } from '#systems/composables/useIndicatorOptions'
import SystemsSettingsMarketFilterSelect from '#systems/components/Settings/MarketFilterSelect.vue'
import SystemsSettingsSingleAssetForm from '#systems/components/Settings/SingleAssetForm.vue'
import type { Cadence, PortfolioSettings, PortfolioWeighting, PriceSource, RankingResolution, RankingSource, RunConfig, TrendKind } from '#systems/types'

const props = defineProps<{ systemId: string }>()
const config = useConfigStore()

const cfg = computed(() => config.get(props.systemId))
const { catalog, scoreTrack, options: memberOptions, trendOptions } = useIndicatorOptions(() => cfg.value)

const trend = computed(() => cfg.value.indicator.trend ?? 'ema_cross')
const members = computed(() => cfg.value.indicator.aggregate ?? [])
// The EMA band's lengths matter when the EMA cross is the signal or votes
// in the aggregate.
const emaInUse = computed(() => trend.value === 'ema_cross' || (trend.value === 'aggregate' && members.value.includes('ema_cross')))

function setAggregate(aggregate: TrendKind[]) {
  const current = config.get(props.systemId)
  config.update(props.systemId, { indicator: { ...current.indicator, aggregate } })
}

function set<K extends keyof RunConfig>(key: K, value: RunConfig[K]) {
  config.update(props.systemId, { [key]: value } as Partial<RunConfig>)
}

/** Portfolio mode's settings, with the proposed defaults shown before it is first switched on. */
const PORTFOLIO_DEFAULTS: PortfolioSettings = { enabled: false, positions: 0, weighting: 'equal', notTrending: 'withUsd', rebalance: 'onChange' }
const portfolio = computed<PortfolioSettings>(() => ({ ...PORTFOLIO_DEFAULTS, ...(cfg.value.portfolio ?? {}) }))

function setPortfolio(change: Partial<PortfolioSettings>) {
  set('portfolio', { ...portfolio.value, ...change })
}

/** A fixed number of positions never exceeds Top N (the store refuses that). */
function setTopN(n: number) {
  set('topN', n)
  if (cfg.value.portfolio && portfolio.value.positions > n) setPortfolio({ positions: n })
}

function setEma<K extends keyof RunConfig['indicator']['emaCross']>(
  key: K,
  value: RunConfig['indicator']['emaCross'][K],
) {
  const current = config.get(props.systemId)
  config.update(props.systemId, {
    indicator: {
      ...current.indicator,
      emaCross: { ...current.indicator.emaCross, [key]: value },
    },
  })
}

/** The Smithery indicators this config runs — the trend, or the aggregate's
 *  members — each with its catalog entry (schema + the version's params). */
const tunable = computed(() => {
  const keys = trend.value === 'aggregate' ? members.value : [trend.value]
  return keys
    .filter(key => key !== 'ema_cross' && key !== 'aggregate')
    .map(key => ({ key, entry: catalog.indicators.find(ind => ind.key === key) ?? null }))
})

function paramValues(key: string, entry: SmitheryCatalogEntry): ParamValues {
  return { ...(entry.params ?? {}), ...(cfg.value.indicator.params?.[key] ?? {}) }
}

function paramIssues(key: string, entry: SmitheryCatalogEntry): number {
  return Object.keys(paramProblems(entry.schema ?? {}, paramValues(key, entry))).length
}

/** Store only what differs from the version; nothing left = no override
 *  (and no `params` at all), so an untouched config saves unchanged. */
function setParams(key: string, values: ParamValues, entry: SmitheryCatalogEntry) {
  const current = config.get(props.systemId)
  const params = { ...(current.indicator.params ?? {}) }
  const diff = paramDiff(values, entry.params ?? {})
  if (Object.keys(diff).length) params[key] = diff
  else delete params[key]
  const { params: _previous, ...indicator } = current.indicator
  config.update(props.systemId, { indicator: Object.keys(params).length ? { ...indicator, params } : indicator })
}

function setTrend(value: TrendKind) {
  const current = config.get(props.systemId)
  config.update(props.systemId, {
    indicator: { ...current.indicator, trend: value },
  })
}

const cadences: Cadence[] = ['1h', '4h', '12h', 'daily', 'weekly', 'monthly']
const sources: RankingSource[] = ['auto', 'cmc', 'local']
const resolutions: { value: RankingResolution; label: string }[] = [
  { value: 'daily', label: 'Daily (previous day)' },
  { value: 'weekly', label: 'Weekly (Sunday)' },
]
const priceSources: PriceSource[] = ['close', 'open', 'high', 'low', 'hl2', 'hlc3', 'ohlc4']

const feePct = computed({
  get: () => +(cfg.value.feeRate * 100).toFixed(4),
  set: v => set('feeRate', (Number(v) || 0) / 100),
})
const slipPct = computed({
  get: () => +(cfg.value.slippageRate * 100).toFixed(4),
  set: v => set('slippageRate', (Number(v) || 0) / 100),
})
</script>

<template>
  <div class="card qs-form">
    <h2 class="qs-form__heading">Run Configuration</h2>

    <div class="qs-form__section qs-form__section--universe">
      <span class="qs-form__legend">{{ cfg.mode === 'single_asset' ? 'Single Asset' : 'Coin Selection' }}</span>
      <SystemsSettingsSingleAssetForm v-if="cfg.mode === 'single_asset'" :model-value="cfg.singleAsset" @update:model-value="set('singleAsset', $event)" />
      <div v-else class="qs-form__grid">
        <div>
          <label class="label">Top N</label>
          <input class="input mono" type="number" min="2" max="1000"
            :value="cfg.topN" @input="setTopN(Math.max(2, Number(($event.target as HTMLInputElement).value) || 0))" />
        </div>
        <div>
          <label class="label">Exclude Top N</label>
          <input class="input mono" type="number" min="0" max="999"
            :value="cfg.excludeTopN" @input="set('excludeTopN', Math.max(0, Number(($event.target as HTMLInputElement).value) || 0))" />
        </div>
        <div>
          <label class="label">Rotation Cadence</label>
          <select class="select" :value="cfg.cadence" @change="set('cadence', ($event.target as HTMLSelectElement).value as Cadence)">
            <option v-for="c in cadences" :key="c" :value="c">{{ c }}</option>
          </select>
        </div>
        <div>
          <label class="label">Ranking Source</label>
          <select class="select" :value="cfg.rankingSource" @change="set('rankingSource', ($event.target as HTMLSelectElement).value as RankingSource)">
            <option v-for="s in sources" :key="s" :value="s">{{ s }}</option>
          </select>
        </div>
        <div>
          <label class="label" title="Which CoinMarketCap ranking decides the coin list and the TOTAL weights on each day">Ranking Snapshots</label>
          <select class="select" :value="cfg.rankingResolution" @change="set('rankingResolution', ($event.target as HTMLSelectElement).value as RankingResolution)">
            <option v-for="r in resolutions" :key="r.value" :value="r.value">{{ r.label }}</option>
          </select>
        </div>
      </div>
      <div v-if="cfg.mode !== 'single_asset'" class="qs-form__checks">
        <label class="qs-check">
          <input type="checkbox" :checked="cfg.excludeStablecoins" @change="set('excludeStablecoins', ($event.target as HTMLInputElement).checked)" />
          <span>Exclude stablecoins</span>
        </label>
        <label class="qs-check">
          <input type="checkbox" :checked="cfg.excludeWrapped" @change="set('excludeWrapped', ($event.target as HTMLInputElement).checked)" />
          <span>Exclude wrapped</span>
        </label>
        <label class="qs-check">
          <input type="checkbox" :checked="cfg.includeUsd" @change="set('includeUsd', ($event.target as HTMLInputElement).checked)" />
          <span>Include USD / cash leg</span>
        </label>
      </div>
    </div>

    <div v-if="cfg.mode !== 'single_asset'" class="qs-form__section qs-form__section--portfolio">
      <span class="qs-form__legend">Portfolio</span>
      <div class="qs-form__checks">
        <label class="qs-check">
          <input type="checkbox" :checked="portfolio.enabled" @change="setPortfolio({ enabled: ($event.target as HTMLInputElement).checked })" />
          <span>Hold several top-ranked coins at once</span>
        </label>
      </div>
      <div v-if="portfolio.enabled" class="qs-form__grid">
        <div>
          <label class="label" :for="`portfolio-positions-${systemId}`">Positions</label>
          <input :id="`portfolio-positions-${systemId}`" class="input mono" type="number" min="0" :max="cfg.topN"
            :value="portfolio.positions"
            @input="setPortfolio({ positions: Math.min(cfg.topN, Math.max(0, Math.round(Number(($event.target as HTMLInputElement).value) || 0))) })" />
        </div>
        <div>
          <label class="label" :for="`portfolio-weighting-${systemId}`">Split</label>
          <select :id="`portfolio-weighting-${systemId}`" class="select" :value="portfolio.weighting"
            @change="setPortfolio({ weighting: ($event.target as HTMLSelectElement).value as PortfolioWeighting })">
            <option value="equal">Equal</option>
            <option value="rank">By rank</option>
            <option value="score">By score</option>
          </select>
        </div>
        <div>
          <label class="label" :for="`portfolio-trend-${systemId}`">Coins that do not trend</label>
          <select :id="`portfolio-trend-${systemId}`" class="select" :value="portfolio.notTrending"
            @change="setPortfolio({ notTrending: ($event.target as HTMLSelectElement).value as PortfolioSettings['notTrending'] })">
            <option value="withUsd">Their share stays in USD</option>
            <option value="withoutUsd">The trending coins share it</option>
          </select>
        </div>
        <div>
          <label class="label" :for="`portfolio-rebalance-${systemId}`">Rebalance</label>
          <select :id="`portfolio-rebalance-${systemId}`" class="select" :value="portfolio.rebalance"
            @change="setPortfolio({ rebalance: ($event.target as HTMLSelectElement).value as PortfolioSettings['rebalance'] })">
            <option value="onChange">When the holdings change</option>
            <option value="daily">Every day</option>
          </select>
        </div>
      </div>
      <p v-if="portfolio.enabled" class="qs-form__hint">
        The top {{ portfolio.positions || cfg.topN }} coins by score each take a slot; only a coin that beats USD holds its own.
        A bearish market filter, or no trending coin, means all USD. Manual execution cannot arm a portfolio system yet.
      </p>
    </div>

    <div class="qs-form__section qs-form__section--window">
      <span class="qs-form__legend">Evaluation dates</span>
      <div class="qs-form__grid">
        <div>
          <label class="label">Backtest Start Date</label>
          <input class="input mono" type="date" :value="cfg.startDate" @change="set('startDate', ($event.target as HTMLInputElement).value)" />
        </div>
        <div>
          <label class="label">Backtest End Date</label>
          <input class="input mono" type="date" :value="cfg.endDate" @change="set('endDate', ($event.target as HTMLInputElement).value)" />
        </div>
        <div>
          <label class="label" :for="`live-start-${systemId}`">Live start day</label>
          <input :id="`live-start-${systemId}`" class="input mono" type="date" required :max="liveToday()"
            :value="cfg.liveStartDate" @change="set('liveStartDate', ($event.target as HTMLInputElement).value)" />
          <p class="qs-form__hint">Track this day through today (UTC) using confirmed candles. Save to keep the start day.</p>
        </div>
      </div>
    </div>

    <div class="qs-form__section qs-form__section--money">
      <span class="qs-form__legend">Money</span>
      <div class="qs-form__grid">
        <div>
          <label class="label" :for="`start-amount-${systemId}`">Start amount ($)</label>
          <input :id="`start-amount-${systemId}`" class="input mono" type="number" min="0" step="any"
            :value="cfg.startAmount ?? DEFAULT_START_AMOUNT"
            @change="set('startAmount', Number(($event.target as HTMLInputElement).value))" />
        </div>
        <div>
          <label class="label" :for="`monthly-deposit-${systemId}`">Monthly deposit ($)</label>
          <input :id="`monthly-deposit-${systemId}`" class="input mono" type="number" min="0" step="any"
            :value="cfg.monthlyDeposit ?? 0"
            @change="set('monthlyDeposit', Number(($event.target as HTMLInputElement).value))" />
        </div>
      </div>
      <p class="qs-form__hint">
        Backtest and Live Eval show what this money becomes. A deposit arrives with the first candle of every month and buys
        what the system holds then. The % figures stay the system's own.
      </p>
    </div>

    <div class="qs-form__section qs-form__section--signals">
      <span class="qs-form__legend">Trend Signal</span>
      <div class="qs-form__grid qs-form__grid--indicator">
        <div>
          <label class="label">Indicator</label>
          <SystemsSettingsIndicatorSelect
            :model-value="trend"
            :options="trendOptions"
            @update:model-value="setTrend($event as TrendKind)"
          />
        </div>
        <div v-if="trend === 'aggregate'">
          <label class="label">Members</label>
          <SystemsBacktestCompareSelect
            class="qs-form__members"
            label="Members"
            title="The indicators whose signals are averaged"
            empty-hint="Pick indicators to average"
            unit="member"
            unit-plural="members"
            :model-value="members"
            :options="memberOptions"
            @update:model-value="setAggregate"
          />
        </div>
      </div>
      <p v-if="trend === 'aggregate'" class="qs-form__hint">
        Averages each member’s +1/−1 signal on the same pair: bullish above 0, bearish below 0.
        Ties keep the previous verdict; warming-up members do not vote.
      </p>
      <p v-else-if="trend !== 'ema_cross'" class="qs-form__hint">
        Runs the chosen version's parameters; change them under Parameters. Scores refer to {{ scoreTrack }} candles; historical references are not fresh certification.
        Validate the indicator on the selected markets, including trading costs.
      </p>
      <div v-if="tunable.length" class="qs-form__params">
        <details v-for="t in tunable" :key="t.key" class="qs-form__param-group">
          <summary>
            <span class="qs-form__param-title">Parameters · {{ t.entry?.name ?? t.key }}</span>
            <span v-if="t.entry && paramIssues(t.key, t.entry)" class="qs-form__param-tag qs-form__param-tag--bad">{{ paramIssues(t.key, t.entry) }} invalid</span>
            <span v-else-if="cfg.indicator.params?.[t.key]" class="qs-form__param-tag">custom</span>
          </summary>
          <QParamForm
            v-if="t.entry?.schema"
            :schema="t.entry.schema"
            :model-value="paramValues(t.key, t.entry)"
            :base="t.entry.params ?? {}"
            @update:model-value="setParams(t.key, $event, t.entry)"
          />
          <p v-else class="qs-form__hint">
            {{ catalog.loading ? 'Loading the parameters…' : 'The engine does not describe this indicator’s parameters — update or restart it.' }}
          </p>
        </details>
      </div>
      <p v-if="catalog.loading" class="qs-form__hint">Loading Smithery indicators…</p>
      <p v-if="catalog.error" class="qs-form__hint" role="alert">
        Smithery could not be loaded: {{ catalog.error }}
        <button class="btn btn--sm" type="button" @click="catalog.load()">Retry</button>
      </p>
      <div v-if="cfg.mode !== 'single_asset'" class="qs-form__checks">
        <label class="qs-check">
          <input type="checkbox" :checked="cfg.marketFilter" @change="set('marketFilter', ($event.target as HTMLInputElement).checked)" />
          <span>Higher filter: TOTAL</span>
        </label>
      </div>
      <p v-if="cfg.mode !== 'single_asset'" class="qs-form__hint">
        Positions only while TOTAL (the ranked top-N, weighted by market cap) is bullish; otherwise USD.
        An independent filter applies to all variants and live evaluation, without changing coin rankings.
      </p>
      <SystemsSettingsMarketFilterSelect v-if="cfg.mode !== 'single_asset' && cfg.marketFilter" :config="cfg"
        @update:model-value="set('marketIndicator', $event)" />
      <div v-if="emaInUse" class="qs-form__grid qs-form__grid--three">
        <div>
          <label class="label">Source</label>
          <select class="select" :value="cfg.indicator.emaCross.src" @change="setEma('src', ($event.target as HTMLSelectElement).value as PriceSource)">
            <option v-for="p in priceSources" :key="p" :value="p">{{ p }}</option>
          </select>
        </div>
        <div>
          <label class="label">Fast Length</label>
          <input class="input mono" type="number" min="1" :value="cfg.indicator.emaCross.fastLength"
            @input="setEma('fastLength', Math.max(1, Number(($event.target as HTMLInputElement).value) || 0))" />
        </div>
        <div>
          <label class="label">Slow Length</label>
          <input class="input mono" type="number" min="1" :value="cfg.indicator.emaCross.slowLength"
            @input="setEma('slowLength', Math.max(1, Number(($event.target as HTMLInputElement).value) || 0))" />
        </div>
      </div>
    </div>

    <div class="qs-form__section qs-form__section--costs">
      <span class="qs-form__legend">Costs &amp; Rate Limit</span>
      <div class="qs-form__grid">
        <div>
          <label class="label">Fee (%)</label>
          <input class="input mono" type="number" step="0.01" min="0" v-model.number="feePct" />
        </div>
        <div>
          <label class="label">Slippage (%)</label>
          <input class="input mono" type="number" step="0.01" min="0" v-model.number="slipPct" />
        </div>
        <div>
          <label class="label">API delay (s)</label>
          <input class="input mono" type="number" step="0.1" min="0" :value="cfg.minRequestInterval"
            @input="set('minRequestInterval', Math.max(0, Number(($event.target as HTMLInputElement).value) || 0))" />
        </div>
      </div>
      <p class="qs-form__hint">
        Delay applies only to uncached API requests. Increase it if you hit rate limits.
      </p>
    </div>
  </div>
</template>

<style scoped>
.qs-form {
  min-width: 0;
  padding: var(--qss-panel-pad);
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  grid-template-areas: 'heading heading' 'universe signals' 'portfolio signals' 'window signals' 'money signals' 'costs signals';
  grid-template-rows: auto auto auto auto auto 1fr;
  column-gap: 24px;
  align-content: start;
}

.qs-form__heading {
  grid-area: heading;
  margin: 0 0 var(--qss-gap-tight);
  font-size: var(--qss-text-section);
  font-weight: 600;
}

.qs-form__section--universe { grid-area: universe; }
.qs-form__section--portfolio { grid-area: portfolio; }
.qs-form__section--window { grid-area: window; }
.qs-form__section--money { grid-area: money; }
.qs-form__section--signals { grid-area: signals; }
.qs-form__section--costs { grid-area: costs; }

.qs-form__section {
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: var(--qss-gap-tight);
  padding: var(--qss-gap-tight) 0 var(--qss-gap);
  border-top: 1px solid var(--qs-border-subtle);
}

.qs-form__section:last-child {
  padding-bottom: 0;
}

.qs-form__legend {
  font-size: var(--qss-text-label);
  font-weight: 600;
  color: var(--qs-text);
}

.qs-form__hint {
  margin: 0;
  font-size: 12px;
  line-height: 1.5;
  color: var(--qs-text-muted);
}

.qs-form__grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: var(--qss-gap-tight) var(--qss-gap);
}

.qs-form__grid > * { min-width: 0; }
.qs-form__grid--indicator { grid-template-columns: minmax(0, 1fr); }
.qs-form__grid--three { grid-template-columns: repeat(3, minmax(0, 1fr)); }
.qs-form__section--costs .qs-form__grid { grid-template-columns: repeat(3, minmax(0, 1fr)); }

.qs-form__checks {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
}

.qs-form__checks .qs-check { padding: 4px 10px; }

/* The member picker fills its grid cell like the inputs beside it. */
.qs-form__members :deep(.qs-cmp__trigger) {
  width: 100%;
  justify-content: space-between;
}

.qs-form__members :deep(.qs-cmp__panel) {
  left: 0;
  right: auto;
}

/* .qs-check (the checkbox chip) lives in the module stylesheet: the backtest
   header uses the same chip for the higher filter. */

@media (max-width: 720px) {
  .qs-form {
    grid-template-columns: minmax(0, 1fr);
    grid-template-areas: 'heading' 'universe' 'portfolio' 'window' 'money' 'signals' 'costs';
  }

  .qs-form__grid {
    grid-template-columns: 1fr;
  }
}

.qs-form__params {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.qs-form__param-group {
  border: 1px solid var(--qs-border-subtle);
  border-radius: var(--qs-radius);
  padding: 0 10px;
}

.qs-form__param-group[open] {
  padding-bottom: 10px;
}

.qs-form__param-group > summary {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 7px 0;
  font-size: 12px;
  color: var(--qs-text-secondary);
  cursor: pointer;
}

.qs-form__param-title {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.qs-form__param-tag {
  flex-shrink: 0;
  border: 1px solid var(--qs-border);
  border-radius: 4px;
  padding: 0 6px;
  font-size: 11px;
  color: var(--qs-text);
}

.qs-form__param-tag--bad {
  border-color: color-mix(in srgb, var(--qs-error) 45%, transparent);
  color: var(--qs-error);
}
</style>
