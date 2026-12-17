<script setup lang="ts">
/**
 * A fund's Execution (card f338e314): the fund trades its systems on one
 * account after the daily close — Off, Paper or Live. Every system's slice
 * has its own books on that account and trades what its system trades; on
 * a rebalance day money moves between the slices, and new cash on the
 * account is split like the method splits that day. The settings and runs
 * are the systems' own (QuantAlgo's manual execution), under `fund:<id>`.
 * A fund of sub-funds trades its sub-funds' systems the same way; a sub-fund
 * never trades by itself (card dbad98d5): its page points to its fund.
 */
definePageMeta({ layout: 'systems', path: '/algo/manual/funds/:id/execution' })

import { invoke } from '@tauri-apps/api/core'
import { useActiveView } from '#systems/composables/useActiveView'
import { useFundsStore } from '#systems/stores/funds'
import { useSystemsStore } from '#systems/stores/systems'
import { money } from '#systems/utils/funds'

type Mode = 'off' | 'paper' | 'live'
interface Settings {
  mode: Mode
  exchange_id: string | null
  market: string
  leverage: number
  capital: { kind: 'fixed' | 'percent' | 'whole'; value: number }
  run_time: string
  retry_hours: number
  coverage_policy: string
  restricted_symbols: string[]
  max_order_value: number | null
  daily_turnover_cap: number | null
  paper_fee_pct: number
  paper_slippage_pct: number
}
interface View { settings: Settings; armed: boolean; armed_at: string | null; ack_not_robust: boolean; next_run: string | null; paper_runs_done: number }
interface Exchange { id: string; name: string; provider: string; sandbox: boolean }
interface Check { name: string; ok: boolean; detail: string }
interface Order { client_order_id: string; side: string; qty: number; state: string; error: string | null; instrument: { symbol: string }; report: { avg_price: number; quote_amount: number; fee_quote: number } | null }
/** One system's slice of the fund on a day: its value before and after, and what it holds now. */
interface Slice { member: string; before: number; after: number; holds: Record<string, number> }
interface Run {
  id: string; status: string; mode: string; close_date: string | null; fees: number; cost: number
  errors: string[]; notes: string[]
  signal: {
    slices?: Slice[]; splitDay?: boolean; deposit?: number; poolRunId?: string; batch?: { funds?: { id: string; name: string }[] }
    /** A fund of sub-funds: what each slice is called ("sub-fund · system"), and the sub-funds that split that day. */
    labels?: Record<string, string>; subFunds?: { id: string; name: string; splitDay: boolean }[]
  }
}
interface RunView { run: Run; orders: Order[] }

const { fundId } = useActiveView()
const funds = useFundsStore()
const systems = useSystemsStore()
const fund = computed(() => funds.byId(fundId.value))
const rowId = computed(() => `fund:${fundId.value}`)
/** A sub-fund trades through its fund only. */
const parent = computed(() => funds.parentOf(fundId.value))
const ofSubFunds = computed(() => funds.holdsSubFunds(fund.value))

const view = ref<View | null>(null)
const form = ref<Settings | null>(null)
const exchanges = ref<Exchange[]>([])
const runs = ref<RunView[]>([])
const openRun = ref<string | null>(null)
const checks = ref<Check[]>([])
const ack = ref(false)
const busy = ref(false)
const error = ref<string | null>(null)

/** Spot accounts the execution core trades on. */
const accounts = computed(() => exchanges.value.filter(e => ['binance', 'bybit', 'hyperliquid', 'jupiter', 'lighter'].includes(e.provider.toLowerCase())))
const dirty = computed(() => JSON.stringify(form.value) !== JSON.stringify(view.value?.settings))
const status = computed(() => {
  const v = view.value
  if (!v || v.settings.mode === 'off') return { label: 'Off', tone: 'muted' }
  if (v.settings.mode === 'paper') return { label: 'Paper', tone: 'ok' }
  return v.armed ? { label: 'Live · armed', tone: 'live' } : { label: 'Live · not armed', tone: 'warn' }
})
/** A slice's name: its system, or in a fund of sub-funds "sub-fund · system" (a sub-fund's own cash too). */
function sliceName(run: Run, member: string) {
  const label = run.signal.labels?.[member]
  if (label) return label
  if (member === 'cash') return 'Fund cash'
  const [sub, system] = member.includes('/') ? member.split('/', 2) as [string, string] : [null, member]
  const subName = sub ? (run.signal.subFunds?.find(s => s.id === sub)?.name ?? funds.byId(sub)?.name ?? sub) : null
  const name = system === 'cash' ? 'cash' : systems.byId(system)?.name ?? system
  return subName ? `${subName} · ${name}` : name
}
/** What the fund trades and how, as whole sentences in one string. */
const settingsHint = computed(() => [
  ofSubFunds.value
    ? 'The fund trades its sub-funds\' systems on one account (best a sub-account of its own). Each system keeps its own slice in its sub-fund (the same system in two sub-funds has two) and trades what it trades in the backtest. On the fund\'s rebalance day money moves between the sub-funds, each keeping its own mix; on a sub-fund\'s own rebalance day it moves between that sub-fund\'s systems. A sub-fund or a system that trades on its own cannot be in a trading fund.'
    : 'The fund trades its systems on one account (best a sub-account of its own). Each system keeps its own slice and trades what it trades in the backtest. A system that trades on its own cannot be in a trading fund.',
  'Funds on the same account with the same run time and mode trade together: what cancels out between their systems (one SOL to cash, another cash to SOL) changes hands in the books and never reaches the exchange.',
].join(' '))
/** The sub-funds that moved money between their own systems on a day. */
function subSplits(r: Run) {
  return (r.signal.subFunds ?? []).filter(s => s.splitDay).map(s => s.name)
}

