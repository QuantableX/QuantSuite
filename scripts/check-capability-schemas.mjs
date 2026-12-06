#!/usr/bin/env node
/**
 * Checks that every agent-callable capability (`quantsuite.<module>.<name>`)
 * declares exactly the arguments its Tauri command takes.
 *
 * Why: local models behind LM Studio (Qwen4 on 2026-12-07) send only the
 * arguments a tool's schema declares. A capability without `inputSchema`
 * reaches them as `properties: {}`, and every call arrives as `{}`, even when
 * the model "knows" the argument from the description. Claude and GPT models
 * pass undeclared arguments anyway, so the gap went unnoticed for months.
 *
 * For each capability in modules/registry.generated.json this finds
 * `#[tauri::command] fn <name>(…)` in the plugin's crate and compares:
 *   - argument names (Tauri's camelCase, or `rename_all = "snake_case"`),
 *   - required vs optional (`Option<…>` is optional),
 *   - the JSON type of each argument,
 *   - for a struct argument whose schema lists properties: its serde fields.
 * Arguments the MCP bridge supplies itself (`workspace`, `scope`, `pilotToken`)
 * need no declaration. Deliberate gaps are listed in DELIBERATE with a reason.
 *
 * Run via `npm run check:schemas` (part of `npm run check`).
 */

import { readFileSync, readdirSync, statSync, existsSync } from 'node:fs'
import { join, dirname, relative } from 'node:path'
import { fileURLToPath } from 'node:url'

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..')

/** Arguments the MCP bridge fills in (crates/…/agent_place.rs, mcp_server.rs with_pilot_token). */
const INJECTED = new Set(['workspace', 'scope', 'pilotToken'])

/**
 * Gaps on purpose. `omit`: arguments/fields the schema leaves out;
 * `requiredOptional`: optional in Rust but required in the schema.
 */
const DELIBERATE = {
  'quantsuite.algo.start_bot': {
    omit: ['strategy_id', 'exchange_id', 'pair', 'config', 'trading_mode'],
    requiredOptional: ['bot_id'],
    reason: 'Agents start an existing bot by id only: this tool places real orders.',
  },
  'quantsuite.pilot.run_project': {
    requiredOptional: ['actionId'],
    reason: 'The command shares its code with project_status; start and stop always need an action.',
  },
  'quantsuite.algo.forge_run': {
    omit: ['request.research_id', 'request.perm', 'request.boot', 'request.garch'],
    reason: 'Research jobs go through research_run; Monte Carlo counts stay the protocol\'s.',
  },
  'quantsuite.algo.get_trade_stats': {
    omit: ['filters.limit', 'filters.offset'],
    reason: 'The command resets both: the stats always cover every matching trade.',
  },
  'quantsuite.memory.set_quality': {
    omit: ['quality.reviewed', 'quality.reviewedContentHash'],
    reason: 'Reviews are the user\'s; agent writes stay pending review.',
  },
}

const FRAMEWORK = /\b(State|AppHandle|Window|WebviewWindow|Webview|Request|InvokeRequest|Channel)\b/

const errors = []
const fail = (tool, message) => errors.push(`${tool}: ${message}`)

function rustFiles(dir) {
  const out = []
  if (!existsSync(dir)) return out
  for (const name of readdirSync(dir)) {
    const path = join(dir, name)
    if (statSync(path).isDirectory()) {
      if (name !== 'target' && !name.startsWith('.')) out.push(...rustFiles(path))
    } else if (name.endsWith('.rs')) out.push(path)
  }
  return out
}

const sourceCache = new Map()
function sources(dir) {
  if (!sourceCache.has(dir)) {
    sourceCache.set(dir, rustFiles(dir).map((file) => ({ file, text: readFileSync(file, 'utf8').replace(/\r\n/g, '\n') })))
  }
  return sourceCache.get(dir)
}

/** Split on commas outside <>, (), [], {}. */
function splitTop(text) {
  const parts = []
  let depth = 0
  let current = ''
  for (const ch of text) {
    if ('<([{'.includes(ch)) depth++
    if ('>)]}'.includes(ch)) depth--
    if (ch === ',' && depth === 0) {
      parts.push(current)
      current = ''
    } else current += ch
  }
  if (current.trim()) parts.push(current)
  return parts.map((p) => p.trim()).filter(Boolean)
}

