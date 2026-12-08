// QuantConsole: an attached or pasted path is quoted for the session's shell.
// Run: node --test scripts/test-console-quote.mjs
import assert from 'node:assert/strict'
import { test } from 'node:test'

const { quotePathForShell } = await import('../modules/console/app/utils/shell-quote.ts')

test('PowerShell gets single quotes, so $(...) and backticks stay text', () => {
  const path = "C:\\Users\\me\\a$(calc)`b's.txt"
  for (const shell of ['powershell.exe', 'C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe', 'pwsh', 'C:/Program Files/PowerShell/7/pwsh.exe']) {
    assert.equal(quotePathForShell(path, shell), "'C:\\Users\\me\\a$(calc)`b''s.txt'", shell)
  }
})

test('POSIX shells get single quotes with the quote escaped', () => {
  assert.equal(quotePathForShell("/home/me/it's $HOME.txt", '/bin/bash'), "'/home/me/it'\\''s $HOME.txt'")
  assert.equal(quotePathForShell('C:\\x\\$y.txt', 'C:\\Program Files\\Git\\bin\\bash.exe'), "'C:\\x\\$y.txt'")
})

test('cmd keeps double quotes, the only quotes it knows', () => {
  assert.equal(quotePathForShell('C:\\My Files\\a.txt', 'cmd.exe'), '"C:\\My Files\\a.txt"')
})

test('an unknown shell is quoted safely for the platform the path comes from', () => {
  assert.equal(quotePathForShell("C:\\a$(b)'.txt", null), "'C:\\a$(b)''.txt'")
  assert.equal(quotePathForShell("/tmp/a'b", ''), "'/tmp/a'\\''b'")
})