function utc(iso: string | null) {
  return iso ? `${iso.slice(0, 10)} ${iso.slice(11, 16)} UTC` : '—'
}

async function load() {
  error.value = null
  try {
    const [v, list] = await Promise.all([
      invoke<View>('plugin:algo|manual_execution_get', { system_id: rowId.value }),
      invoke<Exchange[]>('plugin:algo|list_exchanges'),
    ])
    view.value = v
    // A fund trades on spot with the fund's amount; the rest is the systems' own settings.
    form.value = { ...JSON.parse(JSON.stringify(v.settings)), market: 'spot', leverage: 1 }
    exchanges.value = list
    ack.value = v.ack_not_robust
    await loadRuns()
  } catch (e) {
    error.value = String(e)
  }
}

async function loadRuns() {
  runs.value = await invoke<RunView[]>('plugin:algo|manual_execution_runs', { system_id: rowId.value, limit: 60 })
}

async function save() {
  if (!form.value || !fund.value) return
  busy.value = true
  error.value = null
  try {
    const settings = { ...form.value, capital: { kind: 'fixed', value: fund.value.amount } }
    view.value = await invoke<View>('plugin:algo|manual_execution_save', { system_id: rowId.value, settings })
    form.value = JSON.parse(JSON.stringify(view.value.settings))
    checks.value = []
  } catch (e) {
    error.value = String(e)
  } finally {
    busy.value = false
  }
}

async function arm() {
  busy.value = true
  error.value = null
  try {
    const res = await invoke<{ armed: boolean; checks: Check[] }>('plugin:algo|manual_execution_arm', { system_id: rowId.value, ack_not_robust: ack.value })
    checks.value = res.checks
    view.value = await invoke<View>('plugin:algo|manual_execution_get', { system_id: rowId.value })
  } catch (e) {
    error.value = String(e)
  } finally {
    busy.value = false
  }
}

async function disarm() {
  busy.value = true
  try {
    view.value = await invoke<View>('plugin:algo|manual_execution_disarm', { system_id: rowId.value })
    checks.value = []
  } catch (e) {
    error.value = String(e)
  } finally {
    busy.value = false
  }
}

/** What a slice holds, largest first: "SOL 1.25 · USD 12.40". */
function holds(h: Record<string, number>) {
  const parts = Object.entries(h).filter(([, q]) => Math.abs(q) > 1e-9).map(([a, q]) => `${/^(USDT|USDC)$/i.test(a) ? 'USD' : a} ${q.toLocaleString('en-US', { maximumFractionDigits: q < 10 ? 6 : 2 })}`)
  return parts.length ? parts.join(' · ') : '—'
}
/** The other funds a day was netted with: they share its orders. */
function nettedWith(r: Run) {
  return (r.signal.batch?.funds ?? []).filter(f => f.id !== fundId.value).map(f => f.name)
}

function numberOrNull(text: string) {
  const n = Number(text)
  return text.trim() === '' || !Number.isFinite(n) ? null : n
}

