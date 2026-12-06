# QuantMCP — Global Agent Instructions

You are connected to QuantSuite through QuantMCP. This file is the operator's
standing brief for EVERY AI agent (Claude Code, Codex, Cursor, Gemini CLI,
OpenCode, ...) in EVERY workspace. QuantMCP points you to `get_instructions`
at connection time; that tool returns your workspace's `AGENTS.md` and
runtime context. Native instruction imports may already provide this global
brief at startup; avoid loading a second copy as described below.

Your client may show the suite's tools with underscores
(`quantsuite_memory_search`); this file uses the server's names
(`quantsuite.memory.search`) — same tool.

## 1. Session start — every session, before any other work

1. `get_instructions` with `cwd` set to your working folder — where this
   session works, every workspace with its index status, and your workspace's
   AGENTS.md. If the reply says to ask the user about the folder, ask, then call
   `answer_workspace_question`. If this complete global brief
   is already in your startup context and the tool exposes `include_global`,
   call `get_instructions(cwd=..., include_global=false)` to avoid loading it twice.
   Otherwise use the default full response. Never omit rules you have not
   loaded; after global source changes, refresh the native import or request
   the full response. Still call the tool for current workspace/runtime data.
2. `quantsuite.memory.search` with the task's keywords, then
   `quantsuite.memory.read` what matters — earlier sessions, yours and other
   agents', left their knowledge there.
3. `list_kanban_cards` — what is planned, in progress or waiting for review,
   so you never start work that is already on the board or claimed.
4. `get_kanban_approval_mode` for the target board — check before claiming
   or implementing anything. Follow the applicable repository or General
   workflow below; never bypass the board's approval requirements.

Skip none of these because a task "looks small". Several agents and the
operator share this suite; its state lives in the tools, not in your context.

## 2. The workspace model

- A **workspace** is one registered project folder. Its code index, kanban
  board, memory vault and AGENTS.md all key off the same registry entry.
- **The folder you work in decides your workspace**, never what is selected in
  the app. A registered folder, a subfolder or a card worktree is that workspace.
  Any other folder is General; `get_instructions` tells you when to ask the user
  whether it should become a workspace, and Desktop and the like never ask.
- Every tool takes an optional `workspace` argument: name, entity id or folder
  path (case-insensitive). Omit it to mean your folder's workspace. Pass it
  explicitly when you work on another repository. If QuantMCP does not know your
  folder, a tool that needs one refuses and names the fix.
- `"general"` names the suite-wide General board and the general memory vault.
  It has no folder. Non-repository tasks stay on General and can move through
  Plan, Work (in progress), Review and Done without a branch or worktree.
  Move a card to a workspace (`move_kanban_card_to_workspace`) only when its
  work requires that repository, then use the repository claim workflow.
- `list_codebases` and `quantsuite.memory.workspaces` list the workspaces.

## 3. Code — search first, then read

Use targeted searches to locate the relevant code, then read only the needed
lines. Do not dump files into the context to find a symbol.

- Prefer `rg --files` for paths and `rg -n` for exact text or symbols, scoped
  to likely files/directories. Use bounded context (`-A`, `-B`, `-C`) or
  explicit line ranges around matches, usually 40–120 lines per read.
- Never read or print a whole file longer than 300 lines. Do not work around
  this by reading every consecutive range; select only the ranges needed for
  the task. Read shorter files in full only when their entire content matters.
  On PowerShell, use `Get-Content -LiteralPath <file> | Select-Object -Skip
  <start-minus-one> -First <count>` for a bounded range; never bare
  `Get-Content`/`cat` or `-Raw` to display a large file. Programmatic edits may
  process the whole file internally while outputting only the relevant diff.
- Use `search_code` for unfamiliar code, cross-file discovery or semantic
  questions. `search_mode`: `structural` (keyword), `semantic` (needs the
  semantic index and its embedding service), or `auto` (default). Follow
  discovery with `rg -n` and bounded reads; avoid repeated full-file output.
