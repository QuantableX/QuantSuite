/** Exercise the real Pinia stores and shared queue with deferred engine RPC. */
import assert from 'node:assert/strict'
import { test } from 'node:test'
import { registerHooks } from 'node:module'
import { createPinia, setActivePinia } from 'pinia'
import { ref, reactive, computed } from 'vue'
import { mockIPC, clearMocks } from '@tauri-apps/api/mocks'

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier.startsWith('#systems/')) {
      return nextResolve(new URL(`../modules/systems/app/${specifier.slice(9)}.ts`, import.meta.url).href, context)
    }
    return nextResolve(specifier, context)
  },
})
Object.assign(globalThis, { ref, reactive, computed, window: {} })
const { useBacktestStore } = await import('../modules/systems/app/stores/backtest.ts')
const { useLiveStore } = await import('../modules/systems/app/stores/live.ts')
const { useSystemsStore } = await import('../modules/systems/app/stores/systems.ts')
const { useConfigStore } = await import('../modules/systems/app/stores/config.ts')
const { findIndicatorOption, indicatorOptionRows, sortByOptions } = await import('../modules/systems/app/utils/indicatorOptions.ts')
const { strategyIcon } = await import('../modules/systems/app/utils/strategyIcons.ts')
const { matchesMarket, effectiveCadence } = await import('../modules/systems/app/utils/systemMode.ts')

function deferred() {
  let resolve, reject
  const promise = new Promise((yes, no) => { resolve = yes; reject = no })
  return { promise, resolve, reject }
}
const tick = () => new Promise(resolve => setImmediate(resolve))
const result = { strategies: [], notes: [] }

test('strategy symbols retain legacy defaults and safely handle unknown saved keys', () => {
  assert.equal(strategyIcon({ id: 'lces' }).id, 'layers')
  assert.equal(strategyIcon({ id: 'sces' }).id, 'hexagon')
  assert.equal(strategyIcon({ id: 'custom' }).id, 'grid')
  assert.equal(strategyIcon({ id: 'lces', icon: 'diamond' }).id, 'diamond')
  assert.equal(strategyIcon({ id: 'custom', icon: '<svg>unknown</svg>' }).id, 'grid')
})

test('strategy creation and save send the chosen symbol to persistence', async t => {
  const calls = []
  setup(t, (command, args) => {
    calls.push([command, args])
    return command.endsWith('|create_system') ? { id: 'copy', ...args } : args.config
  })
  const systems = useSystemsStore()
  const copy = await systems.create('Copy', '', '', { topN: 17 }, 'target')
  assert.equal(copy.icon, 'target')
  assert.equal(calls[0][1].icon, 'target')
  const config = useConfigStore()
  config.update('copy', { topN: 17 })
  assert.equal(await config.save('copy', { ...copy, icon: 'wave' }), true)
  assert.equal(calls[1][1].metadata.icon, 'wave')
})

test('an empty catalog stays empty and failed mutations do not change the list', async t => {
  setup(t, command => {
    if (command.endsWith('|list_systems')) return []
    throw new Error('Disk is read-only')
  })
  const systems = useSystemsStore()
  await systems.load()
  assert.equal(systems.loaded, true)
  assert.deepEqual(systems.systems, [])
  await assert.rejects(systems.create('My strategy', '', ''), /read-only/)
  assert.deepEqual(systems.systems, [])
  systems.systems.push({ id: 'custom', name: 'My strategy', short: '', status: 'ready', description: '' })
  await assert.rejects(systems.remove('custom'), /read-only/)
  assert.equal(systems.byId('custom').name, 'My strategy')
})

test('strategy config loading is shared and navigation preserves edits', async t => {
  const job = deferred()
  let calls = 0
  setup(t, () => { calls++; return job.promise })
  const config = useConfigStore()
  const a = config.load('custom')
  const b = config.load('custom')
  assert.equal(calls, 1)
  job.resolve({ topN: 23, indicator: { trend: 'aggregate', aggregate: ['one', 'two'] } })
  await Promise.all([a, b])
  config.update('custom', { topN: 11, endDate: '2024-01-01' })
  await config.load('custom')
  assert.equal(config.get('custom').topN, 11)
  assert.equal(config.get('custom').endDate, '2024-01-01')
  assert.equal(calls, 1)
})