const stripComments = (text) => text.split('\n').map((line) => line.replace(/\/\/.*$/, '')).join('\n')
const camel = (name) => name.replace(/_([a-z0-9])/g, (_, c) => c.toUpperCase())
const bare = (name) => name.replace(/^mut\s+/, '').replace(/^r#/, '').trim()

function closing(text, open, from) {
  const close = { '(': ')', '{': '}' }[open]
  let depth = 1
  let i = from
  while (depth && i < text.length) {
    if (text[i] === open) depth++
    else if (text[i] === close) depth--
    i++
  }
  return i - 1
}

/** The attribute lines directly above line `lineStart` (comments and blanks skipped). */
function attributesAbove(text, lineStart) {
  const lines = text.slice(0, lineStart).split('\n')
  lines.pop()
  const attrs = []
  for (let i = lines.length - 1; i >= 0; i--) {
    const line = lines[i].trim()
    if (line.startsWith('#[')) attrs.push(line)
    else if (line === '' || line.startsWith('//')) continue
    else break
  }
  return attrs.join(' ')
}

function findCommand(dir, fn) {
  const pattern = new RegExp(`(?:^|\\n)[^\\n]*\\bfn\\s+${fn}\\s*(?:<[^>{]*>)?\\s*\\(`, 'g')
  for (const { file, text } of sources(dir)) {
    for (const m of text.matchAll(pattern)) {
      const lineStart = m.index + (text[m.index] === '\n' ? 1 : 0)
      const attrs = attributesAbove(text, lineStart)
      if (!attrs.includes('tauri::command')) continue
      const open = m.index + m[0].length
      const end = closing(text, '(', open)
      const snake = /rename_all\s*=\s*"snake_case"/.test(attrs)
      const params = []
      for (let part of splitTop(stripComments(text.slice(open, end)))) {
        part = part.replace(/#\[[^\]]*\]\s*/g, '')
        const colon = part.indexOf(':')
        if (colon < 0) continue
        const name = bare(part.slice(0, colon))
        const type = part.slice(colon + 1).trim()
        if (FRAMEWORK.test(type) || name === 'self') continue
        params.push({ name: snake ? name : camel(name), type, optional: /^Option\s*</.test(type) })
      }
      return { file: relative(ROOT, file), params }
    }
  }
  return null
}

function structFields(dirs, type) {
  const base = type.replace(/^Option\s*<(.*)>$/, '$1').trim().split('::').pop()
  if (!/^[A-Z]\w*$/.test(base)) return null
  const pattern = new RegExp(`(?:^|\\n)[^\\n]*\\bstruct\\s+${base}\\s*\\{`)
  for (const dir of dirs) {
    for (const { text } of sources(dir)) {
      const m = pattern.exec(text)
      if (!m) continue
      const lineStart = m.index + (text[m.index] === '\n' ? 1 : 0)
      const container = attributesAbove(text, lineStart)
      const rename = /rename_all\s*=\s*"([^"]+)"/.exec(container)?.[1]
      const containerDefault = /serde\([^)]*\bdefault\b/.test(container)
      const open = m.index + m[0].length
      const body = stripComments(text.slice(open, closing(text, '{', open)))
      const fields = []
      for (const part of splitTop(body)) {
        const attrs = [...part.matchAll(/#\[([^\]]*)\]/g)].map((a) => a[1]).join(' ')
        const decl = part.replace(/#\[[^\]]*\]\s*/g, '').trim()
        const fm = /^(?:pub(?:\([^)]*\))?\s+)?(\w+)\s*:\s*([\s\S]+)$/.exec(decl)
        if (!fm) continue
        if (/\bflatten\b/.test(attrs)) return null // cannot check flattened structs field by field
        if (/\bskip(_deserializing)?\b/.test(attrs) && !/skip_serializing/.test(attrs)) continue
        const name = bare(fm[1])
        const key = /rename\s*=\s*"([^"]+)"/.exec(attrs)?.[1] ?? (rename === 'camelCase' ? camel(name) : name)
        fields.push({ name: key, type: fm[2].trim(), optional: /^Option\s*</.test(fm[2].trim()) || /\bdefault\b/.test(attrs) || containerDefault })
      }
      return fields
    }
  }
  return null
}

