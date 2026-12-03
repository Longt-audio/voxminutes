import type { Language } from '@/i18n/languages'

/** 分段顺序：中文|English|한국어|日本語|繁體中文（第 5 段可选，兼容旧四段式） */
const SEGMENT_LANG_ORDER: Language[] = ['zh', 'en', 'ko', 'ja', 'zh-Hant']

/**
 * 网关短文本「中文|English|한국어|日本語[|繁體中文]」→ 按界面语言取对应段。
 * 缺段回退：英文段（parts[1]）→ 第一段；无 `|` 时原样返回（未本地化的旧内容）。
 * 仅用于短文本（模型 tags / languages / 版本 notes / 底部短消息 / 重要通知）；
 * 长文档（欢迎词、公告）走接口的 ?lang= 参数，不要用本函数切（正文可能含表格等 `|`）。
 *
 * 2026-11-14：新增可选第 5 段繁体中文。繁体用户优先取第 5 段；旧四段式内容
 * 没有繁体段时回退简体中文（parts[0]），不要掉到英文段。
 */
export function pickLangSegment(text: string, lang: Language): string {
  const trimmed = text.trim()
  if (!trimmed.includes('|')) return trimmed
  const parts = trimmed.split('|').map((s) => s.trim())
  if (lang === 'zh-Hant') return parts[4] || parts[0] || parts[1] || trimmed
  const idx = SEGMENT_LANG_ORDER.indexOf(lang)
  if (idx < 0) return parts[1] || parts[0] || trimmed
  return parts[idx] || parts[1] || parts[0] || trimmed
}
