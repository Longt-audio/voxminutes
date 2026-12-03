'use client'

import { create } from 'zustand'
import type { RemoteModelItem } from '@/services/ipc'
import { resolveTtsConfig, type LangVoiceConfig } from '@/lib/ttsRouting'

export {
  ALL_TTS_LANGS,
  CHINESE_LANGS,
  MIMO_DEFAULT_ZH_VOICE,
  SUPERTONIC_DEFAULT_SID,
  SUPERTONIC_LANGS,
  canUseMimo,
  canUseSupertonic,
  defaultConfigForLang,
  getLangName,
  isChineseLang,
  resolveTtsConfig,
} from '@/lib/ttsRouting'
export type { LangVoiceConfig, TtsResolution, TtsResolutionError } from '@/lib/ttsRouting'

const STORAGE_KEY = 'voxminutes-tts-default-voice-by-lang'

function loadFromStorage(): Record<string, LangVoiceConfig> {
  if (typeof window === 'undefined') return {}
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY)
    if (!raw) return {}
    const parsed = JSON.parse(raw)
    if (!parsed || typeof parsed !== 'object') return {}
    const out: Record<string, LangVoiceConfig> = {}
    for (const [lang, value] of Object.entries(parsed as Record<string, unknown>)) {
      const config = value as Partial<LangVoiceConfig>
      if (config && typeof config.model === 'string' && config.model) {
        out[lang] = {
          model: config.model,
          voice: typeof config.voice === 'string' ? config.voice : '',
          ...(typeof config.instructions === 'string' && config.instructions
            ? { instructions: config.instructions }
            : {}),
        }
      }
    }
    return out
  } catch {
    return {}
  }
}

function saveToStorage(data: Record<string, LangVoiceConfig>): boolean {
  if (typeof window === 'undefined') return true
  try {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(data))
    return true
  } catch {
    return false
  }
}

interface TtsDefaultVoiceStore {
  byLang: Record<string, LangVoiceConfig>
  persistenceError: string | null
  resolve: (lang: string, models: RemoteModelItem[]) => LangVoiceConfig
  isCustom: (lang: string) => boolean
  setForLang: (lang: string, cfg: LangVoiceConfig) => void
  clearLang: (lang: string) => void
  clearAll: () => void
}

export const useTtsDefaultVoiceStore = create<TtsDefaultVoiceStore>((set, get) => ({
  byLang: loadFromStorage(),
  persistenceError: null,

  resolve: (lang, models) => resolveTtsConfig(lang, models, get().byLang[lang]).config,
  isCustom: (lang) => !!get().byLang[lang],

  setForLang: (lang, cfg) => {
    const next = { ...get().byLang, [lang]: cfg }
    if (!saveToStorage(next)) {
      set({ persistenceError: 'Unable to persist the per-language TTS configuration' })
      return
    }
    set({ byLang: next, persistenceError: null })
  },

  clearLang: (lang) => {
    const next = { ...get().byLang }
    delete next[lang]
    if (!saveToStorage(next)) {
      set({ persistenceError: 'Unable to persist the per-language TTS configuration' })
      return
    }
    set({ byLang: next, persistenceError: null })
  },

  clearAll: () => {
    if (!saveToStorage({})) {
      set({ persistenceError: 'Unable to persist the per-language TTS configuration' })
      return
    }
    set({ byLang: {}, persistenceError: null })
  },
}))
