<script setup lang="ts">
definePageMeta({ layout: 'systems', path: '/algo/manual/funds/new' })

import { useFundsStore } from '#systems/stores/funds'
import SystemsFundForm from '#systems/components/Fund/Form.vue'

const router = useRouter()
const funds = useFundsStore()
/** `?parent=<id>`: a new sub-fund made inside that fund (from its settings). */
const parentId = computed(() => {
  const value = router.currentRoute.value.query.parent
  return typeof value === 'string' && value ? value : undefined
})
const parent = computed(() => parentId.value ? funds.byId(parentId.value) : undefined)
// The page is kept alive: a fresh form each time a fund was saved or the page was left.
const formKey = ref(0)
function saved(id: string) {
  formKey.value++
  // A new sub-fund: back to its fund's settings, where it now is listed.
  void router.push(parent.value ? `/algo/manual/funds/${parent.value.id}/settings` : `/algo/manual/funds/${id}/backtest`)
}
function cancel() {
  formKey.value++
  void router.push(parent.value ? `/algo/manual/funds/${parent.value.id}/settings` : '/algo/manual')
}
onMounted(() => { void funds.load() })
</script>

<template>
  <div class="qs-fund-new">
    <header class="qs-fund-new__head">
      <h1>{{ parent ? `New sub-fund in ${parent.name}` : 'New fund' }}</h1>
      <p v-if="parent">Its systems and how it splits between them. Its money and dates come from {{ parent.name }}, which splits between its sub-funds by its own method.</p>
      <p v-else>One amount, split across several systems or sub-funds: a portfolio that can also trade them on one account (Execution).</p>
    </header>
    <SystemsFundForm :key="`${formKey}:${parentId ?? ''}`" :parent-id="parentId" @saved="fund => saved(fund.id)" @cancel="cancel" />
  </div>
</template>

<style scoped>
.qs-fund-new { display: flex; flex-direction: column; gap: var(--qss-gap); height: 100%; min-height: 0; }
.qs-fund-new__head { flex-shrink: 0; display: flex; flex-wrap: wrap; align-items: baseline; gap: 4px var(--qss-gap); }
.qs-fund-new h1 { margin: 0; font-size: var(--qss-text-title); font-weight: 600; letter-spacing: -.01em; }
.qs-fund-new p { margin: 0; color: var(--qs-text-secondary); font-size: var(--qss-text-label); }
</style>
