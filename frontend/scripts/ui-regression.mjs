// Run with npm run test:ui after npm run build. All IPC, files, and recordings are synthetic.
// No listening server or real gateway. Set CHROME to use an alternate Chromium binary.
import { chromium } from 'playwright-core'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
const root = fileURLToPath(new URL('../out', import.meta.url))
const dir = process.env.UI_SHOTS || fs.mkdtempSync(path.join(os.tmpdir(), 'vox-ui-'))
fs.mkdirSync(dir, { recursive: true })
console.log('Screenshots', dir)
const scale = Number(process.env.UI_SCALE || 1)
const b = await chromium.launch({
  ...(process.env.CHROME
    ? { executablePath: process.env.CHROME }
    : { channel: process.platform === 'win32' ? 'msedge' : 'chrome' }),
  headless: true,
})
const context = await b.newContext({
  viewport: { width: 1100, height: 700 },
  locale: 'zh-CN',
  deviceScaleFactor: scale,
})
const page = await context.newPage()
await context.route('**/*', (route) => {
  let url = new URL(route.request().url()),
    f = path.join(root, decodeURIComponent(url.pathname))
  if (url.hostname !== '127.0.0.1' || !f.startsWith(root + path.sep)) return route.abort()
  if (!fs.existsSync(f) && fs.existsSync(f + '.txt')) f += '.txt'
  if (fs.existsSync(f) && fs.statSync(f).isDirectory()) f = path.join(f, 'index.html')
  return fs.existsSync(f) ? route.fulfill({ path: f }) : route.fulfill({ status: 404 })
})
await page.addInitScript(() => {
  const rec = {
    id: 'sample',
    title: '产品设计周会',
    created_at: '2026-12-17T03:00:00Z',
    duration_ms: 1800000,
    status: 'completed',
    source: 'realtime',
    folder_path: '/sample',
    segments: [
      {
        id: 's1',
        text: '本周先完成界面验收。',
        start_ms: 0,
        end_ms: 3200,
        source: 'offline_asr',
        speaker: '1',
      },
      {
        id: 's2',
        text: '我来整理回归测试的结果。',
        start_ms: 4000,
        end_ms: 6900,
        source: 'offline_asr',
        speaker: '2',
      },
    ],
    audio_path: null,
  }
  // A representative catalogue fixture. These examples do not control live availability.
  const models = [
    { id: 'doubao-asr-file-2.0', protocol: 'doubao-file', display_name: '豆包录音识别 2.0', tags: ['中英混合'], languages: '中 / 英 / 粤等', price: 0.008888 },
    { id: 'qwen-audio-3.1-asr-flash-filetrans', protocol: 'qwen-filetrans', speaker_labels: true, display_name: 'Qwen-ASR 3.1', recommended: true, languages: '中 / 英 / 日 / 韩等', price: 0.2 / 60 },
    { id: 'deepgram-nova-3', protocol: 'deepgram-listen', display_name: 'Deepgram-ASR', languages: '英 / 中 / 日 / 韩 / 法 / 德等', price: 0.02064 },
    { id: 'mimo-v2.5-asr', protocol: 'mimo-chat', display_name: 'MIMO-ASR', languages: '中 / 英', language_codes: ['zh', 'en'], price: 0.005556 },
  ].map((m) => ({ ...m, mode: 'batch', kind: 'asr', price_unit: 'second' }))
  const fixture = new URL(location.href).searchParams.get('testModel')
  const streams = fixture ? [] : [
    { id: 'qwen-audio-3.1-asr-flash-streaming', display_name: 'Qwen-ASR-Streaming 3.1', recommended: false, price: 0.0066 },
    { id: 'doubao-asr-streaming-2.0', display_name: '豆包流式识别 2.0', recommended: true, price: 0.011112 },
    { id: 'future-opaque', display_name: 'Future Live', price: 0.007 },
    { id: 'mimo-v2.5-asr-streaming', display_name: 'MIMO-ASR-Streaming', price: 0.004167 },
  ].map((m) => ({ ...m, mode: 'streaming', kind: 'asr', languages: '中文 / 英文', price_unit: 'second' }))
  const values = {
    preview_untranscribed_recordings: { candidates: 1, enqueueable: 1, skipped: 0 },
    sherpa_onnx_get_models_directory: 'Models',
    get_startup_recovery_status: { phase: 'ready', pending: 0, failed: 0, completed: 0 },
    get_retranscription_queue: [],
    get_recording_state: { is_recording: false },
    api_get_settings: { 'welcome.disabled': true, 'onboarding.completed': true },
    get_remote_enabled: true,
    get_remote_config: { endpoint: 'https://example.invalid', enabled: true },
    api_get_transcript_config: fixture === 'local'
      ? { provider: 'sherpaonnx', model: 'sense-voice' }
      : { provider: 'remote-qwen3-asr', model: 'qwen3-asr-remote' },
    get_remote_model_choice: { asr: fixture === 'unknown' ? '' : location.search.includes('longModel=1') ? 'qwen-audio-3.1-asr-flash-streaming' : 'doubao-asr-streaming-2.0', asr_offline: 'doubao-asr-file-2.0' },
    get_remote_models: { asr_offline: 'doubao-asr-file-2.0' },
    get_translation_enabled: false,
    get_translation_engine: 'hymt2',
    sherpa_onnx_get_models: [{ name: 'sense-voice', status: 'Downloaded' }],
    get_downloadable_models: [],
    get_audio_devices: [
      { name: '麦克风', device_type: 'Input' },
      { name: '扬声器', device_type: 'Output' },
    ],
    get_default_audio_devices: { microphone: '麦克风', speaker: '扬声器' },
    get_playing_output_devices: [],
    list_remote_models: { data: [...models, ...streams] },
    api_get_recordings: [rec],
    api_get_recording: rec,
    api_get_recording_segments: { segments: [], total: 0, hasMore: false },
    'plugin:app|version': '0.2.4',
    'plugin:window|is_maximized': false,
    get_subtitle_segments: [],
  }
  window.__values = values
  window.events = {}
  window.emit = (e, payload) => {
    for (const id of window.events[e] || []) window['_' + id]({ event: e, payload, id })
  }
  window.__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'main' }, currentWebview: { label: 'main' } },
    transformCallback(cb) {
      const n = Math.floor(Math.random() * 1e8)
      window['_' + n] = cb
      return n
    },
    unregisterCallback() {},
    async invoke(cmd, args) {
      if (cmd === 'api_save_transcript') window.wroteTranscript = true
      if (cmd === 'api_get_recording') window.detailReads = (window.detailReads || 0) + 1
      if (cmd === 'plugin:fs|stat' && args.path === '/sample/ready.wav') {
        window.openedAudio = window.detailReads
        return { isFile: true, size: 8044 }
      }
      if (cmd === 'plugin:fs|read_file' && args.path === '/sample/ready.wav') {
        const bytes = new Uint8Array(8044)
        const view = new DataView(bytes.buffer)
        const tag = (offset, value) => bytes.set(new TextEncoder().encode(value), offset)
        tag(0, 'RIFF'); tag(8, 'WAVEfmt '); tag(36, 'data')
        for (const [i, v] of [[4, 8036], [16, 16], [24, 8000], [28, 8000], [40, 8000]]) view.setUint32(i, v, true)
        for (const [i, v] of [[20, 1], [22, 1], [32, 1], [34, 8]]) view.setUint16(i, v, true)
        bytes.fill(128, 44)
        return bytes.buffer
      }
      if (cmd === 'enqueue_untranscribed_recordings' || cmd === 'start_retranscription_command') {
        window.mockSubmission = { cmd, language: args.language }
        return cmd === 'enqueue_untranscribed_recordings' ? 1 : { meeting_id: 'sample', job_id: 'mock-job', message: 'ok' }
      }
      if (cmd === 'switch_asr_model') {
        window.lastSwitch = args.remoteAsrModel
        if (window.failSwitch) throw new Error('mock switch unavailable')
        return null
      }
      if (cmd === 'plugin:event|listen') {
        ;(window.events[args.event] ??= []).push(args.handler)
        return args.handler
      }
      return values[cmd] ?? null
    },
  }
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} }
  window.__TAURI__ = { core: { invoke: window.__TAURI_INTERNALS__.invoke } }
})
let errors = []
page.on('pageerror', (e) => {
  errors.push(e.message)
  console.log('error', page.url(), e.message.slice(0, 100))
})
const sleep = (ms) => page.waitForTimeout(ms)
const shot = async (name) => {
  await sleep(250)
  await page.screenshot({ path: path.join(dir, name + '.png'), animations: 'disabled', omitBackground: true })
}
const go = async (loc) => {
  await page.goto('http://127.0.0.1/' + loc)
  await sleep(420)
}
const live = (from, to) =>
  page.evaluate(
    ([from, to]) => {
      for (let i = from; i <= to; i++)
        emit('transcript-update', {
          sequence_id: i,
          text: '第 ' + i + ' 句，今天我们讨论录音体验和时间安排。',
          is_partial: false,
          audio_start_time: i * 3,
          audio_end_time: i * 3 + 2,
          duration: 2,
          source: 'local',
        })
    },
    [from, to],
  )

