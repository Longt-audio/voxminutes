import test from 'node:test'
import assert from 'node:assert/strict'
import { useRetranscriptionStore } from '../src/stores/retranscriptionStore.ts'

function startAttempt(meetingId = 'meeting-1') {
  const store = useRetranscriptionStore.getState()
  store.conclude()
  store.start(meetingId, 'sense-voice', 'SenseVoice')
  store.setProgress({
    meeting_id: meetingId,
    stage: 'transcribing',
    progress_percentage: 82,
    message: 'old attempt',
  })
  store.setPartial({
    meeting_id: meetingId,
    chunk_index: 0,
    chunks_total: 2,
    text: 'old partial',
    start_ms: 0,
    end_ms: 1000,
  })
}

test('recording resume resets progress and partials for the same meeting attempt', () => {
  startAttempt()
  const store = useRetranscriptionStore.getState()
  store.setRecordingPaused('meeting-1', true)
  assert.equal(useRetranscriptionStore.getState().paused, true)

  store.resetAttempt('meeting-1')
  const state = useRetranscriptionStore.getState()
  assert.equal(state.meetingId, 'meeting-1')
  assert.equal(state.progress, 0)
  assert.equal(state.partials.length, 0)
  assert.equal(state.paused, false)
  assert.equal(state.stage, 'starting')
  store.conclude()
})

test('attempt events for another recording do not clear the active manual attempt', () => {
  startAttempt('meeting-1')
  const store = useRetranscriptionStore.getState()
  store.resetAttempt('meeting-2')
  store.setRecordingPaused('meeting-2', true)

  const state = useRetranscriptionStore.getState()
  assert.equal(state.meetingId, 'meeting-1')
  assert.equal(state.progress, 82)
  assert.equal(state.partials.length, 1)
  assert.equal(state.paused, false)
  store.conclude()
})

function completedResult(meetingId) {
  return {
    meeting_id: meetingId,
    segments_count: 3,
    duration_seconds: 12,
    language: 'zh',
    elapsed_seconds: 2,
    warnings: [],
  }
}

test('another queue completion refreshes results without clearing the active manual attempt', () => {
  startAttempt('meeting-1')
  const store = useRetranscriptionStore.getState()
  const tick = useRetranscriptionStore.getState().completionTick

  store.finish(completedResult('meeting-2'))
  let state = useRetranscriptionStore.getState()
  assert.equal(state.meetingId, 'meeting-1')
  assert.equal(state.progress, 82)
  assert.equal(state.partials.length, 1)
  assert.equal(state.completionTick, tick + 1)
  assert.equal(state.lastResult.meetingId, 'meeting-2')

  store.finish(completedResult('meeting-1'))
  state = useRetranscriptionStore.getState()
  assert.equal(state.meetingId, null)
  assert.equal(state.progress, null)
  assert.equal(state.partials.length, 0)
  assert.equal(state.completionTick, tick + 2)
  store.conclude()
})

test('error and cancelled style conclusion only clears the matching recording', () => {
  startAttempt('meeting-1')
  const store = useRetranscriptionStore.getState()
  store.conclude('meeting-2')

  let state = useRetranscriptionStore.getState()
  assert.equal(state.meetingId, 'meeting-1')
  assert.equal(state.progress, 82)
  assert.equal(state.partials.length, 1)

  store.conclude('meeting-1')
  state = useRetranscriptionStore.getState()
  assert.equal(state.meetingId, null)
  assert.equal(state.progress, null)
  assert.equal(state.partials.length, 0)
})

test('batch cancellation clears at most the matching active attempt', () => {
  startAttempt('meeting-1')
  const store = useRetranscriptionStore.getState()
  store.concludeMany(['meeting-2', 'meeting-3'])

  let state = useRetranscriptionStore.getState()
  assert.equal(state.meetingId, 'meeting-1')
  assert.equal(state.progress, 82)
  assert.equal(state.partials.length, 1)

  store.concludeMany(['meeting-2', 'meeting-1'])
  state = useRetranscriptionStore.getState()
  assert.equal(state.meetingId, null)
  assert.equal(state.progress, null)
  assert.equal(state.partials.length, 0)
})