test('failed saves expose the error and keep the edited config', async t => {
  setup(t, () => { throw new Error('Disk is full') })
  const config = useConfigStore()
  config.update('custom', { topN: 17 })
  assert.equal(await config.save('custom'), false)
  assert.match(config.errors.custom, /Disk is full/)
  assert.equal(config.get('custom').topN, 17)
})

test('live start day survives save, reload and copy independently of backtest dates', async t => {
  let saved = { topN: 7, startDate: '2020-01-01', endDate: '2020-02-01' }
  setup(t, (command, args) => {
    if (command.endsWith('|save_system_config')) saved = JSON.parse(JSON.stringify(args.config))
    return structuredClone(saved)
  })
  const config = useConfigStore()
  await config.load('lces')
  assert.match(config.get('lces').liveStartDate, /^\d{4}-\d{2}-\d{2}$/)
  config.update('lces', { liveStartDate: '2024-02-29' })
  assert.equal(await config.save('lces'), true)
  config.forget('lces')
  await config.load('lces')
  assert.equal(config.get('lces').liveStartDate, '2024-02-29')
  assert.equal(config.get('lces').startDate, '2020-01-01')
  config.remember('copy', structuredClone(saved))
  config.update('copy', { liveStartDate: '2024-03-01' })
  assert.equal(config.get('lces').liveStartDate, '2024-02-29')
})

test('invalid live dates cannot be saved or evaluated', async t => {
  let calls = 0
  const { live } = setup(t, () => { calls++; return {} })
  const config = useConfigStore()
  for (const liveStartDate of ['', '2025-02-29', '2026-9-1', '9999-01-01']) {
    config.update('lces', { liveStartDate })
    assert.equal(await config.save('lces'), false)
    await live.refresh('lces')
    assert.match(config.errors.lces, /[Ll]ive start day/)
    assert.match(live.stateFor('lces').error, /[Ll]ive start day/)
  }
  assert.equal(calls, 0)
})

test('live tracking restarts an older engine once and accepts only the requested window', async t => {
  let runs = 0
  let restarts = 0
  const { live } = setup(t, (command, args) => {
    if (command.endsWith('|start_engine')) restarts++
    if (command.endsWith('|live_eval')) return ++runs === 1
      ? { tracking: null }
      : { asOf: '2026-09-30', tracking: { startDate: args.config.liveStartDate, endDate: '2026-09-30' } }
    return { status: 'running' }
  })
  useConfigStore().update('lces', { liveStartDate: '2026-09-01' })
  await live.refresh('lces')
  assert.equal(runs, 2)
  assert.equal(restarts, 1)
  assert.equal(live.stateFor('lces').result.tracking.startDate, '2026-09-01')
  assert.equal(live.stateFor('lces').error, null)
})

test('an engine still missing tracking after restart returns a clear error', async t => {
  const { live } = setup(t, () => ({ tracking: null }))
  await live.refresh('lces')
  assert.match(live.stateFor('lces').error, /does not support this live tracking window/)
  assert.equal(live.stateFor('lces').result, null)
})

test('a custom strategy can run live and backtest with its own config', async t => {
  const calls = []
  const { live, backtest } = setup(t, (command, args) => {
    calls.push([command, args])
    return result
  })
  useConfigStore().update('custom-id', { topN: 19, excludeTopN: 8 })
  await live.refresh('custom-id')
  await backtest.run('custom-id')
  assert.equal(calls.length, 2)
  for (const [, args] of calls) {
    assert.equal(args.systemId, 'custom-id')
    assert.equal(args.config.topN, 19)
    assert.equal(args.config.excludeTopN, 8)
  }
})

