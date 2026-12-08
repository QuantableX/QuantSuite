/**
 * The shared notes document (`notes/sections`) is saved whole by every window
 * that shows it — the shell drawer and the QuantHUD overlay. When the other
 * window saves while this one still has a save waiting, neither copy may
 * simply win: adopting theirs drops what was typed here, and saving ours
 * later wipes their change.
 *
 * Both windows run every incoming document through this (with nothing changed
 * here it is the incoming document), and save again when the result holds
 * edits the incoming one lacks.
 */
import type { NoteSection, QuickNote } from './dataplane'

const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b)
const clone = <T>(value: T): T => JSON.parse(JSON.stringify(value)) as T

/**
 * A three-way merge, note by note: `remote` as it now stands, with every
 * change `local` made since `base` (the document as this window last saw it)
 * applied on top. A section or note this window added, renamed or edited
 * keeps this window's version; one it deleted goes, unless the other window
 * changed it meanwhile; everything this window did not touch is the other
 * window's.
 */
export function mergeNoteSections(base: NoteSection[], local: NoteSection[], remote: NoteSection[]): NoteSection[] {
  const merged = clone(remote)
  const baseSections = new Map(base.map((s) => [s.id, s]))
  const localSectionIds = new Set(local.map((s) => s.id))
  const baseNotes = new Map<string, { sectionId: string; note: QuickNote }>()
  for (const s of base) for (const note of s.notes) baseNotes.set(note.id, { sectionId: s.id, note })
  const localNoteIds = new Set(local.flatMap((s) => s.notes.map((n) => n.id)))

  const sectionOf = (id: string) => merged.find((s) => s.id === id)
  const findNote = (id: string) => {
    for (const section of merged) {
      const at = section.notes.findIndex((n) => n.id === id)
      if (at !== -1) return { section, at }
    }
    return null
  }

  // Deleted here: gone, unless the other window changed it in the meantime.
  for (const old of base) {
    if (localSectionIds.has(old.id)) continue
    const theirs = sectionOf(old.id)
    if (theirs && same(theirs, old)) merged.splice(merged.indexOf(theirs), 1)
  }
  for (const [id, old] of baseNotes) {
    if (localNoteIds.has(id)) continue
    const theirs = findNote(id)
    if (theirs && same(theirs.section.notes[theirs.at], old.note)) theirs.section.notes.splice(theirs.at, 1)
  }

  // Added or changed here: this window's version.
  for (const mine of local) {
    const old = baseSections.get(mine.id)
    let target = sectionOf(mine.id)
    if (!target) {
      // Deleted there while untouched here: the deletion stands.
      if (old && same(mine, old)) continue
      target = { ...clone(mine), notes: [] }
      merged.push(target)
    } else if (old && (mine.name !== old.name || mine.collapsed !== old.collapsed)) {
      target.name = mine.name
      target.collapsed = mine.collapsed
    }

    for (const note of mine.notes) {
      const before = baseNotes.get(note.id)
      if (before && before.sectionId === mine.id && same(note, before.note)) continue
      const theirs = findNote(note.id)
      if (theirs && theirs.section === target) {
        target.notes[theirs.at] = clone(note)
        continue
      }
      if (theirs) theirs.section.notes.splice(theirs.at, 1)
      target.notes.push(clone(note))
    }
  }
  return merged
}
