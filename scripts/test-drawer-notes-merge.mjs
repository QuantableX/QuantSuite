// The drawer's shared notes: a change from the QuantHUD overlay that arrives
// while the drawer still has a save waiting is merged, not dropped and later
// overwritten.
// Run: node --test scripts/test-drawer-notes-merge.mjs
import assert from 'node:assert/strict'
import { test } from 'node:test'
import { mergeNoteSections } from '../packages/core/src/noteSectionsMerge.ts'

const note = (id, title, content = '') => ({ id, title, content })
const section = (id, notes, name = id) => ({ id, name, collapsed: false, notes })
const clone = (value) => structuredClone(value)

const base = [section('s1', [note('a', 'A', 'alpha'), note('b', 'B', 'beta')]), section('s2', [note('c', 'C')])]

test('typing here and an edit there both survive', () => {
  const local = clone(base)
  local[0].notes[0].content = 'alpha, typed in the drawer'
  const remote = clone(base)
  remote[0].notes[1].title = 'B renamed in the HUD'
  remote[1].notes.push(note('d', 'Added in the HUD'))

  const merged = mergeNoteSections(base, local, remote)
  assert.equal(merged[0].notes[0].content, 'alpha, typed in the drawer')
  assert.equal(merged[0].notes[1].title, 'B renamed in the HUD')
  assert.deepEqual(merged[1].notes.map((n) => n.id), ['c', 'd'])
})

test('the echo of an earlier save does not roll back what was typed since', () => {
  const echo = clone(base)
  echo[0].notes[0].content = 'alpha, first save'
  const local = clone(echo)
  local[0].notes[0].content = 'alpha, first save and more'
  assert.deepEqual(mergeNoteSections(base, local, echo), local)
})

test('a deletion here stands unless the other side changed the note meanwhile', () => {
  const local = clone(base)
  local[0].notes = local[0].notes.filter((n) => n.id !== 'b')
  assert.deepEqual(mergeNoteSections(base, local, clone(base))[0].notes.map((n) => n.id), ['a'])

  const remote = clone(base)
  remote[0].notes[1].content = 'beta, edited in the HUD'
  const merged = mergeNoteSections(base, local, remote)
  assert.deepEqual(merged[0].notes.map((n) => n.id), ['a', 'b'])
  assert.equal(merged[0].notes[1].content, 'beta, edited in the HUD')
})

test('sections added here are kept; one deleted there goes unless edited here', () => {
  const local = clone(base)
  local.push(section('s3', [note('e', 'New here')]))
  local[1].notes[0].content = 'C, edited here'
  const remote = clone(base).filter((s) => s.id !== 's2')
  const merged = mergeNoteSections(base, local, remote)
  assert.deepEqual(merged.map((s) => s.id), ['s1', 's2', 's3'])
  assert.equal(merged[1].notes[0].content, 'C, edited here')

  const untouched = clone(base)
  untouched.push(section('s3', []))
  assert.deepEqual(mergeNoteSections(base, untouched, remote).map((s) => s.id), ['s1', 's3'])
})

test('a note moved here lands once, in its new section', () => {
  const local = clone(base)
  const [moved] = local[0].notes.splice(0, 1)
  local[1].notes.push(moved)
  const merged = mergeNoteSections(base, local, clone(base))
  assert.deepEqual(merged.map((s) => s.notes.map((n) => n.id)), [['b'], ['c', 'a']])
})

// Two windows (drawer and HUD) saving the whole document. Each merges every
// incoming document against what it last saw and saves again when its result
// holds edits the incoming one lacks — the rule both components follow.
test('two windows saving over each other converge with both edits', () => {
  const window = (doc) => ({ base: clone(doc), local: clone(doc) })
  const receive = (w, next, outbox) => {
    const merged = mergeNoteSections(w.base, w.local, next)
    w.base = clone(next)
    w.local = merged
    if (JSON.stringify(merged) !== JSON.stringify(next)) outbox.push(clone(merged))
  }
  const hud = window(base)
  const drawer = window(base)
  const writes = []

  hud.local[0].notes[0].content = 'alpha, typed in the HUD'
  writes.push({ from: hud, doc: clone(hud.local) }) // on its way, overtaken below
  drawer.local[1].notes[0].title = 'C, renamed in the drawer'
  const drawerSave = clone(drawer.local)

  // The drawer's save lands first; then the HUD's older one; then any re-saves.
  const queue = [drawerSave, writes[0].doc]
  let disk = null
  for (let i = 0; i < queue.length && i < 20; i++) {
    disk = queue[i]
    const resaves = []
    receive(hud, disk, resaves)
    receive(drawer, disk, resaves)
    queue.push(...resaves)
  }
  assert.ok(queue.length < 20, 'the windows stop saving')
  assert.equal(disk[0].notes[0].content, 'alpha, typed in the HUD')
  assert.equal(disk[1].notes[0].title, 'C, renamed in the drawer')
  assert.deepEqual(hud.local, disk)
  assert.deepEqual(drawer.local, disk)
})
