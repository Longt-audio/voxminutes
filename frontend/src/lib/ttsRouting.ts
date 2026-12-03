import type { RemoteModelItem } from '@/services/ipc'

export interface LangVoiceConfig {
  model: string
  voice: string
  instructions?: string
}

export type TtsResolutionError =
  | 'catalog-loading'
  | 'model-unavailable'
  | 'unsupported-language'
  | 'invalid-voice'

export interface TtsResolution {
  config: LangVoiceConfig
  error?: TtsResolutionError
  /** 默认路由发生了有据可查的回退；调用方应明确展示，不能暗中换模型。 */
  notice?: 'supertonic-unavailable-mimo-fallback'
}

export const SUPERTONIC_LANGS = [
  'en', 'ja', 'ko', 'es', 'fr', 'de', 'pt', 'ru', 'ar', 'hi', 'vi', 'it',
  'nl', 'pl', 'tr', 'uk', 'id', 'sv', 'da', 'fi', 'el', 'hu', 'ro',
  'cs', 'sk', 'sl', 'bg', 'hr', 'lt', 'lv', 'et',
]

export const CHINESE_LANGS = ['zh', 'yue', 'wuu', 'cmn']
export const ALL_TTS_LANGS: string[] = [...CHINESE_LANGS.slice(0, 1), ...SUPERTONIC_LANGS]
export const SUPERTONIC_DEFAULT_SID = '0'
export const MIMO_DEFAULT_ZH_VOICE = '冰糖'

const LANG_NAMES: Record<string, string> = {
  zh: '中文', yue: '粤语', en: 'English', ja: '日本語', ko: '한국어',
  fr: 'Français', de: 'Deutsch', es: 'Español', ru: 'Русский', ar: 'العربية',
  pt: 'Português', it: 'Italiano', tr: 'Türkçe', vi: 'Tiếng Việt',
  id: 'Bahasa Indonesia', hi: 'हिन्दी', pl: 'Polski', cs: 'Čeština',
  nl: 'Nederlands', sv: 'Svenska', da: 'Dansk', fi: 'Suomi', el: 'Ελληνικά',
  hu: 'Magyar', ro: 'Română', sk: 'Slovenčina', sl: 'Slovenščina',
  bg: 'Български', hr: 'Hrvatski', lt: 'Lietuvių', lv: 'Latviešu',
  et: 'Eesti', uk: 'Українська', th: 'ไทย', ms: 'Bahasa Melayu', tl: 'Filipino',
}

const MIMO_ZH_VOICES = new Set(['mimo_default', '冰糖', '茉莉', '苏打', '白桦'])
const MIMO_EN_VOICES = new Set(['mimo_default', 'Mia', 'Chloe', 'Milo', 'Dean'])
const SUPERTONIC_SIDS = new Set(Array.from({ length: 10 }, (_, index) => String(index)))

export function getLangName(code: string): string {
  return LANG_NAMES[code] || code
}

export function isChineseLang(lang: string): boolean {
  return CHINESE_LANGS.includes(lang) || lang.startsWith('zh')
}

export function canUseSupertonic(lang: string): boolean {
  return !isChineseLang(lang) && SUPERTONIC_LANGS.includes(lang)
}

export function canUseMimo(lang: string): boolean {
  return isChineseLang(lang) || lang === 'en'
}

export function defaultConfigForLang(lang: string, models: RemoteModelItem[]): LangVoiceConfig {
  const has = (id: string) => models.some((model) => model.id === id)
  if (isChineseLang(lang)) {
    return has('mimo-v2.5-tts')
      ? { model: 'mimo-v2.5-tts', voice: MIMO_DEFAULT_ZH_VOICE }
      : { model: '', voice: '' }
  }
  if (canUseSupertonic(lang) && has('supertonic-3')) {
    return { model: 'supertonic-3', voice: SUPERTONIC_DEFAULT_SID }
  }
  // 英文在 Supertonic 下架时有显式 MiMo 回退；其它语言不再暗中换模型。
  if (lang === 'en' && has('mimo-v2.5-tts')) {
    return { model: 'mimo-v2.5-tts', voice: 'Mia' }
  }
  return { model: '', voice: '' }
}

function validateVoice(
  lang: string,
  config: LangVoiceConfig,
  catalogModel: RemoteModelItem,
): TtsResolutionError | undefined {
  if (!config.voice) return undefined
  if (config.model === 'supertonic-3') {
    const available = new Set(
      catalogModel.voices?.length
        ? catalogModel.voices.map((voice) => voice.id)
        : [...SUPERTONIC_SIDS],
    )
    return available.has(config.voice) ? undefined : 'invalid-voice'
  }
  if (config.model.startsWith('mimo-')) {
    if (isChineseLang(lang)) {
      return MIMO_ZH_VOICES.has(config.voice) ? undefined : 'invalid-voice'
    }
    return MIMO_EN_VOICES.has(config.voice) ? undefined : 'invalid-voice'
  }
  return undefined
}

/** 设置展示与播放共用的唯一解析器；error 非空时禁止发送 TTS 请求。 */
export function resolveTtsConfig(
  lang: string,
  models: RemoteModelItem[],
  custom?: LangVoiceConfig,
): TtsResolution {
  const config = custom ?? defaultConfigForLang(lang, models)
  if (models.length === 0) return { config, error: 'catalog-loading' }
  if (!config.model) {
    return {
      config,
      error: canUseSupertonic(lang) || canUseMimo(lang)
        ? 'model-unavailable'
        : 'unsupported-language',
    }
  }
  const catalogModel = models.find((model) => model.id === config.model)
  if (!catalogModel) return { config, error: 'model-unavailable' }
  if (config.model === 'supertonic-3' && !canUseSupertonic(lang)) {
    return { config, error: 'unsupported-language' }
  }
  if (config.model.startsWith('mimo-') && !canUseMimo(lang)) {
    return { config, error: 'unsupported-language' }
  }
  const voiceError = validateVoice(lang, config, catalogModel)
  if (voiceError) return { config, error: voiceError }
  return {
    config,
    notice:
      !custom && lang === 'en' && config.model === 'mimo-v2.5-tts'
        ? 'supertonic-unavailable-mimo-fallback'
        : undefined,
  }
}
