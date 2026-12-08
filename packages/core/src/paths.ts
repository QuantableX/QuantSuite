/**
 * Paths below and moved along with a folder — what an editor needs when the
 * explorer renames, moves or deletes something it has open. Case-insensitive
 * and separator-blind, like `samePath`. No imports: the node tests load it as is.
 */

/** Forward slashes, no trailing one. */
function slashed(path: string): string {
  return path.replace(/\\/g, '/').replace(/\/+$/, '')
}

/**
 * The part of `path` below the folder `root`: "" for `root` itself, "/a/b.ts"
 * inside it, null outside it ("C:/w/src.ts" is not inside "C:/w/src").
 */
export function pathBelow(path: string, root: string): string | null {
  const p = slashed(path)
  const r = slashed(root)
  if (p.toLowerCase() === r.toLowerCase()) return ''
  return p.toLowerCase().startsWith(r.toLowerCase() + '/') ? p.slice(r.length) : null
}

/** Where `path` is after `from` was renamed to `to`; null when that move did not touch it. */
export function movedPath(path: string, from: string, to: string): string | null {
  const rest = pathBelow(path, from)
  return rest === null ? null : rest ? slashed(to) + rest : to
}
