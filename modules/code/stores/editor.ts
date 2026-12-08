/**
 * QuantCode's workbench state: editor groups, their tabs, diagnostics, panels.
 *
 * The store owns the buffers. Monaco holds a model per path and echoes what it
 * is given (see `QCodeEditor`), which is what lets the same file be open in two
 * groups without either of them fighting over the text.
 *
 * Files and git come from `qs.files` — the suite-wide primitives — so this
 * module needs no crate of its own (docs/PLAN-QUANTSPACE.md).
 */
import { defineStore } from 'pinia'
import { computed, ref } from 'vue'
import { bus, qs, samePath } from '@quantsuite/core'
import type { EditorMarker } from '@quantsuite/ui'
import type { CodeSession, CodeTab, EditorGroup, PanelTab, TabKind } from '../shared/types'

const IMAGE_EXTS = new Set(['png', 'jpg', 'jpeg', 'gif', 'webp', 'svg', 'ico', 'bmp', 'avif'])

/**
 * Monaco reads the language off the file extension for anything opened with a
 * `file:` URI, so this map only has to cover what it cannot guess and what the
 * tab strip wants to label. Unknown extensions fall through to plaintext.
 */
const LANGUAGES: Record<string, string> = {
  ts: 'typescript', mts: 'typescript', cts: 'typescript',
  tsx: 'typescript', js: 'javascript', mjs: 'javascript', cjs: 'javascript',
  jsx: 'javascript', vue: 'html', html: 'html', htm: 'html',
  css: 'css', scss: 'scss', less: 'less', json: 'json', jsonc: 'json',
  md: 'markdown', markdown: 'markdown', yaml: 'yaml', yml: 'yaml',
  toml: 'ini', ini: 'ini', rs: 'rust', py: 'python', go: 'go',
  java: 'java', c: 'c', h: 'c', cpp: 'cpp', hpp: 'cpp', cs: 'csharp',
  rb: 'ruby', php: 'php', swift: 'swift', kt: 'kotlin', lua: 'lua',
  sh: 'shell', bash: 'shell', zsh: 'shell', ps1: 'powershell',
  sql: 'sql', graphql: 'graphql', gql: 'graphql', xml: 'xml', svg: 'xml',
  dockerfile: 'dockerfile',
}

export function languageFor(path: string): string {
  const ext = path.split('.').pop()?.toLowerCase() ?? ''
  if (IMAGE_EXTS.has(ext)) return 'image'
  return LANGUAGES[ext] ?? 'plaintext'
}

export function kindFor(path: string): TabKind {
  const ext = path.split('.').pop()?.toLowerCase() ?? ''
  return IMAGE_EXTS.has(ext) ? 'image' : 'text'
}

function fileNameOf(path: string): string {
  return path.split(/[/\\]/).pop() ?? path
}

/** Forward slashes, no trailing one — the spelling paths are compared in. */
function slashed(path: string): string {
  return path.replace(/\\/g, '/').replace(/\/+$/, '')
}

/**
 * The part of `path` below the folder `root` ("" for `root` itself, "/a/b.ts"
 * inside it), or null outside it. Case-insensitive, like `samePath`.
 */
export function pathBelow(path: string, root: string): string | null {
  const p = slashed(path)
  const r = slashed(root)
  if (p.toLowerCase() === r.toLowerCase()) return ''
  return p.toLowerCase().startsWith(r.toLowerCase() + '/') ? p.slice(r.length) : null
}

/** Where `path` is after `from` was renamed to `to` — null when that move did not touch it. */
export function movedPath(path: string, from: string, to: string): string | null {
  const rest = pathBelow(path, from)
  return rest === null ? null : rest ? slashed(to) + rest : to
}

/** The key the unsaved-buffer stash uses for a path. */
const stashKey = (path: string) => slashed(path).toLowerCase()

let counter = 0
const nextId = (prefix: string) => `${prefix}-${++counter}`

function emptyGroup(): EditorGroup {
  return { id: nextId('group'), tabs: [], activeTabId: null }
}

