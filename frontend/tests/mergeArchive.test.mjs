import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import {
  getSourceArchiveFailedSources,
  getSourceArchiveWarning,
  resolveMergeArchiveSources,
  snapshotMergeSources,
  snapshotMergeSourceTitles,
} from '../src/lib/mergeArchive.ts'
import { HISTORY_MESSAGES } from '../src/i18n/areas/history.ts'

test('source_archive_warning is extracted only when it is a non-empty string', () => {
  assert.equal(getSourceArchiveWarning({ source_archive_warning: '  archive failed  ' }), 'archive failed')
  assert.equal(getSourceArchiveWarning({ source_archive_warning: '' }), null)
  assert.equal(getSourceArchiveWarning({ source_archive_warning: '   ' }), null)
  assert.equal(getSourceArchiveWarning({ source_archive_warning: null }), null)
  assert.equal(getSourceArchiveWarning({ source_archive_warning: { sources: ['a'] } }), null)
  assert.equal(getSourceArchiveWarning({}), null)
  assert.equal(getSourceArchiveWarning(null), null)
})

test('source titles are snapshotted in merge order before selection is cleared', () => {
  assert.deepEqual(
    snapshotMergeSourceTitles([{ title: '第一场' }, { title: 'Second' }, { title: '  ' }]),
    ['第一场', 'Second', '  ']
  )
})

test('structured failed-source arrays are preferred and preserve ids/titles/folder paths', () => {
  const structured = getSourceArchiveFailedSources({
    source_archive_failed: [
      { id: 'a', title: '第一场', folder_path: '/a' },
      { id: 'b', title: 'Second', folder_path: null },
      { id: '', title: '' },
    ],
    source_archive_failed_ids: ['wrong-id'],
    source_archive_failed_titles: ['wrong-title'],
  })
  assert.deepEqual(structured, [
    { id: 'a', title: '第一场', folder_path: '/a' },
    { id: 'b', title: 'Second', folder_path: null },
  ])

  assert.deepEqual(
    getSourceArchiveFailedSources({
      source_archive_failed_titles: ['A', 'B'],
      source_archive_failed_ids: ['id-a', 'id-b'],
    }),
    [
      { id: 'id-a', title: 'A' },
      { id: 'id-b', title: 'B' },
    ]
  )
  assert.deepEqual(getSourceArchiveFailedSources({ source_archive_failed_ids: ['id-only'] }), [
    { id: 'id-only', title: 'id-only' },
  ])
  assert.deepEqual(getSourceArchiveFailedSources({}), [])
  assert.deepEqual(getSourceArchiveFailedSources(null), [])
})

test('snapshot fallback is used only when the backend provides no structured failures', () => {
  const fallback = snapshotMergeSources([
    { id: '1', title: 'A', folder_path: '/a' },
    { id: '2', title: 'B' },
  ])
  assert.deepEqual(fallback, [
    { id: '1', title: 'A', folder_path: '/a' },
    { id: '2', title: 'B', folder_path: null },
  ])
  const structured = [{ id: 'x', title: 'X', folder_path: null }]
  assert.deepEqual(
    resolveMergeArchiveSources({ source_archive_failed: structured }, fallback),
    structured
  )
  assert.deepEqual(resolveMergeArchiveSources({}, fallback), fallback)
})

test('MergedRecordingResult exposes the additive source archive warning', () => {
  const types = readFileSync(new URL('../src/types/index.ts', import.meta.url), 'utf8')
  assert.match(types, /source_archive_warning\?: string \| null/)
  assert.match(types, /source_archive_failed_ids\?: string\[\]/)
  assert.match(types, /source_archive_failed_titles\?: string\[\]/)
  assert.match(types, /source_archive_failed\?: Array<\{ id: string; title: string; folder_path\?: string \| null \}>/)
  const ipc = readFileSync(new URL('../src/services/ipc.ts', import.meta.url), 'utf8')
  assert.match(ipc, /Promise<MergedRecordingResult>/)
})

test('merge warning UI keeps the dialog open with an inline alert and a persistent toast', () => {
  const source = readFileSync(
    new URL('../src/components/history/MergeDialog.tsx', import.meta.url),
    'utf8'
  )
  assert.match(source, /getSourceArchiveWarning\(result\)/)
  assert.match(source, /toast\.warning\(t\.histMergeArchiveWarningTitle/)
  assert.match(source, /duration: Infinity/)
  assert.match(source, /role="alert"/)
  assert.match(source, /histMergeArchiveWarningSources/)
  assert.match(source, /archiveWarning\.sources\.map/)
  assert.match(source, /resolveMergeArchiveSources\(result, snapshotMergeSources\(sorted\)\)/)
  assert.match(source, /source\.title \|\| source\.id/)
  assert.match(source, /title=\{source\.folder_path \?\? undefined\}/)
  // Still a success: onMerged is called and the dialog is NOT closed inside
  // the warning branch (the merged recording itself is usable).
  const warningBranch = source.slice(source.indexOf('if (warning)'), source.indexOf('toast.success'))
  assert.match(warningBranch, /onMerged\(result\.id\)/)
  assert.doesNotMatch(warningBranch, /onOpenChange\(false\)/)
  assert.match(warningBranch, /return/)
  // The plain success path is unchanged.
  assert.match(source, /toast\.success\(t\.histMergeSuccess\)/)
})

test('merge archive warning copy exists in all five languages', () => {
  const keys = [
    'histMergeArchiveWarningTitle',
    'histMergeArchiveWarningBody',
    'histMergeArchiveWarningSources',
    'histMergeArchiveWarningDetail',
  ]
  for (const lang of ['en', 'zh', 'zh-Hant', 'ko', 'ja']) {
    for (const key of keys) {
      assert.equal(typeof HISTORY_MESSAGES[lang][key], 'string', `${lang} missing ${key}`)
      assert.ok(HISTORY_MESSAGES[lang][key].trim().length > 0, `${lang} ${key} is empty`)
    }
    assert.match(HISTORY_MESSAGES[lang].histMergeArchiveWarningDetail, /\{warning\}/)
  }
})
