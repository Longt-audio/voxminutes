import test from 'node:test'
import assert from 'node:assert/strict'
import {
  canUseSupertonic,
  resolveTtsConfig,
} from '../src/lib/ttsRouting.ts'
import { detectSpokenLanguage } from '../src/lib/spokenLanguage.ts'

const mimo = { id: 'mimo-v2.5-tts' }
const supertonic = { id: 'supertonic-3', voices: Array.from({ length: 10 }, (_, id) => ({ id: String(id) })) }
const both = [mimo, supertonic]

test('per-language defaults are explicit and reproducible', () => {
  const zh = resolveTtsConfig('zh', both)
  assert.equal(zh.error, undefined)
  assert.deepEqual(zh.config, { model: 'mimo-v2.5-tts', voice: '冰糖' })
  const en = resolveTtsConfig('en', both)
  assert.equal(en.error, undefined)
  assert.deepEqual(en.config, { model: 'supertonic-3', voice: '0' })
})

test('unsupported model/language combinations are rejected, never silently substituted', () => {
  assert.equal(resolveTtsConfig('zh', both, { model: 'supertonic-3', voice: '0' }).error, 'unsupported-language')
  assert.equal(resolveTtsConfig('fr', both, { model: 'mimo-v2.5-tts', voice: 'Mia' }).error, 'unsupported-language')
  const th = resolveTtsConfig('th', both)
  assert.equal(th.error, 'unsupported-language')
  assert.equal(th.config.model, '')
  assert.equal(canUseSupertonic('th'), false)
})

test('empty catalog and removed models block requests', () => {
  assert.equal(resolveTtsConfig('zh', []).error, 'catalog-loading')
  assert.equal(resolveTtsConfig('zh', both, { model: 'removed-model', voice: '' }).error, 'model-unavailable')
  assert.equal(resolveTtsConfig('zh', [supertonic]).error, 'model-unavailable')
})

test('English fallback is explicit; other languages do not silently fall back to MiMo', () => {
  const en = resolveTtsConfig('en', [mimo])
  assert.equal(en.error, undefined)
  assert.equal(en.config.model, 'mimo-v2.5-tts')
  assert.equal(en.notice, 'supertonic-unavailable-mimo-fallback')
  const fr = resolveTtsConfig('fr', [mimo])
  assert.equal(fr.config.model, '')
  assert.equal(fr.error, 'model-unavailable')
})

test('invalid and cross-model voices are rejected', () => {
  assert.equal(resolveTtsConfig('en', both, { model: 'supertonic-3', voice: '50' }).error, 'invalid-voice')
  assert.equal(resolveTtsConfig('zh', both, { model: 'mimo-v2.5-tts', voice: 'Mia' }).error, 'invalid-voice')
  assert.equal(resolveTtsConfig('en', both, { model: 'mimo-v2.5-tts', voice: '0' }).error, 'invalid-voice')
  assert.equal(resolveTtsConfig('en', both, { model: 'supertonic-3', voice: 'Mia' }).error, 'invalid-voice')
})

test('source language detection does not map every non-Chinese text to English', () => {
  const cases = [
    ['안녕하세요', 'ko'],
    ['こんにちは世界', 'ja'],
    ['日本語の文章', 'ja'],
    ['你好，今天天气很好', 'zh'],
    ['Nice to meet you.', 'en'],
    ['Bonjour le monde', 'fr'],
    ['Hola mundo', 'es'],
    ['Hallo Welt und danke', 'de'],
    ['Olá mundo', 'pt'],
    ['Ciao mondo', 'it'],
    ['مرحبا بالعالم', 'ar'],
    ['नमस्ते दुनिया', 'hi'],
    ['สวัสดีชาวโลก', 'th'],
  ]
  for (const [text, expected] of cases) {
    assert.equal(detectSpokenLanguage(text), expected, text)
  }
  assert.equal(detectSpokenLanguage('xyzz qqq'), null)
})
