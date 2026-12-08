// QuantPlan date helpers: multi-day all-day events in every day they cover,
// and an "All events" edit that moves a series by the instance's change
// instead of restarting it on the clicked instance.
// Run: node --test scripts/test-plan-series.mjs
process.env.TZ = 'Europe/Berlin'

const assert = (await import('node:assert/strict')).default
const { test } = await import('node:test')
const { seriesWhenPatch, shiftWallClock, spannedDayKeys } = await import('../modules/plan/app/utils/datetime.ts')

const allDay = (startsOn, endsOn) => ({ isAllDay: true, startsAt: null, endsAt: null, startsOn, endsOn })
const timed = (startsAt, endsAt) => ({ isAllDay: false, startsAt, endsAt, startsOn: null, endsOn: null })

test('an all-day event lands in every day it covers', () => {
  assert.deepEqual(spannedDayKeys(allDay('2026-06-05', '2026-06-08')), ['2026-06-05', '2026-06-06', '2026-06-07', '2026-06-08'])
  assert.deepEqual(spannedDayKeys(allDay('2026-06-05', null)), ['2026-06-05'])
  assert.deepEqual(spannedDayKeys(allDay('2026-10-24', '2026-10-26')), ['2026-10-24', '2026-10-25', '2026-10-26'], 'across the DST change')
  assert.deepEqual(spannedDayKeys(allDay(null, null)), [])
  // Timed events keep their behaviour: an overnight one touches two days.
  assert.deepEqual(spannedDayKeys(timed('2026-06-05T21:00:00Z', '2026-06-06T04:00:00Z')), ['2026-06-05', '2026-06-06'])
})

test('a wall-clock shift keeps the local hour across DST', () => {
  // 09:00 → 10:00 on a summer day moves a winter 09:00 to 10:00 local.
  const moved = shiftWallClock(new Date('2026-01-05T08:00:00Z'), new Date('2026-06-15T07:00:00Z'), new Date('2026-06-15T08:00:00Z'))
  assert.equal(moved.toISOString(), '2026-01-05T09:00:00.000Z')
  assert.equal(new Date('2026-06-15T07:00:00Z').getHours(), 9, 'the test runs in Berlin time')
  // One day later across the spring change: still 09:00 local, an hour less UTC.
  const nextDay = shiftWallClock(new Date('2026-03-28T08:00:00Z'), new Date('2026-06-15T07:00:00Z'), new Date('2026-06-16T07:00:00Z'))
  assert.equal(nextDay.toISOString(), '2026-03-29T07:00:00.000Z')
})

// A weekly 09:00–09:15 Berlin series that began in January, edited on its
// instance of 15 June (07:00Z in summer time).
const series = timed('2026-01-05T08:00:00+00:00', '2026-01-05T08:15:00+00:00')
const instance = timed('2026-06-15T07:00:00+00:00', '2026-06-15T07:15:00+00:00')

test('"All events" without a change of time leaves the series start alone', () => {
  assert.deepEqual(seriesWhenPatch(series, instance, { title: 'Daily' }), { title: 'Daily' })
})

test('"All events" with a new time moves the series start by the same amount', () => {
  const patch = { isAllDay: false, startsAt: '2026-06-15T08:00:00.000Z', endsAt: '2026-06-15T08:30:00.000Z', startsOn: null, endsOn: null, title: 'Later' }
  const out = seriesWhenPatch(series, instance, patch)
  assert.equal(out.startsAt, '2026-01-05T09:00:00.000Z', 'January 10:00 local, not 15 June')
  assert.equal(out.endsAt, '2026-01-05T09:30:00.000Z')
  assert.equal(out.title, 'Later')
})

test('"All events" changing only the end keeps the start out of the patch', () => {
  const patch = { isAllDay: false, startsAt: '2026-06-15T07:00:00.000Z', endsAt: '2026-06-15T07:30:00.000Z', startsOn: null, endsOn: null }
  const out = seriesWhenPatch(series, instance, patch)
  assert.equal(out.startsAt, undefined, 'an unchanged start must not read as a move (it drops the exceptions)')
  assert.equal(out.endsAt, '2026-01-05T08:30:00.000Z')
})