function setup(t, invoke) {
  setActivePinia(createPinia())
  mockIPC(async (command, args) => {
    const response = await invoke(command, args)
    // Ordinary fixtures represent a current engine; explicit tracking=null
    // exercises legacy-engine recovery below.
    if (command.endsWith('|live_eval') && response && !('tracking' in response)) {
      return { ...response, asOf: '2026-09-30', tracking: { startDate: args.config.liveStartDate, endDate: '2026-09-30' } }
    }
    return response
  })
  t.after(clearMocks)
  return { live: useLiveStore(), backtest: useBacktestStore() }
}

test('legacy rotation defaults and single-asset copies survive load, save and switching modes', async t => {
  const saved = { legacy: { topN: 17, cadence: 'weekly' } }
  setup(t, (command, args) => {
    if (command.endsWith('|get_system_config')) return structuredClone(saved[args.systemId])
    if (command.endsWith('|save_system_config')) {
      saved[args.systemId] = JSON.parse(JSON.stringify(args.config))
      return JSON.parse(JSON.stringify(args.config))
    }
  })
  const config = useConfigStore()
  await config.load('legacy')
  assert.equal(config.get('legacy').mode, 'rotation')
  const market = { exchange: 'kraken', pair: 'ETH/BTC', timeframe: '4h', direction: 'long_short' }
  config.update('legacy', { mode: 'single_asset', singleAsset: market })
  assert.equal(effectiveCadence(config.get('legacy')), '4h')
  assert.equal(await config.save('legacy'), true)
  config.forget('legacy')
  await config.load('legacy')
  assert.deepEqual(config.get('legacy').singleAsset, market)
  config.remember('copy', structuredClone(saved.legacy))
  config.update('copy', { singleAsset: { ...market, direction: 'long_cash' } })
  assert.equal(config.get('legacy').singleAsset.direction, 'long_short')
  config.update('legacy', { mode: 'rotation' })
  assert.equal(config.get('legacy').topN, 17)
  assert.equal(effectiveCadence(config.get('legacy')), 'weekly')
  assert.deepEqual(config.get('legacy').singleAsset, market)
})

test('results from another mode, venue, pair, timeframe or direction stay hidden', t => {
  setup(t, () => ({}))
  const config = useConfigStore()
  const market = { exchange: 'coinbase', pair: 'BTC/USD', timeframe: '1d', direction: 'long_cash' }
  assert.equal(matchesMarket({}, config.get('custom')), true)
  config.update('custom', { mode: 'single_asset', singleAsset: market })
  const cfg = config.get('custom')
  assert.equal(matchesMarket({}, cfg), false)
  assert.equal(matchesMarket({ mode: 'single_asset', singleAsset: market }, cfg), true)
  for (const patch of [{ exchange: 'kraken' }, { pair: 'BTC/USDT' }, { timeframe: '4h' }, { direction: 'long_short' }]) {
    assert.equal(matchesMarket({ mode: 'single_asset', singleAsset: { ...market, ...patch } }, cfg), false)
  }
})

test('single-asset requests restart an outdated engine once and reject silent rotation results', async t => {
  const calls = []
  const { live, backtest } = setup(t, command => {
    calls.push(command)
    return command.endsWith('|engine_status') ? { status: 'running' } : result
  })
  useConfigStore().update('single', { mode: 'single_asset' })
  await live.refresh('single')
  await backtest.run('single')
  assert.equal(calls.filter(c => c.endsWith('|live_eval')).length, 2)
  assert.equal(calls.filter(c => c.endsWith('|run_backtest')).length, 2)
  assert.equal(calls.filter(c => c.endsWith('|start_engine')).length, 2)
  for (const state of [live.stateFor('single'), backtest.stateFor('single')]) {
    assert.match(state.error, /does not support this system mode/)
    assert.equal(state.result, null)
  }
})