page.setDefaultTimeout(3200)
let checks = 0
function ok(c, label) {
  assert.ok(c, label)
  console.log('PASS', label)
  checks++
}
// Inspect real screenshot alpha, including portals rendered outside the app frame.
async function frameCheck(rounded, label) {
  const png = await page.screenshot({ omitBackground: true, animations: 'disabled' })
  const { corners, inside } = await page.evaluate(async (bytes) => {
    const image = await createImageBitmap(new Blob([Uint8Array.from(atob(bytes), (c) => c.charCodeAt(0))], { type: 'image/png' }))
    const { width, height } = image
    const ctx = new OffscreenCanvas(width, height).getContext('2d')
    ctx.drawImage(image, 0, 0)
    const alpha = (x, y) => ctx.getImageData(x, y, 1, 1).data[3]
    return {
      corners: [alpha(0, 0), alpha(width - 1, 0), alpha(0, height - 1), alpha(width - 1, height - 1)],
      inside: alpha(width / 2, height / 2),
    }
  }, png.toString('base64'))
  ok(inside === 255 && corners.every((v) => v === (rounded ? 0 : 255)), label + ' pixels ' + corners)
}

async function checkRecordingControls(compact) {
  const result = await page.locator('#recording-controls').evaluate((rail) => {
    const buttons = [...rail.querySelectorAll('button')]
    const [stop, , , translate] = buttons
    const bounds = (el) => el.getBoundingClientRect()
    const shape = (element) => {
      const { width, height } = bounds(element)
      const { borderRadius, paddingLeft, justifyContent } = getComputedStyle(element)
      return [width, height, borderRadius, paddingLeft, justifyContent]
    }
    const status = document.querySelector('[aria-controls="recording-controls"]').parentElement
    const children = [...status.children]
    const fits = (e) => e.scrollWidth <= e.clientWidth + 1
    return {
      stop: shape(stop),
      translate: shape(translate),
      fits: fits(rail) && buttons.every(fits) && fits(status) && fits(document.querySelector('[data-live-model]')),
      separate: children.every((e, i) => !i || bounds(children[i - 1]).right <= bounds(e).left + 1) &&
        buttons.every((e, i) => buttons.slice(0, i).every((other) => {
          const a = bounds(e), b = bounds(other)
          return a.left >= b.right || a.right <= b.left || a.top >= b.bottom || a.bottom <= b.top
        })),
    }
  })
  assert.deepEqual(result.stop, result.translate)
  ok(result.fits && result.separate, 'matching stop / translation controls without overflow, ' + (compact ? 'compact' : 'expanded'))
}

