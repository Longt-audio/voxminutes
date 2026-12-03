import type { Language } from './languages'
import { CORE_MESSAGES, type CoreMessages } from './areas/core'
import { RECORDER_MESSAGES, type RecorderMessages } from './areas/recorder'
import { HISTORY_MESSAGES, type HistoryMessages } from './areas/history'
import { SETTINGS_MESSAGES, type SettingsMessages } from './areas/settings'
import { TRANSLATE_MESSAGES, type TranslateMessages } from './areas/translate'
import { SUMMARY_MESSAGES, type SummaryMessages } from './areas/summary'
import { ONBOARDING_MESSAGES, type OnboardingMessages } from './areas/onboarding'
import { ACCOUNT_MESSAGES, type AccountMessages } from './areas/account'
import { TTS_MESSAGES, type TtsMessages } from './areas/tts'

export type { Language } from './languages'
export { LANGUAGE_OPTIONS } from './languages'

export type Messages = CoreMessages &
  RecorderMessages &
  HistoryMessages &
  SettingsMessages &
  TranslateMessages &
  SummaryMessages &
  OnboardingMessages &
  AccountMessages &
  TtsMessages

export const MESSAGES: Record<Language, Messages> = {
  en: {
    ...CORE_MESSAGES.en,
    ...RECORDER_MESSAGES.en,
    ...HISTORY_MESSAGES.en,
    ...SETTINGS_MESSAGES.en,
    ...TRANSLATE_MESSAGES.en,
    ...SUMMARY_MESSAGES.en,
    ...ONBOARDING_MESSAGES.en,
    ...ACCOUNT_MESSAGES.en,
    ...TTS_MESSAGES.en,
  },
  zh: {
    ...CORE_MESSAGES.zh,
    ...RECORDER_MESSAGES.zh,
    ...HISTORY_MESSAGES.zh,
    ...SETTINGS_MESSAGES.zh,
    ...TRANSLATE_MESSAGES.zh,
    ...SUMMARY_MESSAGES.zh,
    ...ONBOARDING_MESSAGES.zh,
    ...ACCOUNT_MESSAGES.zh,
    ...TTS_MESSAGES.zh,
  },
  ko: {
    ...CORE_MESSAGES.ko,
    ...RECORDER_MESSAGES.ko,
    ...HISTORY_MESSAGES.ko,
    ...SETTINGS_MESSAGES.ko,
    ...TRANSLATE_MESSAGES.ko,
    ...SUMMARY_MESSAGES.ko,
    ...ONBOARDING_MESSAGES.ko,
    ...ACCOUNT_MESSAGES.ko,
    ...TTS_MESSAGES.ko,
  },
  ja: {
    ...CORE_MESSAGES.ja,
    ...RECORDER_MESSAGES.ja,
    ...HISTORY_MESSAGES.ja,
    ...SETTINGS_MESSAGES.ja,
    ...TRANSLATE_MESSAGES.ja,
    ...SUMMARY_MESSAGES.ja,
    ...ONBOARDING_MESSAGES.ja,
    ...ACCOUNT_MESSAGES.ja,
    ...TTS_MESSAGES.ja,
  },
  'zh-Hant': {
    ...CORE_MESSAGES['zh-Hant'],
    ...RECORDER_MESSAGES['zh-Hant'],
    ...HISTORY_MESSAGES['zh-Hant'],
    ...SETTINGS_MESSAGES['zh-Hant'],
    ...TRANSLATE_MESSAGES['zh-Hant'],
    ...SUMMARY_MESSAGES['zh-Hant'],
    ...ONBOARDING_MESSAGES['zh-Hant'],
    ...ACCOUNT_MESSAGES['zh-Hant'],
    ...TTS_MESSAGES['zh-Hant'],
  },
}