test('a restarted engine returns the requested single-asset market and direction', async t => {
  let runs = 0
  const market = { exchange: 'kraken', pair: 'BTC/USD', timeframe: '4h', direction: 'long_short' }
  const { backtest } = setup(t, command => {
    if (command.endsWith('|run_backtest')) return ++runs === 1 ? result : { ...result, mode: 'single_asset', singleAsset: market }
    return { status: 'running' }
  })
  useConfigStore().update('single', { mode: 'single_asset', singleAsset: market })
  await backtest.run('single')
  assert.equal(runs, 2)
  assert.equal(backtest.stateFor('single').error, null)
  assert.deepEqual(backtest.stateFor('single').result.singleAsset, market)
})

test('a backtest waiting for live is queued and cannot claim live progress', async t => {
  const liveJob = deferred()
  const backtestJob = deferred()
  const calls = []
  const { live, backtest } = setup(t, command => {
    calls.push(command)
    return command.endsWith('|live_eval') ? liveJob.promise : backtestJob.promise
  })
  const first = live.refresh('lces')
  await tick()
  const second = backtest.run('lces')
  await tick()
  assert.equal(calls.length, 1)
  assert.equal(backtest.runningSystemId, null)
  assert.match(backtest.stateFor('lces').progressLabel, /Queued/)
  backtest.setProgress('Wrong job', 0.9)
  assert.equal(backtest.stateFor('lces').progressValue, 0)
  liveJob.resolve({})
  await first
  await tick()
  assert.equal(live.runningSystemId, null)
  assert.equal(backtest.runningSystemId, 'lces')
  assert.equal(calls.length, 2)
  backtestJob.resolve(result)
  await second
  assert.equal(backtest.stateFor('lces').isRunning, false)
})

test('a failed live request releases the queue for the backtest', async t => {
  const job = deferred()
  const { live, backtest } = setup(t, command => command.endsWith('|live_eval') ? job.promise : result)
  const first = live.refresh('lces')
  await tick()
  const second = backtest.run('lces')
  job.reject('CoinGecko denied access (HTTP 401)')
  await Promise.all([first, second])
  assert.match(live.stateFor('lces').error, /401/)
  assert.equal(backtest.stateFor('lces').error, null)
  assert.deepEqual(backtest.stateFor('lces').result.strategies, [])
  assert.equal(backtest.runningSystemId, null)
})

test('duplicate backtest starts cannot enqueue the same system twice', async t => {
  const job = deferred()
  let calls = 0
  const { backtest } = setup(t, () => { calls++; return job.promise })
  const first = backtest.run('lces')
  const duplicate = backtest.run('lces')
  await tick()
  assert.equal(calls, 1)
  job.resolve(result)
  await Promise.all([first, duplicate])
  assert.equal(calls, 1)
})

test('duplicate live starts cannot enqueue the same system twice', async t => {
  const job = deferred()
  let calls = 0
  const { live } = setup(t, () => { calls++; return job.promise })
  const first = live.refresh('lces')
  const duplicate = live.refresh('lces')
  await tick()
  assert.equal(calls, 1)
  job.resolve({})
  await Promise.all([first, duplicate])
  assert.equal(calls, 1)
})