async function checkEnglishLayout() {
  // The smallest supported desktop size, a long model, and translation enabled.
  await go('?longModel=1')
  const start = page.getByRole('button', { name: 'Start Recording', exact: true })
  await start.click()
  const dialog = page.getByRole('dialog')
  await dialog.waitFor()
  await sleep(200)
  ok(await dialog.evaluate((e) => {
    const r = e.getBoundingClientRect()
    return r.bottom <= innerHeight && r.top >= 0 && e.scrollWidth <= e.clientWidth + 1 &&
      [...e.querySelectorAll('button')].filter((b) => b.classList.contains('bg-primary')).some((b) => {
        const rect = b.getBoundingClientRect()
        return rect.right <= r.right && rect.bottom <= r.bottom && b.scrollWidth <= b.clientWidth + 1
      })
  }), 'English setup actions fit at minimum size')
  await shot('en-setup')
  await page.keyboard.press('Escape')
  await dialog.waitFor({ state: 'hidden' })
  await page.evaluate(() => {
    __values.get_recording_state = { is_recording: true, active_duration: 97 }
    emit('recording-started', {})
  })
  await page.getByRole('button', { name: 'Translate', exact: true }).click()
  await page.getByRole('button', { name: 'Translating', exact: true }).waitFor()
  await page.mouse.move(2, 2)
  await page.evaluate(() => {
    const notes = [
      'Could we start with a quick update on the design review?',
      'We finished testing the two recording workflows this morning.',
      'The next group will try a mix of short notes and longer meetings.',
      'Please include a few recordings with more than one speaker.',
      'I’ll share the agenda and the sample files this afternoon.',
      'Let’s leave time at the end for questions and feedback.',
    ]
    notes.forEach((text, i) => emit('transcript-update', {
      text, sequence_id: i + 1, is_partial: false, audio_start_time: i * 12, audio_end_time: i * 12 + 8, source: 'local',
    }))
  })
  await sleep(200)
  ok((await page.locator('[data-live-model]').innerText()).includes('Streaming 3.1'), 'English long model')
  await checkRecordingControls(false)
  await shot('en-live')
  await page.locator('[aria-controls=recording-controls]').click()
  await page.mouse.move(2, 2)
  await sleep(200)
  await checkRecordingControls(true)
  await shot('en-compact')
  await go('account/')
  const file = page.getByLabel('Attach screenshot', { exact: true })
  await file.setInputFiles({ name: 'example '.repeat(30) + '.png', mimeType: 'image/png', buffer: await page.screenshot() })
  await page.getByText('Screenshot attached', { exact: true }).waitFor()
  ok(await file.evaluate((e) => {
    const card = e.closest('div.rounded-xl')
    return card && card.scrollWidth <= card.clientWidth + 1 &&
      [...card.querySelectorAll('button,select')].every((b) => b.getBoundingClientRect().right <= card.getBoundingClientRect().right)
  }), 'English feedback with a long attachment name fits')
  await shot('en-feedback')
  await page.getByText('Screenshot attached', { exact: true }).locator('..').getByRole('button', { name: 'Close' }).click()
}

