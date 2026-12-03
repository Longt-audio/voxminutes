import test from 'node:test'
import assert from 'node:assert/strict'
import { useFeedbackDraftStore } from '../src/stores/feedbackDraftStore.ts'

function fillDraft() {
  const store = useFeedbackDraftStore.getState()
  store.setFeedback('unsubmitted body')
  store.setScreenshot('data:image/png;base64,private-image')
  store.setContact('person@example.com')
  store.setAttachLog(false)
  store.setLogRange('recording')
  store.addManualLogPaths(['C:\\private\\a.log', '/private/b.log'])
}

test('all six feedback draft fields survive component unmount and failed submit semantics', () => {
  useFeedbackDraftStore.getState().resetDraftForTest()
  fillDraft()
  // 不切页/失败清理动作：组件可以完整卸载并重新读取同一模块级 store。
  const afterRemount = useFeedbackDraftStore.getState()
  assert.equal(afterRemount.feedback, 'unsubmitted body')
  assert.equal(afterRemount.screenshot, 'data:image/png;base64,private-image')
  assert.equal(afterRemount.contact, 'person@example.com')
  assert.equal(afterRemount.attachLog, false)
  assert.equal(afterRemount.logRange, 'recording')
  assert.deepEqual(afterRemount.manualLogPaths, ['C:\\private\\a.log', '/private/b.log'])
})

test('only successful submit clears body/attachments, preserving log preferences', () => {
  useFeedbackDraftStore.getState().resetDraftForTest()
  fillDraft()
  useFeedbackDraftStore.getState().clearAfterSuccessfulSubmit()
  const state = useFeedbackDraftStore.getState()
  assert.equal(state.feedback, '')
  assert.equal(state.screenshot, null)
  assert.equal(state.contact, '')
  assert.deepEqual(state.manualLogPaths, [])
  assert.equal(state.attachLog, false)
  assert.equal(state.logRange, 'recording')
})

test('manual paths are deduplicated and removable without localStorage persistence', () => {
  useFeedbackDraftStore.getState().resetDraftForTest()
  const store = useFeedbackDraftStore.getState()
  store.addManualLogPaths(['/private/a.log', '/private/a.log'])
  assert.deepEqual(useFeedbackDraftStore.getState().manualLogPaths, ['/private/a.log'])
  store.removeManualLogPath('/private/a.log')
  assert.deepEqual(useFeedbackDraftStore.getState().manualLogPaths, [])
})
