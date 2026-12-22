// 网关声明优先。协议名单仅用于旧网关兼容。
export function supportsSpeakerLabels(model: { protocol?: string; mode?: string; speaker_labels?: boolean }): boolean {
  return (
    model.mode !== 'streaming' &&
    (model.speaker_labels ?? ['doubao-file', 'qwen-filetrans', 'deepgram-listen'].includes(model.protocol ?? ''))
  )
}
