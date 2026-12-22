// Redaction for console messages forwarded to the Rust log file.
//
// Only the copy sent over the `frontend_log` IPC is sanitized; the native
// console still receives the original arguments. This module is pure and has
// no Tauri/DOM imports so Node tests can exercise the exact helper the bridge
// uses.
//
// Two layers:
//   1. Structured values (`console.error('x', { transcript: '…' })`) are
//      rebuilt recursively; sensitive/content keys are replaced wholesale.
//   2. The final text is scanned again for credential shapes (Bearer/API
//      keys/JWTs) and `key=value` / JSON fields, so free-form strings produced
//      by Error.message or template literals cannot carry labelled content.

export const REDACTED_LOG_VALUE = '[redacted]'

const SECRET_KEY_WORDS = [
  'authorization',
  'api[_-]?key',
  'x-api-key',
  'license[_-]?key',
  'licen[cs]e',
  'auth[_-]?code',
  'redeem[_-]?code',
  'access[_-]?token',
  'refresh[_-]?token',
  'id[_-]?token',
  'session[_-]?token',
  'client[_-]?secret',
  'token',
  'secret',
  'password',
  'passwd',
  'pwd',
  'credential',
  'credentials',
  'cookie',
  'set-cookie',
]

const CONTENT_KEY_WORDS = [
  'transcript',
  'transcripts',
  'transcription',
  'transcriptions',
  'translation',
  'translations',
  'partial',
  'partials',
  'partialtranslation',
  'partialtranslations',
  'content',
  'contents',
  'segments',
  'segment',
  'summary',
  'summaries',
  'original',
  'translated',
  'sentence',
  'sentences',
  'utterance',
  'utterances',
  'prompt',
  'prompts',
  'response',
  'responses',
  'completion',
  'completions',
  'body',
  'raw[_-]?text',
  'asr[_-]?text',
  'final[_-]?text',
  'meeting[_-]?name',
  'meeting[_-]?title',
  'recording[_-]?title',
  'title',
  'message',
  'detail',
  'error',
  'reason',
  'text',
]

function normalizeKey(key: string): string {
  return key.toLowerCase().replace(/[\s_-]/g, '')
}

const SECRET_KEYS = new Set([
  'authorization',
  'apikey',
  'xapikey',
  'licensekey',
  'license',
  'licence',
  'authcode',
  'redeemcode',
  'accesstoken',
  'refreshtoken',
  'idtoken',
  'sessiontoken',
  'clientsecret',
  'token',
  'secret',
  'password',
  'passwd',
  'pwd',
  'credential',
  'credentials',
  'cookie',
  'setcookie',
])

const CONTENT_KEYS = new Set([
  'transcript',
  'transcripts',
  'transcription',
  'transcriptions',
  'translation',
  'translations',
  'partial',
  'partials',
  'partialtranslation',
  'partialtranslations',
  'content',
  'contents',
  'segments',
  'segment',
  'summary',
  'summaries',
  'original',
  'translated',
  'sentence',
  'sentences',
  'utterance',
  'utterances',
  'prompt',
  'prompts',
  'response',
  'responses',
  'completion',
  'completions',
  'body',
  'rawtext',
  'asrtext',
  'finaltext',
  'meetingname',
  'meetingtitle',
  'recordingtitle',
  'title',
  'message',
  'detail',
  'error',
  'reason',
  'text',
])

export function isSensitiveLogKey(key: string): boolean {
  const normalized = normalizeKey(key)
  return SECRET_KEYS.has(normalized) || CONTENT_KEYS.has(normalized)
}

const QUOTED_VALUE = String.raw`"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'`
const UNQUOTED_VALUE = String.raw`[^,;}\]]+`

function redactLabeledValues(input: string, keyWords: string[]): string {
  const keys = keyWords.join('|')
  // prefix boundary keeps `monkey: x` from matching the `key` alternative.
  const re = new RegExp(
    `(^|[^A-Za-z0-9_])(["']?)(${keys})\\2(\\s*[:=]\\s*)(${QUOTED_VALUE}|${UNQUOTED_VALUE})`,
    'gi'
  )
  return input.replace(re, (_match, prefix, quote, key, separator) =>
    `${prefix}${quote}${key}${quote}${separator}${REDACTED_LOG_VALUE}`
  )
}

/**
 * Sanitize a log string: credentials and labelled transcript/translation
 * content are replaced with `[redacted]`. Over-redaction is intentional.
 */
export function sanitizeLogText(input: string): string {
  let text = String(input)

  // Credential schemes and common token shapes.
  text = text.replace(/\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{4,}/gi, `$1 ${REDACTED_LOG_VALUE}`)
  text = text.replace(/\beyJ[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}\b/g, REDACTED_LOG_VALUE)
  text = text.replace(/\bsk-[A-Za-z0-9_-]{12,}\b/g, REDACTED_LOG_VALUE)
  text = text.replace(/(https?:\/\/)[^/\s:@]+:[^/\s@]+@/gi, `$1${REDACTED_LOG_VALUE}@`)

  // Secret fields first, then content fields. Quoted values are matched as a
  // whole; unquoted values run to the next delimiter (newlines included).
  text = redactLabeledValues(text, SECRET_KEY_WORDS)
  text = redactLabeledValues(text, CONTENT_KEY_WORDS)
  return text
}

function sanitizeStructured(value: unknown, seen: WeakSet<object>): unknown {
  if (typeof value === 'string') return sanitizeLogText(value)
  if (value === null || typeof value !== 'object') return value
  if (value instanceof Error) {
    return sanitizeLogText(`${value.name}: ${value.message}${value.stack ? `\n${value.stack}` : ''}`)
  }
  if (seen.has(value)) return '[circular]'
  seen.add(value)
  if (Array.isArray(value)) {
    return value.map((item) => sanitizeStructured(item, seen))
  }
  const output: Record<string, unknown> = {}
  for (const [key, item] of Object.entries(value as Record<string, unknown>)) {
    output[key] = isSensitiveLogKey(key) ? REDACTED_LOG_VALUE : sanitizeStructured(item, seen)
  }
  return output
}

function serializeArg(arg: unknown): string {
  if (typeof arg === 'string') return sanitizeLogText(arg)
  if (arg instanceof Error) return sanitizeStructured(arg, new WeakSet()) as string
  if (arg === null || typeof arg !== 'object') return String(arg)
  try {
    return JSON.stringify(sanitizeStructured(arg, new WeakSet()))
  } catch {
    return sanitizeLogText(String(arg))
  }
}

/**
 * Serialize and sanitize console arguments for the Rust log bridge, matching
 * the bridge's old join-with-space format but without credentials or content.
 */
export function sanitizeLogArgs(args: readonly unknown[]): string {
  try {
    return sanitizeLogText(args.map(serializeArg).join(' '))
  } catch {
    return sanitizeLogText(String(args))
  }
}