/** A sub-fund: only whether its own Execution is still on (it became a sub-fund while it traded by itself). */
async function loadOwn() {
  error.value = null
  try {
    view.value = await invoke<View>('plugin:algo|manual_execution_get', { system_id: rowId.value })
  } catch (e) {
    error.value = String(e)
  }
}
/** Its own Execution to Off: then its fund can trade it. */
async function turnOff() {
  if (!view.value) return
  busy.value = true
  error.value = null
  try {
    view.value = await invoke<View>('plugin:algo|manual_execution_save', { system_id: rowId.value, settings: { ...view.value.settings, mode: 'off' } })
  } catch (e) {
    error.value = String(e)
  } finally {
    busy.value = false
  }
}
function refresh() {
  if (!fundId.value) return
  void (parent.value ? loadOwn() : load())
}
watch(fundId, refresh)
onMounted(async () => {
  await funds.load()
  refresh()
})
</script>

<template>
  <div v-if="fund && parent" class="qs-fexec">
    <header class="qs-fexec__head"><h1 class="qs-fexec__title">Execution</h1></header>
    <section class="card qs-fexec__card qs-fexec__sub">
      <p class="qs-fexec__hint">
        {{ fund.name }} is a sub-fund of {{ parent.name }}: it trades through {{ parent.name }}, on {{ parent.name }}'s account,
        with the part {{ parent.name }}'s method gives it. It never trades by itself.
      </p>
      <template v-if="view && view.settings.mode !== 'off'">
        <p class="qs-fexec__bad">
          Its own Execution is still {{ view.settings.mode === 'live' ? 'Live' : 'Paper' }}: it does not run as a sub-fund, and
          {{ parent.name }} does not trade while it is on. Set it to Off; what it holds on its account stays there.
        </p>
        <div class="qs-fexec__actions qs-fexec__actions--start">
          <button class="btn" :disabled="busy" @click="turnOff">{{ busy ? 'Saving…' : 'Set its Execution to Off' }}</button>
        </div>
      </template>
      <p v-if="error" class="qs-fexec__error" role="alert">{{ error }}</p>
      <div class="qs-fexec__actions qs-fexec__actions--start">
        <NuxtLink class="btn btn-primary" :to="`/algo/manual/funds/${parent.id}/execution`">Execution of {{ parent.name }}</NuxtLink>
      </div>
    </section>
  </div>
  <div v-else-if="fund" class="qs-fexec">
    <header class="qs-fexec__head">
      <h1 class="qs-fexec__title">Execution</h1>
      <span class="qs-fexec__pill" :class="`qs-fexec__pill--${status.tone}`">{{ status.label }}</span>
      <span v-if="view?.next_run" class="qs-fexec__meta">Next run {{ utc(view.next_run) }}</span>
    </header>
    <p v-if="error" class="qs-fexec__error" role="alert">{{ error }}</p>

    <div class="qs-fexec__grid">
      <section v-if="form" class="card qs-fexec__card">
        <h2 class="qs-fexec__section">Settings</h2>
        <p class="qs-fexec__hint">{{ settingsHint }}</p>
        <div class="qs-fexec__fields">
          <label><span class="label">Mode</span>
            <select v-model="form.mode" class="select">
              <option value="off">Off</option>
              <option value="paper">Paper</option>
              <option value="live">Live (real orders)</option>
            </select>
          </label>
          <label><span class="label">Account (spot)</span>
            <select v-model="form.exchange_id" class="select">
              <option :value="null">Choose an account</option>
              <option v-for="e in accounts" :key="e.id" :value="e.id">{{ e.name }} · {{ e.provider }}{{ e.sandbox ? ' · test network' : '' }}</option>
            </select>
          </label>
          <label><span class="label">Run time (UTC)</span><input v-model="form.run_time" class="input" placeholder="00:15"></label>
          <label><span class="label">Retry window (hours)</span><input v-model.number="form.retry_hours" class="input" type="number" min="1" max="23"></label>
          <label><span class="label">Max order value (optional)</span>
            <input class="input" type="number" min="0" step="any" :value="form.max_order_value ?? ''" @input="form.max_order_value = numberOrNull(($event.target as HTMLInputElement).value)">
          </label>
          <label><span class="label">Daily turnover cap (optional)</span>
            <input class="input" type="number" min="0" step="any" :value="form.daily_turnover_cap ?? ''" @input="form.daily_turnover_cap = numberOrNull(($event.target as HTMLInputElement).value)">
          </label>
          <template v-if="form.mode === 'paper'">
            <label><span class="label">Paper fee (%)</span><input v-model.number="form.paper_fee_pct" class="input" type="number" min="0" max="1" step="0.01"></label>
            <label><span class="label">Paper slippage (%)</span><input v-model.number="form.paper_slippage_pct" class="input" type="number" min="0" max="1" step="0.01"></label>
          </template>
        </div>
        <p class="qs-fexec__hint">
          Capital: the fund's amount, {{ money(fund.amount) }}, split by its method on the first run{{ ofSubFunds ? ', then by each sub-fund\'s' : '' }}; it must be free on
          the account. Live: cash that arrives later counts as a deposit and is split the same way, so keep only the
          funds' money on this account (a system trading on its own there switches deposit detection off). If the
          account ever holds less than the funds' books, nothing trades until that is cleared up.
        </p>
        <div class="qs-fexec__actions">
          <button class="btn btn-primary" :disabled="busy || !dirty" @click="save">{{ busy ? 'Saving…' : 'Save' }}</button>
        </div>

        <template v-if="view?.settings.mode === 'live'">
          <h2 class="qs-fexec__section">Arm Live</h2>
          <p class="qs-fexec__hint">Armed, the fund places real orders from its next run. It needs a completed paper run first ({{ view.paper_runs_done }} so far).</p>
          <label class="qs-check"><input v-model="ack" type="checkbox"> I know a system in this fund{{ ofSubFunds ? ' (in one of its sub-funds)' : '' }} is not robust</label>
          <ul v-if="checks.length" class="qs-fexec__checks">
            <li v-for="c in checks" :key="c.name" :class="c.ok ? 'qs-fexec__ok' : 'qs-fexec__bad'">{{ c.ok ? '✓' : '✗' }} {{ c.name }}: {{ c.detail }}</li>
          </ul>
          <div class="qs-fexec__actions">
            <button v-if="!view.armed" class="btn btn-primary" :disabled="busy || dirty" @click="arm">Arm</button>
            <button v-else class="btn" :disabled="busy" @click="disarm">Disarm</button>
          </div>
        </template>
      </section>

      <section class="card qs-fexec__card qs-fexec__runs">
        <div class="qs-fexec__runs-head">
          <h2 class="qs-fexec__section">Runs</h2>
          <button class="btn" :disabled="busy" @click="loadRuns">Refresh</button>
        </div>
        <p v-if="!runs.length" class="qs-fexec__hint">No run yet. Paper or Live runs after the daily close at the run time.</p>
        <div class="qs-fexec__list">
          <article v-for="r in runs" :key="r.run.id" class="qs-fexec__run">
            <button class="qs-fexec__run-row" :aria-expanded="openRun === r.run.id" @click="openRun = openRun === r.run.id ? null : r.run.id">
              <span class="mono">{{ r.run.close_date ?? '—' }}</span>
              <span class="qs-fexec__status" :class="`qs-fexec__status--${r.run.status}`">{{ r.run.status.replace('_', ' ') }}</span>
              <span>{{ r.run.mode }}</span>
              <span v-if="r.run.signal.splitDay" class="pill">split day</span>
              <span v-else-if="subSplits(r.run).length" class="pill">{{ subSplits(r.run).join(', ') }} split</span>
              <span v-if="(r.run.signal.deposit ?? 0) >= 1" class="pill">deposit {{ money(r.run.signal.deposit ?? 0) }}</span>
              <span class="qs-fexec__spacer" />
              <span class="mono">fees {{ money(r.run.fees) }}</span>
            </button>
            <div v-if="openRun === r.run.id" class="qs-fexec__detail">
              <table class="qs-fexec__table">
                <thead><tr><th>{{ r.run.signal.labels ? 'Sub-fund · system' : 'System' }}</th><th class="num">Before</th><th class="num">After</th><th>Holds</th></tr></thead>
                <tbody>
                  <tr v-for="s in r.run.signal.slices ?? []" :key="s.member">
                    <td>{{ sliceName(r.run, s.member) }}</td>
                    <td class="num mono">{{ money(s.before) }}</td>
                    <td class="num mono">{{ money(s.after) }}</td>
                    <td class="mono">{{ holds(s.holds) }}</td>
                  </tr>
                </tbody>
              </table>
              <p v-if="nettedWith(r.run).length" class="qs-fexec__hint">Netted with {{ nettedWith(r.run).join(', ') }}: the orders below are the batch's, shared by its funds.</p>
              <table v-if="r.orders.length" class="qs-fexec__table">
                <thead><tr><th>Order</th><th class="num">Qty</th><th class="num">Price</th><th class="num">Value</th><th>State</th></tr></thead>
                <tbody>
                  <tr v-for="o in r.orders" :key="o.client_order_id">
                    <td>{{ o.side }} {{ o.instrument.symbol }}</td>
                    <td class="num mono">{{ o.qty }}</td>
                    <td class="num mono">{{ o.report?.avg_price ?? '—' }}</td>
                    <td class="num mono">{{ o.report ? money(o.report.quote_amount) : '—' }}</td>
                    <td>{{ o.error ?? o.state }}</td>
                  </tr>
                </tbody>
              </table>
              <p v-for="e in r.run.errors" :key="e" class="qs-fexec__bad">{{ e }}</p>
              <p v-for="n in r.run.notes" :key="n" class="qs-fexec__hint">{{ n }}</p>
            </div>
          </article>
        </div>
      </section>
    </div>
  </div>
  <div v-else-if="funds.loaded" class="qs-fexec__hint">This fund no longer exists.</div>
