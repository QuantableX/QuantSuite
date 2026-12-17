<script setup lang="ts">
/** A fund's settings, for a new fund and an existing one. A fund holds systems or sub-funds (other funds, one level
 *  deep). A sub-fund's money, deposits and dates are its fund's: its form shows only its systems and its split. */
import { invoke } from '@tauri-apps/api/core'
import { useSystemsStore } from '#systems/stores/systems'
import { useFundsStore, emptyFund, backtestWindow } from '#systems/stores/funds'
import { FUND_LOOKBACKS, FUND_METHODS, FUND_REBALANCES, KELLY_FRACTIONS, money, usesPerformance } from '#systems/utils/funds'
import type { Fund } from '#systems/types'

/** `parentId`: a new fund made inside that fund, as its sub-fund. */
const props = defineProps<{ fund?: Fund; parentId?: string }>()
const emit = defineEmits<{ saved: [fund: Fund]; cancel: [] }>()
const systems = useSystemsStore()
const funds = useFundsStore()
const router = useRouter()

/** UTC, as the store checks dates. */
const today = new Date().toISOString().slice(0, 10)

type Holds = 'systems' | 'subFunds'

function fresh(): Fund {
  if (!props.fund) return emptyFund()
  const copy: Fund = JSON.parse(JSON.stringify(props.fund))
  copy.monthlyDeposit ??= 0  // saved before deposits existed
  if (!copy.startDate) Object.assign(copy, backtestWindow())  // saved before the window existed
  copy.endDate ||= today  // no end: through today
  copy.subFunds ??= []
  return copy
}
const form = ref<Fund>(fresh())
const holds = ref<Holds>(funds.holdsSubFunds(props.fund) ? 'subFunds' : 'systems')
const filter = ref('')
const busy = ref(false)
const error = ref<string | null>(null)
watch(() => props.fund, () => {
  form.value = fresh()
  holds.value = funds.holdsSubFunds(props.fund) ? 'subFunds' : 'systems'
  error.value = null
})

/** The fund this one is a sub-fund of (or is made in): its money and dates are that fund's. */
const parent = computed(() => props.parentId ? funds.byId(props.parentId) : props.fund ? funds.parentOf(props.fund.id) : undefined)
const ofSubFunds = computed(() => !parent.value && holds.value === 'subFunds')
const noun = computed(() => ofSubFunds.value ? 'sub-fund' : 'system')

// A system (or sub-fund) deleted since is shown nowhere here: saving drops it.
const known = computed(() => form.value.members.filter(id => systems.byId(id)))
const removed = computed(() => form.value.members.length - known.value.length)
const knownSubs = computed(() => (form.value.subFunds ?? []).filter(id => funds.byId(id)))
const listed = computed(() => {
  const term = filter.value.trim().toLowerCase()
  const ready = systems.systems.filter(s => s.status === 'ready')
  return term ? ready.filter(s => `${s.name} ${s.short ?? ''}`.toLowerCase().includes(term)) : ready
})
/** Funds that can be a sub-fund here: funds of systems that are no other fund's sub-fund. */
const candidates = computed(() => {
  const term = filter.value.trim().toLowerCase()
  const id = form.value.id
  return funds.funds
    .filter(f => f.id !== id && !funds.holdsSubFunds(f) && (!funds.parentOf(f.id) || funds.parentOf(f.id)?.id === id))
    .filter(f => !term || f.name.toLowerCase().includes(term))
})
function systemCount(f: Fund) {
  const count = f.members.filter(id => systems.byId(id)).length
  return `${count} ${count === 1 ? 'system' : 'systems'}`
}