async function themeChecks() {
  const mark = page.locator('header .spectrum-mark')
  const fill = () => mark.evaluate((e) => getComputedStyle(e).backgroundColor)
  ok((await fill()) === 'rgb(189, 64, 67)', 'deep red by default')
  await frameCheck(true, 'normal window')
  for (const maximized of [true, false]) {
    await page.evaluate((value) => {
      __values['plugin:window|is_maximized'] = value
      emit('tauri://resize', {})
    }, maximized)
    await page.waitForFunction((max) => document.documentElement.hasAttribute('data-maximized') === max, maximized)
    await frameCheck(!maximized, maximized ? 'maximized' : 'restored')
  }
  await go('settings/')
  await page.getByRole('button', { name: '外观', exact: true }).click()
  await shot('appearance')
  const ball = await page.context().newPage()
  ball.on('pageerror', (e) => errors.push(e.message))
  await ball.setViewportSize({ width: 56, height: 56 })
  await ball.goto('http://127.0.0.1/floating-ball.html')
  const colors = new Set()
  const selected = (value) => page.locator('input[name=palette][value=' + value + ']')
  for (const value of ['garnet', 'coral', 'teal', 'iris', 'blue']) {
    await selected(value).locator('..').click()
    await page.mouse.move(2, 2)
    await ball.waitForFunction((v) => document.documentElement.dataset.palette === v, value, { timeout: 2500 })
    const color = await fill()
    colors.add(color)
    const active = await selected(value).isChecked()
    const ballColor = await ball.locator('#ball').evaluate((e) => getComputedStyle(e).backgroundColor)
    ok(active && color === ballColor, 'main and floating recorder ' + value + ' ' + color)
    if (value === 'coral') assert.equal(color, 'rgb(255, 75, 75)')
    if (value === 'blue') assert.equal(color, 'rgb(24, 91, 226)')
    if (scale === 1) {
      await ball.screenshot({ path: path.join(dir, 'ball-' + value + '.png'), omitBackground: true })
      await shot('appearance-' + value)
    }
  }
  ok(colors.size === 5, 'five distinct themes')
  await go('settings/?tab=appearance')
  ok((await selected('blue').isChecked()) && (await fill()) === 'rgb(24, 91, 226)', 'preference survives reload')
  await selected('blue').press('ArrowRight')
  await page.waitForFunction(() => document.documentElement.dataset.palette === 'teal')
  ok(await selected('teal').isChecked(), 'keyboard selection')
  await ball.reload()
  ok(await ball.locator('html[data-palette=teal]').count(), 'new floating window reads preference')
  await page.evaluate(() => localStorage.setItem('voxminutes.appearance', 'unknown'))
  await go('settings/?tab=appearance')
  ok(await selected('garnet').isChecked(), 'invalid setting falls back to default')
  await page.evaluate(() => {
    Storage.prototype.setItem = () => { throw new Error('mock storage unavailable') }
  })
  await selected('iris').locator('..').click()
  ok(await page.getByText('颜色暂时只在当前窗口生效，无法保存到本机。').isVisible(), 'failed persistence is visible')
  await ball.close()
  await page.evaluate(() => localStorage.removeItem('voxminutes.appearance'))
}

async function earlyHistoryChecks() {
  for (const outcome of ['completed', 'recoverable', 'error', 'instant', 'away']) {
    await go('')
    await page.evaluate((mode) => {
      const rec = __values.api_get_recording
      rec.segments = [{ id: 'sample::a', source: 'realtime', text: '这是一段合成转录。', start_ms: 0, end_ms: 950 }]
      rec.status = 'saving_audio'
      rec.audio_path = null
      emit('recording-started', {})
      emit('recording-history-ready', { recording_id: 'sample' })
      window.finishAudio = () => {
        rec.status = ['recoverable', 'error'].includes(mode) ? mode : 'completed'
        if (rec.status === 'completed') rec.audio_path = '/sample/ready.wav'
        emit('recording-stopped', { recording_id: rec.id, status: rec.status, audio_path: rec.audio_path })
      }
      if (mode === 'instant') window.finishAudio()
    }, outcome)
    const transcript = page.getByText('这是一段合成转录。', { exact: false }).first()
    await transcript.waitFor({ timeout: 5000 })
    const offline = page.getByRole('button', { name: '离线识别', exact: true }).first()
    if (outcome !== 'instant') {
      ok(await page.getByText(/音频正在后台处理/).isVisible() && await offline.isDisabled()
        && await page.getByRole('button', { name: '删除', exact: true }).isDisabled()
        && !await page.evaluate(() => window.openedAudio), 'read transcript while audio is guarded')
      if (outcome === 'completed') await shot('history-saving')
      if (outcome === 'away') {
        await page.locator('a[href^="/translate"]').first().click()
        await page.waitForURL(/translate/)
        await page.evaluate(() => window.finishAudio())
        await page.getByText(/音频已保存，可回放或离线识别/).waitFor({ timeout: 4000 })
        await sleep(550)
        ok(page.url().includes('/translate'), 'completion notifies without stealing navigation')
        continue
      }
      await page.evaluate(() => window.finishAudio())
    }
    if (outcome === 'recoverable' || outcome === 'error') {
      await page.getByText(/音频尚未完成保存/).first().waitFor({ timeout: 4000 })
      ok(await transcript.isVisible() && await offline.isDisabled() && !await page.evaluate(() => window.openedAudio),
        'failed audio preserves text and never starts playback ' + outcome)
    } else {
      await page.getByRole('button', { name: '播放录音' }).waitFor({ timeout: 4000 })
      ok(await offline.isEnabled() && await page.evaluate(() => window.openedAudio >= 1 && !window.wroteTranscript),
        'audio available after scoped detail read without replacing transcript ' + outcome)
      if (outcome === 'completed') await shot('history-audio-ready')
    }
  }
}

