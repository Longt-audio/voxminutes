const LATIN_HINTS: Record<string, string[]> = {
  en: ['hello', 'world', 'nice', 'meet', 'you', 'the', 'and', 'is', 'this', 'that', 'thank', 'good', 'morning'],
  es: ['hola', 'mundo', 'gracias', 'el', 'la', 'los', 'las', 'que', 'es', 'una', 'buenos', 'dias'],
  fr: ['bonjour', 'merci', 'monde', 'francais', 'français', 'vous', 'est', 'une', 'les', 'des', 'je', 'tu'],
  de: ['hallo', 'welt', 'danke', 'und', 'der', 'die', 'das', 'ist', 'nicht', 'ich', 'guten'],
  pt: ['ola', 'olá', 'mundo', 'obrigado', 'obrigada', 'voce', 'você', 'nao', 'não', 'uma', 'que'],
  it: ['ciao', 'mondo', 'grazie', 'il', 'lo', 'la', 'che', 'non', 'sono', 'buongiorno'],
  nl: ['hallo', 'wereld', 'dank', 'je', 'het', 'een', 'niet', 'goedemorgen'],
}

function countScript(text: string, ranges: Array<[number, number]>): number {
  return [...text].filter((char) => {
    const point = char.codePointAt(0) ?? 0
    return ranges.some(([start, end]) => point >= start && point <= end)
  }).length
}

function detectLatinLanguage(text: string): string | null {
  const tokens = text
    .toLocaleLowerCase()
    .replace(/[^\p{L}\p{N}]+/gu, ' ')
    .split(/\s+/)
    .filter(Boolean)
  const scores = Object.entries(LATIN_HINTS).map(([lang, hints]) => {
    const hintSet = new Set(hints)
    return [lang, tokens.filter((token) => hintSet.has(token)).length] as const
  })
  scores.sort((a, b) => b[1] - a[1])
  if (!scores[0] || scores[0][1] === 0) return null
  // 相同最高分时不武断选择；请用户用源语言下拉明确指定。
  if (scores[1] && scores[1][1] === scores[0][1]) return null
  return scores[0][0]
}

/**
 * 返回可支持的明确语言；无法可靠识别时返回 null，调用方必须要求手动选择，
 * 不得把“非中文”一律当英文。它覆盖常用脚本，不宣称是完整语言识别模型。
 */
export function detectSpokenLanguage(text: string): string | null {
  const compact = text.replace(/\s/g, '')
  if (!compact) return null
  if (countScript(compact, [[0xac00, 0xd7af], [0x1100, 0x11ff]]) > 0) return 'ko'
  if (countScript(compact, [[0x3040, 0x30ff]]) > 0) return 'ja'
  if (countScript(compact, [[0x0600, 0x06ff]]) > 0) return 'ar'
  if (countScript(compact, [[0x0900, 0x097f]]) > 0) return 'hi'
  if (countScript(compact, [[0x0e00, 0x0e7f]]) > 0) return 'th'
  if (/日本語|日本人|日本|私|僕|先生|学生|会社|時間/.test(compact)) return 'ja'

  const han = countScript(compact, [[0x3400, 0x4dbf], [0x4e00, 0x9fff]])
  if (han * 10 > [...compact].length * 3) return 'zh'
  return detectLatinLanguage(text)
}