const chosen = computed(() => ofSubFunds.value ? knownSubs.value : known.value)
const method = computed(() => FUND_METHODS.find(m => m.id === form.value.method))
const fixedTotal = computed(() => chosen.value.reduce((sum, id) => sum + (Number(form.value.fixedPct[id]) || 0), 0))
const equalShare = computed(() => chosen.value.length ? form.value.amount / chosen.value.length : 0)
/** The hint under the fields, as whole sentences in one string: separate template blocks lost the space between them. */
const hint = computed(() => {
  const f = form.value
  const count = chosen.value.length
  const sub = !!parent.value
  const monthly = !sub && Number(f.monthlyDeposit) > 0 ? Number(f.monthlyDeposit) : 0
  const parts: string[] = []
  if (f.method === 'equal' && count) {
    const deposit = monthly ? `, plus ${money(monthly / count)} each on the 1st of every month` : ''
    parts.push(sub ? `The same share for every system of its part of ${parent.value?.name}.` : `The same share for every ${noun.value}: ${money(equalShare.value)} each${deposit}.`)
  } else {
    parts.push((method.value?.hint ?? '').replace(/system/g, noun.value))
    if (f.method === 'fixed') parts.push(`${fixedTotal.value}% assigned.`)
    if (usesPerformance(f.method)) {
      parts.push(`Until a full lookback exists the split is Equal. A ${noun.value} that lost money over the lookback gets nothing, except under Inverse volatility.`)
      const cap = Number(f.capPct)
      if (count >= 2 && cap * count <= 100 + 1e-9) {
        parts.push(`With ${count} ${noun.value}s and a cap of ${cap}%, each gets at most ${cap}%: the method cannot weight them. Raise the cap to let it.`)
      }
    }
    if (monthly) {
      const split = f.method === 'fixed' ? 'split by the same shares' : 'split by that day\'s shares'
      parts.push(`Plus ${money(monthly)} on the 1st of every month, ${split}.`)
    }
  }
  if (ofSubFunds.value) parts.push('Each sub-fund then splits its part between its systems by its own method and rebalances by its own period.')
  return parts.filter(Boolean).join(' ')
})

function toggle(id: string, on: boolean) {
  form.value.members = on ? [...known.value, id] : known.value.filter(m => m !== id)
}
function toggleSub(id: string, on: boolean) {
  form.value.subFunds = on ? [...knownSubs.value, id] : knownSubs.value.filter(m => m !== id)
}

/** Funds about to become sub-funds that trade by themselves (their Execution is not Off). Unknown when QuantAlgo
 *  cannot answer: the runs refuse such a fund then. */
async function tradingAlone(ids: string[]) {
  const out: string[] = []
  for (const id of ids) {
    try {
      const view = await invoke<{ settings: { mode: string } }>('plugin:algo|manual_execution_get', { system_id: `fund:${id}` })
      if (view.settings.mode !== 'off') out.push(`${funds.byId(id)?.name ?? id} (${view.settings.mode})`)
    } catch { /* QuantAlgo not loaded: the runs check it */ }
  }
  return out
}

