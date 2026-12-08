/**
 * Local-date helpers. Every date the calendar reasons about is a *local* date;
 * UTC only appears at the IPC boundary.
 *
 * The one rule to keep: **never `new Date("2026-09-01")`.** A bare date string
 * parses as UTC midnight, which is the previous day for everyone west of
 * Greenwich — the single most common calendar bug there is. Use `fromKey`.
 */

/** `YYYY-MM-DD` for a local date. */
export function toKey(date: Date): string {
  const m = `${date.getMonth() + 1}`.padStart(2, '0')
  const d = `${date.getDate()}`.padStart(2, '0')
  return `${date.getFullYear()}-${m}-${d}`
}

/** A local Date at midnight from `YYYY-MM-DD`, built from the parts. */
export function fromKey(key: string): Date {
  const [y, m, d] = key.slice(0, 10).split('-').map(Number)
  return new Date(y ?? 1970, (m ?? 1) - 1, d ?? 1)
}

export function startOfDay(date: Date): Date {
  return new Date(date.getFullYear(), date.getMonth(), date.getDate())
}

export function addDays(date: Date, days: number): Date {
  const out = new Date(date)
  out.setDate(out.getDate() + days)
  return out
}

export function addMonths(date: Date, months: number): Date {
  const out = new Date(date.getFullYear(), date.getMonth() + months, 1)
  // Keep the day where it exists, clamp where it does not — this is for
  // *navigation* ("next month"), not for recurrence, where skipping is right.
  const lastDay = new Date(out.getFullYear(), out.getMonth() + 1, 0).getDate()
  out.setDate(Math.min(date.getDate(), lastDay))
  return out
}

/** `weekStartsOn`: 0 = Sunday, 1 = Monday. */
export function startOfWeek(date: Date, weekStartsOn = 1): Date {
  const day = date.getDay()
  const diff = (day - weekStartsOn + 7) % 7
  return addDays(startOfDay(date), -diff)
}

/**
 * ISO 8601 week number (the German "KW"): weeks start on Monday and week 1
 * holds the year's first Thursday, so Dec 29 2025 is week 1 of 2026.
 */
export function isoWeek(date: Date): number {
  // The Thursday of this ISO week decides its year.
  const thursday = new Date(date.getFullYear(), date.getMonth(), date.getDate() + 3 - ((date.getDay() + 6) % 7))
  const firstThursday = new Date(thursday.getFullYear(), 0, 4)
  firstThursday.setDate(firstThursday.getDate() + 3 - ((firstThursday.getDay() + 6) % 7))
  return 1 + Math.round((thursday.getTime() - firstThursday.getTime()) / (7 * 86400000))
}

export function isSameDay(a: Date, b: Date): boolean {
  return (
    a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate()
  )
}

export function isToday(date: Date): boolean {
  return isSameDay(date, new Date())
}

export function minutesSinceMidnight(date: Date): number {
  return date.getHours() * 60 + date.getMinutes()
}

/** Round to the nearest slot — what a drag on the grid snaps to. */
export function snapMinutes(minutes: number, slot: number): number {
  return Math.round(minutes / slot) * slot
}

export function formatTime(date: Date, format: '24h' | '12h' = '24h'): string {
  return date.toLocaleTimeString('en-US', {
    hour: format === '24h' ? '2-digit' : 'numeric',
    minute: '2-digit',
    hour12: format === '12h',
  })
}

export function formatHour(hour: number, format: '24h' | '12h' = '24h'): string {
  if (format === '12h') {
    const suffix = hour < 12 ? 'AM' : 'PM'
    const h = hour % 12 === 0 ? 12 : hour % 12
    return `${h} ${suffix}`
  }
  return `${`${hour}`.padStart(2, '0')}:00`
}

export function formatDay(date: Date, opts: Intl.DateTimeFormatOptions = {}): string {
  return date.toLocaleDateString('en-US', opts)
}

/** A local Date at `minutes` past midnight on `day`. */
export function atMinutes(day: Date, minutes: number): Date {
  const out = startOfDay(day)
  out.setMinutes(minutes)
  return out
}

/**
 * The start of an occurrence as a local Date.
 *
 * Timed occurrences carry a full ISO string with an offset, which `new Date`
 * parses correctly. All-day ones carry a bare date and must go through
 * `fromKey` — that split is the whole reason this helper exists.
 */
export function occurrenceStart(occ: { startsAt: string | null; startsOn: string | null }): Date {
  if (occ.startsAt) return new Date(occ.startsAt)
  if (occ.startsOn) return fromKey(occ.startsOn)
  return new Date()
}

export function occurrenceEnd(occ: {
  startsAt: string | null
  endsAt: string | null
  startsOn: string | null
  endsOn: string | null
}): Date {
  if (occ.endsAt) return new Date(occ.endsAt)
  if (occ.endsOn) return fromKey(occ.endsOn)
  return occurrenceStart(occ)
}

/** The four timestamp columns every occurrence carries. */
export interface OccurrenceTimes {
  startsAt: string | null
  endsAt: string | null
  startsOn: string | null
  endsOn: string | null
}