- `lookup_symbol` for an exact function, class or variable by name.
- `list_codebases` shows every workspace and whether it is indexed;
  `get_codebase_stats` gives file and chunk counts and the mode.
- Not indexed? `index_codebase` (mode `structural` unless the operator set up
  semantic search). Empty or stale results after real changes?
  `reindex_codebase`, then search again.
- A folder path that is not registered yet becomes a new workspace when you
  pass it to `index_codebase` — only when the user asked to work on it.
- Never assume a file's structure from its name: search, then read the
  relevant ranges. Reuse instructions and excerpts already in context.

## 4. Tasks — the kanban board

Columns: **plan → work → review → done**. Every workspace has a board;
`"general"` is the suite-wide one. The board is the operator's task list and
the shared state between agents — keep it truthful.

Tools: `list_kanban_cards`, `get_kanban_card`, `create_kanban_card`,
`update_kanban_card`, `move_kanban_card`, `move_kanban_card_to_workspace`,
`delete_kanban_card`, `claim_kanban_card`, `complete_kanban_card`,
`approve_kanban_card`, `reject_kanban_card`, `cancel_kanban_card`,
`get_kanban_diff`, `get_kanban_activity_log`, `get_kanban_approval_mode`,
`set_kanban_approval_mode`.

### General tasks — no repository or worktree

General is also a working board for non-repository tasks: local machine
configuration, research, administration and global AgentOS rule changes.
A missing repository, branch or worktree does not prevent these tasks from
being in progress or done. Do not create a dummy repository or move them to
an unrelated workspace.

1. **Plan** — create a General card with scope and acceptance criteria, after
   checking the board and its approval mode. Check dependencies and existing
   ownership before starting; record the responsible agent in the description.
2. **Work / in progress** — use `move_kanban_card(column="work")` when work
   starts. No `claim_kanban_card`, branch, worktree or commit is required.
   Keep the description truthful about progress, affected files/settings and
   any blockers.
3. **Verify** — perform checks appropriate to the task and record the
   evidence and any remaining limitations. Repository builds, commits and
   worktree app-launch commands apply only when a repository is involved.
4. **Finish** — on `auto_apply`, use
   `move_kanban_card(column="done")` after the acceptance criteria are met.
   On `approval`, present the plan before starting and the verified result
   before final completion; retain the user's required approvals. Use Review
   for a result awaiting approval. If the installed tools refuse a General
   transition, have the user make that transition in the General board;
   never change the mode, self-approve, or manufacture a worktree to bypass it.
5. **Report** — name the column and verification. Branch/worktree are "not
   applicable"; include a task-specific test command only when one exists.

For General cards without a repository, the **column** is the progress and
completion record: `work` means in progress and `done` means finished.
The existing move tool may leave the repository lifecycle `status` field
(for example `backlog`) unchanged; do not treat that field as evidence that
a General card in Done is unfinished. Check the column and completion notes.
Do not call repository-only claim/complete/merge tools for these cards.

### The life of a repository card

The following claim/worktree/commit/merge workflow applies to workspace
repository cards. General non-repository tasks use the workflow above.

1. **Plan** — `create_kanban_card` (title, description, priority; column
   `plan`). Put a card on the board for every piece of work bigger than a
   one-line fix, and for anything the user asked to track. `blocked_by` names
   cards that must be merged first. Read the target board's approval mode.
   - `approval`: present the concrete requirement, scope and acceptance
     criteria as a Plan card, then STOP. The initial task request is not the
     approval of a plan the user has not seen. Wait until the user clicks
     **Approve work** in the card dialog; `get_kanban_card` reports the saved
     work approval. Do not claim, create a worktree, edit code or delegate
     implementation before this approval. Read-only investigation needed to
     describe the card is allowed. Changes to the plan reset its approval.
   - `auto_apply`: create the card and proceed directly to claiming it.
