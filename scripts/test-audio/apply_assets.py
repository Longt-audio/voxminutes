#!/usr/bin/env python3
"""把测试音频资产汇总进客户端（2026-10-17 语言扩展）。

读取：
  · scripts/test-audio/sentences.json —— 自建 TTS 语言的原台词（s1+s2）
  · scripts/test-audio/manifest.json  —— Common Voice / FLEURS 真人样本的参考文本
  · frontend/src-tauri/example_audio_<lang>.wav —— 实际文件

生成/更新：
  · frontend/src/lib/testAudioCorpus.ts —— 语言列表 + 参考文本（单一事实来源）
  · frontend/src-tauri/tauri.conf.json  —— bundle.resources 里的音频条目
"""
import io, json, os, re

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), '..', '..'))
TAURI = os.path.join(ROOT, 'frontend', 'src-tauri')
CORPUS_TS = os.path.join(ROOT, 'frontend', 'src', 'lib', 'testAudioCorpus.ts')
CONF = os.path.join(TAURI, 'tauri.conf.json')
SENT = os.path.join(ROOT, 'scripts', 'test-audio', 'sentences.json')
MANIFEST = os.path.join(ROOT, 'scripts', 'test-audio', 'manifest.json')

# 展示/排序顺序（与 frontend/src/lib/asrLanguages.ts 的 LANGUAGE_ORDER 保持一致）
ORDER = ['zh','en','yue','ja','ko','vi','th','id','ms','tl','hi','ar','he','fa','fr','de','es','pt','it','nl','ca',
         'ru','uk','be','pl','cs','sk','hu','ro','bg','hr','sr','sl','mk','bs','sv','da','fi','no','is','el','tr',
         'lt','lv','et','hy','ka','kk','mn','ne','as','bn','gu','kn','mr','pa','ta','te','ur','af','ps']

# 官方 SenseVoice 测试音频的参考文本（回环识别 + 人工核对）
OFFICIAL = {
    'zh': '开放时间早上九点至下午五点。',
    'en': 'The tribal chieftain called for the boy and presented him with 50 pieces of gold.',
    'ja': 'うちの中学は弁当制で、持って行けない場合は50円の学校販売のパンを買う。',
    'ko': '조금만 생각을 하면서 살면 훨씬 편할 거야.',
    'yue': '呢幾個字都表達唔到我想講嘅意思。',
}


def main():
    sent = json.load(io.open(SENT, encoding='utf-8'))['languages']
    manifest = {}
    if os.path.exists(MANIFEST):
        manifest = json.load(io.open(MANIFEST, encoding='utf-8'))

    texts = dict(OFFICIAL)
    for lang, v in sent.items():
        if 's1' in v and 's2' in v:
            texts[lang] = f"{v['s1']} {v['s2']}"
        elif 'ref' in v:
            texts[lang] = v['ref']
    for lang, v in manifest.items():
        texts[lang] = v['text']

    files = {
        m.group(1)
        for m in (re.match(r'example_audio_(.+)\.wav$', f) for f in os.listdir(TAURI))
        if m
    }
    langs = [l for l in ORDER if l in files and l in texts]
    missing_text = sorted(files - set(texts))
    missing_audio = sorted(set(ORDER) - files)
    print(f'音频 {len(files)} 个；有文本 {len(langs)} 个；缺文本 {missing_text}；缺音频 {missing_audio}')

    # 1) testAudioCorpus.ts
    entries = ',\n'.join("  '%s': %s" % (l, json.dumps(texts[l], ensure_ascii=False)) for l in langs)
    ts = f"""// src/lib/testAudioCorpus.ts
//
// 语音测试音频的语言与参考文本（2026-10-17 语言扩展）。
//
// 与 `frontend/src-tauri/example_audio_<code>.wav` 一一对应：
//   · zh / en / ja / ko / yue —— SenseVoice 官方 test_wavs（真人语音）
//   · 自建 Supertonic 3 合成（男女双声）
//   · 其余 —— Mozilla Common Voice 17（CC0）或 Google FLEURS（CC-BY-4.0）真人样本
//
// 参考文本 = 当前语料「应识别出的内容」，展示在测试弹窗里供用户对照
// （标点/简繁/数字形式允许有差异，UI 里另有小字说明）。

/** 有测试音频的语言（顺序 = 下拉排序）。 */
export const TEST_AUDIO_LANGS = [
{chr(10).join("  '%s'," % l for l in langs)}
] as const

export type TestAudioLang = (typeof TEST_AUDIO_LANGS)[number]

/** 参考文本。 */
export const TEST_AUDIO_CORPUS: Partial<Record<TestAudioLang, string>> = {{
{entries},
}}

/** 参考文本（没有语料时返回 null）。 */
export function testAudioReference(code: string): string | null {{
  const text = TEST_AUDIO_CORPUS[code as TestAudioLang]
  return text && text.trim() ? text : null
}}

/**
 * 在「模型支持 ∩ 有音频」里挑测试语言：
 * 优先界面语言（zh-Hant → zh），其次英语，再其次列表第一个。
 */
export function pickTestLanguage(supported: string[], uiLanguage: string): string {{
  const pool = supported.filter((c) => (TEST_AUDIO_LANGS as readonly string[]).includes(c))
  if (pool.length === 0) return 'en'
  const wanted = uiLanguage === 'zh-Hant' ? 'zh' : uiLanguage
  if (pool.includes(wanted)) return wanted
  if (pool.includes('en')) return 'en'
  return pool[0]
}}
"""
    io.open(CORPUS_TS, 'w', encoding='utf-8').write(ts)

    # 2) tauri.conf.json resources
    conf = json.load(io.open(CONF, encoding='utf-8'))
    res = conf['bundle']['resources']
    for key in list(res):
        if key.startswith('example_audio_') and key.endswith('.wav'):
            del res[key]
    if 'example_audio.wav' not in res:
        res['example_audio.wav'] = 'example_audio.wav'
    for l in sorted(files):
        name = f'example_audio_{l}.wav'
        res[name] = name
    io.open(CONF, 'w', encoding='utf-8').write(json.dumps(conf, ensure_ascii=False, indent=4) + '\n')
    print(f'testAudioCorpus.ts: {len(langs)} 语言；tauri resources: {len(files)} 音频')


if __name__ == '__main__':
    main()
