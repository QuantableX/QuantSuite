<script setup lang="ts">
definePageMeta({ layout: 'systems', path: '/algo/manual/:id/settings' })

import { useAppStore } from '#systems/stores/app'
import { useSystemsStore } from '#systems/stores/systems'
import { useConfigStore } from '#systems/stores/config'
import { useEngine } from '#systems/composables/useEngine'
import { useBacktestStore } from '#systems/stores/backtest'
import { useLiveStore } from '#systems/stores/live'
import { strategyIcon } from '#systems/utils/strategyIcons'
import SystemsSettingsSymbolSelect from '#systems/components/Settings/SymbolSelect.vue'
import type { SystemMode } from '#systems/types'

const route = useRoute()
const app = useAppStore()
const systems = useSystemsStore()
const config = useConfigStore()
const engine = useEngine()
const router = useRouter()
const backtest = useBacktestStore()
const live = useLiveStore()

const systemId = computed(() => route.params.id as string)
const system = computed(() => systems.byId(systemId.value))
const cfg = computed(() => config.get(systemId.value))
const planned = computed(() => system.value?.status !== 'ready')

const saving = ref(false)
const savedAt = ref<string | null>(null)
const engineRunning = computed(() => app.engineStatus.status === 'running')
const panel = ref<'configuration' | 'signals' | 'data'>('configuration')
const name = ref('')
const short = ref('')
const description = ref('')
const icon = ref('grid')
const confirmDelete = ref(false)
const deleting = ref(false)
const deleteError = ref<string | null>(null)
const evaluating = computed(() => backtest.stateFor(systemId.value).isRunning || live.stateFor(systemId.value).loading)
watch(system, s => {
  name.value = s?.name ?? ''
  short.value = s?.short ?? ''
  description.value = s?.description ?? ''
  icon.value = strategyIcon(s).id
  confirmDelete.value = false
}, { immediate: true })
// Warm cache: a return to this module always shows the first step.
onDeactivated(() => { confirmDelete.value = false })

let savedTimer: ReturnType<typeof setTimeout> | null = null

onMounted(() => config.load(systemId.value))
onUnmounted(() => { if (savedTimer) clearTimeout(savedTimer) })

async function save() {
  if (!system.value || !name.value.trim()) return
  saving.value = true
  const metadata = { ...system.value, name: name.value.trim(), short: short.value.trim(), description: description.value.trim(), icon: icon.value }
  const ok = await config.save(systemId.value, metadata)
  saving.value = false
  if (!ok) return
  systems.replace(metadata)
  // Inline confirmation next to the button, gone again after a few seconds.
  savedAt.value = new Date().toLocaleTimeString('en-US', { hourCycle: 'h23' })
  if (savedTimer) clearTimeout(savedTimer)
  savedTimer = setTimeout(() => { savedAt.value = null }, 4000)
}

const engineBusy = ref(false)
async function remove() {
  if (evaluating.value || deleting.value) return
  const id = systemId.value
  deleting.value = true
  deleteError.value = null
  try {
    await systems.remove(id)
    config.forget(id)
    app.setActiveSystem(systems.systems[0]?.id ?? '')
    await router.replace('/algo/manual')
  } catch (e) {
    deleteError.value = String(e)
  } finally {
    deleting.value = false
  }
}

const engineError = ref<string | null>(null)
async function toggleEngine() {
  engineBusy.value = true
  engineError.value = null
  try {
    if (app.engineStatus.status === 'running') await engine.stopEngine()
    else await engine.startEngine()
    await app.refreshEngineStatus()
  } catch (e) {
    // A missing Python or a failed spawn would otherwise only reset the button.
    engineError.value = String(e)
  } finally {
    engineBusy.value = false
  }
}
</script>