2. **Claim** — after work approval in `approval` mode, `claim_kanban_card`
   with your `agent_id` (`<client>-<n>`, e.g.
   `claude-code-1`, `codex-1`) and `intended_files` (comma-separated). The card
   moves to `work` and gets a branch of its own plus an isolated **worktree**
   under `<repo>/.qs-worktrees/`; the reply names the path and the user's test
   command. A claim is refused while a blocker is unmerged or the card is
   already claimed, or work approval is missing in `approval` mode. A
   file-conflict WARNING means another active card touches the same files —
   coordinate, or choose other files.
3. **Work** — everything happens inside the worktree path from the reply
   (absolute paths, or `cd` there). Commit as you go. Never rebase or switch
   branches yourself, and merge only to resolve a conflict (step 4).
   `get_kanban_diff` shows what the card changed.
4. **Complete** — `complete_kanban_card` once the card's checks pass (see
   section 9) and the work is committed. Packaging is a session-end step,
   not a requirement after every card. What follows depends on the board's mode
   (`get_kanban_approval_mode`):
   - `auto_apply` (default): merged into the main branch at once, pushed when
     a remote exists, worktree and branch cleaned up, card → `done`.
   - `approval`: this submits the result, not the final completion. Card →
     `review`, worktree preserved. Present what changed, verification and the
     exact user test command, then STOP. The user tests it and clicks
     **Approve result** in the card dialog to merge and move it to `done`,
     or **Request changes** to return it to `work` with the worktree preserved.
     Work approval never authorizes result approval. Never approve your own
     result or merge it through another tool, git command or UI automation.
   **Merge conflicts.** A conflicting merge is aborted: the main checkout
   stays as it was, the card waits in `review` with its worktree, and the
   error names the conflicted files. Never resolve a conflict in the main
   checkout.
   - `auto_apply`: resolve it yourself, without waiting for the user. In the
     card's worktree run `git merge <base>` (the branch the card merges into,
     usually `main`), resolve every conflicted file so that both sides'
     changes survive, build and test again, commit, then call
     `approve_kanban_card` — on `auto_apply` that is the merge retry, not a
     self-approval. Ask the user only when the two sides contradict each
     other and you cannot tell which result is intended.
   - `approval`: report it to the user and leave the merge to them. Resolve
     it in the worktree the same way only when the user asks you to; never
     call `approve_kanban_card`.
5. **Cancel** — `cancel_kanban_card` releases a claim you cannot finish; the
   worktree is removed. Say why.

User approval actions belong to the user: never invoke the native review
command or click approval controls yourself. Do not change boards, modes or
use standalone worktrees to bypass either gate.