try {
  await go('')
  await earlyHistoryChecks()
  await go('')
  await themeChecks()
  await go('')
  await shot('home')
  const palettes = ['coral', 'blue', 'teal', 'iris', 'garnet']
  const selectTheme = (value) => page.evaluate((v) => window.setVoxPalette(v), value)
  if (scale === 1) {
    for (const value of palettes) {
      await selectTheme(value)
      await shot('home-' + value)
    }
  }
  const start = page.getByRole('button', { name: '开始录音', exact: true })
  await start.click()
  await page.getByRole('dialog').waitFor()
  await shot('setup')
  await page.keyboard.press('Escape')
  await page.getByRole('dialog').waitFor({ state: 'hidden' })
  ok(await start.isVisible(), 'centered record action opens and dismisses setup')
  await page.evaluate(() => {
    __values.get_recording_state.is_recording = true
    __values.get_recording_state.active_duration = 144
    emit('recording-started', {})
  })
  await page.waitForFunction(() => window.events['transcript-update']?.length)
  await page.waitForFunction(() => window.events['audio-levels']?.length)
  await page.evaluate(() => emit('audio-levels', {
    levels: [
      { device_type: 'output', rms_level: 0.1, is_active: true },
      { device_type: 'input', rms_level: 0.05, is_active: true,
        spectrum: Array.from({ length: 64 }, (_, i) => (0.1 + Math.abs(Math.sin(i * 0.75))) * Math.sin(i / 5) ** 2 * 0.85) },
    ],
  }))
  await live(1, 42)
  const currentModel = page.locator('[data-live-model]')
  const modelSelect = page.locator('#live-asr')
  ok((await currentModel.innerText()) === '豆包流式识别 2.0' && (await modelSelect.inputValue()) === 'remote:doubao-asr-streaming-2.0',
    'show chosen streaming model instead of generic remote or first recommendation')
  await shot('live')
  await page.getByRole('button', { name: '已静音', exact: true }).click()
  await page.getByRole('button', { name: '静音', exact: true }).waitFor()
  ok(!(await page.getByText('当前仅录制系统声音，点此开启麦克风').count()), 'unmuting clears the mic hint')
  const scroller = page.locator('[role=region][tabindex="0"]').first()
  const distance = () => scroller.evaluate((e) => e.scrollHeight - e.clientHeight - e.scrollTop)
  ok((await distance()) < 2 && (await scroller.evaluate((e) => e.scrollTop > 200)), 'initial live follow')
  await scroller.evaluate((e) => {
    e.scrollTop = 330
  })
  await sleep(100)
  const pos = () => scroller.evaluate((e) => e.scrollTop)
  const previous = await pos()
  await live(43, 47)
  await sleep(150)
  ok(Math.abs((await pos()) - previous) < 1, 'append while reading')
  await page.getByRole('button', { name: '翻译', exact: true }).click()
  await page.evaluate(() => {
    emit('vad-speech-activity', { active: true })
    emit('translate-update', { sequence_id: 45, translated_text: 'Translation preview', is_partial: true })
    emit('transcript-update', { sequence_id: 47, text: '临时内容', is_partial: true, audio_start_time: 65 })
  })
  await sleep(120)
  ok(
    Math.abs((await pos()) - previous) < 1 && (await page.getByText('Translation preview').count()) === 1,
    'partial updates, VAD and translation stay put',
  )
  const jump = page.getByRole('button', { name: '5 条新内容' })
  await jump.waitFor()
  await page.mouse.move(2, 2)
  await shot('reading')
  const stop = page.getByRole('button', { name: '停止录音', exact: true })
  const bg = (control) => control.evaluate((e) => getComputedStyle(e).backgroundColor)
  const stopTint = await bg(stop)
  ok(stopTint.endsWith(', 0.08)') && (await bg(jump)) === 'rgb(255, 255, 255)', 'light stop and unread controls')
  if (scale === 1) {
    for (const value of palettes) {
      await selectTheme(value)
      await shot('reading-' + value)
      assert.equal(await bg(stop), stopTint)
      assert.equal(await bg(jump), 'rgb(255, 255, 255)')
      assert.equal(await pos(), previous)
    }
  }
  ok((await pos()) === previous, 'reader stays anchored after control updates')
  const collapse = page.getByRole('button', { name: '收起录音工具栏' })
  const expand = page.getByRole('button', { name: '展开录音工具栏' })
  const rail = page.locator('#recording-controls')
  const width = () => rail.evaluate((e) => e.clientWidth)
  await checkRecordingControls(false)
  const expandedWidth = await width()
  const viewTop = () => scroller.evaluate((e) => e.getBoundingClientRect().top)
  const originalTop = await viewTop()
  ok(expandedWidth > 145 && (await collapse.getAttribute('aria-expanded')) === 'true', 'recording tools start expanded')
  await collapse.click()
  await expand.waitFor()
  await page.mouse.move(2, 2)
  await sleep(200)
  ok((await width()) < expandedWidth / 2 && (await stop.isVisible()) && (await modelSelect.isVisible()) &&
    (await currentModel.innerText()).includes('豆包') && (await jump.isVisible()), 'collapse keeps model, stop and unread controls')
  ok(Math.abs((await viewTop()) - originalTop) <= 1, 'collapse keeps transcript viewport aligned')
  await checkRecordingControls(true)
  await shot('compact')
  if (scale === 1) {
    for (const value of palettes) {
      await selectTheme(value)
      await shot('compact-' + value)
    }
  }
  const pause = page.getByRole('button', { name: '暂停', exact: true })
  await pause.focus()
  await page.getByRole('tooltip', { name: '暂停' }).waitFor()
  ok((await page.locator('#live-translation-model').isVisible()) && (await page.getByRole('button', { name: '翻译中', exact: true }).getAttribute('aria-pressed')) === 'true',
    'keyboard tooltip and translation controls in compact mode')
  await page.setViewportSize({ width: 900, height: 600 })
  await sleep(150)
  ok(await page.locator('main').evaluate((e) => {
    const controls = e.querySelector('#recording-controls')
    return e.scrollWidth <= e.clientWidth + 1 && controls.scrollWidth <= controls.clientWidth + 1
  }), 'compact controls fit minimum window')
  await page.setViewportSize({ width: 1100, height: 700 })
  await expand.press('Enter')
  await collapse.waitFor()
  await sleep(150)
  ok((await width()) === expandedWidth && Math.abs((await pos()) - previous) < 1 && (await jump.isVisible()),
    'expand restores labels without jumping to latest')
  // A translation arriving above the viewport must keep the first visible text stationary.
  const lineTop = () =>
    page
      .getByText('第 10 句，今天我们讨论录音体验和时间安排。', { exact: true })
      .evaluate((e) => e.getBoundingClientRect().top)
  const priorTop = await lineTop()
  await page.evaluate(() =>
    emit('translate-update', {
      sequence_id: 2,
      translated_text: 'Translation before visible text',
      is_partial: false,
    }),
  )
  await sleep(140)
  ok(Math.abs((await lineTop()) - priorTop) <= 1, 'late translation above viewport preserves anchor')
  await jump.click()
  await sleep(150)
  ok((await distance()) < 2, 'click returns to latest')
  await live(48, 50)
  await sleep(120)
  ok((await distance()) < 2, 'resume follow')
  await scroller.evaluate((e) => {
    const sel = window.getSelection()
    const sentences = e.querySelectorAll('.transcript-line p')
    const range = document.createRange()
    range.setStart(sentences[sentences.length - 3].firstChild, 0)
    range.setEnd(sentences[sentences.length - 2].firstChild, 5)
    sel.removeAllRanges()
    sel.addRange(range)
  })
  await sleep(80)
  const selectionBefore = await page.evaluate(() => String(getSelection()))
  await live(47, 47)
  await live(51, 56)
  await sleep(180)
  ok(
    (await distance()) > 100 &&
      selectionBefore.length > 5 &&
      (await page.evaluate(() => String(getSelection()))) === selectionBefore,
    'text selection pauses follow',
  )
  await scroller.evaluate((e) => {
    getSelection().removeAllRanges()
    e.scrollTop = e.scrollHeight
  })
  await sleep(100)
  await live(57, 59)
  await sleep(130)
  ok((await distance()) < 2, 'manual return resumes follow')
  await page.evaluate(() =>
    localStorage.setItem('vox.lastRecordingWindow', JSON.stringify({ startMs: Date.now() })),
  )
  await modelSelect.selectOption('remote:qwen-audio-3.1-asr-flash-streaming')
  await page.waitForFunction(() => window.lastSwitch === 'qwen-audio-3.1-asr-flash-streaming')
  ok((await currentModel.innerText()) === 'Qwen-ASR-Streaming 3.1' &&
    (await currentModel.evaluate((e) => e.scrollWidth <= e.clientWidth + 1 && e.clientHeight > 20)), 'long model wraps after successful switch')
  await page.getByRole('button', { name: '信息展示' }).click()
  await page.getByText(/Qwen-ASR-Streaming 3.1 · qwen-audio-3.1-asr-flash-streaming/).first().waitFor()
  await page.setViewportSize({ width: 900, height: 600 })
  await sleep(180)
  ok(await page.locator('#recorder-info').evaluate((el) => {
    const r = el.getBoundingClientRect()
    return r.top >= 0 && r.bottom <= innerHeight && r.left >= 0 && r.right <= innerWidth
  }), 'session info remains on screen at minimum size')
  await shot('model-details')
  await page.setViewportSize({ width: 1100, height: 700 })
  await page.getByRole('button', { name: '信息展示' }).click()
  await page.evaluate(() => { window.failSwitch = true })
  await modelSelect.selectOption('remote:doubao-asr-streaming-2.0')
  await page.waitForFunction(() => window.lastSwitch === 'doubao-asr-streaming-2.0' && !document.querySelector('#live-asr').disabled)
  ok((await modelSelect.inputValue()) === 'remote:qwen-audio-3.1-asr-flash-streaming', 'failed switch preserves active model')
  await collapse.click()
  await page.locator('nav a[href^="/settings"]').click()
  await page.getByRole('button', { name: '外观', exact: true }).waitFor()
  await page.locator('nav a[href="/"]').click()
  await expand.waitFor()
  ok((await modelSelect.inputValue()) === 'remote:qwen-audio-3.1-asr-flash-streaming', 'session model and collapsed preference survive navigation')
  await page.evaluate(() => {
    __values.get_recording_state.is_recording = false
    emit('recording-stopped', {})
  })
  await start.waitFor()
  await page.evaluate(() => {
    __values.get_recording_state.is_recording = true
    emit('recording-started', {})
  })
  await collapse.waitFor()
  ok((await collapse.getAttribute('aria-expanded')) === 'true', 'next recording opens expanded')
  await page.evaluate(() => { window.failSwitch = false })
  await modelSelect.selectOption('remote:future-opaque')
  await page.waitForFunction(() => window.lastSwitch === 'future-opaque')
  ok((await currentModel.innerText()) === 'Future Live', 'catalog-only streaming ID without known vendor or suffix')
  for (const [fixture, name] of [['nocatalog', 'doubao-asr-streaming-2.0'], ['unknown', '未获取到远程模型名'], ['local', 'SenseVoice']]) {
    await go('?testModel=' + fixture)
    await page.evaluate(() => {
      __values.get_recording_state.is_recording = true
      emit('recording-started', {})
    })
    await currentModel.waitFor()
    ok((await currentModel.innerText()).includes(name), 'active model fallback ' + fixture)
    if (fixture === 'local') assert.ok(await modelSelect.isDisabled())
  }
  await go('account/')
  ok(
    (await page.locator('option[value=recording]').count()) === 1 && !errors.length,
    'recent recording feedback range after hydration',
  )
  ok(await page.getByRole('main').locator('textarea').first().evaluate((e) => {
    const section = e.closest('div.rounded-xl')
    return section && parseFloat(getComputedStyle(section).borderTopWidth) > 0
  }), 'feedback form grouped with a border')
  await shot('account')
  for (const loc of ['settings', 'translate', 'translate/models', 'tts']) {
    await go(loc + '/')
    if (loc === 'translate') {
      const panels = page.locator('[data-translation-panel]')
      ok(await panels.evaluateAll((els) => els.length === 2 && els.every((el) => {
        const style = getComputedStyle(el)
        return ['Top', 'Bottom', 'Right', 'Left'].every((edge) =>
          style['border' + edge + 'Style'] === 'solid' && parseFloat(style['border' + edge + 'Width']) >= 1)
      }) && els[0].getBoundingClientRect().right < els[1].getBoundingClientRect().left), 'translation uses two separately outlined panels')
      await panels.first().locator('textarea').fill('你好')
      await panels.first().locator('textarea').blur()
    }
    await shot(loc.replace('/', '-'))
    ok(!errors.length && !(await page.locator('body').innerText()).includes('页面出错'), 'render ' + loc)
  }
  await page.setViewportSize({ width: 900, height: 600 })
  await go('history/')
  await shot('history')
  await page.getByRole('button', { name: '批量离线转写' }).click()
  const dialog = page.getByRole('dialog')
  const checkDialog = async () =>
    dialog.evaluate((e) => {
      const r = e.getBoundingClientRect(),
        b = e.querySelector('button.bg-primary')?.getBoundingClientRect()
      return (
        r.top >= 0 &&
        r.bottom <= innerHeight &&
        b &&
        b.bottom <= innerHeight &&
        b.top > 0 &&
        e.scrollWidth <= e.clientWidth + 1
      )
    })
  await sleep(260)
  ok(await checkDialog(), 'bulk actions visible at minimum size')
  ok(await dialog.locator('button[aria-pressed]').evaluateAll((buttons) => {
    const cards = buttons.filter((b) => b.classList.contains('absolute'))
    return cards.length >= 4 && cards.every((b) => parseFloat(getComputedStyle(b.parentElement).borderTopWidth) > 0)
  }), 'model cards retain individual outlines')
  await shot('bulk')
  await frameCheck(true, 'dialog overlay')
  const checkLanguage = async (cmd, language) => {
    const selector = dialog.locator('select')
    await selector.selectOption(language)
    await dialog.locator('button.bg-primary').click()
    await page.waitForFunction(() => !!window.mockSubmission)
    assert.deepEqual(await page.evaluate(() => window.mockSubmission), { cmd, language })
    ok(true, cmd + ' receives ' + language)
  }
  await checkLanguage('enqueue_untranscribed_recordings', 'en')
  await sleep(230)
  await page.evaluate(() => {
    const old = {
      id: 'old',
      recording_id: 'sample',
      folder_path: '/sample',
      status: 'failed',
      result_status: 'recoverable',
      partial_result_path: '/demo/partial_recovery/old.json',
      created_at: '2026-01-01T00:00:00Z',
    }
    emit('retranscription-queue-updated', {
      jobs: [
        old,
        {
          ...old,
          id: 'new',
          status: 'completed',
          result_status: 'complete',
          created_at: '2026-01-02T00:00:00Z',
        },
      ],
    })
  })
  await sleep(100)
  ok((await page.getByText(/已有更新的识别结果/).count()) === 1, 'old recovery marked obsolete')
  ok(
    (await page.getByText('恢复本地输出', { exact: true }).count()) === 0 &&
      (await page.getByText('放弃恢复', { exact: true }).count()) === 1,
    'only explicit disposal on superseded output',
  )
  await shot('superseded')
  const appearanceLabels = {
    zh: '外观',
    'zh-Hant': '外觀',
    en: 'Appearance',
    ko: '모양',
    ja: '外観',
  }
  for (const [lang, label] of Object.entries({
    zh: '区分说话人',
    'zh-Hant': '區分說話者',
    en: 'Speaker labels',
    ko: '화자 구분',
    ja: '話者分離',
  })) {
    await page.evaluate(
      (lang) =>
        localStorage.setItem(
          'voxminutes-language',
          JSON.stringify({ state: { language: lang }, version: 0 }),
        ),
      lang,
    )
    if (lang === 'en') await checkEnglishLayout()
    await go('settings/')
    await page.getByRole('button', { name: appearanceLabels[lang], exact: true }).click()
    const choices = page.getByRole('radio')
    ok((await choices.count()) === 5 && (await choices.last().evaluate((e) => {
      const r = e.parentElement.getBoundingClientRect()
      return r.right <= innerWidth && r.bottom <= innerHeight
    })), 'theme picker fits ' + lang)
    await go('history/')
    await page.getByText('产品设计周会', { exact: true }).first().click()
    await sleep(200)
    const hdr = page.locator('header[data-tauri-drag-region]')
    const fits = await hdr.evaluate(
      (e) =>
        e.scrollWidth <= e.clientWidth + 1 &&
        e.firstElementChild.scrollWidth <= e.firstElementChild.clientWidth + 1,
    )
    if (!fits) await shot('nav-' + lang)
    ok(fits, 'navigation fits ' + lang)
    const offlineButton = page.locator('main header button[aria-describedby="offline-speaker-hint"]')
    const speakerHint = page.locator('#offline-speaker-hint')
    ok(await speakerHint.isVisible() && await offlineButton.isVisible() && await speakerHint.evaluate((hint) => {
      const button = hint.nextElementSibling
      const a = hint.getBoundingClientRect(), b = button.getBoundingClientRect()
      return a.right <= b.left && Math.abs(a.top + a.height / 2 - b.top - b.height / 2) < 2 &&
        b.bottom < 165 && hint.closest('header').scrollWidth <= hint.closest('header').clientWidth + 1
    }), 'compact history and speaker hint beside offline action ' + lang)
    if (lang === 'zh' || lang === 'en') await shot('history-selected-' + lang)
    await offlineButton.click()
    await sleep(240)
    ok(await checkDialog(), 'picker footer ' + lang)
    ok(
      (await dialog.getByText(label, { exact: true }).count()) === 3,
      '3 supported cards incl custom tags ' + lang,
    )
    if (lang === 'en') {
      await shot('en-picker')
      await checkLanguage('start_retranscription_command', 'ja')
    }
    if (lang === 'zh') {
      await shot('small')
      await page.setViewportSize({ width: 1100, height: 700 })
      const mimo = dialog.getByRole('button', { name: /MIMO-ASR/ })
      ok((await mimo.count()) === 1 && !(await mimo.getAttribute('aria-label')).includes('区分说话人') &&
        (await dialog.getByRole('button', { name: /Qwen-ASR/ }).count()) === 1, 'single Qwen and MiMo without unsupported speaker labels')
      const qwen = dialog.getByRole('button', { name: /Qwen-ASR/ })
      ok((await qwen.getAttribute('aria-label')).includes('0.20 积分/分钟') &&
        await qwen.locator('..').getByText('0.20 积分/分钟', { exact: true }).isVisible(), 'Qwen 3.1 offline displays 0.20 credits per minute')
      await mimo.click()
      await sleep(150)
      ok((await mimo.getAttribute('aria-pressed')) === 'true', 'MiMo selectable for offline recognition')
      await shot('picker')
      await page.setViewportSize({ width: 900, height: 600 })
      const remote = dialog.getByRole('button', { name: /Deepgram-ASR/ })
      await remote.click()
      await sleep(120)
      ok(
        (await remote.getAttribute('aria-pressed')) === 'true' && (await checkDialog()),
        'select cloud model after scrolling',
      )
      await page.keyboard.press('Escape')
      await sleep(220)
      await page.getByRole('button', { name: '离线识别', exact: true }).last().click()
      await page.getByRole('button', { name: '说话人1', exact: true }).click()
      const rename = page.getByRole('textbox', { name: '点击名字可重命名' })
      await rename.fill('主持人')
      await rename.press('Enter')
      await page.getByRole('button', { name: '主持人', exact: true }).waitFor()
      ok((await page.getByText('点击名字可重命名').count()) === 1, 'speaker rename in offline results')
      await shot('speakers')
    }
  }
  await page.setViewportSize({ width: 620, height: 285 })
  await go('subtitle-overlay.html')
  const overlay = (from, end, translated = false) =>
    page.evaluate(
      ([from, end, translated]) => {
        __values.get_subtitle_segments = Array.from({ length: end - from + 1 }, (_, idx) => ({
          sequence_id: from + idx,
          text: 'Sentence ' + (idx + from),
          translation: translated && idx < 8 ? 'Translation for this sentence' : null,
        }))
      },
      [from, end, translated],
    )
  await overlay(1, 45)
  await sleep(400)
  await page.locator('#content').evaluate((e) => (e.scrollTop = 700))
  await sleep(120)
  const reading = () =>
    page.evaluate(() => {
      const top = document.querySelector('#content').getBoundingClientRect().top
      const row = [...document.querySelectorAll('.segment')].find(
        (n) => n.getBoundingClientRect().bottom > top,
      )
      return [row.dataset.seq, row.getBoundingClientRect().top - top]
    })
  const anchor = await reading()
  const checkAnchor = async () => {
    const [row, y] = await reading()
    assert.equal(row, anchor[0])
    // Scroll positions are quantized to device pixels in Chromium.
    assert.ok(Math.abs(y - anchor[1]) <= 1, 'reader displaced by ' + (y - anchor[1]) + 'px')
  }
  await overlay(1, 49)
  await sleep(430)
  assert.deepEqual(await reading(), anchor)
  ok(true, 'overlay append')
  await overlay(4, 53, true)
  await sleep(440)
  await checkAnchor()
  for (let i = 5; i < 18; i++) {
    await overlay(i, i + 49, true)
    await page.waitForFunction((n) => document.querySelector('.segment')?.dataset.seq === String(n), i)
    await checkAnchor()
  }
  ok(true, 'overlay repeated eviction and translation')
  await overlay(30, 79)
  await page.waitForFunction(() => document.querySelector('.segment')?.dataset.seq === '30')
  ok(
    (await reading())[0] === '30' && (await page.locator('#content').evaluate((e) => e.scrollTop)) === 0,
    'evicted anchor keeps oldest available sentence visible',
  )
  await page.locator('#jump-latest').click()
  await sleep(120)
  ok(
    await page.locator('#content').evaluate((e) => e.scrollHeight - e.clientHeight - e.scrollTop < 2),
    'overlay resume follow',
  )
  assert.deepEqual(errors, [])
  console.log('verified', checks)
} catch (e) {
  await shot('failure')
  throw e
} finally {
  await b.close()
}
