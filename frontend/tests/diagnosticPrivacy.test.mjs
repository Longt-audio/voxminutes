import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import {
  formatFrontendDiagSnapshot,
  sanitizeDiagDetail,
  sanitizeDiagKind,
} from '../src/lib/frontendDiagSnapshot.ts'
import { sanitizeLogArgs, sanitizeLogText } from '../src/lib/logSanitize.ts'

const TITLE = 'SYNTHETIC_MEETING_TITLE_9f3a'
const TRANSCRIPT = 'SYNTHETIC_TRANSCRIPT_MARKER_7c1d'
const TRANSLATION = 'SYNTHETIC_TRANSLATION_MARKER_2b8e'
const PARTIAL = 'SYNTHETIC_PARTIAL_TRANSLATION_5aa0'

test('frontend diagnostic snapshot is metadata-only: no title, transcript or translation text', () => {
  const snapshot = formatFrontendDiagSnapshot({
    now: 1_700_000_000_000,
    language: 'zh',
    isRecording: false,
    isPaused: true,
    isProcessing: true,
    asrStopReason: 'credits',
    transcripts: [{ text: TRANSCRIPT, translation: TRANSLATION }],
    translations: new Map([[1, TRANSLATION]]),
    partialTranslations: new Map([[2, PARTIAL]]),
    paragraphStarts: { 1: { text: TRANSCRIPT } },
    meetingName: TITLE,
    events: [
      { t: 1_699_999_999_000, kind: 'recording_error', detail: `free-form ${TRANSCRIPT}` },
      { t: 1_699_999_999_100, kind: 'asr_status', detail: 'credits' },
    ],
  })

  assert.ok(!snapshot.includes(TITLE), 'meeting title must not be included')
  assert.ok(!snapshot.includes(TRANSCRIPT), 'transcript text must not be included')
  assert.ok(!snapshot.includes(TRANSLATION), 'translation text must not be included')
  assert.ok(!snapshot.includes(PARTIAL), 'partial translation text must not be included')
  // Counts and state still make it into the snapshot.
  assert.match(snapshot, /isRecording=false isPaused=true isProcessing=true asrStopReason=credits/)
  assert.match(snapshot, /transcripts=1 translations=1 partialTranslations=1/)
  assert.match(snapshot, /paragraphStarts=1/)
  assert.match(snapshot, /界面语言: zh/)
  assert.match(snapshot, /asr_status · credits/)
  // A rejected arbitrary detail is omitted, the event kind itself remains.
  assert.match(snapshot, /recording_error/)
  assert.doesNotMatch(snapshot, /会议名/)
})

test('diagnostic detail uses a strict allowlist rather than a blocklist', () => {
  assert.equal(sanitizeDiagDetail('running'), 'running')
  assert.equal(sanitizeDiagDetail('unavailable'), 'unavailable')
  assert.equal(sanitizeDiagDetail('peak=0.0000'), 'peak=0.0000')
  assert.equal(sanitizeDiagDetail('12'), '12')
  assert.equal(sanitizeDiagDetail('SYNTHETIC_TRANSCRIPT_MARKER'), undefined)
  assert.equal(sanitizeDiagDetail('recording failed: SECRET transcript'), undefined)
  assert.equal(sanitizeDiagDetail(TITLE), undefined)
  assert.equal(sanitizeDiagDetail(''), undefined)
  assert.equal(sanitizeDiagKind('recording_error'), 'recording_error')
  assert.equal(sanitizeDiagKind('SECRET transcript'), undefined)
})

test('recording_error no longer passes raw backend prose into the diag event', () => {
  const appShell = readFileSync(new URL('../src/components/AppShell.tsx', import.meta.url), 'utf8')
  assert.match(appShell, /recordDiagEvent\('recording_error'\)/)
  assert.doesNotMatch(appShell, /recordDiagEvent\('recording_error', msg\)/)
})

test('logger redacts labelled content fields and credentials in structured args', () => {
  const out = sanitizeLogArgs([
    {
      kind: 'save_failed',
      duration_ms: 42,
      model: 'sense-voice',
      text: TRANSCRIPT,
      transcript: [{ text: TRANSCRIPT }],
      translation: TRANSLATION,
      partialTranslations: [PARTIAL],
      meetingName: TITLE,
      apiKey: 'SYNTHETIC_API_KEY_ABC',
      authorization: 'Bearer SYNTHETIC_BEARER_TOKEN',
    },
  ])
  for (const marker of [TITLE, TRANSCRIPT, TRANSLATION, PARTIAL, 'SYNTHETIC_API_KEY_ABC', 'SYNTHETIC_BEARER_TOKEN']) {
    assert.ok(!out.includes(marker), `${marker} must be redacted`)
  }
  assert.match(out, /duration_ms/)
  assert.match(out, /42/)
  assert.match(out, /sense-voice/)
})

test('logger redacts free-form credentials, JWTs and labelled content in strings/Errors', () => {
  const text = [
    'Authorization: Bearer SYNTHETIC_BEARER_TOKEN',
    'api_key=SYNTHETIC_API_KEY_SECRET',
    'license_key: SYNTHETIC_LICENSE_SECRET',
    'transcript: SYNTHETIC_TRANSCRIPT_MARKER_7c1d',
    'translation="SYNTHETIC_TRANSLATION_MARKER_2b8e"',
    'text=SYNTHETIC_MULTILINE_START\nSYNTHETIC_MULTILINE_END',
    'eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJTWU5USEVUSUMifQ.SYNTHETIC_SIGNATURE',
    'sk-SYNTHETICSECRETKEY1234567890',
  ].join('\n')
  const out = sanitizeLogText(text)
  for (const marker of [
    'SYNTHETIC_BEARER_TOKEN',
    'SYNTHETIC_API_KEY_SECRET',
    'SYNTHETIC_LICENSE_SECRET',
    'SYNTHETIC_TRANSCRIPT_MARKER_7c1d',
    'SYNTHETIC_TRANSLATION_MARKER_2b8e',
    'SYNTHETIC_MULTILINE_START',
    'SYNTHETIC_MULTILINE_END',
    'SYNTHETIC_SIGNATURE',
    'SYNTHETICSECRETKEY1234567890',
  ]) {
    assert.ok(!out.includes(marker), `${marker} must be redacted`)
  }
  assert.match(out, /\[redacted\]/)
})

test('logger sanitizes Error messages/stacks before enqueue', () => {
  const err = new Error(`handling transcript: ${TRANSCRIPT} token=SYNTHETIC_ERR_TOKEN`)
  const out = sanitizeLogArgs(['保存转录记录失败:', err])
  assert.ok(!out.includes(TRANSCRIPT))
  assert.ok(!out.includes('SYNTHETIC_ERR_TOKEN'))
  assert.match(out, /保存转录记录失败/)
})

test('logger bridge sanitizes the queued copy but keeps the native console call intact', () => {
  const source = readFileSync(new URL('../src/services/logger.ts', import.meta.url), 'utf8')
  assert.match(source, /import \{ sanitizeLogArgs \} from '@\/lib\/logSanitize'/)
  assert.match(source, /const text = sanitizeLogArgs\(args\)/)
  // The native console is still invoked with the original args before enqueue.
  assert.match(source, /nativeConsole\.error\(\.\.\.args\)/)
  assert.match(source, /enqueue\('error', args\)/)
  assert.doesNotMatch(source, /function safeSerialize/)
})