export const useEditorStore = defineStore('code/editor', () => {
  // ---- State ----
  const groups = ref<EditorGroup[]>([emptyGroup()])
  const activeGroupId = ref<string>(groups.value[0]!.id)
  /** Diagnostics by path. Monaco reports them per model, the panel shows all. */
  const markersByPath = ref<Map<string, EditorMarker[]>>(new Map())
  const explorerVisible = ref(true)
  const rightPanelVisible = ref(true)
  const panel = ref<PanelTab | null>(null)
  const wordWrap = ref(false)
  const minimap = ref(true)
  /** The folder everything is relative to. Set by the page from core.db. */
  const workspacePath = ref<string | null>(null)

  /** The session key of the General view — not a folder on disk. */
  const GENERAL_SESSION = '__general__'

  /**
   * The workspace as a filesystem ROOT — for search, git and the right
   * panel. `workspacePath` doubles as the session key, and the General
   * view's key is a sentinel, not a folder: those panels get null there
   * (their no-workspace state), never a fake path.
   */
  const rootPath = computed(() => (workspacePath.value === GENERAL_SESSION ? null : workspacePath.value))
  /** Bumped to make the explorer re-walk after a write it could not see. */
  const explorerRefreshKey = ref(0)
  /** Where the caret is in the focused editor — what a bookmark toggle pins. */
  const cursorLine = ref(1)

  /**
   * The live drag, shared across every tab strip: the strip a drag STARTED in
   * owns the pointer (capture), but the tab may land on another group's strip
   * or editor body — and that strip draws the insertion line for a gesture it
   * does not own. `before` is a tab id, null meaning "end of the row".
   */
  const dragTabId = ref<string | null>(null)
  const dropTarget = ref<{ groupId: string; row: 'pinned' | 'tabs'; before: string | null } | null>(null)

  /**
   * Which files were looked at, in order — what back/forward walk through.
   *
   * Paths, not tab ids: a tab can be closed and reopened, and the history
   * should survive that the way a browser's does.
   */
  const history = ref<string[]>([])
  const historyIndex = ref(-1)
  /** Set while back/forward drives the change, so it does not record itself. */
  let navigating = false

  /**
   * A close that would lose unsaved edits, waiting for the user's answer
   * (Save / Don't Save / Cancel — the page shows it). `keep` is the tab
   * "Close others" keeps; `group` means the whole group closes.
   */
  const pendingClose = ref<{ groupId: string; tabIds: string[]; keep: string | null; group: boolean } | null>(null)
  /**
   * A save refused because the file changed on disk since this tab loaded or
   * last saved it (an agent, git, another editor). The page asks: Overwrite
   * or Reload.
   */
  const saveConflict = ref<{ tabId: string; path: string; fileName: string } | null>(null)

  /**
   * Unsaved edits of tabs a view switch took off screen, by path. The switch
   * cannot be cancelled — the explorer has already moved on — so instead of
   * dropping them the store keeps them, and the file opens with them again
   * (dirty) when it comes back, here or in another view. Memory only.
   */
  const unsaved = new Map<string, { path: string; content: string; savedContent: string }>()

  // ---- Getters ----
  const activeGroup = computed<EditorGroup>(
    () => groups.value.find((g) => g.id === activeGroupId.value) ?? groups.value[0]!
  )

  const activeTab = computed<CodeTab | undefined>(() => {
    const g = activeGroup.value
    return g.tabs.find((t) => t.id === g.activeTabId)
  })

  /** Every diagnostic across every open file, worst first. */
  const allMarkers = computed<EditorMarker[]>(() => {
    const order = { error: 0, warning: 1, info: 2, hint: 3 }
    return [...markersByPath.value.values()]
      .flat()
      .sort((a, b) => order[a.severity] - order[b.severity] || a.line - b.line)
  })

  const errorCount = computed(() => allMarkers.value.filter((m) => m.severity === 'error').length)
  const warningCount = computed(() => allMarkers.value.filter((m) => m.severity === 'warning').length)

  /** A tab is dirty when its buffer differs from what is on disk. */
  function isDirty(tab: CodeTab): boolean {
    return tab.content !== tab.savedContent
  }

  const dirtyCount = computed(() =>
    groups.value.reduce((n, g) => n + g.tabs.filter(isDirty).length, 0)
  )

  const canGoBack = computed(() => historyIndex.value > 0)
  const canGoForward = computed(() => historyIndex.value < history.value.length - 1)

  // ---- History ----

  /** Record a visit. Repeats of the current entry are ignored. */
  function recordVisit(path: string): void {
    if (navigating) return
    if (history.value[historyIndex.value] === path) return
    // A new visit after going back drops the forward tail, as a browser does.
    history.value = [...history.value.slice(0, historyIndex.value + 1), path]
    historyIndex.value = history.value.length - 1
  }

  /** Show a path that is already in the history — reopening it if it was closed. */
  async function goTo(index: number): Promise<void> {
    const path = history.value[index]
    if (!path) return
    navigating = true
    historyIndex.value = index
    try {
      // Prefer a group that already has it, so back/forward does not move the
      // file between splits under the user.
      for (const group of groups.value) {
        const tab = group.tabs.find((t) => samePath(t.path, path))
        if (tab) {
          group.activeTabId = tab.id
          activeGroupId.value = group.id
          return
        }
      }
      await openFile(path)
    } finally {
      navigating = false
    }
  }

  const goBack = () => (canGoBack.value ? goTo(historyIndex.value - 1) : Promise.resolve())
  const goForward = () => (canGoForward.value ? goTo(historyIndex.value + 1) : Promise.resolve())

  // ---- Tabs ----

  function groupById(id: string): EditorGroup | undefined {
    return groups.value.find((g) => g.id === id)
  }

  /**
   * Open a file in a group, or focus it if that group already has it.
   *
   * Content is passed in when the caller already read the file (the explorer
   * does), and read here otherwise — so a path from the bus or the search panel
   * opens with one call and no duplicated read.
   */
  async function openFile(
    path: string,
    opts: {
      content?: string
      groupId?: string
      kind?: TabKind
      /** A read-only viewer tab (Timeline snapshots). Skipped by the session. */
      readOnly?: boolean
      /** Display name, when the path is a pseudo-path a file name can't be cut from. */
      title?: string
      /** Language override, for a pseudo-path whose extension says nothing. */
      language?: string
    } = {}
  ): Promise<void> {
    // No explicit target: a file already open in ANY group is focused where
    // it lives — a bookmark or explorer click must not mint a second tab just
    // because the file sits in the other split (the same rule goTo applies).
    if (!opts.groupId) {
      // The active group first: open in both splits means "stay where I am".
      const inOrder = [activeGroup.value, ...groups.value.filter((g) => g !== activeGroup.value)]
      for (const g of inOrder) {
        const tab = g.tabs.find((t) => !t.readOnly && samePath(t.path, path))
        if (tab) {
          g.activeTabId = tab.id
          activeGroupId.value = g.id
          recordVisit(path)
          return
        }
      }
    }

    // An explicit groupId that no longer resolves means the caller's group is
    // gone (a session restore superseded mid-flight) — opening into "whatever
    // is active now" is never what that caller meant.
    const group = opts.groupId ? groupById(opts.groupId) : activeGroup.value
    if (!group) return

    const existing = group.tabs.find((t) => samePath(t.path, path))
    if (existing) {
      group.activeTabId = existing.id
      activeGroupId.value = group.id
      if (!existing.readOnly) recordVisit(path)
      return
    }

    let content = opts.content
    const kind = opts.kind ?? kindFor(path)

    // One buffer per path: if the file is already open in another group, that
    // buffer wins — over the disk AND over content the caller read, both of
    // which would silently revert unsaved edits the other group is holding.
    // So do edits a view switch put aside (`unsaved`).
    const openElsewhere = opts.readOnly
      ? undefined
      : groups.value.flatMap((g) => g.tabs).find((t) => !t.readOnly && samePath(t.path, path))
    const kept = opts.readOnly || openElsewhere ? undefined : unsaved.get(stashKey(path))
    let unreadable = false
    if (openElsewhere) {
      content = openElsewhere.content
    } else if (kept) {
      content = kept.content
      unsaved.delete(stashKey(path))
    } else if (content == null) {
      try {
        content = await qs.files.readFile(path)
      } catch (e) {
        // Not text, or not readable right now (locked). The tab says so and
        // is read-only: saving this stand-in would replace the real file.
        content = `Could not read ${fileNameOf(path)}: ${String(e)}\n`
        unreadable = true
      }
    }

    const tab: CodeTab = {
      id: nextId('tab'),
      path,
      fileName: opts.title ?? fileNameOf(path),
      content,
      // Dirty state must carry over too: a buffer with unsaved edits opened in
      // a second group is dirty there as well, not "clean at the edited text".
      savedContent: openElsewhere ? openElsewhere.savedContent : kept ? kept.savedContent : content,
      language: opts.language ?? languageFor(path),
      kind,
      pinned: false,
      readOnly: (opts.readOnly ?? false) || unreadable,
      // A `.md` opens rendered, the way QuantCanvas' file window opens one —
      // a document is more often opened to be read than to be edited, and the
      // toggle sits one click away in the breadcrumb bar.
      preview: (opts.language ?? languageFor(path)) === 'markdown',
    }
    group.tabs.push(tab)
    group.activeTabId = tab.id
    activeGroupId.value = group.id
    // A read-only viewer's pseudo-path has nothing to reopen — keep it out of
    // the back/forward history the same way it stays out of the session.
    if (!tab.readOnly) recordVisit(path)
    persistSession()
  }

  function setActiveTab(groupId: string, tabId: string): void {
    const group = groupById(groupId)
    if (!group) return
    // A drag may have moved the tab out of this group between the gesture and
    // the click that trails it — activating an id the group does not hold
    // would leave the group pointing at nothing.
    const tab = group.tabs.find((t) => t.id === tabId)
    if (!tab) return
    group.activeTabId = tabId
    activeGroupId.value = groupId
    if (!tab.readOnly) recordVisit(tab.path)
    persistSession()
  }

  /**
   * The tabs among `tabIds` whose close would lose edits: dirty, and no tab
   * outside the set (the same file in the other split) keeps the buffer. One
   * per path.
   */
  function unsavedAmong(tabIds: string[]): CodeTab[] {
    const closing = new Set(tabIds)
    const all = groups.value.flatMap((g) => g.tabs)
    const out: CodeTab[] = []
    for (const tab of all) {
      if (!closing.has(tab.id) || tab.readOnly || !isDirty(tab)) continue
      const keptElsewhere = all.some((t) => !closing.has(t.id) && !t.readOnly && samePath(t.path, tab.path))
      if (!keptElsewhere && !out.some((t) => samePath(t.path, tab.path))) out.push(tab)
    }
    return out
  }

  /**
   * Close a tab. One with unsaved edits waits for the user (`pendingClose`)
   * unless `force` — the answer, or a file that is gone from disk.
   */
  function closeTab(groupId: string, tabId: string, opts: { force?: boolean } = {}): void {
    const group = groupById(groupId)
    if (!group) return
    const index = group.tabs.findIndex((t) => t.id === tabId)
    if (index === -1) return
    if (!opts.force && unsavedAmong([tabId]).length) {
      pendingClose.value = { groupId, tabIds: [tabId], keep: null, group: false }
      return
    }

    group.tabs.splice(index, 1)
    if (group.activeTabId === tabId) {
      // The neighbour to the left, or the new first tab — VS Code's rule, and
      // the one that does not jump the eye across the strip.
      group.activeTabId = group.tabs[Math.max(0, index - 1)]?.id ?? null
    }
    // An empty group disappears, unless it is the last one standing.
    if (!group.tabs.length && groups.value.length > 1) {
      closeGroup(group.id)
      return
    }
    persistSession()
  }

  function closeOthers(groupId: string, tabId: string, opts: { force?: boolean } = {}): void {
    const group = groupById(groupId)
    if (!group) return
    const closing = group.tabs.filter((t) => t.id !== tabId && !t.pinned).map((t) => t.id)
    if (!opts.force && unsavedAmong(closing).length) {
      pendingClose.value = { groupId, tabIds: closing, keep: tabId, group: false }
      return
    }
    closeOthersNow(groupId, closing, tabId)
  }

  /** The user's answer to `pendingClose`. */
  async function resolvePendingClose(choice: 'save' | 'discard' | 'cancel'): Promise<void> {
    const pending = pendingClose.value
    pendingClose.value = null
    if (!pending || choice === 'cancel') return
    if (choice === 'save') {
      for (const tab of unsavedAmong(pending.tabIds)) {
        // A save that was refused (changed on disk) or failed keeps every tab
        // open: those edits exist nowhere else.
        if (!(await saveTab(tab.id))) return
      }
    }
    if (pending.group) closeGroup(pending.groupId, { force: true })
    else if (pending.keep) closeOthersNow(pending.groupId, pending.tabIds, pending.keep)
    else closeTab(pending.groupId, pending.tabIds[0]!, { force: true })
  }

  /** Close exactly `tabIds` — the ids asked about, not "every other tab now":
   *  a tab opened while the question was up was never part of it. */
  function closeOthersNow(groupId: string, tabIds: string[], keep: string): void {
    const group = groupById(groupId)
    if (!group) return
    const gone = new Set(tabIds)
    group.tabs = group.tabs.filter((t) => !gone.has(t.id))
    if (group.tabs.some((t) => t.id === keep)) group.activeTabId = keep
    persistSession()
  }

  function togglePin(groupId: string, tabId: string): void {
    const tab = groupById(groupId)?.tabs.find((t) => t.id === tabId)
    if (!tab) return
    tab.pinned = !tab.pinned
    persistSession()
  }

  /**
   * Markdown: rendered document ↔ source. A no-op on anything else, so the
   * keyboard shortcut can fire without the caller checking the language first.
   */
  function toggleMarkdownPreview(tabId: string): void {
    for (const group of groups.value) {
      const tab = group.tabs.find((t) => t.id === tabId)
      if (tab?.language === 'markdown') tab.preview = !tab.preview
    }
  }

  function updateContent(tabId: string, content: string): void {
    for (const group of groups.value) {
      const tab = group.tabs.find((t) => t.id === tabId)
      if (!tab) continue
      tab.content = content
      // The same file open in another group must not go stale behind this one.
      for (const other of groups.value) {
        for (const t of other.tabs) {
          if (t.id !== tab.id && samePath(t.path, tab.path)) t.content = content
        }
      }
      return
    }
  }

  /**
   * Move a tab: to another group, to another place in its row, or between the
   * pinned and working rows — one function, because a drag can do all three at
   * once and they have to land as a single change.
   *
   * `before` is the tab to drop in front of, or null for "the end of the row".
   * A tab id rather than an index: the rows are filtered views of one array, so
   * an index would have to be translated, and a stale one would land the tab
   * somewhere the user did not point at.
   */
  function moveTab(
    tabId: string,
    to: { groupId: string; before?: string | null; pinned?: boolean }
  ): void {
    const from = groups.value.find((g) => g.tabs.some((t) => t.id === tabId))
    const target = groupById(to.groupId)
    if (!from || !target) return

    const index = from.tabs.findIndex((t) => t.id === tabId)
    const tab = from.tabs[index]
    if (!tab) return

    // Dropping a tab onto itself is a no-op, not a move to the end.
    if (to.before === tabId) return

    // Another group already showing this file: focus it rather than making a
    // second tab for the same path.
    if (from.id !== target.id) {
      const already = target.tabs.find((t) => samePath(t.path, tab.path))
      if (already) {
        from.tabs.splice(index, 1)
        if (from.activeTabId === tabId) {
          from.activeTabId = from.tabs[Math.max(0, index - 1)]?.id ?? null
        }
        target.activeTabId = already.id
        activeGroupId.value = target.id
        if (!from.tabs.length && groups.value.length > 1) closeGroup(from.id)
        else persistSession()
        return
      }
    }

    from.tabs.splice(index, 1)
    if (from.activeTabId === tabId && from.id !== target.id) {
      from.activeTabId = from.tabs[Math.max(0, index - 1)]?.id ?? null
    }

    // Which row it lands in IS its pinned state — dragging up pins, down unpins.
    if (to.pinned !== undefined) tab.pinned = to.pinned

    const at = to.before ? target.tabs.findIndex((t) => t.id === to.before) : -1
    if (at >= 0) target.tabs.splice(at, 0, tab)
    else target.tabs.push(tab)

    target.activeTabId = tab.id
    activeGroupId.value = target.id

    if (from.id !== target.id && !from.tabs.length && groups.value.length > 1) {
      closeGroup(from.id)
    } else {
      persistSession()
    }
  }

  // ---- Groups (the split) ----

  /**
   * Split: a new group to the right, carrying a file into it.
   *
   * With no argument it carries the active tab (Ctrl+\). The tab strip's
   * context menu passes the tab that was right-clicked — which need not be
   * the active one, and splitting the ACTIVE tab on a right-click at another
   * is exactly the bug that made this a parameter (2026-08-27).
   */
  function splitGroup(from?: { groupId: string; tabId: string }): void {
    const source = (from && groupById(from.groupId)) ?? activeGroup.value
    // Through the proxy, not the raw local — see restoreSession.
    groups.value.push(emptyGroup())
    const group = groups.value[groups.value.length - 1]!

    const tab = source.tabs.find((t) => t.id === (from?.tabId ?? source.activeTabId))
    if (tab) {
      const copy: CodeTab = { ...tab, id: nextId('tab') }
      group.tabs.push(copy)
      group.activeTabId = copy.id
    }
    activeGroupId.value = group.id
    persistSession()
  }

  function closeGroup(groupId: string, opts: { force?: boolean } = {}): void {
    if (groups.value.length <= 1) return
    const index = groups.value.findIndex((g) => g.id === groupId)
    if (index === -1) return
    const tabIds = groups.value[index]!.tabs.map((t) => t.id)
    if (!opts.force && unsavedAmong(tabIds).length) {
      pendingClose.value = { groupId, tabIds, keep: null, group: true }
      return
    }
    groups.value.splice(index, 1)
    if (activeGroupId.value === groupId) {
      activeGroupId.value = groups.value[Math.max(0, index - 1)]!.id
    }
    persistSession()
  }

  function setActiveGroup(groupId: string): void {
    if (groupById(groupId)) activeGroupId.value = groupId
  }

  // ---- Disk ----

  /**
   * Write a tab to disk. The one place this module writes the filesystem.
   *
   * The file is read first. When it no longer holds what this tab loaded or
   * last saved — an agent, git or another editor wrote it since — the save is
   * refused and `saveConflict` asks the user, instead of the stale buffer
   * silently replacing the newer file. `force` is the user's "Overwrite".
   * A file that is gone is written again. True when the file was written.
   */
  async function saveTab(tabId: string, opts: { force?: boolean } = {}): Promise<boolean> {
    const tab = groups.value.flatMap((g) => g.tabs).find((t) => t.id === tabId)
    if (!tab || tab.kind === 'image' || tab.readOnly) return false
    // What is written, as it is now — typing during the awaits below must not
    // be marked clean without having been written.
    const { path, content } = tab
    try {
      if (!opts.force) {
        let changed: boolean
        try {
          changed = (await qs.files.readFile(path)) !== tab.savedContent
        } catch (e) {
          // Gone: nothing to protect, it is written again. Unreadable now (no
          // longer text, locked): not what this tab loaded, so ask.
          changed = !String(e).startsWith('File does not exist:')
        }
        if (changed) {
          saveConflict.value = { tabId, path, fileName: tab.fileName }
          return false
        }
      }
      await qs.files.writeFile(path, content)
      // Every copy of this file across the splits is clean now.
      for (const g of groups.value) {
        for (const t of g.tabs) {
          if (!t.readOnly && samePath(t.path, path)) t.savedContent = content
        }
      }
      void bus.emit('code.file.saved', { path })
      // The Timeline's feed: one snapshot per save, deduped in the backend.
      void qs.files.timelineSnapshot(path, content).catch(() => {})
      explorerRefreshKey.value++
      return true
    } catch (e) {
      console.error('[code] save failed', e)
      return false
    }
  }

  async function saveAll(): Promise<void> {
    const dirty = groups.value.flatMap((g) => g.tabs.filter(isDirty))
    for (const tab of dirty) {
      // The same file in both splits is clean after its first save.
      if (!isDirty(tab)) continue
      // One question at a time: stop at a file that changed on disk.
      if (!(await saveTab(tab.id)) && saveConflict.value) return
    }
  }

  /** The user's answer to `saveConflict`. */
  async function resolveSaveConflict(choice: 'overwrite' | 'reload' | 'cancel'): Promise<void> {
    const conflict = saveConflict.value
    saveConflict.value = null
    if (!conflict || choice === 'cancel') return
    if (choice === 'overwrite') {
      await saveTab(conflict.tabId, { force: true })
      return
    }
    // Reload: the file as it is on disk now, in every tab showing it — the
    // edits made here are dropped, which is what the user chose.
    try {
      const text = await qs.files.readFile(conflict.path)
      for (const g of groups.value) {
        for (const t of g.tabs) {
          if (!t.readOnly && samePath(t.path, conflict.path)) {
            t.content = text
            t.savedContent = text
          }
        }
      }
    } catch (e) {
      console.error('[code] reload failed', e)
    }
  }

  /**
   * A file or folder vanished from disk — drop every tab showing it or
   * something inside it, and any edits put aside for those files.
   */
  function forgetPath(path: string): void {
    for (const group of [...groups.value]) {
      for (const tab of group.tabs.filter((t) => pathBelow(t.path, path) !== null)) {
        closeTab(group.id, tab.id, { force: true })
      }
    }
    for (const [key, buffer] of [...unsaved]) {
      if (pathBelow(buffer.path, path) !== null) unsaved.delete(key)
    }
  }

  /**
   * A file or folder was renamed or moved: every tab showing it, or something
   * inside it, follows — so its next save writes the new path instead of
   * bringing the old name back. The history and put-aside edits follow too.
   */
  function renamePath(from: string, to: string): void {
    for (const group of groups.value) {
      for (const tab of group.tabs) {
        const next = tab.readOnly ? null : movedPath(tab.path, from, to)
        if (next === null) continue
        tab.path = next
        tab.fileName = fileNameOf(next)
        if (tab.kind === 'text' && languageFor(next) !== 'image') tab.language = languageFor(next)
      }
    }
    history.value = history.value.map((p) => movedPath(p, from, to) ?? p)
    for (const [key, buffer] of [...unsaved]) {
      const next = movedPath(buffer.path, from, to)
      if (next === null) continue
      unsaved.delete(key)
      unsaved.set(stashKey(next), { ...buffer, path: next })
    }
    // Diagnostics are reported per model, and the model is the path: the
    // moved files report again under their new one.
    const markers = new Map([...markersByPath.value].filter(([p]) => pathBelow(p, from) === null))
    if (markers.size !== markersByPath.value.size) markersByPath.value = markers
    persistSession()
  }

  function setCursorLine(line: number): void {
    cursorLine.value = line
  }

  // ---- Diagnostics ----

  function setMarkers(path: string, markers: EditorMarker[]): void {
    const next = new Map(markersByPath.value)
    if (markers.length) next.set(path, markers)
    else next.delete(path)
    markersByPath.value = next
  }

  // ---- Panels ----

  function togglePanel(tab: PanelTab): void {
    panel.value = panel.value === tab ? null : tab
  }

  function toggleExplorer(): void {
    explorerVisible.value = !explorerVisible.value
  }

  function toggleRightPanel(): void {
    rightPanelVisible.value = !rightPanelVisible.value
  }

  // ---- Session, per workspace ----

  const SETTINGS_SCOPE = 'code'
  const SESSION_KEY = 'session.byWorkspace'
  /** Keep the memory bounded — the same cap QuantConsole uses for layouts. */
  const MAX_WORKSPACES = 12

  let saveTimer: ReturnType<typeof setTimeout> | null = null
  /** The view the pending `saveTimer` write is for. */
  let saveTimerKey: string | null = null
  let sessionReady = false
  /**
   * Which restore run is current. At startup two `syncWorkspace` calls can
   * overlap (onMounted and the registry's workspaces-changed announcement) —
   * without this, two restores interleave and the second's groups end up
   * holding the first's tabs, with the editor showing a file the tab strip
   * does not claim. Every await in `restoreSession` re-checks the generation
   * and a superseded run stops instead of writing on.
   */
  let restoreGen = 0

  function snapshot(): CodeSession {
    return {
      groups: groups.value.map((g) => ({
        // Read-only viewers are transient — their pseudo-paths cannot reopen.
        tabs: g.tabs.filter((t) => !t.readOnly).map((t) => ({ path: t.path, pinned: t.pinned })),
        activeTabPath:
          g.tabs.find((t) => t.id === g.activeTabId && !t.readOnly)?.path ?? null,
      })),
      activeGroupIndex: Math.max(0, groups.value.findIndex((g) => g.id === activeGroupId.value)),
    }
  }

  /**
   * Remember the open files for this workspace, debounced. Re-inserted rather
   * than updated in place: `Object` keeps insertion order for string keys, so
   * trimming from the front drops the workspace nobody has opened in longest.
   */
  function persistSession(): void {
    const key = workspacePath.value
    if (!key || !sessionReady) return
    if (saveTimer) clearTimeout(saveTimer)
    saveTimerKey = key
    saveTimer = setTimeout(() => {
      saveTimer = null
      void writeSession(key, snapshot())
    }, 600)
  }

  /**
   * A pending session write goes out now. Called before the tabs are replaced
   * by another view's: the timer would otherwise snapshot THOSE tabs and file
   * them under this view's key.
   */
  function flushSession(): void {
    if (!saveTimer || !saveTimerKey) return
    clearTimeout(saveTimer)
    saveTimer = null
    void writeSession(saveTimerKey, snapshot())
  }

  async function writeSession(key: string, session: CodeSession): Promise<void> {
    try {
      const all = (await qs.core.getSetting<Record<string, CodeSession>>(SETTINGS_SCOPE, SESSION_KEY)) ?? {}
      delete all[key]
      all[key] = session
      const keys = Object.keys(all)
      for (const stale of keys.slice(0, Math.max(0, keys.length - MAX_WORKSPACES))) delete all[stale]
      await qs.core.setSetting(SETTINGS_SCOPE, SESSION_KEY, all)
    } catch {
      // Browser development, or no backend — the session is a convenience.
    }
  }

  /**
   * Reopen what was open here last time. Silent when there is nothing.
   *
   * Unsaved edits of the view being left are put aside (`unsaved`), not
   * dropped: they come back with their files.
   */
  async function restoreSession(path: string | null): Promise<void> {
    const gen = ++restoreGen
    flushSession()
    for (const tab of groups.value.flatMap((g) => g.tabs)) {
      if (!tab.readOnly && tab.kind === 'text' && isDirty(tab)) {
        unsaved.set(stashKey(tab.path), { path: tab.path, content: tab.content, savedContent: tab.savedContent })
      }
    }
    // Questions about tabs that are going away are moot.
    pendingClose.value = null
    saveConflict.value = null
    sessionReady = false
    groups.value = [emptyGroup()]
    activeGroupId.value = groups.value[0]!.id
    markersByPath.value = new Map()
    history.value = []
    historyIndex.value = -1
    workspacePath.value = path

    if (!path) {
      sessionReady = true
      return
    }

    try {
      const all = await qs.core.getSetting<Record<string, CodeSession>>(SETTINGS_SCOPE, SESSION_KEY)
      if (gen !== restoreGen) return
      const session = all?.[path]
      if (session?.groups?.length) {
        groups.value = []
        for (const saved of session.groups) {
          // Re-read through the array: `push` stores the raw object, and every
          // later write (activeTabId below!) must go through the reactive
          // proxy — a raw write updates the data but re-renders NOTHING, which
          // left the editor on one file while the strip claimed another
          // (startup mismatch bug, 2026-08-27).
          groups.value.push(emptyGroup())
          const group = groups.value[groups.value.length - 1]!
          for (const entry of saved.tabs) {
            await openFile(entry.path, { groupId: group.id })
            if (gen !== restoreGen) return
            const tab = group.tabs[group.tabs.length - 1]
            if (tab) tab.pinned = entry.pinned
          }
          const active = group.tabs.find((t) => samePath(t.path, saved.activeTabPath))
          group.activeTabId = active?.id ?? group.tabs[0]?.id ?? null
        }
        if (!groups.value.length) groups.value = [emptyGroup()]
        activeGroupId.value =
          groups.value[Math.min(session.activeGroupIndex, groups.value.length - 1)]!.id
      }
    } catch {
      // Nothing recorded, or no backend — start empty.
    }
    if (gen === restoreGen) sessionReady = true
  }

  return {
    // State
    groups,
    activeGroupId,
    rootPath,
    GENERAL_SESSION,
    markersByPath,
    explorerVisible,
    rightPanelVisible,
    explorerRefreshKey,
    cursorLine,
    dragTabId,
    dropTarget,
    panel,
    wordWrap,
    minimap,
    workspacePath,
    pendingClose,
    saveConflict,
    // Getters
    activeGroup,
    activeTab,
    allMarkers,
    errorCount,
    warningCount,
    dirtyCount,
    isDirty,
    canGoBack,
    canGoForward,
    // History
    goBack,
    goForward,
    // Tabs
    openFile,
    setActiveTab,
    closeTab,
    closeOthers,
    resolvePendingClose,
    togglePin,
    toggleMarkdownPreview,
    updateContent,
    moveTab,
    // Groups
    splitGroup,
    closeGroup,
    setActiveGroup,
    // Disk
    saveTab,
    saveAll,
    resolveSaveConflict,
    forgetPath,
    renamePath,
    // Diagnostics
    setMarkers,
    setCursorLine,
    // Panels
    togglePanel,
    toggleExplorer,
    toggleRightPanel,
    // Session
    restoreSession,
  }
})