/**
 * How an occurrence sits inside ONE day.
 *
 * An event from 23:00 to 06:00 is one event but two blocks: the evening of one
 * day and the morning of the next. Every view that draws or labels a day needs
 * the same four facts about it, so they are worked out once, here.
 */
export function daySegment(
  occ: OccurrenceTimes,
  day: Date,
): { start: Date; end: Date; continuesBefore: boolean; continuesAfter: boolean } {
  const start = occurrenceStart(occ)
  const end = occurrenceEnd(occ)
  const dayStart = startOfDay(day)
  const dayEnd = addDays(dayStart, 1)
  return {
    start,
    end,
    continuesBefore: start < dayStart,
    // An end exactly at midnight closes this day rather than opening the next.
    continuesAfter: end > dayEnd,
  }
}

/**
 * Every local day key an occurrence touches — one for most events, more for
 * anything crossing midnight.
 *
 * The guard is not paranoia: a corrupt row with a decade-long span would
 * otherwise loop until the tab dies.
 */
export function spannedDayKeys(occ: OccurrenceTimes, limit = 400): string[] {
  if (!occ.startsAt) {
    // All day: every date from the first to the last, both included.
    if (!occ.startsOn) return []
    const last = (occ.endsOn ?? occ.startsOn).slice(0, 10)
    const keys: string[] = []
    let day = fromKey(occ.startsOn)
    for (let i = 0; i < limit; i++) {
      const key = toKey(day)
      keys.push(key)
      if (key >= last) break
      day = addDays(day, 1)
    }
    return keys
  }
  const end = occurrenceEnd(occ)
  const keys: string[] = []
  let day = startOfDay(occurrenceStart(occ))
  for (let i = 0; i < limit; i++) {
    keys.push(toKey(day))
    const next = addDays(day, 1)
    if (end <= next) break
    day = next
  }
  return keys
}

/**
 * `base` moved by the wall-clock distance from `from` to `to`: the same number
 * of calendar days and the same number of minutes on the clock, so 09:00 in
 * winter moved like 09:00 → 10:00 in summer lands on 10:00, not 09:00.
 */
export function shiftWallClock(base: Date, from: Date, to: Date): Date {
  const days = Math.round((startOfDay(to).getTime() - startOfDay(from).getTime()) / 86_400_000)
  const out = addDays(base, days)
  out.setMinutes(out.getMinutes() + minutesSinceMidnight(to) - minutesSinceMidnight(from))
  return out
}

/** The when-fields of an event patch. */
export interface WhenPatch {
  isAllDay?: boolean
  startsAt?: string | null
  endsAt?: string | null
  startsOn?: string | null
  endsOn?: string | null
}

/**
 * Turn a change made on ONE instance of a series into the change of the series
 * itself — the "All events" answer.
 *
 * The instance moved by some days and minutes; the series start moves by the
 * same, instead of jumping to the instance that was clicked (which dropped
 * every earlier instance). The length is the instance's new length. A start
 * that ends up where the series already starts is left out, so a change of
 * only the end keeps the series' exceptions. A patch without when-fields
 * passes through untouched.
 */
export function seriesWhenPatch<P extends WhenPatch>(
  series: OccurrenceTimes & { isAllDay: boolean },
  occ: OccurrenceTimes & { isAllDay: boolean },
  patch: P,
): P {
  const touched = (['isAllDay', 'startsAt', 'endsAt', 'startsOn', 'endsOn'] as const).some(
    (key) => patch[key] !== undefined,
  )
  if (!touched) return patch

  const allDay = patch.isAllDay ?? occ.isAllDay
  const now: OccurrenceTimes = allDay
    ? { startsAt: null, endsAt: null, startsOn: patch.startsOn ?? occ.startsOn, endsOn: patch.endsOn ?? occ.endsOn }
    : { startsAt: patch.startsAt ?? occ.startsAt, endsAt: patch.endsAt ?? occ.endsAt, startsOn: null, endsOn: null }
  const start = occurrenceStart(now)
  const moved = shiftWallClock(occurrenceStart(series), occurrenceStart(occ), start)
  const next: WhenPatch = { ...patch }

  if (allDay) {
    const first = startOfDay(moved)
    const span = Math.round((startOfDay(occurrenceEnd(now)).getTime() - start.getTime()) / 86_400_000)
    next.startsOn = toKey(first)
    next.endsOn = toKey(addDays(first, Math.max(0, span)))
    if (series.isAllDay && series.startsOn?.slice(0, 10) === next.startsOn) delete next.startsOn
  } else {
    const length = Math.max(0, occurrenceEnd(now).getTime() - start.getTime())
    next.startsAt = moved.toISOString()
    next.endsAt = new Date(moved.getTime() + length).toISOString()
    if (!series.isAllDay && series.startsAt && new Date(series.startsAt).getTime() === moved.getTime()) {
      delete next.startsAt
    }
  }
  return next as P
}

/** The browser's IANA zone, for stamping newly created events. */
export function localZone(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC'
  } catch {
    return 'UTC'
  }
}
