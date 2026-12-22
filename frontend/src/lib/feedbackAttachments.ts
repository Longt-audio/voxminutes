// Pure selection of what a feedback submission may attach.
//
// Privacy rule: diagnostic logs (automatic range logs, the frontend state
// snapshot and manually picked log files) are only uploaded after the user
// explicitly ticks the diagnostic-log checkbox. Manual paths may still be in
// the draft store after an unchecked toggle; that must never put them on the
// wire. The screenshot is a separate file the user picks explicitly.

export interface FeedbackAttachmentDraft {
  attachLog: boolean
  screenshot: string | null
  manualLogPaths: readonly string[]
}

export interface FeedbackAttachmentPlan {
  /** Collect and upload the automatic log range for the chosen window. */
  collectAutoLog: boolean
  /** Include the metadata-only frontend state snapshot. */
  collectFrontendSnapshot: boolean
  /** Explicitly chosen log files; always empty unless logs are opted in. */
  manualLogPaths: string[]
  /** Screenshot explicitly chosen through the file picker. */
  screenshot: string | null
}

export function planFeedbackAttachments(draft: FeedbackAttachmentDraft): FeedbackAttachmentPlan {
  const logsEnabled = draft.attachLog === true
  return {
    collectAutoLog: logsEnabled,
    collectFrontendSnapshot: logsEnabled,
    manualLogPaths: logsEnabled
      ? Array.from(new Set(draft.manualLogPaths.filter((p): p is string => typeof p === 'string' && p.length > 0)))
      : [],
    screenshot: typeof draft.screenshot === 'string' && draft.screenshot.length > 0 ? draft.screenshot : null,
  }
}
