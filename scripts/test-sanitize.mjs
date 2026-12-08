// The Markdown sanitiser (packages/ui/src/sanitize.ts) in a real Chromium:
// script-capable markup never survives, the suite's own markup does.
// Run: node --test scripts/test-sanitize.mjs
// SANITIZE_BROWSER (or PROGRESS_BROWSER) may name a Chrome/Edge executable.
import assert from 'node:assert/strict'
import { test } from 'node:test'
import fs from 'node:fs/promises'
import { existsSync } from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { spawn } from 'node:child_process'
import { stripTypeScriptTypes } from 'node:module'
import { fileURLToPath } from 'node:url'

const root = fileURLToPath(new URL('../', import.meta.url))
const browser = [process.env.SANITIZE_BROWSER, process.env.PROGRESS_BROWSER,
  'C:/Program Files/Google/Chrome/Application/chrome.exe',
  'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  '/usr/bin/google-chrome', '/usr/bin/chromium',
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
].find(p => p && existsSync(p))
const artifactRoot = path.join(process.env.QUANTSUITE_HOME ?? path.join(os.homedir(), '.quantsuite'), 'artifacts', 'sanitize-tests')

/** Markup that must come out unable to run anything. */
const HOSTILE = {
  script: `<p>a</p><script>window.__pwned = 'script'</script>`,
  imgOnerror: `<img src="x" onerror="window.__pwned = 'img'">`,
  svgAnimateHref: `<svg><a><animate attributeName="href" values="javascript:window.__pwned='animate'"/><text y="20">click</text></a></svg>`,
  svgSet: `<svg><set attributeName="onmouseover" to="window.__pwned='set'"/><rect width="9" height="9"/></svg>`,
  svgScript: `<svg><script>window.__pwned = 'svg-script'</script></svg>`,
  tabbedScheme: `<a href="java&#x09;script:window.__pwned='tab'">x</a>`,
  spacedScheme: `<a href=" javascript:window.__pwned='space'">x</a>`,
  dataHtml: `<a href="data:text/html,<script>parent.__pwned='data'</script>">x</a>`,
  iframe: `<iframe src="javascript:parent.__pwned='iframe'"></iframe>`,
  objectEmbed: `<object data="x.swf"></object><embed src="x.swf">`,
  mathMxss: `<math><mtext><table><mglyph><style><img src=x onerror="window.__pwned='mxss'">`,
  details: `<details open ontoggle="window.__pwned='toggle'"><summary>s</summary></details>`,
  form: `<form action="https://example.invalid/"><button formaction="javascript:window.__pwned='form'">go</button></form>`,
  style: `<style>body { display: none }</style><p>visible</p>`,
  headTags: `<base href="https://example.invalid/"><meta http-equiv="refresh" content="0;url=javascript:alert(1)"><link rel="stylesheet" href="https://example.invalid/x.css">`,
}

const FORBIDDEN = /<script|<iframe|<object|<embed|<style|<form|<base|<meta|<link|<animate|<set[\s/>]|javascript:|data:text\/html|\son[a-z]+\s*=/i

