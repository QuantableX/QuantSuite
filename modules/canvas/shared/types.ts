// QuantCode Shared Types

// ============= Workspace Types =============

// A workspace IS a folder, and its type lives in `@quantsuite/core`
// (`Workspace`) — one definition for the whole suite. The module-local
// `WorkspaceInfo`/`WorkspacesConfig` pair and its `folders[]` multi-root field
// were deleted on 2026-08-26 (docs/PLAN-WORKSPACES.md); so was this module's
// own `workspaces.json`. Import `Workspace` from `@quantsuite/core` instead.

// ============= Navigation History =============

export interface NavHistoryEntry {
  workspaceId: string | null
  tabId: string | null
}

// ============= Canvas Types =============

export interface CanvasTransform {
  x: number
  y: number
  scale: number
}

export interface WindowPosition {
  x: number
  y: number
  width: number
  height: number
}

export type WindowType = 'terminal' | 'diff' | 'spec' | 'file' | 'browser' | 'chat' | 'card' | 'artboard' | 'moodboard'

/** Shell flavour a terminal window runs. Re-exported from `stores/app`. */
export type ShellType = 'powershell' | 'cmd' | 'bash' | 'wsl' | 'git-bash'

export type WindowStatus = 'idle' | 'thinking' | 'live' | 'error' | 'minimized'

export type FilePreviewKind = 'image' | 'code' | 'markdown' | 'text' | 'binary'

export interface FileConfig {
  filePath: string
  previewKind: FilePreviewKind
  language?: string
  content?: string
  base64Data?: string
  mimeType?: string
}

export type SearchEngine = 'google' | 'duckduckgo' | 'bing' | 'brave'

export interface BrowserTab {
  id: string
  url: string
  title: string
  isLoading: boolean
}

export interface BrowserHistoryEntry {
  url: string
  title: string
  visitedAt: string
  favicon?: string
}

export interface BrowserBookmark {
  id: string
  url: string
  title: string
  folder?: string
  createdAt: string
}

export interface BrowserConfig {
  url: string
  tabs?: BrowserTab[]
  activeTabId?: string
  searchEngine?: SearchEngine
  /** Page zoom of this browser window (Ctrl +/-), on top of the canvas zoom. */
  pageZoom?: number
}

export interface CanvasWindow {
  id: string
  type: WindowType
  title: string
  position: WindowPosition
  status: WindowStatus
  minimized: boolean
  zIndex: number
  terminalId?: string
  /** Chosen once per terminal window; absent means "still needs to be picked". */
  shellType?: ShellType
  fileConfig?: FileConfig
  browserConfig?: BrowserConfig
  /** A QuantPilot chat window: only its thread id is kept (pre-1.1.0). */
  chatConfig?: ChatConfig
  /** A kanban card on the canvas (round 2, card 09). */
  cardConfig?: CardConfig
  /** A diff of another checkout than the workspace's — a thread's worktree (round 2, card 09). */
  diffConfig?: DiffConfig
  /** A design artboard: an HTML mockup with element comments (round 3, card 06). */
  artboardConfig?: ArtboardConfig
  /** A moodboard: reference images agents can see (round 3, card 07). */
  moodboardConfig?: MoodboardConfig
  /** A crew worker's chat: the orchestrator thread it belongs to (round 2, card 09). */
  crewOf?: string
  /** An orchestrator's chat: its workers fold into one node. */
  crewCollapsed?: boolean
}

export type ArtboardDevice = 'desktop' | 'tablet' | 'phone'

export interface ArtboardConfig {
  /** The artboard id in the workspace's design folder; null until one is picked. */
  artboard: string | null
  device: ArtboardDevice
}

export interface MoodboardConfig {
  /** The moodboard id in the workspace's moodboards folder; null until one is picked. */
  board: string | null
}

export interface CardConfig {
  cardId: string
  boardId: string
  title: string
}

export interface DiffConfig {
  repoPath: string
  /** Compare with this branch's merge base (a worktree's own commits), else the uncommitted changes. */
  base?: string
}

/**
 * A connection between two windows (round 2, card 09). `link` edges are
 * made by QuantCanvas (a card's thread, a thread's diff and preview),
 * `manual` ones by the user from a window's port. Saved with the canvas.
 */
export interface CanvasEdge {
  id: string
  from: string
  to: string
  kind: 'link' | 'manual'
}

export interface ChatConfig {
  threadId: string | null
}

export interface CanvasState {
  workspaceId: string
  transform: CanvasTransform
  windows: CanvasWindow[]
  nextZIndex: number
  /** Connections between windows (round 2, card 09). */
  edges?: CanvasEdge[]
}

// ============= Spec Types =============

export type SpecStatus = 'open' | 'verify' | 'done'

export interface SpecFrontmatter {
  title: string
  status: SpecStatus
  priority?: 'low' | 'medium' | 'high' | 'critical'
  assignedTo?: string
  verifyMode?: boolean
  linkedFiles?: string[]
  tags?: string[]
  createdAt: string
  updatedAt: string
}

export interface SpecFile {
  path: string
  frontmatter: SpecFrontmatter
  content: string
  rawContent: string
}

// ============= File Explorer Types =============

export interface FileNode {
  name: string
  path: string
  isDirectory: boolean
  children?: FileNode[]
  expanded?: boolean
  gitStatus?: GitFileStatus
}

export type GitFileStatus = 'modified' | 'untracked' | 'staged' | 'deleted' | 'renamed' | 'clean'

// ============= Git Types =============

export interface GitStatus {
  branch: string
  files: GitStatusFile[]
  ahead: number
  behind: number
}

export interface GitStatusFile {
  path: string
  status: GitFileStatus
  staged: boolean
}

// ============= Diff Types =============

export interface DiffHunk {
  id: string
  filePath: string
  oldStart: number
  oldLines: number
  newStart: number
  newLines: number
  oldContent: string
  newContent: string
  accepted?: boolean
}

export interface FileDiff {
  filePath: string
  hunks: DiffHunk[]
  isNew: boolean
  isDeleted: boolean
}

// ============= App State Types =============

export interface AppState {
  fileExplorerVisible: boolean
  editorVisible: boolean
  activeEditorTabs: EditorTab[]
  activeTabId: string | null
}

export interface EditorTab {
  id: string
  filePath: string
  fileName: string
  content: string
  savedContent: string
  isDirty: boolean
  cursorPosition: { line: number; column: number }
  language: string
  /** The file could not be read: the tab shows why and never saves. */
  readOnly?: boolean
}

// ============= Terminal Types =============

export interface TerminalSession {
  id: string
  windowId: string
  pid?: number
  cwd: string
  active: boolean
}

/** One line the workspace search matched. Mirrors the Rust `SearchMatch`. */
export interface SearchMatch {
  path: string
  lineNumber: number
  /** The whole line, trimmed to 400 chars by the backend. */
  line: string
  /** Byte offsets of the hit inside `line`, for highlighting. */
  matchStart: number
  matchEnd: number
}
