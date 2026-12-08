// The drawer's shared notes: a change from the QuantHUD overlay that arrives
// while the drawer still has a save waiting is merged, not dropped and later
// overwritten.
// Run: node --test scripts/test-drawer-notes-merge.mjs
import assert from 'node:assert/strict'
import { test } from 'node:test'
import { mergeNoteSections } from '../packages/ui/src/noteSectionsMerge.ts'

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
