/**
 * Whether two RRULE texts mean the same rule. The recurrence field rewrites a
 * stored rule (its own part order, UNTIL as a bare date, INTERVAL=1 dropped)
 * without changing what it means — and that alone must not count as an edit:
 * a new rule drops the series' exceptions, and a split series would restart
 * its COUNT.
 */
export function sameRecurrenceRule(a: string | null | undefined, b: string | null | undefined): boolean {
  return ruleKey(a) === ruleKey(b)
}

function ruleKey(raw: string | null | undefined): string {
  if (!raw) return ''
  return raw
    .replace(/^RRULE:/i, '')
    .split(';')
    .map((part) => part.trim().toUpperCase())
    .filter((part) => part && part !== 'INTERVAL=1')
    .map((part) => (part.startsWith('UNTIL=') ? part.slice(0, 14) : part))
    .sort()
    .join(';')
}
