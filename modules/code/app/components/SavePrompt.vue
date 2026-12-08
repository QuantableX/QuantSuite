<script setup lang="ts">
/**
 * The two questions QuantCode asks before edits could be lost: closing tabs
 * with unsaved changes (Save / Don't Save / Cancel), and a save refused
 * because the file changed on disk since it was opened here (Overwrite /
 * Reload / Cancel). The store holds the question; this only shows it.
 */
import { useEditorStore } from '#code-root/stores/editor'

const store = useEditorStore()

/** The files a close would lose edits in — for the message. */
const closingNames = computed(() => {
  const pending = store.pendingClose
  if (!pending) return []
  const ids = new Set(pending.tabIds)
  const names: string[] = []
  for (const tab of store.groups.flatMap((g) => g.tabs)) {
    if (ids.has(tab.id) && !tab.readOnly && store.isDirty(tab) && !names.includes(tab.fileName)) names.push(tab.fileName)
  }
  return names
})

const primary = ref<HTMLButtonElement | null>(null)
watch(
  () => !!store.pendingClose || !!store.saveConflict,
  async (open) => {
    if (!open) return
    await nextTick()
    primary.value?.focus()
  }
)

function cancel() {
  if (store.saveConflict) void store.resolveSaveConflict('cancel')
  else void store.resolvePendingClose('cancel')
}
</script>

<template>
  <Teleport to="body">
    <div v-if="store.saveConflict" class="sp-overlay" @click.self="cancel" @keydown.esc="cancel">
      <div class="sp-box" role="alertdialog" aria-labelledby="sp-title">
        <div id="sp-title" class="sp-title">{{ store.saveConflict.fileName }} changed on disk</div>
        <p class="sp-desc">
          It was changed outside QuantCode after you opened it. Overwrite replaces it with your
          version; Reload drops your edits and shows the file as it is now.
        </p>
        <div class="sp-actions">
          <button class="sp-btn" @click="cancel">Cancel</button>
          <button class="sp-btn" @click="store.resolveSaveConflict('reload')">Reload</button>
          <button ref="primary" class="sp-btn sp-btn--primary" @click="store.resolveSaveConflict('overwrite')">
            Overwrite
          </button>
        </div>
      </div>
    </div>

    <div v-else-if="store.pendingClose" class="sp-overlay" @click.self="cancel" @keydown.esc="cancel">
      <div class="sp-box" role="alertdialog" aria-labelledby="sp-title">
        <div id="sp-title" class="sp-title">
          <template v-if="closingNames.length === 1">Save changes to {{ closingNames[0] }}?</template>
          <template v-else>Save changes to {{ closingNames.length }} files?</template>
        </div>
        <p class="sp-desc">
          <template v-if="closingNames.length > 1">{{ closingNames.join(', ') }}. </template>
          Your changes are lost if you don't save them.
        </p>
        <div class="sp-actions">
          <button class="sp-btn" @click="cancel">Cancel</button>
          <button class="sp-btn" @click="store.resolvePendingClose('discard')">Don't Save</button>
          <button ref="primary" class="sp-btn sp-btn--primary" @click="store.resolvePendingClose('save')">
            Save
          </button>
        </div>
      </div>
    </div>
  </Teleport>
</template>

<style scoped>
.sp-overlay {
  position: fixed;
  inset: 0;
  z-index: 9999;
  display: flex;
  align-items: center;
  justify-content: center;
  background: rgb(0 0 0 / 0.45);
}

.sp-box {
  min-width: 300px;
  max-width: 400px;
  padding: 20px;
  border-radius: 12px;
  border: 1px solid var(--qss-border);
  background: var(--qss-bg-overlay, var(--qss-bg-raised));
  box-shadow: 0 20px 48px rgb(0 0 0 / 0.35);
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.sp-title {
  font-size: 13px;
  font-weight: 600;
  color: var(--qss-text);
  overflow-wrap: anywhere;
}

.sp-desc {
  margin: 0;
  font-size: 12px;
  line-height: 1.5;
  color: var(--qss-text-muted);
  overflow-wrap: anywhere;
}

.sp-actions {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
  padding-top: 4px;
}

.sp-btn {
  font-size: 12px;
  padding: 6px 14px;
  border-radius: 7px;
  border: 1px solid var(--qss-border);
  background: transparent;
  color: var(--qss-text);
  cursor: pointer;
}

.sp-btn:hover {
  background: var(--qss-bg-hover);
}

.sp-btn--primary {
  border-color: transparent;
  background: var(--qss-accent);
  color: var(--qss-accent-ink);
}

.sp-btn--primary:hover {
  background: var(--qss-accent-hover, var(--qss-accent));
}
</style>