</template>

<style scoped>
.qs-fexec { display: flex; flex-direction: column; gap: var(--qss-gap); height: 100%; min-height: 0; }
.qs-fexec__head { flex-shrink: 0; display: flex; align-items: center; gap: var(--qss-gap); flex-wrap: wrap; }
.qs-fexec__title { margin: 0; font-size: var(--qss-text-title); font-weight: 600; letter-spacing: -.01em; }
.qs-fexec__meta { font-size: var(--qss-text-label); color: var(--qs-text-muted); }
.qs-fexec__pill { padding: 2px 8px; border-radius: 999px; font-size: 12px; border: 1px solid var(--qs-border); color: var(--qs-text-secondary); }
.qs-fexec__pill--ok { color: var(--qs-success); }
.qs-fexec__pill--warn { color: var(--qs-warning, var(--qs-error)); }
.qs-fexec__pill--live { color: var(--qs-bg); background: var(--qs-success); border-color: var(--qs-success); }
.qs-fexec__error { flex-shrink: 0; margin: 0; color: var(--qs-error); font-size: var(--qss-text-label); overflow-wrap: anywhere; }
.qs-fexec__grid { flex: 1; min-height: 0; display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 1fr); gap: var(--qss-gap); }
.qs-fexec__card { min-height: 0; overflow-y: auto; display: flex; flex-direction: column; gap: var(--qss-gap-tight); padding: var(--qss-panel-pad); }
.qs-fexec__section { margin: 0; font-size: var(--qss-text-section); font-weight: 600; }
.qs-fexec__hint { margin: 0; font-size: 12px; line-height: 1.5; color: var(--qs-text-muted); overflow-wrap: anywhere; }
.qs-fexec__fields { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--qss-gap-tight) var(--qss-gap); }
.qs-fexec__fields label { display: flex; flex-direction: column; min-width: 0; }
.qs-fexec__actions { display: flex; justify-content: flex-end; gap: var(--qss-gap-tight); }
.qs-fexec__actions--start { justify-content: flex-start; }
.qs-fexec__sub { flex: 0 0 auto; max-width: 720px; }
.qs-fexec__checks { margin: 0; padding: 0; list-style: none; font-size: 12px; display: flex; flex-direction: column; gap: 2px; }
.qs-fexec__ok { color: var(--qs-success); }
.qs-fexec__bad { margin: 0; color: var(--qs-error); font-size: 12px; }
.qs-fexec__runs { overflow: hidden; }
.qs-fexec__runs-head { display: flex; align-items: center; justify-content: space-between; }
.qs-fexec__list { flex: 1; min-height: 0; overflow-y: auto; display: flex; flex-direction: column; gap: 4px; }
.qs-fexec__run { border: 1px solid var(--qs-border-subtle); border-radius: var(--qs-radius); }
.qs-fexec__run-row { width: 100%; display: flex; align-items: center; gap: 10px; padding: 6px 10px; border: 0; background: transparent; color: var(--qs-text-secondary); font-size: 12px; cursor: pointer; text-align: left; }
.qs-fexec__run-row:hover { color: var(--qs-text); background: var(--qs-bg-hover); }
.qs-fexec__spacer { flex: 1; }
.qs-fexec__status--done { color: var(--qs-success); }
.qs-fexec__status--failed, .qs-fexec__status--guard_stopped, .qs-fexec__status--partial { color: var(--qs-error); }
.qs-fexec__detail { padding: 6px 10px 10px; display: flex; flex-direction: column; gap: 6px; }
.qs-fexec__table { width: 100%; border-collapse: collapse; font-size: 12px; }
.qs-fexec__table th { padding: 3px 6px; color: var(--qs-text-muted); font-weight: 500; text-align: left; }
.qs-fexec__table td { padding: 3px 6px; border-top: 1px solid var(--qs-border); }
.qs-fexec__table .num { text-align: right; font-variant-numeric: tabular-nums; }
@media (max-width: 1200px) {
  .qs-fexec__grid { grid-template-columns: minmax(0, 1fr); grid-template-rows: auto minmax(240px, 1fr); }
}
</style>
