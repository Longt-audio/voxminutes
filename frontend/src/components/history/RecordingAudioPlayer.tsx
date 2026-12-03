'use client'

import { forwardRef, useCallback, useEffect, useImperativeHandle, useRef, useState } from 'react'
import { readFile, stat } from '@tauri-apps/plugin-fs'
import { AlertCircle, Loader2, Pause, Play, Volume2, VolumeX } from 'lucide-react'
import { useMessages } from '@/i18n/useMessages'
import { audioMimeFromPath, findActiveSegmentId } from '@/lib/transcriptTimeline'
import type { RecordingSegment } from '@/types'

const MAX_AUDIO_BYTES = 200 * 1024 * 1024
const PLAYBACK_RATES = [1, 1.25, 1.5, 2] as const

type LoadState = 'loading' | 'ready' | 'missing' | 'too-large' | 'error'

export interface RecordingAudioPlayerHandle {
  /** 跳到指定秒数并继续播放；音频尚未加载时不做操作。 */
  seekTo: (seconds: number, autoplay?: boolean) => void
}

interface RecordingAudioPlayerProps {
  recordingId: string
  audioPath?: string | null
  recordingStatus?: string | null
  segments: RecordingSegment[]
  onActiveSegmentChange: (segmentId: string | null) => void
  followPlayback: boolean
  onFollowPlaybackChange: (follow: boolean) => void
}

function formatClock(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return '0:00'
  const total = Math.floor(seconds)
  const hours = Math.floor(total / 3600)
  const minutes = Math.floor((total % 3600) / 60)
  const secs = String(total % 60).padStart(2, '0')
  return hours > 0
    ? `${hours}:${String(minutes).padStart(2, '0')}:${secs}`
    : `${minutes}:${secs}`
}