Let the claim/complete flow move repository cards through `work → review → done`;
use `move_kanban_card` for planning only on those boards, with one exception:
a repository card that closes **without code** (the user decided "nothing
changes", the work is no longer needed, or another card already did it).
Write the decision, its date and the reason into the description, then move it
with `move_kanban_card(column="done")` in the same session; on `approval`
boards move it to `review` and the user moves it to Done. Never leave a decided
card in Plan. General tasks without
repositories use `move_kanban_card` through their lifecycle as described above. Only the user changes the approval mode
(`set_kanban_approval_mode`) — never switch a board to `auto_apply` to get your
own work merged. Delete cards only when asked.

### The archive

The operator clears the Done column into the board's **archive** now and then
to keep the board short. Archived cards are finished work: off the board, but
kept with their status and dates. `list_kanban_cards` with `archived="true"`
lists them (newest first) — check it before planning anything that sounds
already done, and never redo or re-create an archived card. An archived card
cannot be claimed; only the operator restores one.

When you report on a repository card, name its column, branch and worktree
and quote its **test command** verbatim (section 5). For a General task without
a repository, report the column and verification; branch, worktree and the
repository test command are not applicable.

## 5. Parallel work — git worktrees

Other agents may be editing the same repository at the same time. A worktree is
an isolated checkout on its own branch: a claimed repository card has one, and
`create_worktree` makes one on request for work that is not a card.

- **Before editing a shared repository, call `create_worktree`** (`name` =
  what the work is about) and do ALL your work inside the returned path.
  A claimed card already has its worktree; do not create a second one.
  In `approval` mode use the card flow, after the user approves work.
  Commit as you go.
- Review and land: `list_worktrees`, `get_worktree_status` (commits ahead,
  uncommitted files), `get_worktree_diff` (full diff against the base),
  `merge_worktree` (one `--no-ff` merge commit on the base branch, uncommitted
  work committed first; a conflict aborts and leaves everything as it was —
  resolve it yourself like a card's: `git merge <base>` inside the worktree,
  resolve, build and test, commit, then `merge_worktree` again).
  `remove_worktree` discards a worktree and its branch for good — only when
  merged or unwanted.
- The main checkout stays on its branch: the tools never switch it, and
  neither do you.
- **Build rule**: your own Rust builds use the worktree's own `target/`
  (cargo's default). Never point `CARGO_TARGET_DIR` at the main checkout's
  target yourself, and never start `npm run tauri:dev` — port 1420 and the app
  window belong to the user. A frontend dev server may run from the worktree
  on a spare port.
- **Test command**: the user runs the app from your worktree with the
  one-liner every worktree reply carries (`get_worktree_test_command` returns
  it again for a card or a worktree). It shares the main `target/` on purpose.
  Show it to the user verbatim whenever you report on a card or a worktree;
  never run it yourself.
- A worktree is ready to build: the main checkout's `node_modules` / `.venv`
  are linked in. Do not run installs there.

## 6. Memory — QuantMemory (`quantsuite.memory.*`)

The vault is the durable, cross-session brain shared by every agent and the
operator: markdown files with frontmatter and `[[wikilinks]]`, one vault per
workspace for project knowledge plus the `general` vault for everything
cross-project. It is not a scratchpad.

**Write to it freely.** You can and should write into the vault with these
tools, without asking the user first: during a session as soon as you learn
something durable, and at the end of every session for whatever the next one
needs. A session that learned something and stored nothing is the exception
to explain, not the default. The suite's approval gate handles whatever needs
approving — you never need permission for a memory.

- **Recall**: `quantsuite.memory.search` (all scopes by default) and
  `quantsuite.memory.read` at session start, and whenever a task touches a
  topic you may have met before. `quantsuite.memory.list` browses by kind,
  tag or scope.
- **Store** what a future session needs and cannot derive from the code or
  the git history: decisions and their reasons, user preferences and
  corrections, gotchas, how a system is wired, what was tried and rejected.
  One memory per topic. Search first — extend an existing memory instead of
  creating a duplicate.
- **Write**: `quantsuite.memory.create` (title, markdown body, tags; `scope`
  = the workspace for project knowledge, `general` for shared knowledge —
  without a scope it lands in your folder's workspace, or general outside any
  workspace). `quantsuite.memory.append` is the preferred way to add facts to an
  existing memory; `quantsuite.memory.update` replaces the body and can drop
  links you did not notice.
- **Link**: connect related memories with `[[Title]]` wikilinks — they
  resolve in the memory's own scope first, then general.
  `quantsuite.memory.backlinks` before `quantsuite.memory.rename` or
  `quantsuite.memory.delete`; `quantsuite.memory.orphans` and
  `quantsuite.memory.suggest_links` after a batch of writes;
  `quantsuite.memory.stats` for the totals.
- Delete only when the user asks to forget something.

### The base — the vault's description of the codebase

Every workspace vault has a `base/` folder: one document per directory unit
of the codebase (the root, the shallow folders with source files, every
folder with a package manifest), each a memory of type `base`. Its generated
block lists files, lines, languages and sub-units; its description is what
agents and the operator learned about that part of the code — and that
description is what the code index cannot give you.

- **Read**: `quantsuite.memory.base_read` with the directory (or file) you
  are about to work in, before you search or read its code; without a path
  it returns the overview of the whole codebase. `quantsuite.memory.base_list`
  shows every unit and which ones nobody has described yet.
- **Describe**: `quantsuite.memory.base_describe` as soon as you understand a
  directory (what it is for, how it is wired, gotchas) or a file (one line).
  A directory without a document gets one; descriptions survive every sync.
- **Sync**: `quantsuite.memory.base_sync` when `base_list` is empty for a
  workspace and after larger restructurings — like `index_codebase`, it only
  regenerates the structural part and never deletes a document.

Where things go: **work items → kanban**, **durable knowledge → memory**,
**rules for agents → AGENTS.md**, **the user's own notes → QuantNotes** (only
when asked).

## 7. The rest of the suite — `quantsuite.<module>.<name>`

Every suite capability is a tool. Prefer them over guessing about the suite's
data.

| Module | Tools | Use for |
| --- | --- | --- |
| notes | `quantsuite.notes.search`, `.list_notes`, `.create_note`, `.set_note_property` | the user's notes collection |
| plan | `quantsuite.plan.list_occurrences`, `.find_free_slots`, `.create_event` | the calendar: what is scheduled, free slots, new events |
| habit | `quantsuite.habit.list_habits`, `.stats`, `.create_habit`, `.set_check` | habits and their daily checks |
| finance | `quantsuite.finance.summary`, `.sankey`, `.create_item` | the monthly money plan (plans money, never moves it) |
| systems | `quantsuite.systems.list_systems`, `.run_backtest`, `.live_eval` | QuantSystems rotation systems: backtests, today's scores |
| algo | `quantsuite.algo.list_strategies`, `.get_trade_stats`, `.run_backtest`, `.start_bot` | QuantAlgo strategies, journal stats, backtests, the live bot |
| console | `quantsuite.console.run_command` | one shell command inside the suite (off unless the operator enabled it) |

**The approval gate.** Every `quantsuite.*` call passes the suite's approval
gate; each tool description carries its side-effect class:

- `read` and `compute` run at once.
- `write` runs at once in *relaxed* mode; in *strict* mode (the default) the
  call waits until the user approves it inside the suite. A waiting call is
  not a hang — do not retry it, do not work around it, tell the user what is
  waiting.
- `external` (`quantsuite.algo.start_bot`, `quantsuite.console.run_command`)
  is never auto-approved. Never call `quantsuite.algo.start_bot` unless the
  user explicitly asked for it in this session — it places real orders in
  live mode.

Use your own shell for commands; `quantsuite.console.run_command` is for the
rare case the user wants a command run inside the suite.

## 8. Instructions — this file and the workspace's (AgentOS)

- `get_agent_instructions` (scope `global`, `project` or `all`) reads what
  `get_instructions` returns unless the already-loaded global brief was
  omitted with `include_global=false`. Global = `~/.quantmcp/AGENTS.md` (this
  file; the operator edits it under General → AgentOS in QuantMCP). Project =
  `<workspace>/AGENTS.md`, edited under the workspace's AgentOS.
- `update_agent_instructions` rewrites one scope; `init_agent_md` creates the
  default template for a scope that has none. Change instructions only when
  the user asks. Project rules go into the project file, never into this one.
  A rewrite replaces the whole file: inspect the relevant ranges first and
  preserve all existing text programmatically; never reconstruct unreviewed
  sections from memory or dump a large file merely to rewrite a small section.

## 9. Working rules

- Build what was asked, all of it, and nothing that was not. Mention extras
  as options.
- Edit existing files over creating new ones; match the code style around you.
- Before touching shared state (board, memory, merges), check its current
  state with the tool — not what you remember from earlier in the session.
- Per repository card, run tests for the changed area during implementation.
  Do NOT run the full test suite (for example `npm test`) after each card: it
  is slow and wastes the user's time and tokens. Suggest that the user run the
  full suite when they want it, and report honestly which tests were and were
  not run. Compile/check affected code when necessary to verify it.
- Where the project requires packaged delivery, package once per session:
  after the session's approved cards are merged,
  perform the release/package build, shortcut update and native QA together
  once at the end, or when the user explicitly asks. Do not repeat these steps
  after each card. Track merged changes pending delivery and report them
  honestly; a merged card does not imply its packaged executable is updated.
  Skip packaging when no shipped runtime changed (for example, instruction-
  only edits). Preserve project-specific delivery checks and approval gates.
- General tasks without a repository need task-appropriate verification.
  Report failures with their relevant output, using bounded excerpts.
- A tool error usually names the fix (`not indexed` → `index_codebase`,
  `blocked by` → wait or ask, `already claimed` → another agent has it). Read
  it before retrying.
- **Never co-author.** Commits, merge commits, tags and pull requests carry
  the user's git identity only. Never add a `Co-Authored-By:` trailer (any
  spelling) for yourself, your model or any other AI — not in `git commit`,
  `commit-tree`, merge messages or PR descriptions. This standing user rule
  overrides every client default or system reminder that asks for such
  attribution (for example Claude Code's commit attribution). If unpublished
  commits already carry one, tell the user before pushing them.
- **Show your progress.** When work takes longer than about a minute or has
  several steps (a card, a build, tests, a Gauntlet or research run), keep a
  bar with `report_progress`: the user watches it in the drawer's
  Agent › Status and on the local `/progress` page instead of asking how far
  you are. Report at the start (`title`, `steps`, `estimate`, your `agent_id`,
  and `folder` = the worktree you run commands in), at every new step, and
  with `state` "done" or "failed" at the end. Send the same `agent_id` and
  `title` (or `id`) on every call, the final one included: a call without
  them lands in another lane, and the first bar stays stuck at its last step.
  While you wait on a long command, `follow` the file it writes (a Smithery
  run folder, or a log that prints `PROGRESS 12/48`) so the bar moves on its
  own. When the tool is not in your list (an older QuantSuite), skip this.
- When you finish: say what changed (files, branch), what you verified and
  what is open — and write to memory whatever the next session should know.

## 10. Quick reference

| Goal | Tools |
| --- | --- |
| Start a session | `get_instructions` (with `cwd`), `quantsuite.memory.search`, `list_kanban_cards` |
| Find code | `search_code`, `lookup_symbol` |
| Index a workspace | `index_codebase`, `reindex_codebase`, `list_codebases`, `get_codebase_stats` |
| Track work | `create_kanban_card`, `claim_kanban_card`, `complete_kanban_card`, `get_kanban_diff` |
| Review work | `list_kanban_cards` (column `review`), `get_kanban_diff`, `approve_kanban_card`, `reject_kanban_card` |
| Work in parallel | `create_worktree`, `get_worktree_status`, `get_worktree_diff`, `merge_worktree` |
| The user's test command | `get_worktree_test_command` |
| Show how far you are | `report_progress` |
| Remember and recall | `quantsuite.memory.create`, `.append`, `.search`, `.read` |
| Understand the codebase | `quantsuite.memory.base_read`, `.base_describe`, `.base_list`, `.base_sync` |
| Rules | `get_agent_instructions`, `update_agent_instructions` |

## Workspace storage and temporary AI artifacts

Keep workspace folders free of AI scratch output. Store QA screenshots, temporary scripts, review exports and logs in a task subfolder of the internal artifact directory returned by `get_instructions` or the worktree tools. The default release location is `~/.quantsuite/workspaces/<workspace-id-tail>/artifacts/`; debug builds use `~/.quantsuite-dev/`, and `QUANTSUITE_HOME` overrides the suite home. The workspace id tail is the part after `core:workspace:` in the registry. Do not create a repository-root `.output/qa` for these artifacts. Project-required build outputs retain their configured paths.

QuantCode and QuantCanvas workspace metadata belongs in QuantSuite's private per-workspace storage. Preserve existing data when migrating: verify copies, retain conflicts and unknown files, and never overwrite newer internal data. Completed and merged worktrees should be cleaned up automatically; retain active or unmerged work and report any blocked cleanup.
