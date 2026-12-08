/** QuantCode's editor store against a fake disk: stale saves, unreadable files,
 * unsaved edits on close and on a workspace switch, renames and deletes.
 * Run with Node 24+: node --test scripts/test-code-editor.mjs
 */
import assert from 'node:assert/strict'
import { test } from 'node:test'
import { registerHooks } from 'node:module'
import { createPinia, setActivePinia } from 'pinia'

// `@quantsuite/core` is the app's bridge to Tauri; the store only needs files,
// settings, the bus and `samePath`, which the tests below provide.
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === '@quantsuite/core') {
      return { url: 'data:text/javascript,export const { bus, qs, samePath, movedPath, pathBelow } = globalThis.__qsCore', shortCircuit: true }
    }
    return nextResolve(specifier, context)
  },
})

const { movedPath, pathBelow } = await import('../packages/core/src/paths.ts')

const key = (p) => p.replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase()
/** The fake disk: path → text, or an Error for a file that cannot be read. */
const disk = new Map()
const writes = []
const settings = new Map()
globalThis.__qsCore = {
  movedPath,
  pathBelow,
  samePath: (a, b) => !!a && !!b && key(a) === key(b),
  bus: { emit: async () => {}, on: () => () => {} },
  qs: {
    files: {
      readFile: async (path) => {
        const value = disk.get(key(path))
        if (value === undefined) throw `File does not exist: ${path}`
        if (value instanceof Error) throw `Failed to read ${path}: ${value.message}`
        return value
      },
      writeFile: async (path, content) => {
        writes.push(path)
        disk.set(key(path), content)
      },
      timelineSnapshot: async () => true,
    },
    core: {
      getSetting: async (scope, name) => structuredClone(settings.get(`${scope}/${name}`) ?? null),
      setSetting: async (scope, name, value) => void settings.set(`${scope}/${name}`, structuredClone(value)),
    },
  },
}

const { useEditorStore } = await import('../modules/code/stores/editor.ts')
const { useBookmarksStore } = await import('../modules/code/stores/bookmarks.ts')

function setup(files = {}) {
  disk.clear()
  writes.length = 0
  settings.clear()
  for (const [path, text] of Object.entries(files)) disk.set(key(path), text)
  setActivePinia(createPinia())
  return useEditorStore()
}
const tabs = (store) => store.groups.flatMap((g) => g.tabs)
const tabAt = (store, path) => tabs(store).find((t) => key(t.path) === key(path))

test('a save never replaces a file that changed on disk since it was opened', async () => {
  const store = setup({ 'C:/w/a.ts': 'one' })
  await store.openFile('C:/w/a.ts')
  const tab = tabAt(store, 'C:/w/a.ts')
  store.updateContent(tab.id, 'mine')
  disk.set(key('C:/w/a.ts'), 'written by an agent')

  assert.equal(await store.saveTab(tab.id), false)
  assert.equal(disk.get(key('C:/w/a.ts')), 'written by an agent', 'the newer file stays')
  assert.deepEqual(writes, [])
  assert.equal(store.saveConflict?.path, 'C:/w/a.ts')

  // Reload: the disk's version, clean.
  await store.resolveSaveConflict('reload')
  assert.equal(store.saveConflict, null)
  assert.equal(tab.content, 'written by an agent')
  assert.equal(store.isDirty(tab), false)

  // Unchanged on disk since: saves normally.
  store.updateContent(tab.id, 'mine, on top')
  assert.equal(await store.saveTab(tab.id), true)
  assert.equal(disk.get(key('C:/w/a.ts')), 'mine, on top')

  // Overwrite: the user's choice, written.
  store.updateContent(tab.id, 'mine again')
  disk.set(key('C:/w/a.ts'), 'agent again')
  assert.equal(await store.saveTab(tab.id), false)
  await store.resolveSaveConflict('overwrite')
  assert.equal(disk.get(key('C:/w/a.ts')), 'mine again')
  assert.equal(store.isDirty(tab), false)

  // A file deleted meanwhile is written again — nothing newer to protect.
  disk.delete(key('C:/w/a.ts'))
  store.updateContent(tab.id, 'back')
  assert.equal(await store.saveTab(tab.id), true)
  assert.equal(disk.get(key('C:/w/a.ts')), 'back')
})

