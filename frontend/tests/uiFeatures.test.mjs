import test from 'node:test'
import assert from 'node:assert/strict'
import { supportsSpeakerLabels } from '../src/lib/speakerLabels.ts'
import { isSupersededRecovery, selectPendingRecoveryJobs } from '../src/lib/retranscriptionQueue.ts'

test('speaker labels require a known file ASR protocol independent of marketing tags', () => {
  for (const protocol of ['doubao-file', 'qwen-filetrans', 'deepgram-listen']) {
    assert.equal(supportsSpeakerLabels({ protocol, mode: 'batch', tags: ['New'] }), true)
    assert.equal(supportsSpeakerLabels({ protocol, mode: 'streaming' }), false)
  }
  for (const protocol of ['sense-voice', 'qwen-asr-sync', 'mimo-chat', 'unknown', undefined]) {
    assert.equal(supportsSpeakerLabels({ protocol, tags: ['Speaker labels'] }), false)
  }
})

test('a newer completed result leaves the old recovery visible for explicit disposal only', () => {
  const old = {
    id: 'old',
    recording_id: 'demo',
    updated_at: '2026-12-01T06:30:00Z',
    status: 'failed',
    result_status: 'recoverable',
    partial_result_path: '/demo/partial_recovery/old.json',
  }
  const newer = {
    id: 'new',
    recording_id: 'demo',
    updated_at: '2026-12-01T15:01:00+08:00',
    status: 'completed',
  }
  assert.deepEqual(selectPendingRecoveryJobs([newer, old]), [old])
  assert.equal(isSupersededRecovery(old, [newer, old]), true)
  for (const change of [
    { status: 'cancelled' },
    { status: 'failed' },
    { recording_id: 'other' },
    { updated_at: 'bad date' },
    { updated_at: old.updated_at },
    { updated_at: '2026-12-01T07:00:00+08:00' },
  ]) {
    assert.equal(isSupersededRecovery(old, [old, { ...newer, ...change }]), false)
  }
})

test('catalog controls speaker labels independently of model IDs and legacy protocol names', () => {
  assert.equal(supportsSpeakerLabels({ mode: 'batch', protocol: 'future', speaker_labels: true }), true)
  assert.equal(supportsSpeakerLabels({ mode: 'batch', protocol: 'qwen-filetrans', speaker_labels: false }), false)
  assert.equal(supportsSpeakerLabels({ mode: 'streaming', speaker_labels: true }), false)
})