const PAGE = `<!doctype html>
<meta charset="utf-8">
<script type="importmap">{ "imports": { "dompurify": "/purify.es.mjs" } }</script>
<div id="mount"></div>
<script type="module">
  const failures = []
  const passed = []
  const report = () => fetch('/result', { method: 'POST', body: JSON.stringify({ failures, passed }) })
  try {
    const { sanitizeHtml } = await import('/sanitize.js')
    const hostile = ${JSON.stringify(HOSTILE).replace(/</g, '\\u003c')}
    const forbidden = ${FORBIDDEN}
    const mount = document.getElementById('mount')
    for (const [name, dirty] of Object.entries(hostile)) {
      const clean = sanitizeHtml(dirty)
      if (forbidden.test(clean)) failures.push(name + ': ' + clean)
      else passed.push(name)
      mount.insertAdjacentHTML('beforeend', clean)
    }
    // The suite's own Markdown output: KaTeX spans, QuantPilot's code blocks,
    // file references and diagram buttons, wikilinks, task lists, tables.
    const own = sanitizeHtml([
      '<span class="katex"><span class="mord" style="margin-right:0.1em" aria-hidden="true">x</span></span>',
      '<div class="qp-md-code" data-lang="ts"><div class="qp-md-code-head"><span class="qp-md-code-lang">ts</span>',
      '<button type="button" class="qp-md-copy" data-copy>Copy</button></div><pre><code data-lang="ts">let a = 1</code></pre></div>',
      '<code class="qp-md-file" tabindex="0" data-file="src/a.ts" data-line="3" title="Open in the Files tab">a.ts</code>',
      '<button type="button" class="qp-md-mm-act" data-mm-act="toggle" data-mm="abc" aria-pressed="false">Source</button>',
      '<div class="qp-md-mm-view" role="img" aria-label="Mermaid diagram"></div>',
      '<a href="#qm:Some%20Target">Some Target</a> <a href="#qm-new:Missing">Missing</a>',
      '<a href="https://example.com/page" title="t" data-link>link</a> <a href="mailto:a@example.com">mail</a>',
      '<ul><li><input checked="" disabled="" type="checkbox"> done</li></ul>',
      '<table><thead><tr><th align="left">h</th></tr></thead><tbody><tr><td>c</td></tr></tbody></table>',
      '<img src="https://example.com/a.png" alt="pic"> <img src="data:image/png;base64,iVBORw0KGgo=" alt="inline">',
      '<blockquote class="qp-md-alert is-note"><p class="qp-md-alert-title">Note</p></blockquote>',
      '<h2 id="section">Section</h2><del>old</del><sup>1</sup><kbd>K</kbd>',
    ].join(''))
    const box = document.createElement('div')
    box.innerHTML = own
    const keep = {
      'katex style': () => box.querySelector('.katex .mord')?.getAttribute('style')?.includes('margin-right'),
      'aria-hidden': () => box.querySelector('.mord')?.getAttribute('aria-hidden') === 'true',
      'copy button': () => box.querySelector('button.qp-md-copy')?.getAttribute('type') === 'button' && box.querySelector('button.qp-md-copy').hasAttribute('data-copy'),
      'code data-lang': () => box.querySelector('pre code')?.dataset.lang === 'ts',
      'file reference': () => { const c = box.querySelector('code.qp-md-file'); return c?.dataset.file === 'src/a.ts' && c.dataset.line === '3' && c.getAttribute('tabindex') === '0' && !!c.title },
      'diagram button': () => box.querySelector('[data-mm-act="toggle"]')?.getAttribute('aria-pressed') === 'false',
      'role and label': () => box.querySelector('[role="img"]')?.getAttribute('aria-label') === 'Mermaid diagram',
      'wikilinks': () => [...box.querySelectorAll('a[href^="#qm"]')].length === 2,
      'https link': () => box.querySelector('a[href="https://example.com/page"]')?.hasAttribute('data-link'),
      'mailto link': () => !!box.querySelector('a[href^="mailto:"]'),
      'task list': () => { const i = box.querySelector('input[type="checkbox"]'); return !!i && i.checked && i.disabled },
      'table': () => box.querySelector('th')?.getAttribute('align') === 'left' && !!box.querySelector('td'),
      'images': () => box.querySelectorAll('img').length === 2,
      'alert': () => !!box.querySelector('blockquote.qp-md-alert .qp-md-alert-title'),
      'inline tags': () => !!box.querySelector('h2#section') && !!box.querySelector('del') && !!box.querySelector('kbd'),
    }
    for (const [name, check] of Object.entries(keep)) {
      if (check()) passed.push('kept: ' + name)
      else failures.push('lost: ' + name + ' in ' + own)
    }
    // Give loaders (onerror, animations) a moment to fire, then look.
    await new Promise(r => setTimeout(r, 400))
    for (const el of mount.querySelectorAll('a, details, svg *')) el.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }))
    if (window.__pwned) failures.push('ran: ' + window.__pwned)
    else passed.push('nothing ran')
  } catch (e) {
    failures.push('page: ' + (e && e.stack || e))
  }
  await report()
</script>`

test('the sanitiser keeps the suite\'s markup and nothing that runs', { skip: !browser && 'Set SANITIZE_BROWSER to an installed Chromium browser', timeout: 40_000 }, async () => {
  await fs.mkdir(artifactRoot, { recursive: true })
  const artifacts = await fs.mkdtemp(path.join(artifactRoot, 'run-'))
  const sanitize = stripTypeScriptTypes(await fs.readFile(path.join(root, 'packages/ui/src/sanitize.ts'), 'utf8'))
  let report
  const reported = new Promise(resolve => { report = resolve })
  const server = http.createServer(async (req, res) => {
    if (req.url === '/result' && req.method === 'POST') {
      let body = ''
      for await (const chunk of req) body += chunk
      report(JSON.parse(body)); res.end('ok'); return
    }
    const routes = {
      '/': [PAGE, 'text/html'],
      '/sanitize.js': [sanitize, 'text/javascript'],
      '/purify.es.mjs': [await fs.readFile(path.join(root, 'node_modules/dompurify/dist/purify.es.mjs'), 'utf8'), 'text/javascript'],
    }
    const route = routes[req.url]
    if (!route) { res.writeHead(404).end(); return }
    res.setHeader('Content-Type', `${route[1]}; charset=utf-8`)
    res.end(route[0])
  })
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve))
  const profile = path.join(artifacts, 'profile')
  const child = spawn(browser, ['--headless=new', '--disable-gpu', '--no-first-run', '--no-default-browser-check',
    '--remote-debugging-port=0', `--user-data-dir=${profile}`, `http://127.0.0.1:${server.address().port}/`], { windowsHide: true, stdio: 'ignore' })
  const startupError = new Promise((_, reject) => child.once('error', reject))
  let timeout
  try {
    const result = await Promise.race([reported, startupError, new Promise((_, reject) => { timeout = setTimeout(() => reject(new Error('Browser test timed out')), 30_000) })])
    await fs.writeFile(path.join(artifacts, 'result.json'), JSON.stringify(result, null, 2))
    assert.deepEqual(result.failures, [])
    assert.ok(result.passed.length >= Object.keys(HOSTILE).length + 16, result.passed.join('\n'))
  } finally {
    clearTimeout(timeout)
    // Close only this test's browser through its private debugging endpoint.
    try {
      const [port] = (await fs.readFile(path.join(profile, 'DevToolsActivePort'), 'utf8')).split('\n')
      const { webSocketDebuggerUrl } = await fetch(`http://127.0.0.1:${port}/json/version`).then(r => r.json())
      const ws = new WebSocket(webSocketDebuggerUrl)
      await new Promise((resolve, reject) => { ws.onopen = resolve; ws.onerror = reject })
      ws.send(JSON.stringify({ id: 1, method: 'Browser.close' }))
      await new Promise(resolve => { ws.onclose = resolve; setTimeout(resolve, 1500) })
      ws.close()
    } catch { child.kill() }
    server.closeAllConnections()
    await new Promise(resolve => server.close(resolve))
  }
})
