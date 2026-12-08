/**
 * The only place cents become a string, and the only place a string becomes
 * cents.
 *
 * Money is `i64` cents from the database to the DOM. It is turned into a
 * decimal exactly once, at the moment it is displayed. If you find yourself
 * writing `amount / 100` anywhere else, that is the bug.
 */
import { formatMoney } from '@quantsuite/core/money'

/** `123456` → `"1,234.56€"`: the suite's money format, symbol last. */
export function formatCents(cents: number, currency = 'EUR'): string {
  return formatMoney(cents / 100, currency, { minimumFractionDigits: 2, maximumFractionDigits: 2 })
}

/** Without the currency symbol — for table columns that carry it in the header. */
export function formatAmount(cents: number, locale?: string): string {
  return new Intl.NumberFormat(locale, {
    minimumFractionDigits: 2,
    maximumFractionDigits: 2,
  }).format(cents / 100)
}

/** A compact axis/label form: `123456` → `"1.2K"`, `12345678` → `"123.5K"`. */
export function formatCompact(cents: number, locale?: string): string {
  const units = Math.round(cents / 100)
  return new Intl.NumberFormat(locale, { notation: 'compact', maximumFractionDigits: 1 }).format(units)
}

/**
 * Parse a typed amount into cents.
 *
 * Accepts both separators (`1.234,56` and `1,234.56`) by treating the LAST
 * separator as the decimal point and dropping the rest as grouping — which is
 * what a person typing either convention means. Exactly three digits after
 * the last separator group thousands ("2,500" is 2,500.00). Returns `null` for anything
 * it cannot read, so a caller can refuse rather than store a silent zero.
 *
 * Rounding happens once, here, on a value that has been a string until now —
 * never on an accumulated float.
 */
export function parseCents(raw: string): number | null {
  const trimmed = raw.trim().replace(/\s| /g, '')
  if (!trimmed) return null

  const negative = /^-/.test(trimmed) || /^\(.*\)$/.test(trimmed)
  const digitsOnly = trimmed.replace(/[^0-9.,]/g, '')
  if (!digitsOnly) return null

  const lastComma = digitsOnly.lastIndexOf(',')
  const lastDot = digitsOnly.lastIndexOf('.')
  const decimalAt = Math.max(lastComma, lastDot)

  let whole = digitsOnly
  let fraction = ''
  if (decimalAt !== -1) {
    const tail = digitsOnly.slice(decimalAt + 1)
    const head = digitsOnly.slice(0, decimalAt)
    // Three digits after the last separator is grouping, not cents: "1.234",
    // "2,500", "1,234,567". A lone separator behind a zero ("0.500") cannot
    // group anything, so that one stays a decimal point.
    const grouping = tail.length === 3 && (/[.,]/.test(head) || /^[1-9]\d{0,2}$/.test(head))
    if (!grouping) {
      whole = digitsOnly.slice(0, decimalAt)
      fraction = tail
    }
  }

  const wholeDigits = whole.replace(/[^0-9]/g, '')
  const fractionDigits = (fraction.replace(/[^0-9]/g, '') + '00').slice(0, 2)
  if (!wholeDigits && !fraction) return null

  const cents = Number(wholeDigits || '0') * 100 + Number(fractionDigits)
  if (!Number.isFinite(cents)) return null
  return negative ? -cents : cents
}