test('the pickers show one row per base indicator with its versions; the values stay version keys', () => {
  const verdict = score => ({ score, grade: score >= 80 ? 'A' : 'B', certified: score >= 70, source: 'release' })
  const catalog = [
    {
      key: 'dcl', name: 'DonchianLevels', role: 'standard', certification: null,
      versions: { standard: 'dcl', optimized: 'dcl_opt', optimized_1h: 'dcl_opt_1h', optimized_4h: null, optimized_1d: 'dcl_opt_1d' },
      timeframes: { '1d': verdict(71), '1h': verdict(60) },
    },
    { key: 'dcl_opt', name: 'DonchianLevels · Optimized', base_key: 'dcl', role: 'optimized', variant: { base_key: 'dcl', label: 'Optimized', status: 'release', role: 'optimized' }, certification: null, timeframes: { '1d': verdict(78) } },
    { key: 'dcl_opt_1h', name: 'DonchianLevels · Optimized 1H', base_key: 'dcl', role: 'optimized_1h', variant: { base_key: 'dcl', label: 'Optimized 1H', status: 'release', role: 'optimized_1h' }, certification: null, timeframes: { '1h': verdict(66) } },
    { key: 'dcl_opt_1d', name: 'DonchianLevels · Optimized 1D', base_key: 'dcl', role: 'optimized_1d', variant: { base_key: 'dcl', label: 'Optimized 1D', status: 'release', role: 'optimized_1d' }, certification: null, timeframes: { '1d': verdict(84) } },
    { key: 'dcl_fast', name: 'DonchianLevels · fast', base_key: 'dcl', role: null, variant: { base_key: 'dcl', label: 'fast', status: 'research' }, certification: null, timeframes: { '1d': verdict(50) } },
    { key: 'dmi', name: 'DMI', certification: null, timeframes: { '1d': verdict(74) } },
  ]

  const daily = indicatorOptionRows(catalog, '1d')
  assert.deepEqual(daily.map(o => o.name), ['DonchianLevels', 'DMI', 'DonchianLevels › fast'], 'versions fold into their base; research keys keep a row')
  const dcl = daily[0]
  assert.equal(dcl.value, 'dcl_opt_1d', 'a click on the row picks the version of the cadence track')
  assert.equal(dcl.score, 84)
  assert.deepEqual(dcl.versions.map(v => [v.value, v.short, v.matches]), [
    ['dcl', 'S', false], ['dcl_opt', 'G', false], ['dcl_opt_1h', '1H', false], ['dcl_opt_1d', '1D', true],
  ])
  assert.equal(daily[1].versions, undefined, 'an indicator without versions stays a plain row')
  assert.equal(dcl.versions[2].tag, 'no 1d verdict', 'a timeframe version is only measured on its own track')
  assert.equal(findIndicatorOption(daily, 'dcl_opt'), dcl, "LCES's stored key finds its base row")
  assert.equal(findIndicatorOption(daily, 'dcl_fast').name, 'DonchianLevels › fast')
  assert.equal(findIndicatorOption(daily, 'nope'), undefined)

  const fourHour = indicatorOptionRows(catalog, '4h')
  assert.equal(fourHour.find(o => o.name === 'DonchianLevels').value, 'dcl_opt', 'no 4h version: the general one')
  const twelveHour = indicatorOptionRows(catalog, '12h')
  assert.ok(twelveHour.find(o => o.name === 'DonchianLevels').versions.every(v => !v.matches), '12h has no track, so nothing is marked')

  const stored = ['dmi', 'nope', 'dcl_fast', 'dcl_opt']
  assert.deepEqual(sortByOptions(stored, daily), ['dcl_opt', 'dmi', 'dcl_fast', 'nope'],
    'picked values read in picker order whatever order they were stored in; unknown keys last')
  assert.deepEqual(sortByOptions(['dmi', 'dcl_opt'], daily), sortByOptions(['dcl_opt', 'dmi'], daily))
  assert.deepEqual(stored, ['dmi', 'nope', 'dcl_fast', 'dcl_opt'], 'the stored list is left as it is')
})


test('chart log coordinates retain real equity values, including losses and zero', async () => {
  const { toEquityLog, fromEquityLog } = await import('../modules/systems/app/utils/equityScale.ts')
  const values = [-1e6, -1, -0.000001, 0, 0.000001, 0.01, 1, 13.57, 32588.62, 1e12]
  const coordinates = values.map(toEquityLog)
  assert.ok(coordinates.every(Number.isFinite))
  assert.equal(coordinates[3], 0)
  for (let i = 1; i < coordinates.length; i++) assert.ok(coordinates[i] > coordinates[i - 1])
  for (const value of values) {
    assert.ok(Math.abs(fromEquityLog(toEquityLog(value)) - value) <= Math.max(1, Math.abs(value)) * 1e-12)
  }
  // Equal multiplicative growth occupies equal plot distance, across the
  // five orders of magnitude in the reported backtest.
  const steps = [1, 10, 100, 1000, 10000, 100000].map(toEquityLog)
  for (let i = 1; i < steps.length; i++) assert.ok(Math.abs(steps[i] - steps[i - 1] - 1) < 0.0001)
})