test('an unreadable file opens read-only and is never written', async () => {
  const store = setup({ 'C:/w/blob.dat': new Error('stream did not contain valid UTF-8') })
  await store.openFile('C:/w/blob.dat')
  const tab = tabAt(store, 'C:/w/blob.dat')
  assert.equal(tab.readOnly, true)
  assert.match(tab.content, /Could not read blob\.dat/)
  assert.equal(await store.saveTab(tab.id), false)
  await store.saveAll()
  assert.deepEqual(writes, [])
})

test('closing tabs with unsaved edits asks first', async () => {
  const store = setup({ 'C:/w/a.ts': 'a', 'C:/w/b.ts': 'b', 'C:/w/c.ts': 'c' })
  for (const f of ['a', 'b', 'c']) await store.openFile(`C:/w/${f}.ts`)
  const group = store.groups[0]
  const [a, b, c] = ['a', 'b', 'c'].map((f) => tabAt(store, `C:/w/${f}.ts`))
  store.updateContent(a.id, 'a edited')

  store.closeTab(group.id, a.id)
  assert.ok(tabAt(store, 'C:/w/a.ts'), 'still open while the question is up')
  assert.deepEqual(store.pendingClose?.tabIds, [a.id])
  assert.deepEqual(store.pendingCloseNames, ['a.ts'])
  await store.resolvePendingClose('cancel')
  assert.ok(tabAt(store, 'C:/w/a.ts'))

  // Save: written, then closed.
  store.closeTab(group.id, a.id)
  await store.resolvePendingClose('save')
  assert.equal(disk.get(key('C:/w/a.ts')), 'a edited')
  assert.equal(tabAt(store, 'C:/w/a.ts'), undefined)

  // A clean tab closes at once.
  store.closeTab(group.id, c.id)
  assert.equal(store.pendingClose, null)
  assert.equal(tabAt(store, 'C:/w/c.ts'), undefined)

  // Close others with a dirty other tab: asks; Don't Save closes without writing.
  await store.openFile('C:/w/a.ts')
  store.updateContent(b.id, 'b edited')
  const keep = tabAt(store, 'C:/w/a.ts')
  store.closeOthers(group.id, keep.id)
  assert.equal(tabs(store).length, 2)
  await store.resolvePendingClose('discard')
  assert.deepEqual(tabs(store).map((t) => t.id), [keep.id])
  assert.equal(disk.get(key('C:/w/b.ts')), 'b', 'nothing written')

  // The same file still open in the other split keeps the edits: no question.
  store.updateContent(keep.id, 'a twice')
  store.splitGroup()
  store.closeTab(group.id, keep.id)
  assert.equal(store.pendingClose, null)
  assert.equal(tabs(store).length, 1)
  assert.equal(tabs(store)[0].content, 'a twice')

  // A save refused because the disk changed keeps the tab open.
  disk.set(key('C:/w/a.ts'), 'agent')
  const last = tabs(store)[0]
  store.closeTab(store.groups[0].id, last.id)
  await store.resolvePendingClose('save')
  assert.ok(store.saveConflict)
  assert.equal(tabs(store).length, 1)
})

test('a workspace switch keeps unsaved edits for when the files come back', async () => {
  const store = setup({ 'C:/w/a.ts': 'a', 'C:/v/x.ts': 'x' })
  await store.restoreSession('C:/w')
  await store.openFile('C:/w/a.ts')
  store.updateContent(tabAt(store, 'C:/w/a.ts').id, 'a edited')

  await store.restoreSession('C:/v')
  assert.equal(tabAt(store, 'C:/w/a.ts'), undefined)
  await store.openFile('C:/v/x.ts')

  await store.restoreSession('C:/w')
  const back = tabAt(store, 'C:/w/a.ts')
  assert.ok(back, "the left view's tabs were recorded under its own key")
  assert.equal(back.content, 'a edited')
  assert.equal(store.isDirty(back), true)
  assert.equal(tabAt(store, 'C:/v/x.ts'), undefined, "the other view's tabs are not filed under this one")
  assert.deepEqual(writes, [])
})

