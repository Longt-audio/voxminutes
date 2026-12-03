import type { RecordingSegment } from '@/types'

/** 段落在时间轴上的结束时间：优先自身 end_ms，否则下一段起点，最后一段用音频总时长。 */
export function segmentEndMs(
  segments: RecordingSegment[],
  index: number,
  totalDurationMs?: number | null,
): number | null {
  const segment = segments[index]
  if (!segment) return null
  if (segment.end_ms != null && Number.isFinite(segment.end_ms)) return segment.end_ms
  const nextStart = segments[index + 1]?.start_ms
  if (nextStart != null && Number.isFinite(nextStart)) return nextStart
  return totalDurationMs != null && Number.isFinite(totalDurationMs) ? totalDurationMs : null
}

/**
 * 用二分查找找到当前时间所属的段落。segments 已按 start_ms 升序；
 * 时间恰好落在段尾时属于下一段，最后一段的总时长未知时延伸到最后。
 */
export function findActiveSegmentId(
  segments: RecordingSegment[],
  timeMs: number,
  totalDurationMs?: number | null,
): string | null {
  if (segments.length === 0 || !Number.isFinite(timeMs) || timeMs < segments[0].start_ms) {
    return null
  }

  let low = 0
  let high = segments.length - 1
  let candidate = -1
  while (low <= high) {
    const mid = Math.floor((low + high) / 2)
    if (segments[mid].start_ms <= timeMs) {
      candidate = mid
      low = mid + 1
    } else {
      high = mid - 1
    }
  }
  if (candidate < 0) return null

  const segment = segments[candidate]
  const endMs = segmentEndMs(segments, candidate, totalDurationMs)
  return endMs == null || timeMs < endMs ? segment.id : null
}

/** 按录音文件扩展名选择浏览器 Blob MIME；未知格式仍交给 <audio> 尝试解码。 */
export function audioMimeFromPath(path: string): string {
  const lower = path.toLowerCase()
  if (lower.endsWith('.mp4') || lower.endsWith('.m4a') || lower.endsWith('.aac')) return 'audio/mp4'
  if (lower.endsWith('.mp3')) return 'audio/mpeg'
  if (lower.endsWith('.wav')) return 'audio/wav'
  if (lower.endsWith('.ogg')) return 'audio/ogg'
  if (lower.endsWith('.flac')) return 'audio/flac'
  return 'application/octet-stream'
}