<template>
  <SystemsSystemPlanned v-if="planned" :system="system" />
  <div v-else class="qs-settings" :data-panel="panel">
    <header class="qs-settings__head">
      <h1 class="qs-settings__title">{{ system?.name }}</h1>
      <span class="qs-settings__engine" :class="{ 'qs-settings__engine--on': engineRunning }">
        <span class="qs-settings__dot" />
        {{ engineRunning ? 'engine running' : 'engine stopped' }}
      </span>
      <div class="qs-settings__actions">
        <Transition name="fade">
          <span v-if="savedAt" class="qs-settings__saved">Saved {{ savedAt }}</span>
        </Transition>
        <button class="btn" :disabled="engineBusy" @click="toggleEngine">
          {{ engineRunning ? 'Stop Engine' : 'Start Engine' }}
        </button>
        <button class="btn btn-primary" :disabled="saving || deleting || !name.trim() || !config.configBySystem[systemId]" @click="save">
          {{ saving ? 'Saving…' : 'Save strategy' }}
        </button>
      </div>
    </header>

    <div v-if="engineError" class="qs-settings__error">{{ engineError }}</div>

    <section class="card qs-settings__identity" aria-label="Strategy details">
      <label class="qs-settings__name"><span class="label">Name</span><input v-model="name" class="input" :disabled="saving || deleting" required /></label>
      <label><span class="label">Short label (optional)</span><input v-model="short" class="input" :disabled="saving || deleting" /></label>
      <SystemsSettingsSymbolSelect v-model="icon" :disabled="saving || deleting" />
      <label><span class="label">System mode</span><select class="select" :value="cfg.mode" :disabled="saving || deleting || evaluating"
        @change="config.update(systemId, { mode: ($event.target as HTMLSelectElement).value as SystemMode })">
        <option value="rotation">Evaluation Rotation System</option><option value="single_asset">Single Asset</option>
      </select></label>
      <label class="qs-settings__description"><span class="label">Description</span><input v-model="description" class="input" :disabled="saving || deleting" /></label>
      <div class="qs-settings__manage">
        <button class="btn" :disabled="saving || deleting" @click="router.push({ path: '/algo/manual/new', query: { copy: systemId } })">Duplicate</button>
        <button class="btn" :disabled="saving || deleting || evaluating" @click="confirmDelete = !confirmDelete">Delete</button>
      </div>
      <div v-if="confirmDelete" class="qs-settings__confirm" role="alert">
        <span>Delete “{{ system?.name }}” and its saved settings?</span>
        <button class="btn" :disabled="deleting" @click="confirmDelete = false">Cancel</button>
        <button class="btn" :disabled="deleting || evaluating" @click="remove">{{ deleting ? 'Deleting…' : 'Delete strategy' }}</button>
      </div>
      <p v-if="deleteError" class="qs-settings__error" role="alert">{{ deleteError }}</p>
    </section>

    <nav class="qs-settings__tabs" aria-label="Settings sections">
      <button type="button" :aria-pressed="panel === 'configuration'" @click="panel = 'configuration'">{{ cfg.mode === 'single_asset' ? 'Market & costs' : 'Universe & costs' }}</button>
      <button type="button" :aria-pressed="panel === 'signals'" @click="panel = 'signals'">Signals</button>
      <button type="button" :aria-pressed="panel === 'data'" @click="panel = 'data'">Data &amp; cache</button>
    </nav>

    <div class="qs-settings__grid">
      <SystemsSettingsRunConfigForm class="qs-settings__form" :system-id="systemId" />
      <div class="qs-settings__side">
        <SystemsSettingsProviderStatus v-if="cfg.mode !== 'single_asset'" class="qs-settings__side-card" />
        <SystemsSettingsCacheStatsPanel class="qs-settings__side-card" />
      </div>
    </div>
  </div>
</template>

<style scoped>
/* The page is the main area: identity on one row, the form and the side panels
   take the rest and scroll inside when the signal parameters get long. */
.qs-settings {
  container: manual-settings / inline-size;
  display: flex;
  flex-direction: column;
  gap: var(--qss-gap);
  width: 100%;
  height: 100%;
  min-height: 0;
}

.qs-settings__tabs { display: none; flex-shrink: 0; }

.qs-settings__identity { flex-shrink: 0; display: grid; grid-template-columns: minmax(0, 2fr) minmax(0, 1fr) 120px minmax(204px, 1fr) minmax(0, 3fr) auto; gap: var(--qss-gap); padding: var(--qss-panel-pad); }
.qs-settings__identity label { min-width: 0; }
.qs-settings__manage { display: flex; gap: var(--qss-gap-tight); align-items: flex-end; justify-content: flex-end; }
.qs-settings__confirm { grid-column: 1 / -1; display: flex; flex-wrap: wrap; align-items: center; gap: var(--qss-gap-tight); color: var(--qs-error); font-size: var(--qss-text-section); }
.qs-settings__confirm span { flex: 1; }

.qs-settings__head {
  flex-shrink: 0;
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: var(--qss-gap-tight) var(--qss-gap);
}

.qs-settings__title {
  overflow-wrap: anywhere;
  margin: 0;
  font-size: var(--qss-text-title);
  font-weight: 600;
  letter-spacing: -.01em;
}

.qs-settings__engine {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 1px 8px;
  border: 1px solid var(--qs-border);
  border-radius: 999px;
  font-size: 11px;
  color: var(--qs-text-muted);
}

.qs-settings__dot {
  width: 6px;
  height: 6px;
  border-radius: 999px;
  background: var(--qs-text-muted);
}

.qs-settings__engine--on {
  color: var(--qs-text-secondary);
  border-color: color-mix(in srgb, var(--qs-success) 40%, var(--qs-border));
}

.qs-settings__engine--on .qs-settings__dot {
  background: var(--qs-success);
}

