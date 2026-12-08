// HUD position calculator: numbers that cannot be traded as shown are warned.
// Run: node --test scripts/test-hud-calculator.mjs
import assert from 'node:assert/strict'
import { test } from 'node:test'
import { reactive, ref } from 'vue'

// Nuxt auto-imports these in the app.
globalThis.reactive = reactive
globalThis.ref = ref
const { useCalculator } = await import('../modules/hud/app/composables/useCalculator.ts')

function run({ long = true, entry, sl, tp, capital = 100, risk = 1, leverage = 5 }) {
  const calc = useCalculator()
  Object.assign(calc.inputs, { capital, riskPercent: risk, leverage, makerFee: 0, takerFee: 0 })
  Object.assign(calc.levels, { entry, sl, tp })
  calc.isLong.value = long
  return calc.calculate()
}

test('a plain setup has no warnings', () => {
  const r = run({ entry: 100, sl: 98, tp: 106 })
  assert.deepEqual(r.warnings, [])
})

test('a margin above the capital is warned', () => {
  // 1% of 100$ risked over a 0.1% stop: a 1000$ position, 200$ margin at 5x.
  const r = run({ entry: 100, sl: 99.9, tp: 101 })
  assert.equal(r.warnings.length, 1, r.warnings)
  assert.match(r.warnings[0], /Margin 200\.00\$ is more than the capital 100\.00\$/)
})

test('a stop beyond the liquidation price is warned, long and short', () => {
  // 10x: liquidated about 10% away; a 15% stop is never reached.
  const long = run({ entry: 100, sl: 85, tp: 120, leverage: 10, risk: 1 })
  assert.ok(long.warnings.some(w => /liquidation price \(about 90\) at 10x/.test(w)), long.warnings)
  const short = run({ long: false, entry: 100, sl: 115, tp: 80, leverage: 10, risk: 1 })
  assert.ok(short.warnings.some(w => /liquidation price \(about 110\) at 10x/.test(w)), short.warnings)
  const inside = run({ entry: 100, sl: 95, tp: 120, leverage: 10, risk: 1 })
  assert.ok(!inside.warnings.some(w => /liquidation/.test(w)), inside.warnings)
})