function jsonType(rustType) {
  const t = rustType.replace(/^Option\s*<(.*)>$/, '$1').trim()
  if (/^(String|&str|&'\w+ str|PathBuf|Cow<.*str>)$/.test(t)) return ['string']
  if (t === 'bool') return ['boolean']
  if (/^[ui](8|16|32|64|128|size)$/.test(t)) return ['integer']
  if (/^f(32|64)$/.test(t)) return ['number', 'integer']
  if (/^(Vec<|&\[)/.test(t)) return ['array']
  if (/^(HashMap|BTreeMap|serde_json::Map|Map)</.test(t)) return ['object']
  if (/^[A-Z]\w*$/.test(t) && t !== 'Value') return ['object', 'string'] // struct or enum
  return null
}

function compare(tool, path, accepted, schema, deliberate, structDirs) {
  const props = schema?.properties ?? {}
  const required = new Set(schema?.required ?? [])
  const names = new Set(accepted.map((a) => a.name))
  const omit = new Set(deliberate?.omit ?? [])
  const requiredOptional = new Set(deliberate?.requiredOptional ?? [])
  for (const arg of accepted) {
    const key = path ? `${path}.${arg.name}` : arg.name
    if (!path && INJECTED.has(arg.name)) continue
    if (!(arg.name in props)) {
      if (!omit.has(key)) fail(tool, `${arg.optional ? 'optional' : 'REQUIRED'} argument \`${key}\` (${arg.type}) is not declared in inputSchema`)
      continue
    }
    if (!arg.optional && !required.has(arg.name)) fail(tool, `\`${key}\` is required by the command but not listed in "required"`)
    if (arg.optional && required.has(arg.name) && !requiredOptional.has(key)) fail(tool, `\`${key}\` is optional in the command but listed in "required"`)
    const declared = props[arg.name]
    const want = jsonType(arg.type)
    const got = [].concat(declared?.type ?? [])
    if (want && got.length && !got.some((g) => want.includes(g))) fail(tool, `\`${key}\` is declared as ${got.join('|')} but the command takes ${arg.type}`)
    if (declared && declared.properties && Object.keys(declared.properties).length) {
      const fields = structFields(structDirs, arg.type)
      if (fields) compare(tool, key, fields, declared, deliberate, structDirs)
    }
  }
  for (const key of Object.keys(props)) {
    if (!names.has(key) && !(!path && INJECTED.has(key))) fail(tool, `declares \`${path ? `${path}.` : ''}${key}\`, which the command does not take`)
  }
}

const registry = JSON.parse(readFileSync(join(ROOT, 'modules/registry.generated.json'), 'utf8'))
const pluginDirs = { qs: join(ROOT, 'crates/qs-core/src') }
for (const id of readdirSync(join(ROOT, 'modules'))) {
  const manifest = join(ROOT, 'modules', id, 'module.json')
  if (!existsSync(manifest)) continue
  const plugin = JSON.parse(readFileSync(manifest, 'utf8')).plugin
  if (plugin) pluginDirs[plugin] = join(ROOT, 'modules', id, 'crate', 'src')
}

let checked = 0
for (const cap of registry.capabilities ?? []) {
  const [plugin, fn] = cap.command.replace(/^plugin:/, '').split('|')
  const dir = pluginDirs[plugin]
  const command = dir && findCommand(dir, fn)
  if (!command) {
    fail(cap.tool, `command fn \`${fn}\` not found in plugin "${plugin}"`)
    continue
  }
  checked++
  compare(cap.tool, '', command.params, cap.inputSchema ?? { type: 'object', properties: {} }, DELIBERATE[cap.tool], [dir, join(ROOT, 'crates')])
}

if (errors.length) {
  console.error(`  FAIL  capability schemas: ${errors.length} problem(s)\n`)
  for (const e of errors) console.error(`        ${e}`)
  console.error('\n  Every argument an agent must send has to be in the capability\'s inputSchema (module.json):')
  console.error('  local models (LM Studio) send only declared arguments. Deliberate gaps go into DELIBERATE')
  console.error('  in scripts/check-capability-schemas.mjs, with a reason.')
  process.exit(1)
}
console.log(`  ok    ${checked} capability schemas match their commands`)
