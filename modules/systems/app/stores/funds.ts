import { defineStore } from 'pinia'
import { useEngine, runExclusive } from '#systems/composables/useEngine'
import { useAppStore } from '#systems/stores/app'
import type { Fund, FundResult } from '#systems/types'

/** Manual funds: their list and, per fund and page, the last result. A result stays until the next run. */
export type FundMode = 'backtest' | 'live'

interface FundRunState {
  result: FundResult | null
  isRunning: boolean
  error: string | null
  progressLabel: string
  progressValue: number
}

/** An engine process from before funds exists answers this way; one restart loads the current code. */
const STALE_ENGINE = /Unknown method: fund|restart the engine process/i

export function emptyFund(): Fund {
  return {
    id: '',
    name: '',
    amount: 500,
    monthlyDeposit: 0,
    members: [],
    method: 'equal',
    lookbackDays: 180,
    rebalance: 'monthly',
    capPct: 50,
    kellyFraction: 0.25,
    fixedPct: {},
    liveStartDate: utcDay(0),
    ...backtestWindow(),
  }
}

/** A UTC day `yearsAgo` years back from today, as the engine and the store's checks count days. */
function utcDay(yearsAgo: number) {
  const day = new Date()
  day.setUTCFullYear(day.getUTCFullYear() - yearsAgo)
  return day.toISOString().slice(0, 10)
}

/** The default Backtest window, like a new system's: the last three years through today. */
export function backtestWindow() {
  return { startDate: utcDay(3), endDate: utcDay(0) }
}

export const useFundsStore = defineStore('systems/funds', () => {
  const engine = useEngine()
  const app = useAppStore()
  const funds = ref<Fund[]>([])
  const loaded = ref(false)
  const error = ref<string | null>(null)
  const states = reactive<Record<string, FundRunState>>({})
  const runningKey = ref<string | null>(null)

  function byId(id: string) {
    return funds.value.find(f => f.id === id)
  }

  /** Whether a fund holds sub-funds (or held them and lost them all: it still runs as a fund of sub-funds). */
  function holdsSubFunds(fund: Fund | undefined) {
    return !!fund && Array.isArray(fund.subFunds) && !fund.members.length
  }

  /** The fund that holds `id` as a sub-fund. */
  function parentOf(id: string) {
    return funds.value.find(f => f.id !== id && (f.subFunds ?? []).includes(id))
  }

  /** A fund's sub-funds that still exist, in its order. */
  function subFundsOf(id: string) {
    return (byId(id)?.subFunds ?? []).map(byId).filter((f): f is Fund => !!f)
  }

  /** The rail's order: every fund that is no one's sub-fund, each with its sub-funds right under it. */
  const tree = computed(() => funds.value
    .filter(f => !parentOf(f.id))
    .map(f => ({ fund: f, subs: holdsSubFunds(f) ? subFundsOf(f.id) : [] })))

  async function load(force = false) {
    if (loaded.value && !force) return
    try {
      funds.value = await engine.listFunds()
      loaded.value = true
      error.value = null
    } catch (e) {
      error.value = String(e)
    }
  }

  /** Saves a fund; with `parentId` it becomes a sub-fund of that fund too. A save that changes which funds hold which
   *  reads the whole list again, so every fund shows its new place. */
  async function save(fund: Fund, parentId?: string) {
    const before = byId(fund.id)
    const saved = await engine.saveFund(fund, parentId)
    const at = funds.value.findIndex(f => f.id === saved.id)
    if (at >= 0) funds.value[at] = saved
    else funds.value.push(saved)
    if (parentId || JSON.stringify(before?.subFunds ?? []) !== JSON.stringify(saved.subFunds ?? [])) await load(true)
    return saved
  }

  async function remove(id: string) {
    await engine.deleteFund(id)
    funds.value = funds.value.filter(f => f.id !== id)
    for (const mode of ['backtest', 'live'] as const) delete states[`${id}:${mode}`]
    // A fund that held it lost it; the sub-funds of a deleted fund are funds of their own again.
    await load(true)
  }

  function stateFor(id: string, mode: FundMode): FundRunState {
    const key = `${id}:${mode}`
    if (!states[key]) states[key] = { result: null, isRunning: false, error: null, progressLabel: '', progressValue: 0 }
    return states[key]
  }

  function setProgress(label: string, value: number) {
    const key = runningKey.value
    if (!key || !states[key]) return
    states[key].progressLabel = label
    states[key].progressValue = value
  }

  async function runFresh(id: string, mode: FundMode) {
    try {
      return await engine.runFund(id, mode === 'live')
    } catch (e) {
      if (!STALE_ENGINE.test(String(e))) throw e
    }
    setProgress('Restarting the engine', 0.02)
    try { await engine.stopEngine() } catch { /* already stopped */ }
    await engine.startEngine()
    await app.refreshEngineStatus()
    return engine.runFund(id, mode === 'live')
  }

  async function run(id: string, mode: FundMode) {
    const state = stateFor(id, mode)
    if (state.isRunning) return
    state.isRunning = true
    state.error = null
    state.progressLabel = 'Queued — waiting for the current evaluation'
    state.progressValue = 0
    await runExclusive(async () => {
      runningKey.value = `${id}:${mode}`
      state.progressLabel = 'Starting'
      state.progressValue = 0.02
      try {
        state.result = await runFresh(id, mode)
      } catch (e) {
        state.error = String(e)
      } finally {
        state.isRunning = false
        state.progressLabel = ''
        state.progressValue = 0
        runningKey.value = null
      }
    })
  }

  return { funds, loaded, error, states, runningKey, tree, byId, holdsSubFunds, parentOf, subFundsOf, load, save, remove, stateFor, setProgress, run }
})