async function save() {
  if (busy.value) return
  busy.value = true
  error.value = null
  try {
    // An end of today is saved as none, so the backtest keeps running through today on later days.
    const endDate = form.value.endDate && form.value.endDate < today ? form.value.endDate : undefined
    const subFunds = ofSubFunds.value ? knownSubs.value : undefined
    if (subFunds) {
      const joining = subFunds.filter(id => !(props.fund?.subFunds ?? []).includes(id))
      const alone = await tradingAlone(joining)
      if (alone.length) {
        error.value = `${alone.join(', ')} ${alone.length === 1 ? 'trades' : 'trade'} by itself: set its Execution to Off first. A sub-fund trades through its fund.`
        return
      }
    }
    emit('saved', await funds.save({ ...form.value, endDate, members: ofSubFunds.value ? [] : known.value, subFunds }, props.parentId))
  } catch (e) {
    error.value = String(e)
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <form class="qs-fund-form" @submit.prevent="save">
    <section class="card qs-fund-form__panel">
      <label class="qs-fund-form__wide"><span class="label">Name</span><input v-model="form.name" class="input" required maxlength="80" :placeholder="parent ? 'My sub-fund' : 'My fund'" :disabled="busy" /></label>
      <template v-if="!parent">
        <label><span class="label">Amount ($)</span><input v-model.number="form.amount" class="input" type="number" min="0" step="any" required :disabled="busy" /></label>
        <label><span class="label">Monthly deposit ($)</span><input v-model.number="form.monthlyDeposit" class="input" type="number" min="0" step="any" :disabled="busy" /></label>
      </template>
      <label v-if="!parent"><span class="label">Holds</span>
        <select v-model="holds" class="select" :disabled="busy"><option value="systems">Systems</option><option value="subFunds">Sub-funds</option></select>
      </label>
      <label><span class="label">Rebalance</span>
        <select v-model="form.rebalance" class="select" :disabled="busy"><option v-for="r in FUND_REBALANCES" :key="r.id" :value="r.id">{{ r.label }}</option></select>
      </label>
      <label class="qs-fund-form__wide"><span class="label">Split method</span>
        <select v-model="form.method" class="select" :disabled="busy"><option v-for="m in FUND_METHODS" :key="m.id" :value="m.id">{{ m.label }}</option></select>
      </label>
      <label v-if="usesPerformance(form.method)"><span class="label">Lookback</span>
        <select v-model.number="form.lookbackDays" class="select" :disabled="busy"><option v-for="d in FUND_LOOKBACKS" :key="d" :value="d">{{ d }} days</option></select>
      </label>
      <label v-if="usesPerformance(form.method)"><span class="label">Cap per {{ noun }} (%)</span><input v-model.number="form.capPct" class="input" type="number" min="1" max="100" step="1" :disabled="busy" /></label>
      <label v-if="form.method === 'kelly'"><span class="label">Kelly fraction</span>
        <select v-model.number="form.kellyFraction" class="select" :disabled="busy"><option v-for="k in KELLY_FRACTIONS" :key="k.value" :value="k.value">{{ k.label }}</option></select>
      </label>
      <template v-if="!parent">
        <label><span class="label">Live start</span><input v-model="form.liveStartDate" class="input" type="date" :disabled="busy" /></label>
        <label><span class="label">Backtest start</span><input v-model="form.startDate" class="input" type="date" required :max="form.endDate" :disabled="busy" /></label>
        <label><span class="label">Backtest end</span><input v-model="form.endDate" class="input" type="date" required :min="form.startDate" :max="today" :disabled="busy" /></label>
      </template>
      <p v-if="parent" class="qs-fund-form__hint qs-fund-form__parent">
        A sub-fund of <NuxtLink :to="`/algo/manual/funds/${parent.id}/settings`">{{ parent.name }}</NuxtLink>: its money, deposits,
        dates and trading are {{ parent.name }}'s. Here you choose its systems and how it splits its part between them.
      </p>
      <p class="qs-fund-form__hint">{{ hint }}</p>
    </section>

    <section class="card qs-fund-form__systems">
      <div class="qs-fund-form__systems-head">
        <span class="label">{{ ofSubFunds ? `Sub-funds (${knownSubs.length})` : `Systems (${known.length})` }}</span>
        <div class="qs-fund-form__head-actions">
          <button v-if="ofSubFunds && props.fund && funds.holdsSubFunds(props.fund)" type="button" class="btn" :disabled="busy"
            @click="router.push(`/algo/manual/funds/new?parent=${props.fund.id}`)">New sub-fund</button>
          <input v-model="filter" class="input qs-fund-form__filter" placeholder="Filter" :aria-label="ofSubFunds ? 'Filter funds' : 'Filter systems'" />
        </div>
      </div>
      <div v-if="ofSubFunds" class="qs-fund-form__list">
        <div v-for="f in candidates" :key="f.id" class="qs-fund-form__system">
          <label class="qs-check">
            <input type="checkbox" :checked="knownSubs.includes(f.id)" :disabled="busy" @change="toggleSub(f.id, ($event.target as HTMLInputElement).checked)" />
            <span>{{ f.name }} <span class="qs-fund-form__muted">· {{ systemCount(f) }}</span></span>
          </label>
          <input v-if="form.method === 'fixed' && knownSubs.includes(f.id)" v-model.number="form.fixedPct[f.id]" class="input qs-fund-form__share" type="number" min="0" max="100" step="any" placeholder="%" :aria-label="`Share of ${f.name} in percent`" :disabled="busy" />
        </div>
        <p v-if="!candidates.length" class="qs-fund-form__hint">
          {{ filter.trim() ? 'No fund matches.' : 'No fund can be a sub-fund yet: a sub-fund is a fund of systems that is in no other fund.' }}
        </p>
      </div>
      <div v-else class="qs-fund-form__list">
        <div v-for="s in listed" :key="s.id" class="qs-fund-form__system">
          <label class="qs-check">
            <input type="checkbox" :checked="known.includes(s.id)" :disabled="busy" @change="toggle(s.id, ($event.target as HTMLInputElement).checked)" />
            <span :title="s.name">{{ s.short?.trim() ? `${s.short} · ${s.name}` : s.name }}</span>
          </label>
          <input v-if="form.method === 'fixed' && known.includes(s.id)" v-model.number="form.fixedPct[s.id]" class="input qs-fund-form__share" type="number" min="0" max="100" step="any" placeholder="%" :aria-label="`Share of ${s.name} in percent`" :disabled="busy" />
        </div>
        <p v-if="!listed.length" class="qs-fund-form__hint">No system matches.</p>
      </div>
      <p v-if="ofSubFunds && props.fund && !funds.holdsSubFunds(props.fund)" class="qs-fund-form__hint">Save first to make new sub-funds inside this fund; funds of systems you already have can be ticked here.</p>
      <p v-if="ofSubFunds && !props.fund" class="qs-fund-form__hint">Tick funds you already have. After saving you can also make new sub-funds inside this fund.</p>
      <p v-if="!ofSubFunds && removed" class="qs-fund-form__hint">{{ removed }} deleted {{ removed === 1 ? 'system' : 'systems' }} will be dropped from this fund on saving.</p>
      <p v-if="!ofSubFunds && props.fund && funds.holdsSubFunds(props.fund)" class="qs-fund-form__hint">Saved with systems, this fund lets its sub-funds go: they become funds of their own again.</p>
    </section>

    <p v-if="error" class="qs-fund-form__error" role="alert">{{ error }}</p>
    <div class="qs-fund-form__actions">
      <slot name="actions" />
      <button type="button" class="btn" :disabled="busy" @click="emit('cancel')">Cancel</button>
      <button class="btn btn-primary" :disabled="busy">{{ busy ? 'Saving…' : parent && !props.fund ? 'Save sub-fund' : 'Save fund' }}</button>
    </div>
  </form>
</template>

<style scoped>
.qs-fund-form { display: flex; flex-direction: column; flex: 1; gap: var(--qss-gap); min-height: 0; }
.qs-fund-form__panel { flex-shrink: 0; display: grid; grid-template-columns: repeat(4, minmax(0, 1fr)); gap: var(--qss-gap); padding: var(--qss-panel-pad); }
.qs-fund-form__panel label { display: flex; flex-direction: column; min-width: 0; }
.qs-fund-form__wide { grid-column: span 2; }
.qs-fund-form__hint { grid-column: 1 / -1; margin: 0; color: var(--qs-text-muted); font-size: var(--qss-text-label); line-height: 1.5; }
.qs-fund-form__parent { color: var(--qs-text-secondary); }
.qs-fund-form__parent a { color: var(--qs-accent); }
.qs-fund-form__muted { color: var(--qs-text-muted); }
.qs-fund-form__systems { flex: 1; display: flex; flex-direction: column; gap: var(--qss-gap-tight); min-height: 120px; padding: var(--qss-panel-pad); }
.qs-fund-form__systems-head { flex-shrink: 0; display: flex; align-items: center; justify-content: space-between; gap: var(--qss-gap); }
.qs-fund-form__head-actions { display: flex; align-items: center; gap: var(--qss-gap-tight); min-width: 0; }
.qs-fund-form__head-actions .btn { flex-shrink: 0; white-space: nowrap; }
.qs-fund-form__filter { max-width: 220px; }
.qs-fund-form__list { flex: 1; min-height: 0; overflow-y: auto; display: grid; grid-template-columns: repeat(auto-fill, minmax(260px, 1fr)); align-content: start; gap: 2px var(--qss-gap); }
.qs-fund-form__system { display: flex; align-items: center; justify-content: space-between; gap: 8px; min-width: 0; min-height: 30px; }
.qs-fund-form__system .qs-check { min-width: 0; }
.qs-fund-form__system .qs-check span { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.qs-fund-form__share { flex: 0 0 72px; width: 72px; }
.qs-fund-form__error { flex-shrink: 0; margin: 0; color: var(--qs-error); font-size: var(--qss-text-label); overflow-wrap: anywhere; }
.qs-fund-form__actions { flex-shrink: 0; display: flex; justify-content: flex-end; flex-wrap: wrap; gap: var(--qss-gap-tight); }
</style>
