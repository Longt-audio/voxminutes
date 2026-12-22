import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { compareSemver, isNewerVersion, isValidSemver, parseSemver } from '../src/lib/semver.ts'

test('0.2.3 release is newer than 0.2.2 and every distributed queue-diag pre-release', () => {
  assert.equal(isNewerVersion('0.2.3', '0.2.2'), true)
  assert.equal(isNewerVersion('0.2.3', '0.2.3-queue-diag.6'), true)
  assert.equal(isNewerVersion('0.2.3', '0.2.3-queue-diag.7'), true)
  assert.equal(isNewerVersion('0.2.2', '0.2.3-queue-diag.7'), false)
  assert.equal(isNewerVersion('0.2.3-queue-diag.6', '0.2.3'), false)
  assert.equal(isNewerVersion('0.2.3-queue-diag.7', '0.2.3'), false)
})

test('numeric pre-release identifiers compare numerically (diag.10 > diag.9)', () => {
  assert.equal(isNewerVersion('0.2.3-queue-diag.10', '0.2.3-queue-diag.9'), true)
  assert.equal(isNewerVersion('0.2.3-queue-diag.9', '0.2.3-queue-diag.10'), false)
  assert.equal(isNewerVersion('0.2.3-queue-diag.7', '0.2.3-queue-diag.6'), true)
  assert.equal(isNewerVersion('0.2.3-queue-diag.6', '0.2.3-queue-diag.7'), false)
  // Numeric identifiers are lower precedence than alphanumeric identifiers.
  assert.equal(isNewerVersion('1.0.0-alpha.beta', '1.0.0-alpha.1'), true)
  assert.equal(isNewerVersion('1.0.0-1', '1.0.0-alpha'), false)
})

test('SemVer 2.0.0 pre-release precedence chain', () => {
  const chain = [
    '1.0.0-alpha',
    '1.0.0-alpha.1',
    '1.0.0-alpha.beta',
    '1.0.0-beta',
    '1.0.0-beta.2',
    '1.0.0-beta.11',
    '1.0.0-rc.1',
    '1.0.0',
  ]
  for (let i = 0; i < chain.length - 1; i++) {
    assert.equal(compareSemver(chain[i + 1], chain[i]), 1, `${chain[i + 1]} > ${chain[i]}`)
    assert.equal(isNewerVersion(chain[i], chain[i + 1]), false, `${chain[i]} not > ${chain[i + 1]}`)
  }
})

test('equal versions and downgrades are not newer', () => {
  assert.equal(isNewerVersion('0.2.3', '0.2.3'), false)
  assert.equal(isNewerVersion('0.2.3-queue-diag.7', '0.2.3-queue-diag.7'), false)
  assert.equal(isNewerVersion('0.2.2', '0.2.3'), false)
  assert.equal(isNewerVersion('0.1.9', '0.2.0'), false)
  assert.equal(compareSemver('1.2.3', '1.2.3'), 0)
})

test('build metadata does not affect precedence', () => {
  assert.equal(compareSemver('1.0.0+build.1', '1.0.0+build.2'), 0)
  assert.equal(compareSemver('1.0.0+20130313144700', '1.0.0'), 0)
  assert.equal(isNewerVersion('1.0.0+build.2', '1.0.0'), false)
  assert.equal(isNewerVersion('1.0.0+build.2', '1.0.0+build.1'), false)
  assert.equal(isNewerVersion('1.0.0-beta+exp.sha', '1.0.0-beta+other'), false)
  assert.equal(isNewerVersion('1.0.0', '1.0.0-rc.1+build.9'), true)
  assert.deepEqual(parseSemver('1.0.0-beta+exp.sha')?.build, ['exp', 'sha'])
})

test('invalid values are rejected instead of being coerced to 0', () => {
  for (const invalid of [
    '',
    'not-a-version',
    '1.2',
    '1.2.3.4',
    '01.2.3',
    '1.02.3',
    '1.2.3-01',
    '1.2.3-',
    '1.2.3+',
    '1.2.3-beta..1',
    '1.2.x',
    '1.2.3 4',
    null,
    undefined,
    123,
  ]) {
    assert.equal(compareSemver(invalid, '0.2.3'), null, `invalid ${String(invalid)}`)
    assert.equal(isNewerVersion(invalid, '0.2.3'), false)
    assert.equal(isNewerVersion('0.2.3', invalid), false)
    assert.equal(isValidSemver(invalid), false)
  }
  assert.equal(isValidSemver('0.2.3-queue-diag.7'), true)
  assert.equal(isValidSemver('v0.2.3'), true)
  assert.equal(isNewerVersion('v0.2.4', 'v0.2.3'), true)
})

test('both update entry points use the shared comparator and keep no private copy', () => {
  const banner = readFileSync(new URL('../src/components/UpdateBanner.tsx', import.meta.url), 'utf8')
  const about = readFileSync(new URL('../src/components/settings/AboutSection.tsx', import.meta.url), 'utf8')
  assert.match(banner, /from '@\/lib\/semver'/)
  assert.match(banner, /isNewerVersion\(lv\.version, cur\)/)
  assert.match(banner, /isNewerVersion\(latest\.version, current\)/)
  assert.doesNotMatch(banner, /function isNewer/)
  assert.doesNotMatch(about, /function isNewer/)
  // The settings page relies on the Tauri updater's own SemVer check; it must
  // not reintroduce a hand-rolled comparator.
  assert.doesNotMatch(about, /parseInt\(n, 10\) \|\| 0/)
})
