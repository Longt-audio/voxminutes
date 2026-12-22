import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { useFeedbackDraftStore } from '../src/stores/feedbackDraftStore.ts'
import { planFeedbackAttachments } from '../src/lib/feedbackAttachments.ts'

function reset() {
  useFeedbackDraftStore.getState().resetDraftForTest()
}

test('a fresh feedback draft does not opt into diagnostic logs', () => {
  reset()
  assert.equal(useFeedbackDraftStore.getState().attachLog, false)
  assert.deepEqual(useFeedbackDraftStore.getState().manualLogPaths, [])
})

test('unchecked logs never include automatic logs, snapshot or stale manual paths', () => {
  const planOff = planFeedbackAttachments({
    attachLog: false,
    screenshot: 'data:image/png;base64,explicit-shot',
    manualLogPaths: ['/private/a.log', 'C:\\private\\b.log'],
  })
  assert.equal(planOff.collectAutoLog, false)
  assert.equal(planOff.collectFrontendSnapshot, false)
  assert.deepEqual(planOff.manualLogPaths, [])
  // The screenshot is a separate attachment the user picked explicitly.
  assert.equal(planOff.screenshot, 'data:image/png;base64,explicit-shot')
})

test('checked logs include only explicitly chosen manual paths, deduplicated', () => {
  const planOn = planFeedbackAttachments({
    attachLog: true,
    screenshot: null,
    manualLogPaths: ['/private/a.log', '/private/a.log', '', 'C:\\private\\b.log'],
  })
  assert.equal(planOn.collectAutoLog, true)
  assert.equal(planOn.collectFrontendSnapshot, true)
  assert.deepEqual(planOn.manualLogPaths, ['/private/a.log', 'C:\\private\\b.log'])
  assert.equal(planOn.screenshot, null)
})

test('unchecking logs drops stale manual paths so rechecking cannot silently re-upload them', () => {
  reset()
  const store = useFeedbackDraftStore.getState()
  store.setAttachLog(true)
  store.addManualLogPaths(['/private/a.log'])
  assert.deepEqual(useFeedbackDraftStore.getState().manualLogPaths, ['/private/a.log'])

  useFeedbackDraftStore.getState().setAttachLog(false)
  let state = useFeedbackDraftStore.getState()
  assert.equal(state.attachLog, false)
  assert.deepEqual(state.manualLogPaths, [])

  useFeedbackDraftStore.getState().setAttachLog(true)
  state = useFeedbackDraftStore.getState()
  assert.deepEqual(state.manualLogPaths, [])
})

test('screenshot can be explicitly removed without clearing the rest of the draft', () => {
  reset()
  const store = useFeedbackDraftStore.getState()
  store.setFeedback('still here')
  store.setScreenshot('data:image/png;base64,shot')
  store.setScreenshot(null)
  const state = useFeedbackDraftStore.getState()
  assert.equal(state.screenshot, null)
  assert.equal(state.feedback, 'still here')
})

test('FeedbackSection gates manual log collection on the shared attachment plan', () => {
  const source = readFileSync(
    new URL('../src/components/settings/FeedbackSection.tsx', import.meta.url),
    'utf8'
  )
  assert.match(source, /planFeedbackAttachments\(/)
  assert.match(source, /attachments\.manualLogPaths/)
  assert.doesNotMatch(source, /if \(manualLogPaths\.length\)/)
  assert.match(source, /disabled=\{!attachLog\}/)
})