/** 历史录音播放器。仅通过 audio.timeupdate 同步时间轴，避免逐帧刷新 React。 */
export const RecordingAudioPlayer = forwardRef<RecordingAudioPlayerHandle, RecordingAudioPlayerProps>(
  function RecordingAudioPlayer(
    {
      recordingId,
      audioPath,
      recordingStatus,
      segments,
      onActiveSegmentChange,
      followPlayback,
      onFollowPlaybackChange,
    },
    ref,
  ) {
    const t = useMessages()
    const audioRef = useRef<HTMLAudioElement | null>(null)
    const [source, setSource] = useState<string | null>(null)
    const [loadState, setLoadState] = useState<LoadState>('loading')
    const [playbackFailed, setPlaybackFailed] = useState(false)
    const [playing, setPlaying] = useState(false)
    const [currentTime, setCurrentTime] = useState(0)
    const [duration, setDuration] = useState(0)
    const [playbackRate, setPlaybackRate] = useState(1)
    const [volume, setVolume] = useState(1)

    const syncActiveSegment = useCallback(
      (seconds: number) => {
        onActiveSegmentChange(
          findActiveSegmentId(segments, seconds * 1000, duration > 0 ? duration * 1000 : null),
        )
      },
      [segments, duration, onActiveSegmentChange],
    )

    useImperativeHandle(
      ref,
      () => ({
        seekTo(seconds, autoplay = true) {
          const audio = audioRef.current
          if (!audio || !source || !Number.isFinite(seconds)) return
          const upperBound = Number.isFinite(audio.duration) && audio.duration > 0
            ? audio.duration
            : Number.POSITIVE_INFINITY
          const next = Math.max(0, Math.min(seconds, upperBound))
          try {
            audio.currentTime = next
          } catch {
            return
          }
          setCurrentTime(next)
          syncActiveSegment(next)
          if (autoplay) {
            void audio.play().catch(() => setPlaybackFailed(true))
          }
        },
      }),
      [source, syncActiveSegment],
    )

    useEffect(() => {
      let cancelled = false
      let objectUrl: string | null = null
      const audio = audioRef.current
      audio?.pause()
      setSource(null)
      setCurrentTime(0)
      setDuration(0)
      setPlaying(false)
      setPlaybackFailed(false)
      onActiveSegmentChange(null)

      if (!audioPath) {
        setLoadState('missing')
        return () => {
          cancelled = true
        }
      }

      setLoadState('loading')
      const load = async () => {
        try {
          const metadata = await stat(audioPath)
          if (cancelled) return
          if (!metadata.isFile || metadata.size > MAX_AUDIO_BYTES) {
            setLoadState(metadata.size > MAX_AUDIO_BYTES ? 'too-large' : 'missing')
            return
          }
          const bytes = await readFile(audioPath)
          if (cancelled) return
          objectUrl = URL.createObjectURL(
            new Blob([new Uint8Array(bytes).buffer], { type: audioMimeFromPath(audioPath) }),
          )
          setSource(objectUrl)
          setLoadState('ready')
        } catch {
          if (!cancelled) setLoadState('error')
        }
      }
      void load()

      return () => {
        cancelled = true
        audio?.pause()
        if (objectUrl) URL.revokeObjectURL(objectUrl)
      }
    }, [recordingId, audioPath, onActiveSegmentChange])

    // 切换实时/离线 tab 后，用同一个音频位置重新计算高亮，不暂停也不重置播放器。
    useEffect(() => {
      syncActiveSegment(audioRef.current?.currentTime ?? currentTime)
      // currentTime 只作为 tab/segments 变化时的兜底，不作为 effect 依赖。
      // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [syncActiveSegment])

    const togglePlay = () => {
      const audio = audioRef.current
      if (!audio || !source) return
      if (audio.paused) {
        void audio.play().catch(() => setPlaybackFailed(true))
      } else {
        audio.pause()
      }
    }

    const errorMessage =
      loadState === 'missing'
        ? recordingStatus === 'recoverable' || recordingStatus === 'error'
          ? t.histAudioRecoverable
          : t.histAudioMissing
        : loadState === 'too-large'
          ? t.histAudioTooLarge
          : loadState === 'error'
            ? t.histAudioReadFailed
            : playbackFailed
              ? t.histAudioPlaybackFailed
              : null

    return (
      <div className="shrink-0 rounded-md border border-border/60 bg-muted/20 px-3 py-2">
        <audio
          ref={audioRef}
          src={source ?? undefined}
          preload="metadata"
          onLoadedMetadata={(event) => {
            const audio = event.currentTarget
            const nextDuration = Number.isFinite(audio.duration) ? audio.duration : 0
            setDuration(nextDuration)
            setCurrentTime(audio.currentTime || 0)
            audio.playbackRate = playbackRate
            audio.volume = volume
            syncActiveSegment(audio.currentTime || 0)
          }}
          onDurationChange={(event) => {
            const nextDuration = event.currentTarget.duration
            setDuration(Number.isFinite(nextDuration) ? nextDuration : 0)
          }}
          onTimeUpdate={(event) => {
            const next = event.currentTarget.currentTime
            setCurrentTime(next)
            syncActiveSegment(next)
          }}
          onSeeking={(event) => {
            const next = event.currentTarget.currentTime
            setCurrentTime(next)
            syncActiveSegment(next)
          }}
          onPlay={() => {
            setPlaying(true)
            setPlaybackFailed(false)
          }}
          onPause={() => setPlaying(false)}
          onEnded={() => setPlaying(false)}
          onError={() => {
            if (source) setLoadState('error')
          }}
        />

        {loadState === 'loading' ? (
          <div className="flex h-8 items-center gap-2 text-xs text-muted-foreground">
            <Loader2 className="h-3.5 w-3.5 animate-spin" />
            {t.histAudioLoading}
          </div>
        ) : loadState !== 'ready' ? (
          <div role="status" className="flex min-h-8 items-center gap-2 text-xs text-muted-foreground">
            <AlertCircle className="h-3.5 w-3.5 shrink-0" />
            <span>{errorMessage}</span>
          </div>
        ) : (
          <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
            <button
              type="button"
              className="flex h-8 w-8 shrink-0 items-center justify-center rounded-full bg-primary text-primary-foreground shadow-sm hover:opacity-90"
              onClick={togglePlay}
              aria-label={playing ? t.histAudioPause : t.histAudioPlay}
              title={playing ? t.histAudioPause : t.histAudioPlay}
            >
              {playing ? <Pause className="h-4 w-4 fill-current" /> : <Play className="ml-0.5 h-4 w-4 fill-current" />}
            </button>

            <span className="shrink-0 text-xs tabular-nums text-muted-foreground">
              {formatClock(currentTime)} / {formatClock(duration)}
            </span>
            <input
              type="range"
              className="h-1.5 min-w-[100px] flex-1 cursor-pointer accent-[#ff4b4b]"
              min={0}
              max={duration > 0 ? duration : 0}
              step={0.1}
              value={duration > 0 ? Math.min(currentTime, duration) : 0}
              disabled={!source || duration <= 0}
              aria-label={t.histAudioProgress}
              onChange={(event) => {
                const next = Number(event.target.value)
                if (audioRef.current) audioRef.current.currentTime = next
                setCurrentTime(next)
                syncActiveSegment(next)
              }}
            />

            <select
              className="h-7 rounded border border-input bg-background px-1.5 text-xs"
              value={playbackRate}
              aria-label={t.histAudioSpeed}
              title={t.histAudioSpeed}
              onChange={(event) => {
                const next = Number(event.target.value)
                setPlaybackRate(next)
                if (audioRef.current) audioRef.current.playbackRate = next
              }}
            >
              {PLAYBACK_RATES.map((rate) => (
                <option key={rate} value={rate}>{rate.toFixed(rate === 1 || rate === 2 ? 1 : 2)}×</option>
              ))}
            </select>

            <div className="flex items-center gap-1.5" title={t.histAudioVolume}>
              {volume === 0 ? <VolumeX className="h-3.5 w-3.5 text-muted-foreground" /> : <Volume2 className="h-3.5 w-3.5 text-muted-foreground" />}
              <input
                type="range"
                className="h-1.5 w-16 cursor-pointer accent-[#ff4b4b]"
                min={0}
                max={1}
                step={0.05}
                value={volume}
                aria-label={t.histAudioVolume}
                onChange={(event) => {
                  const next = Number(event.target.value)
                  setVolume(next)
                  if (audioRef.current) audioRef.current.volume = next
                }}
              />
            </div>

            <label className="ml-auto flex cursor-pointer select-none items-center gap-1.5 whitespace-nowrap text-[11px] text-muted-foreground">
              <input
                type="checkbox"
                className="h-3.5 w-3.5 accent-[#ff4b4b]"
                checked={followPlayback}
                onChange={(event) => onFollowPlaybackChange(event.target.checked)}
              />
              {t.histAudioFollow}
            </label>
          </div>
        )}
        {loadState === 'ready' && playbackFailed && (
          <p role="alert" className="mt-1 text-[11px] text-amber-700">{errorMessage}</p>
        )}
      </div>
    )
  },
)
