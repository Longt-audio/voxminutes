// SemVer 2.0.0 precedence (https://semver.org/#spec-item-11).
//
// The updater banner and the settings page used to each carry their own
// `parseInt(segment)` comparator, which ignored pre-release identifiers:
// `0.2.3-queue-diag.7 > 0.2.3` came out true and diag.6/diag.7 were both
// considered newer than the 0.2.3 release.  Keep one shared, pure
// implementation so the two screens can never drift apart again and so Node
// unit tests can import it directly.

export interface SemVer {
  major: number
  minor: number
  patch: number
  /** Dot-separated pre-release identifiers (`[]` for a normal release). */
  prerelease: string[]
  /** Build metadata is parsed for validation but never affects precedence. */
  build: string[]
}

// Deliberately strict: exactly major.minor.patch, optional -prerelease and
// +build. A common leading "v" is tolerated because release tags use it.
const SEMVER_RE =
  /^[vV]?(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$/

function hasLeadingZero(value: string): boolean {
  return value.length > 1 && value.startsWith('0')
}

/** Parse a SemVer 2.0.0 string. Invalid input returns null (never 0.0.0). */
export function parseSemver(input: unknown): SemVer | null {
  if (typeof input !== 'string') return null
  const match = SEMVER_RE.exec(input.trim())
  if (!match) return null

  const core = [match[1], match[2], match[3]]
  const numbers: number[] = []
  for (const part of core) {
    if (hasLeadingZero(part)) return null
    const n = Number(part)
    if (!Number.isSafeInteger(n)) return null
    numbers.push(n)
  }

  const prerelease = match[4] ? match[4].split('.') : []
  for (const identifier of prerelease) {
    // Numeric identifiers must not include leading zeroes.
    if (/^\d+$/.test(identifier) && hasLeadingZero(identifier)) return null
  }

  return {
    major: numbers[0],
    minor: numbers[1],
    patch: numbers[2],
    prerelease,
    build: match[5] ? match[5].split('.') : [],
  }
}

export function isValidSemver(input: unknown): boolean {
  return parseSemver(input) !== null
}

function compareNumericIdentifier(a: string, b: string): number {
  // Valid numeric identifiers have no leading zeroes, so length then lexical
  // order equals exact numeric order even for values beyond Number.MAX_SAFE_INTEGER.
  if (a.length !== b.length) return a.length < b.length ? -1 : 1
  if (a === b) return 0
  return a < b ? -1 : 1
}

function comparePrereleaseIdentifier(a: string, b: string): number {
  const aNumeric = /^\d+$/.test(a)
  const bNumeric = /^\d+$/.test(b)
  if (aNumeric && bNumeric) return compareNumericIdentifier(a, b)
  // Numeric identifiers always have lower precedence than non-numeric ones.
  if (aNumeric) return -1
  if (bNumeric) return 1
  // ASCII sort order.
  if (a === b) return 0
  return a < b ? -1 : 1
}

function comparePrerelease(a: string[], b: string[]): number {
  // A version without a pre-release has higher precedence than one with it.
  if (a.length === 0 && b.length === 0) return 0
  if (a.length === 0) return 1
  if (b.length === 0) return -1

  const len = Math.max(a.length, b.length)
  for (let i = 0; i < len; i++) {
    if (i >= a.length) return -1 // a has fewer fields and is lower precedence
    if (i >= b.length) return 1
    const cmp = comparePrereleaseIdentifier(a[i], b[i])
    if (cmp !== 0) return cmp
  }
  return 0
}

/**
 * Compare two SemVer strings per SemVer 2.0.0 precedence.
 * Returns 1 when a > b, -1 when a < b, 0 when equal, and null when either
 * input is not a valid SemVer string. Build metadata is ignored.
 */
export function compareSemver(a: unknown, b: unknown): number | null {
  const left = parseSemver(a)
  const right = parseSemver(b)
  if (!left || !right) return null

  for (const key of ['major', 'minor', 'patch'] as const) {
    if (left[key] !== right[key]) return left[key] > right[key] ? 1 : -1
  }
  return comparePrerelease(left.prerelease, right.prerelease)
}

/**
 * True only when `candidate` is a valid SemVer string with strictly higher
 * precedence than `current`. Invalid values are never treated as newer, so a
 * malformed remote version can never show a bogus update banner.
 */
export function isNewerVersion(candidate: unknown, current: unknown): boolean {
  return compareSemver(candidate, current) === 1
}
