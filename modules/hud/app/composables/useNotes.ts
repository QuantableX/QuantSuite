import { mergeNoteSections, notesStore, type NoteSection, type QuickNote } from "@quantsuite/core";

/**
 * v2 (PLAN-V2 E3): these are the **suite's** notes now. The document lives in
 * `core.db` (`notes/sections`) and this overlay, the shell drawer and later
 * QuantNotes are different views of the same sections. The bus keeps every
 * window live; the pre-E3 storage (`_notes` in the hud plugin config) is
 * copy-imported once and left in place, never deleted.
 */
export type Note = QuickNote;
export type Section = NoteSection;

const NOTES_KEY = "quanthud_notes";

function generateId(): string {
  return Date.now().toString(36) + Math.random().toString(36).slice(2, 8);
}

function clone(value: Section[]): Section[] {
  return JSON.parse(JSON.stringify(value));
}

export function useNotes() {
  const sections = ref<Section[]>([]);
  /** Set when the shared document could not be read. Editing is off until it
   * arrives: an edit of this empty list would replace everybody's notes. */
  const loadError = ref("");
  const loaded = ref(false);
  /** The document as last seen from the store — what a merge measures this
   * window's own edits against. */
  let base: Section[] = [];
  /** Saves one at a time, in order: a save after a merge has to land after
   * the one it corrects. */
  let saving: Promise<unknown> = Promise.resolve();

  // --- Persistence ---

  async function loadNotes() {
    let shared: Section[] | null;
    try {
      shared = await notesStore.load();
    } catch (e) {
      console.warn("Failed to load notes:", e);
      loadError.value = String(e);
      return;
    }
    loaded.value = true;
    if (shared) {
      sections.value = shared;
      base = clone(shared);
      return;
    }

    // Shared store empty — one-time copy-import of the pre-E3 data. The
    // source keys stay where they are (standing rule: copy, never move).
    try {
      let legacy: Section[] | null = null;
      if (typeof window !== "undefined" && (window as any).__TAURI__) {
        const { invoke } = await import("@tauri-apps/api/core");
        const saved = await invoke<string>("plugin:hud|load_config");
        if (saved) legacy = JSON.parse(saved)._notes ?? null;
      } else {
        const saved = localStorage.getItem(NOTES_KEY);
        if (saved) legacy = JSON.parse(saved);
      }
      if (legacy) {
        sections.value = legacy;
        await saveNotes();
      }
    } catch (e) {
      console.warn("Failed to import the earlier notes:", e);
    }
  }

  async function saveNotes() {
    if (!loaded.value || loadError.value) return;
    const doc = clone(sections.value);
    saving = saving
      .then(() => notesStore.save(doc))
      .catch((e) => console.warn("Failed to save notes:", e));
    await saving;
  }

  // --- Section CRUD ---

  function addSection(name = "New Section") {
    sections.value.push({
      id: generateId(),
      name,
      collapsed: false,
      notes: [],
    });
    saveNotes();
  }

  function renameSection(sectionId: string, name: string) {
    const s = sections.value.find((s) => s.id === sectionId);
    if (s) {
      s.name = name;
      saveNotes();
    }
  }

  function deleteSection(sectionId: string) {
    sections.value = sections.value.filter((s) => s.id !== sectionId);
    saveNotes();
  }

  function toggleSection(sectionId: string) {
    const s = sections.value.find((s) => s.id === sectionId);
    if (s) {
      s.collapsed = !s.collapsed;
      saveNotes();
    }
  }

  function moveSectionUp(sectionId: string) {
    const idx = sections.value.findIndex((s) => s.id === sectionId);
    if (idx > 0) {
      const tmp = sections.value[idx];
      sections.value[idx] = sections.value[idx - 1];
      sections.value[idx - 1] = tmp;
      saveNotes();
    }
  }

  function moveSectionDown(sectionId: string) {
    const idx = sections.value.findIndex((s) => s.id === sectionId);
    if (idx < sections.value.length - 1) {
      const tmp = sections.value[idx];
      sections.value[idx] = sections.value[idx + 1];
      sections.value[idx + 1] = tmp;
      saveNotes();
    }
  }

  // --- Note CRUD ---

  function addNote(sectionId: string, title = "New Note") {
    const s = sections.value.find((s) => s.id === sectionId);
    if (s) {
      s.notes.push({ id: generateId(), title, content: "" });
      saveNotes();
    }
  }

  function renameNote(sectionId: string, noteId: string, title: string) {
    const s = sections.value.find((s) => s.id === sectionId);
    const n = s?.notes.find((n) => n.id === noteId);
    if (n) {
      n.title = title;
      saveNotes();
    }
  }

  function updateNoteContent(
    sectionId: string,
    noteId: string,
    content: string,
  ) {
    const s = sections.value.find((s) => s.id === sectionId);
    const n = s?.notes.find((n) => n.id === noteId);
    if (n) {
      n.content = content;
      saveNotes();
    }
  }

  function deleteNote(sectionId: string, noteId: string) {
    const s = sections.value.find((s) => s.id === sectionId);
    if (s) {
      s.notes = s.notes.filter((n) => n.id !== noteId);
      saveNotes();
    }
  }

  function moveNoteUp(sectionId: string, noteId: string) {
    const s = sections.value.find((s) => s.id === sectionId);
    if (!s) return;
    const idx = s.notes.findIndex((n) => n.id === noteId);
    if (idx > 0) {
      const tmp = s.notes[idx];
      s.notes[idx] = s.notes[idx - 1];
      s.notes[idx - 1] = tmp;
      saveNotes();
    }
  }

  function moveNoteDown(sectionId: string, noteId: string) {
    const s = sections.value.find((s) => s.id === sectionId);
    if (!s) return;
    const idx = s.notes.findIndex((n) => n.id === noteId);
    if (idx < s.notes.length - 1) {
      const tmp = s.notes[idx];
      s.notes[idx] = s.notes[idx + 1];
      s.notes[idx + 1] = tmp;
      saveNotes();
    }
  }

  function moveNoteToSection(
    fromSectionId: string,
    noteId: string,
    toSectionId: string,
  ) {
    const from = sections.value.find((s) => s.id === fromSectionId);
    const to = sections.value.find((s) => s.id === toSectionId);
    if (!from || !to) return;
    const noteIdx = from.notes.findIndex((n) => n.id === noteId);
    if (noteIdx === -1) return;
    const [note] = from.notes.splice(noteIdx, 1);
    to.notes.push(note);
    saveNotes();
  }

  // --- Duplicate helpers ---

  function duplicateSection(sectionId: string) {
    const s = sections.value.find((s) => s.id === sectionId);
    if (!s) return;
    const idx = sections.value.indexOf(s);
    const newSection: Section = {
      id: generateId(),
      name: s.name + " (copy)",
      collapsed: false,
      notes: s.notes.map((n) => ({
        id: generateId(),
        title: n.title,
        content: n.content,
      })),
    };
    sections.value.splice(idx + 1, 0, newSection);
    saveNotes();
  }

  function duplicateNote(sectionId: string, noteId: string) {
    const s = sections.value.find((s) => s.id === sectionId);
    if (!s) return;
    const nIdx = s.notes.findIndex((n) => n.id === noteId);
    if (nIdx === -1) return;
    const original = s.notes[nIdx];
    const newNote: Note = {
      id: generateId(),
      title: original.title + " (copy)",
      content: original.content,
    };
    s.notes.splice(nIdx + 1, 0, newNote);
    saveNotes();
  }

  // --- Drag & drop reorder helpers ---

  function reorderSection(fromIndex: number, toIndex: number) {
    if (fromIndex === toIndex) return;
    const [moved] = sections.value.splice(fromIndex, 1);
    sections.value.splice(toIndex, 0, moved);
    saveNotes();
  }

  function reorderNote(sectionId: string, fromIndex: number, toIndex: number) {
    const s = sections.value.find((s) => s.id === sectionId);
    if (!s || fromIndex === toIndex) return;
    const [moved] = s.notes.splice(fromIndex, 1);
    s.notes.splice(toIndex, 0, moved);
    saveNotes();
  }

  function moveNoteToSectionAt(
    fromSectionId: string,
    noteIndex: number,
    toSectionId: string,
    toIndex: number,
  ) {
    const from = sections.value.find((s) => s.id === fromSectionId);
    const to = sections.value.find((s) => s.id === toSectionId);
    if (!from || !to) return;
    const [note] = from.notes.splice(noteIndex, 1);
    to.notes.splice(toIndex, 0, note);
    saveNotes();
  }

  let _syncCleanup: (() => void) | null = null;
  let _unmounted = false;

  onMounted(async () => {
    await loadNotes();
    // Another window saved (the drawer, or a second overlay), or our own
    // save echoes back. Merge note by note against what was last seen, so a
    // draft typed here and their change both survive.
    const cleanup = notesStore.onChange((next) => {
      loadError.value = "";
      loaded.value = true;
      const merged = mergeNoteSections(base, sections.value, next);
      base = clone(next);
      if (JSON.stringify(merged) !== JSON.stringify(sections.value)) {
        sections.value = merged;
      }
      // Edits from here the incoming document lacks — a save on its way may
      // have been overtaken — are saved (again).
      if (JSON.stringify(merged) !== JSON.stringify(next)) saveNotes();
    });
    // loadNotes can outlast the component — unregister right away then
    if (_unmounted) cleanup();
    else _syncCleanup = cleanup;
  });

  onUnmounted(() => {
    _unmounted = true;
    _syncCleanup?.();
    _syncCleanup = null;
  });

  return {
    sections,
    loadError,
    addSection,
    renameSection,
    deleteSection,
    toggleSection,
    moveSectionUp,
    moveSectionDown,
    addNote,
    renameNote,
    updateNoteContent,
    deleteNote,
    moveNoteUp,
    moveNoteDown,
    moveNoteToSection,
    reorderSection,
    reorderNote,
    moveNoteToSectionAt,
    duplicateSection,
    duplicateNote,
  };
}