.qs-settings__actions {
  display: flex;
  align-items: center;
  gap: var(--qss-gap-tight);
  flex-shrink: 0;
  margin-left: auto;
}

.qs-settings__saved {
  font-size: 12px;
  color: var(--qs-success);
  white-space: nowrap;
}

.qs-settings__error {
  flex-shrink: 0;
  padding: var(--qss-gap-tight) var(--qss-panel-pad);
  border: 1px solid color-mix(in srgb, var(--qs-error) 50%, var(--qs-border));
  border-radius: var(--qs-radius);
  background: color-mix(in srgb, var(--qs-error) 12%, transparent);
  color: var(--qs-error);
  font-size: 13px;
}

.qs-settings__grid {
  flex: 1 1 0;
  min-height: 0;
  display: grid;
  grid-template-columns: minmax(0, 1fr) 280px;
  gap: var(--qss-gap);
  align-items: stretch;
}

.qs-settings .qs-settings__form {
  min-height: 0;
  overflow-y: auto;
}

.qs-settings__side {
  min-width: 0;
  min-height: 0;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: var(--qss-gap);
}

/* Cards keep their own height and only the last one fills the column: shared
   equally, a long member list stretched Data Providers and pushed Local Cache
   below the window. */
.qs-settings__side-card {
  flex: 0 0 auto;
}

.qs-settings__side-card:last-child {
  flex: 1 1 auto;
}

/* Wide: the form's sections side by side, a third column for the signals. Every section of RunConfigForm needs
   its area here: one without lands in an extra implicit column and squeezes the others. */
@container manual-settings (min-width: 1240px) {
  .qs-settings .qs-settings__form {
    grid-template-columns: repeat(3, minmax(0, 1fr));
    grid-template-areas: 'heading heading heading' 'universe window signals' 'universe money signals' 'portfolio costs signals';
    grid-template-rows: auto auto auto 1fr;
  }
}

/* Identity on two rows before its fields get cramped. */
@container manual-settings (max-width: 1239px) {
  .qs-settings__identity { grid-template-columns: minmax(0, 2fr) minmax(0, 1fr) 130px minmax(170px, 1fr); }
  .qs-settings__description { grid-column: 1 / 4; }
}

@container manual-settings (max-width: 950px) {
  .qs-settings__identity { grid-template-columns: repeat(2, minmax(0, 1fr)); }
  .qs-settings__description { grid-column: 1; }
  .qs-settings__tabs { display: flex; gap: 4px; border-bottom: 1px solid var(--qs-border-subtle); }
  .qs-settings__tabs button {
    padding: 6px 10px;
    border: 0;
    border-bottom: 2px solid transparent;
    background: transparent;
    color: var(--qs-text-muted);
    font-size: 13px;
    cursor: pointer;
  }
  .qs-settings__tabs button[aria-pressed='true'] { color: var(--qs-text); border-bottom-color: var(--qs-accent); }
  /* One tab at a time at its own height: the main area scrolls if it must. */
  .qs-settings__grid { flex: none; grid-template-columns: minmax(0, 1fr); }
  .qs-settings .qs-settings__form,
  .qs-settings__side { overflow-y: visible; }
  [data-panel='configuration'] .qs-settings__form { grid-template-areas: 'universe universe' 'portfolio portfolio' 'window costs' 'money money'; }
  [data-panel='configuration'] .qs-settings__form :deep(.qs-form__section--universe .qs-form__grid) { grid-template-columns: repeat(auto-fit, minmax(130px, 1fr)); }
  [data-panel='configuration'] .qs-settings__form :deep(.qs-form__section--signals) { display: none; }
  [data-panel='signals'] .qs-settings__form { grid-template-columns: minmax(0, 1fr); grid-template-areas: 'signals'; }
  [data-panel='signals'] .qs-settings__form :deep(.qs-form__section:not(.qs-form__section--signals)) { display: none; }
  .qs-settings__side { display: none; }
  [data-panel='data'] .qs-settings__form { display: none; }
  [data-panel='data'] .qs-settings__side { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); align-items: start; }
  .qs-settings__form :deep(.qs-form__heading) { display: none; }
}

@container manual-settings (max-width: 540px) {
  .qs-settings__identity { grid-template-columns: minmax(0, 1fr) 140px; }
  .qs-settings__name, .qs-settings__description, .qs-settings__manage { grid-column: 1 / -1; }
  [data-panel='data'] .qs-settings__side { grid-template-columns: minmax(0, 1fr); }
  [data-panel='configuration'] .qs-settings__form { grid-template-columns: minmax(0, 1fr); grid-template-areas: 'universe' 'portfolio' 'window' 'money' 'costs'; }
  [data-panel='configuration'] .qs-settings__form :deep(.qs-form__section--universe .qs-form__grid) { grid-template-columns: repeat(2, minmax(0, 1fr)); }
}
</style>
