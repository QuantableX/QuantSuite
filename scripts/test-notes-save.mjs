// QuantNotes: a note reopened within the save delay shows what was typed,
// and the saves of one note land in the order they were made.
// Run: node --test scripts/test-notes-save.mjs
import assert from 'node:assert/strict'
import { test } from 'node:test'
import { createPinia, setActivePinia } from 'pinia'
import { ref, computed } from 'vue'
import { mockIPC, clearMocks } from '@tauri-apps/api/mocks'

Object.assign(globalThis, { ref, computed, window: {} })
const { useNotesStore } = await import('../modules/notes/app/stores/notes.ts')

const doc = (text) => ({ type: 'doc', content: [{ type: 'paragraph', content: [{ type: 'text', text }] }] })
const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

function setup(t, { saveDelay = () => 0 } = {}) {
  const disk = new Map([['A', doc('old A')], ['B', doc('B')]])
  const summary = (id) => ({ id, parentId: null, title: id, icon: null, cover: null, properties: {}, wordCount: 0, sortIndex: 0, isArchived: false, createdAt: 'x', updatedAt: 'x' })
  setActivePinia(createPinia())
  mockIPC(async (command, args) => {
    if (command === 'plugin:notes|get_note') return { ...summary(args.id), content: structuredClone(disk.get(args.id)) }
    if (command === 'plugin:notes|save_note_content') {
      await wait(saveDelay(args.content))
      disk.set(args.id, structuredClone(args.content))
      return summary(args.id)
    }
    throw new Error(`unexpected ${command}`)
  })
  t.after(clearMocks)
  return { disk, store: useNotesStore() }
}

test('A → B → A within the save delay loads what was typed into A', async (t) => {
  const { store, disk } = setup(t)
  await store.open('A')
  store.scheduleSave('A', doc('new A'))
  await store.open('B')
  await store.open('A')
  assert.deepEqual(store.openNote.content, doc('new A'), 'the reopened note must not be its older copy')
  assert.deepEqual(disk.get('A'), doc('new A'))
})

test('a slow older save cannot land after a newer one', async (t) => {
  const { store, disk } = setup(t, { saveDelay: (content) => (content.content[0].content[0].text === 'first' ? 30 : 0) })
  await store.open('A')
  const first = store.saveContent('A', doc('first'))
  const second = store.saveContent('A', doc('second'))
  await Promise.all([first, second])
  assert.deepEqual(disk.get('A'), doc('second'))
})

test('a scheduled save waits for the typing to pause, then lands once', async (t) => {
  let saves = 0
  const { store, disk } = setup(t, { saveDelay: () => { saves++; return 0 } })
  await store.open('A')
  store.scheduleSave('A', doc('a'))
  store.scheduleSave('A', doc('ab'))
  await wait(800)
  assert.equal(saves, 1)
  assert.deepEqual(disk.get('A'), doc('ab'))
})
