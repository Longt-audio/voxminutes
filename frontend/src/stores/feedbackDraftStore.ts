import { create } from 'zustand'

export type FeedbackLogRange = '1' | '2' | '5' | 'day' | 'recording'

interface FeedbackDraftState {
  feedback: string
  screenshot: string | null
  contact: string
  attachLog: boolean
  logRange: FeedbackLogRange
  manualLogPaths: string[]
  setFeedback: (value: string) => void
  setScreenshot: (value: string | null) => void
  setContact: (value: string) => void
  setAttachLog: (value: boolean) => void
  setLogRange: (value: FeedbackLogRange) => void
  addManualLogPaths: (paths: string[]) => void
  removeManualLogPath: (path: string) => void
  /** 仅提交成功调用；保留日志开关和范围作为用户偏好，清理本次附件与正文。 */
  clearAfterSuccessfulSubmit: () => void
  /** 仅测试/应用退出语义使用；不要用于切页、刷新组件或提交失败。 */
  resetDraftForTest: () => void
}

const initialDraft = {
  feedback: '',
  screenshot: null,
  contact: '',
  // Privacy: diagnostic logs are opt-in. A fresh draft never attaches logs.
  attachLog: false,
  logRange: '5' as FeedbackLogRange,
  manualLogPaths: [] as string[],
}

/** 进程内草稿：绝不把截图或日志绝对路径写入 localStorage。 */
export const useFeedbackDraftStore = create<FeedbackDraftState>()((set) => ({
  ...initialDraft,
  setFeedback: (feedback) => set({ feedback }),
  setScreenshot: (screenshot) => set({ screenshot }),
  setContact: (contact) => set({ contact }),
  // Turning logs off also drops manually picked paths so re-enabling later
  // cannot silently upload files chosen before the opt-out.
  setAttachLog: (attachLog) => set(
    attachLog ? { attachLog: true } : { attachLog: false, manualLogPaths: [] }
  ),
  setLogRange: (logRange) => set({ logRange }),
  addManualLogPaths: (paths) => set((state) => ({
    manualLogPaths: [...new Set([...state.manualLogPaths, ...paths])],
  })),
  removeManualLogPath: (path) => set((state) => ({
    manualLogPaths: state.manualLogPaths.filter((item) => item !== path),
  })),
  clearAfterSuccessfulSubmit: () => set({
    feedback: '',
    screenshot: null,
    contact: '',
    manualLogPaths: [],
  }),
  resetDraftForTest: () => set({ ...initialDraft, manualLogPaths: [] }),
}))