test('a rename or move takes open tabs along; a deleted folder closes its tabs', async () => {
  const store = setup({ 'C:/w/src/a.ts': 'a', 'C:/w/src/sub/b.ts': 'b', 'C:/w/srcx.ts': 'x' })
  for (const p of ['C:/w/src/a.ts', 'C:/w/src/sub/b.ts', 'C:/w/srcx.ts']) await store.openFile(p)
  store.updateContent(tabAt(store, 'C:/w/src/a.ts').id, 'a edited')

  // The explorer renamed the folder on disk, then told the store.
  for (const [from, to] of [['C:/w/src/a.ts', 'C:/w/lib/a.ts'], ['C:/w/src/sub/b.ts', 'C:/w/lib/sub/b.ts']]) {
    disk.set(key(to), disk.get(key(from)))
    disk.delete(key(from))
  }
  store.renamePath('C:\\w\\src', 'C:/w/lib')
  const a = tabAt(store, 'C:/w/lib/a.ts')
  assert.ok(a && tabAt(store, 'C:/w/lib/sub/b.ts'))
  assert.equal(a.fileName, 'a.ts')
  assert.equal(tabAt(store, 'C:/w/srcx.ts')?.path, 'C:/w/srcx.ts', 'a sibling with the same prefix stays')

  assert.equal(await store.saveTab(a.id), true)
  assert.equal(disk.get(key('C:/w/lib/a.ts')), 'a edited')
  assert.equal(disk.has(key('C:/w/src/a.ts')), false, 'the old name does not come back')

  // A file renamed on its own.
  store.renamePath('C:/w/lib/a.ts', 'C:/w/lib/alpha.ts')
  assert.equal(tabAt(store, 'C:/w/lib/alpha.ts')?.fileName, 'alpha.ts')

  // Deleting the folder closes everything inside it, dirty or not, without asking.
  store.updateContent(tabAt(store, 'C:/w/lib/sub/b.ts').id, 'b edited')
  store.forgetPath('C:/w/lib')
  assert.deepEqual(tabs(store).map((t) => t.path), ['C:/w/srcx.ts'])
  assert.equal(store.pendingClose, null)
})

test('movedPath follows a folder and leaves look-alike siblings', () => {
  assert.equal(movedPath('C:/w/src/a.ts', 'C:/w/src', 'C:/w/lib'), 'C:/w/lib/a.ts')
  assert.equal(movedPath('C:\\w\\SRC\\x\\y.ts', 'c:/w/src', 'C:/w/lib'), 'C:/w/lib/x/y.ts')
  assert.equal(movedPath('C:/w/src.ts', 'C:/w/src', 'C:/w/lib'), null)
  assert.equal(movedPath('C:/w/src', 'C:/w/src/', 'C:/w/lib'), 'C:/w/lib')
})

test('bookmarks follow a rename and go with a deleted folder', async () => {
  setup()
  const bookmarks = useBookmarksStore()
  await bookmarks.load('C:/w')
  bookmarks.toggle('C:/w/src/a.ts', 3)
  bookmarks.toggle('C:/w/src/sub/b.ts', 7)
  bookmarks.toggle('C:/w/srcx.ts', 1)
  bookmarks.renamePath('C:/w/src', 'C:/w/lib')
  assert.deepEqual(bookmarks.bookmarks.map((b) => [b.path, b.line]), [['C:/w/lib/a.ts', 3], ['C:/w/lib/sub/b.ts', 7], ['C:/w/srcx.ts', 1]])
  bookmarks.forgetPath('C:/w/lib/sub')
  assert.deepEqual(bookmarks.bookmarks.map((b) => b.path), ['C:/w/lib/a.ts', 'C:/w/srcx.ts'])
  bookmarks.forgetPath('C:/w/lib')
  assert.deepEqual(bookmarks.bookmarks.map((b) => b.path), ['C:/w/srcx.ts'])
})