test('"All events" on an all-day series moves its first day and keeps the new length', () => {
  const daySeries = allDay('2026-01-02', '2026-01-04')
  const dayInstance = allDay('2026-06-02', '2026-06-04')
  const out = seriesWhenPatch(daySeries, dayInstance, { isAllDay: true, startsOn: '2026-06-03', endsOn: '2026-06-06', startsAt: null, endsAt: null })
  assert.equal(out.startsOn, '2026-01-03')
  assert.equal(out.endsOn, '2026-01-06')
  const longer = seriesWhenPatch(daySeries, dayInstance, { isAllDay: true, startsOn: '2026-06-02', endsOn: '2026-06-05', startsAt: null, endsAt: null })
  assert.equal(longer.startsOn, undefined)
  assert.equal(longer.endsOn, '2026-01-05')
})

test('a rule rewritten by the recurrence field is still the same rule', async () => {
  const { sameRecurrenceRule } = await import('../modules/plan/app/utils/rrule.ts')
  assert.ok(sameRecurrenceRule('FREQ=WEEKLY;UNTIL=20260501T000000Z', 'FREQ=WEEKLY;UNTIL=20260501'))
  assert.ok(sameRecurrenceRule('FREQ=DAILY;COUNT=10;INTERVAL=2', 'FREQ=DAILY;INTERVAL=2;COUNT=10'))
  assert.ok(sameRecurrenceRule('RRULE:FREQ=DAILY;INTERVAL=1', 'FREQ=DAILY'))
  assert.ok(sameRecurrenceRule(null, undefined))
  assert.ok(!sameRecurrenceRule('FREQ=DAILY;COUNT=10', 'FREQ=DAILY;COUNT=5'))
  assert.ok(!sameRecurrenceRule('FREQ=DAILY', null))
})

// The store path a drag in the time grid takes once "Move which events?" is
// answered (flow/pages/flow/index.vue → applyToSeries).
test('a dragged instance moves alone, or the whole series by the same amount', async (t) => {
  const { registerHooks } = await import('node:module')
  const { ref, computed } = await import('vue')
  const { createPinia, setActivePinia } = await import('pinia')
  const { mockIPC, clearMocks } = await import('@tauri-apps/api/mocks')
  registerHooks({ resolve(specifier, context, next) {
    return next(specifier.startsWith('#plan/') ? new URL(`../modules/plan/app/${specifier.slice(6)}.ts`, import.meta.url).href : specifier, context)
  } })
  Object.assign(globalThis, { ref, computed, window: globalThis.window ?? {} })
  const { useEventsStore } = await import('../modules/plan/app/stores/events.ts')

  const calls = []
  setActivePinia(createPinia())
  mockIPC((command, args) => {
    calls.push({ command, args })
    if (command === 'plugin:plan|get_event') return { id: 'e', calendarId: 'c', title: 'Standup', ...series, tz: 'Europe/Berlin', rrule: 'FREQ=WEEKLY', color: null }
    return true
  })
  t.after(clearMocks)
  const store = useEventsStore()
  const occ = { ...instance, eventId: 'e', occurrenceStart: instance.startsAt, isRecurring: true, rrule: 'FREQ=WEEKLY' }

  await store.applyToSeries(occ, 'this', { startsAt: '2026-06-15T09:00:00.000Z', endsAt: '2026-06-15T09:15:00.000Z' })
  const override = calls.find((c) => c.command === 'plugin:plan|override_occurrence')
  assert.equal(override.args.kind, 'moved')
  assert.equal(override.args.occurrenceStart, instance.startsAt)

  calls.length = 0
  await store.applyToSeries(occ, 'all', { startsAt: '2026-06-15T08:00:00.000Z', endsAt: '2026-06-15T08:15:00.000Z' })
  let patch = calls.find((c) => c.command === 'plugin:plan|update_event').args.patch
  assert.equal(patch.startsAt, '2026-01-05T09:00:00.000Z', 'the January start moves one hour, not to 15 June')

  calls.length = 0
  // A resize: the start stays, so the exceptions stay.
  await store.applyToSeries(occ, 'all', { startsAt: '2026-06-15T07:00:00.000Z', endsAt: '2026-06-15T07:45:00.000Z' })
  patch = calls.find((c) => c.command === 'plugin:plan|update_event').args.patch
  assert.equal(patch.startsAt, undefined)
  assert.equal(patch.endsAt, '2026-01-05T08:45:00.000Z')
})
