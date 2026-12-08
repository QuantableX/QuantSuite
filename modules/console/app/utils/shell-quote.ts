/**
 * A file path quoted for the shell line it is written onto.
 *
 * Double quotes are not safe everywhere: PowerShell (and POSIX shells) expand
 * `$(...)`, `$name` and backticks inside them, so a file named
 * `a$(calc).txt` would run `calc` the moment the user presses Enter.
 *
 *  - PowerShell: single quotes are literal; a `'` inside is doubled.
 *  - POSIX shells (bash, zsh, sh, fish, Git Bash): single quotes are literal; a
 *    `'` inside ends the quote, is escaped, and opens a new one.
 *  - cmd: only knows double quotes (and a Windows path holds no `"`).
 *
 * `shell` is the session's shell executable (name or path). Unknown shells get
 * PowerShell's rules for a Windows path — the console's default there — and
 * POSIX rules otherwise.
 */
export function quotePathForShell(path: string, shell: string | null | undefined): string {
  const name = (shell ?? '').split(/[\\/]/).pop()?.toLowerCase().replace(/\.exe$/, '') ?? ''
  if (name === 'cmd') return `"${path}"`
  if (name === 'powershell' || name === 'pwsh') return `'${path.replace(/'/g, "''")}'`
  if (name) return `'${path.replace(/'/g, `'\\''`)}'`
  return /^[a-z]:[\\/]|\\/i.test(path) ? `'${path.replace(/'/g, "''")}'` : `'${path.replace(/'/g, `'\\''`)}'`
}
