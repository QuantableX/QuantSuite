<script setup lang="ts">
/**
 * The two questions an editor asks before edits could be lost: closing files
 * with unsaved changes (Save / Don't Save / Cancel), and a save refused
 * because the file changed on disk since it was opened (Overwrite / Reload /
 * Cancel). The host's store holds the question; this only shows it — QuantCode
 * and QuantCanvas' editors both mount it.
 */
const props = defineProps<{
  question: { kind: 'conflict' | 'close'; fileNames: string[] } | null
}>()

const emit = defineEmits<{
  /** conflict: 'overwrite' | 'reload' | 'cancel'; close: 'save' | 'discard' | 'cancel'. */
  (e: 'answer', choice: string): void
}>()

const primary = ref<HTMLButtonElement | null>(null)
watch(
  () => props.question,
  async (question) => {
    if (!question) return
    await nextTick()
    primary.value?.focus()
  }
)

const names = computed(() => props.question?.fileNames ?? [])
</script>

<template>
  <Teleport to="body">
    <div
      v-if="question"
      class="sp-overlay"
      @click.self="emit('answer', 'cancel')"
      @keydown.esc="emit('answer', 'cancel')"
    >
      <div v-if="question.kind === 'conflict'" class="sp-box" role="alertdialog" aria-labelledby="sp-title">
        <div id="sp-title" class="sp-title">{{ names[0] }} changed on disk</div>
        <p class="sp-desc">
          It was changed outside this editor after you opened it. Overwrite replaces it with your
          version; Reload drops your edits and shows the file as it is now.
        </p>
        <div class="sp-actions">
          <button class="sp-btn" @click="emit('answer', 'cancel')">Cancel</button>
          <button class="sp-btn" @click="emit('answer', 'reload')">Reload</button>
          <button ref="primary" class="sp-btn sp-btn--primary" @click="emit('answer', 'overwrite')">
            Overwrite
          </button>
        </div>
      </div>

      <div v-else class="sp-box" role="alertdialog" aria-labelledby="sp-title">
        <div id="sp-title" class="sp-title">
          <template v-if="names.length === 1">Save changes to {{ names[0] }}?</template>
          <template v-else>Save changes to {{ names.length }} files?</template>
        </div>
        <p class="sp-desc">
          <template v-if="names.length > 1">{{ names.join(', ') }}. </template>
          Your changes are lost if you don't save them.
        </p>
        <div class="sp-actions">
          <button class="sp-btn" @click="emit('answer', 'cancel')">Cancel</button>
          <button class="sp-btn" @click="emit('answer', 'discard')">Don't Save</button>
          <button ref="primary" class="sp-btn sp-btn--primary" @click="emit('answer', 'save')">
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
