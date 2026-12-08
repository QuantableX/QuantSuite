/** QuantCanvas' layout store: nothing is saved for a workspace before its saved
 * layout was read — a quick switch or a failed load must not wipe canvas.json.
 * Run with Node 24+: node --test scripts/test-canvas-layout.mjs
 */
import assert from 'node:assert/strict'
import { test } from 'node:test'
import { registerHooks } from 'node:module'
import { createPinia, setActivePinia } from 'pinia'
import { mockIPC, clearMocks } from '@tauri-apps/api/mocks'

// The workspaces store reaches the registry through `@quantsuite/core`; the
// layout store only asks it which folder a workspace id is.
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === './workspaces' && context.parentURL?.endsWith('/modules/canvas/stores/canvas.ts')) {
      return { url: 'data:text/javascript,export const useWorkspacesStore = () => globalThis.__workspaces', shortCircuit: true }
    }
    return nextResolve(specifier, context)
  },
})
globalThis.window = { crypto: globalThis.crypto }
globalThis.__workspaces = {
  GENERAL_CONTENT: '__general__',
  activeWorkspace: null,
  contentWorkspaceId: null,
  workspaces: ['a', 'b', 'c'].map((id) => ({ id, path: `C:/${id}` })),
}
const { useCanvasStore } = await import('../modules/canvas/stores/canvas.ts')

const layout = (id, windows) => JSON.stringify({ workspaceId: id, transform: { x: 0, y: 0, scale: 1 }, windows, nextZIndex: windows.length + 1 })
const win = (id) => ({ id, type: 'terminal', title: id, position: { x: 0, y: 0, width: 100, height: 100 }, zIndex: 1 })

function setup(t, load) {
  const saves = []
  mockIPC((cmd, args) => {
    if (cmd === 'plugin:canvas|load_canvas_state') return load(args.folderPath)
    if (cmd === 'plugin:canvas|save_canvas_state') return void saves.push({ folder: args.folderPath, data: JSON.parse(args.data) })
    throw new Error(`Unexpected command: ${cmd}`)
  })
  t.after(clearMocks)
  setActivePinia(createPinia())
  return { store: useCanvasStore(), saves }
}

/** What the canvas layout's workspace watcher does on a switch (layouts/canvas.vue). */
async function switchTo(store, id, previous) {
  if (previous && previous !== id) await store.saveCanvasState(previous)
  if (!id) return
  if (!store.canvasStates.has(id)) {
    store.initCanvas(id)
    await store.loadCanvasState(id)
  }
}

test('a quick A -> B -> A switch never saves B before its layout is read', async (t) => {
  let releaseB, bRequested
  const bOnDisk = new Promise((resolve) => (releaseB = resolve))
  const bLoading = new Promise((resolve) => (bRequested = resolve))
  const { store, saves } = setup(t, (folder) => {
    if (folder !== 'C:/b') return layout('a', [win('a1')])
    bRequested()
    return bOnDisk
  })
  await switchTo(store, 'a')
  const toB = switchTo(store, 'b', 'a')
  await bLoading
  await switchTo(store, 'a', 'b') // while B is still loading
  assert.deepEqual(saves.map((s) => s.folder), ['C:/a'], "B's empty starting state is not written")

  releaseB(layout('b', [win('b1'), win('b2')]))
  await toB
  assert.deepEqual(store.getCanvasState('b').windows.map((w) => w.id), ['b1', 'b2'])
  // Loaded now: its saves go through, with the real windows.
  await store.saveCanvasState('b')
  assert.deepEqual(saves.at(-1).data.windows.map((w) => w.id), ['b1', 'b2'])
})

test('a failed load never lets the empty state overwrite the file', async (t) => {
  t.mock.method(console, 'error', () => {})
  const { store, saves } = setup(t, (folder) => {
    if (folder === 'C:/c') throw new Error('sharing violation')
    return layout('a', [])
  })
  await switchTo(store, 'c')
  assert.deepEqual(store.getCanvasState('c').windows, [])
  store.addWindow('c', win('new'))
  await store.saveCanvasState('c')
  await switchTo(store, 'a', 'c')
  assert.deepEqual(saves.filter((s) => s.folder === 'C:/c'), [])
})
