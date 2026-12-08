/** QuantCanvas' editor panel store against a fake disk: a save never replaces
 * a file changed since it was loaded, unreadable files open read-only, unsaved
 * edits are asked about on close, and open files follow renames and deletes.
 * Run with Node 24+: node --test scripts/test-canvas-editor.mjs
 */
import assert from 'node:assert/strict'
import { test } from 'node:test'
import { registerHooks } from 'node:module'
import { createPinia, setActivePinia } from 'pinia'
import { mockIPC, clearMocks } from '@tauri-apps/api/mocks'

// The store needs only the path helpers from `@quantsuite/core`.
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === '@quantsuite/core') {
      return nextResolve(new URL('../packages/core/src/paths.ts', import.meta.url).href, context)
    }
    return nextResolve(specifier, context)
  },
})
globalThis.window = { crypto: globalThis.crypto }
const { useAppStore } = await import('../modules/canvas/stores/app.ts')

const key = (p) => p.replace(/\\/g, '/').toLowerCase()

function setup(t, files) {
  const disk = new Map(Object.entries(files).map(([p, v]) => [key(p), v]))
  const writes = []
  mockIPC((cmd, args) => {
    if (cmd === 'plugin:canvas|read_file') {
      const value = disk.get(key(args.path))
      if (value === undefined) throw `File does not exist: ${args.path}`
      if (value instanceof Error) throw `Failed to read ${args.path}: ${value.message}`
      return value
    }
    if (cmd === 'plugin:canvas|write_file') {
      writes.push(args.path)
      disk.set(key(args.path), args.content)
      return null
    }
    throw new Error(`Unexpected command: ${cmd}`)
  })
  t.after(clearMocks)
  setActivePinia(createPinia())
  return { store: useAppStore(), disk, writes }
}
const tick = () => new Promise((resolve) => setImmediate(resolve))

test('a save never replaces a file that changed on disk since it was loaded', async (t) => {
  const { store, disk, writes } = setup(t, { 'C:/w/a.ts': 'one' })
  await store.openFileTab('C:/w/a.ts')
  const tab = store.activeTab
  store.updateTabContent(tab.id, 'mine')
  disk.set(key('C:/w/a.ts'), 'agent')

  // Cancel: nothing written, still dirty.
  let saving = store.saveTab(tab.id)
  await tick()
  assert.equal(store.savePrompt?.kind, 'conflict')
  assert.deepEqual(store.savePrompt.fileNames, ['a.ts'])
  store.savePrompt.answer('cancel')
  assert.equal(await saving, false)
  assert.deepEqual(writes, [])
  assert.equal(store.activeTab.isDirty, true)

  // Reload: the disk's text, clean.
  saving = store.saveTab(tab.id)
  await tick()
  store.savePrompt.answer('reload')
  assert.equal(await saving, false)
  assert.equal(store.activeTab.content, 'agent')
  assert.equal(store.activeTab.isDirty, false)

  // Unchanged since: saves without a question. Overwrite: the user's text.
  store.updateTabContent(tab.id, 'mine 2')
  assert.equal(await store.saveTab(tab.id), true)
  assert.equal(disk.get(key('C:/w/a.ts')), 'mine 2')
  store.updateTabContent(tab.id, 'mine 3')
  disk.set(key('C:/w/a.ts'), 'agent 2')
  saving = store.saveTab(tab.id)
  await tick()
  store.savePrompt.answer('overwrite')
  assert.equal(await saving, true)
  assert.equal(disk.get(key('C:/w/a.ts')), 'mine 3')
  assert.equal(store.savePrompt, null)
})

test('a file window save is checked the same way', async (t) => {
  const { store, disk } = setup(t, { 'C:/w/doc.md': 'v1' })
  disk.set(key('C:/w/doc.md'), 'v2 by an agent')
  const writing = store.writeChecked('C:/w/doc.md', 'my edit', 'v1')
  await tick()
  assert.equal(store.savePrompt?.kind, 'conflict')
  store.savePrompt.answer('cancel')
  assert.equal(await writing, null)
  assert.equal(disk.get(key('C:/w/doc.md')), 'v2 by an agent')
  assert.deepEqual(await store.writeChecked('C:/w/doc.md', 'my edit', 'v2 by an agent'), { written: true })
})

test('an unreadable file opens read-only and is never written', async (t) => {
  const { store, writes } = setup(t, { 'C:/w/blob.dat': new Error('stream did not contain valid UTF-8') })
  await store.openFileTab('C:/w/blob.dat')
  assert.equal(store.activeTab.readOnly, true)
  assert.match(store.activeTab.content, /Could not read blob\.dat/)
  assert.equal(await store.saveTab(store.activeTab.id), false)
  assert.deepEqual(writes, [])
})

test('closing a tab with unsaved edits asks first', async (t) => {
  const { store, disk } = setup(t, { 'C:/w/a.ts': 'a' })
  await store.openFileTab('C:/w/a.ts')
  const id = store.activeTab.id
  store.updateTabContent(id, 'edited')

  let closing = store.requestCloseTab(id)
  await tick()
  assert.equal(store.savePrompt?.kind, 'close')
  store.savePrompt.answer('cancel')
  await closing
  assert.equal(store.activeEditorTabs.length, 1)

  closing = store.requestCloseTab(id)
  await tick()
  store.savePrompt.answer('save')
  await closing
  assert.equal(disk.get(key('C:/w/a.ts')), 'edited')
  assert.equal(store.activeEditorTabs.length, 0)
})

test('open files follow a rename or move; a deleted folder closes them', async (t) => {
  const { store } = setup(t, { 'C:/w/src/a.ts': 'a', 'C:/w/src/sub/b.md': 'b', 'C:/w/srcx.ts': 'x' })
  for (const p of ['C:/w/src/a.ts', 'C:/w/src/sub/b.md', 'C:/w/srcx.ts']) await store.openFileTab(p)
  store.notifyFileRenamed('C:\\w\\src', 'C:/w/lib')
  assert.deepEqual(store.activeEditorTabs.map((t) => t.filePath), ['C:/w/lib/a.ts', 'C:/w/lib/sub/b.md', 'C:/w/srcx.ts'])
  assert.equal(store.lastRenamedFile?.to, 'C:/w/lib')
  store.notifyFileRenamed('C:/w/lib/a.ts', 'C:/w/lib/alpha.ts')
  assert.equal(store.activeEditorTabs[0].fileName, 'alpha.ts')
  store.notifyFileDeleted('C:/w/lib')
  assert.deepEqual(store.activeEditorTabs.map((t) => t.filePath), ['C:/w/srcx.ts'])
})