test('a savings plan grows with the curve from the bar each deposit arrives on', async () => {
  const { moneyOf, planOf } = await import('../modules/systems/app/utils/deposits.ts')
  // The user's example: 1,000$ start, +100$ a month, +5% a month, flat on each month's first close.
  const curve = [
    { time: '2025-01-01', value: 1 }, { time: '2025-01-31', value: 1.05 },
    { time: '2025-02-01', value: 1.05 }, { time: '2025-02-28', value: 1.1025 },
    { time: '2025-03-01', value: 1.1025 }, { time: '2025-03-31', value: 1.157625 },
  ]
  const starts = [{ time: '2025-02-01', keep: 1 }, { time: '2025-03-01', keep: 1 }]
  const money = moneyOf(curve, starts, { start: 1000, monthly: 100 })
  assert.equal(money.putIn, 1200)
  assert.ok(Math.abs(money.value - 1372.875) < 1e-9)
  // Up to February only: 1,207.50$ of 1,100$.
  const feb = moneyOf(curve.slice(0, 4), starts.slice(0, 1), { start: 1000, monthly: 100 })
  assert.ok(Math.abs(feb.value - 1207.5) < 1e-9)
  // A deposit into a coin pays its fill; no deposit needs no month starts (an older engine, a benchmark).
  const fee = moneyOf(curve, [{ time: '2025-02-01', keep: 0.999 }, { time: '2025-03-01', keep: 1 }], { start: 1000, monthly: 100 })
  assert.ok(Math.abs(money.value - fee.value - 0.1 * 1.157625 / 1.05) < 1e-9)
  assert.ok(Math.abs(moneyOf(curve, undefined, { start: 500, monthly: 0 }).value - 578.8125) < 1e-9)
  assert.equal(moneyOf(curve, undefined, { start: 500, monthly: 10 }), null)
  assert.equal(moneyOf([], starts, { start: 500, monthly: 10 }), null)
  // Configs saved before the money settings get the defaults; nonsense never reaches the table.
  assert.deepEqual(planOf({}), { start: 1000, monthly: 0 })
  assert.deepEqual(planOf({ startAmount: 2500, monthlyDeposit: 50 }), { start: 2500, monthly: 50 })
  assert.deepEqual(planOf({ startAmount: -1, monthlyDeposit: Number.NaN }), { start: 1000, monthly: 0 })
})

test('the money chart has the plan on every bar, with and without deposits', async () => {
  const { moneySeries, moneyOf } = await import('../modules/systems/app/utils/deposits.ts')
  const curve = [
    { time: '2025-01-01', value: 1 }, { time: '2025-01-31', value: 1.05 },
    { time: '2025-02-01', value: 1.05 }, { time: '2025-02-28', value: 1.1025 },
  ]
  const starts = [{ time: '2025-02-01', keep: 1 }]
  const series = moneySeries(curve, starts, { start: 1000, monthly: 100 })
  assert.deepEqual(series.map(p => p.putIn), [1000, 1000, 1100, 1100])
  assert.deepEqual(series.map(p => Math.round(p.value * 100) / 100), [1000, 1050, 1150, 1207.5])
  assert.deepEqual(series.map(p => Math.round(p.without * 100) / 100), [1000, 1050, 1050, 1102.5])
  // Its last point is the table's money, and without deposits both lines are the same.
  assert.deepEqual(moneyOf(curve, starts, { start: 1000, monthly: 100 }), { putIn: 1100, value: series.at(-1).value })
  assert.ok(moneySeries(curve, undefined, { start: 1000, monthly: 0 }).every(p => p.value === p.without && p.putIn === 1000))
})
