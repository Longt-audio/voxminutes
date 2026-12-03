#!/usr/bin/env node
/**
 * 账户页远程开关回归：真实 React 页面 + 有状态 Tauri IPC mock。
 * 覆盖关闭/开启真实 IPC、客户端切页、整页重载、失败回滚与成功事件。
 * 用法：先启动 frontend dev server，再运行 node scripts/ui-remote-toggle.mjs。
 */
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdirSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const BASE = process.env.BASE || 'http://127.0.0.1:3118'
const PORT = Number(process.env.CDP_PORT || 9225)
const CHROME = process.env.CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome'
const PROFILE = join(tmpdir(), `vox-ui-remote-toggle-${process.pid}`)
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

const MOCK = `
window.__SET_CALLS = JSON.parse(localStorage.getItem('__mockSetCalls') || '[]');
window.__FEEDBACK_CALLS = [];
window.__CONFIG_EVENTS = Number(localStorage.getItem('__mockConfigEvents') || '0');
window.addEventListener('vox:remote-config-changed', function () {
  window.__CONFIG_EVENTS += 1;
  localStorage.setItem('__mockConfigEvents', String(window.__CONFIG_EVENTS));
});
window.__TAURI_INTERNALS__ = {
  metadata: { currentWindow: { label: 'main' }, currentWebview: { label: 'main' } },
  transformCallback: function (cb) { var id = Math.floor(Math.random()*1e9); window['_'+id]=cb; return id; },
  invoke: function (cmd, args) {
    switch (cmd) {
      case 'plugin:event|listen': return Promise.resolve(1);
      case 'plugin:event|unlisten': return Promise.resolve(null);
      case 'plugin:app|version': return Promise.resolve('0.2.2-test');
      case 'plugin:window|is_maximized': return Promise.resolve(false);
      case 'get_remote_enabled': {
        var saved = localStorage.getItem('__mockRemoteEnabled');
        return Promise.resolve(saved === null ? true : saved === 'true');
      }
      case 'set_remote_enabled': {
        window.__SET_CALLS.push({ cmd: cmd, args: args });
        localStorage.setItem('__mockSetCalls', JSON.stringify(window.__SET_CALLS));
        if (window.__FAIL_NEXT_SET) {
          window.__FAIL_NEXT_SET = false;
          return Promise.reject(new Error('injected settings save failure'));
        }
        localStorage.setItem('__mockRemoteEnabled', String(!!(args && args.enabled)));
        return Promise.resolve(null);
      }
      case 'get_remote_usage': return Promise.resolve({ name: 'test', credits: 100 });
      case 'get_remote_config': return Promise.resolve({ server_url: 'https://example.invalid', license: 'test' });
      case 'get_remote_ledger':
      case 'get_remote_usage_by_model':
      case 'get_remote_usage_tasks': return Promise.resolve({ items: [] });
      case 'submit_feedback':
        window.__FEEDBACK_CALLS.push(args);
        if (window.__FAIL_FEEDBACK) {
          window.__FAIL_FEEDBACK = false;
          return Promise.reject(new Error('injected feedback failure'));
        }
        return Promise.resolve(null);
      case 'collect_diag_log': return Promise.resolve('mock diagnostic log');
      case 'collect_manual_logs': return Promise.resolve('mock manual log');
      case 'get_log_dir': return Promise.resolve('C:\\logs');
      case 'plugin:dialog|open': return Promise.resolve(['C:\\private\\a.log']);
      case 'get_translation_engine': return Promise.resolve('opus');
      case 'get_downloadable_models':
      case 'sherpa_onnx_get_models': return Promise.resolve([]);
      case 'summary_get_config': return Promise.resolve(null);
      case 'list_remote_models': return Promise.resolve({ data: [], updated_at: 'test' });
      case 'api_get_recordings': return Promise.resolve([]);
      default: return Promise.resolve(null);
    }
  }
};
window.__TAURI__ = { core: { invoke: window.__TAURI_INTERNALS__.invoke } };
`

function rpc(ws, state, method, params) {
  const id = ++state.id
  return new Promise((resolve, reject) => {
    const onMsg = (event) => {
      const message = JSON.parse(event.data)
      if (message.id !== id) return
      ws.removeEventListener('message', onMsg)
      if (message.error) reject(new Error(JSON.stringify(message.error)))
      else resolve(message)
    }
    ws.addEventListener('message', onMsg)
    ws.send(JSON.stringify({ id, method, params }))
  })
}

async function evalJs(ws, state, expression) {
  const response = await rpc(ws, state, 'Runtime.evaluate', {
    expression,
    returnByValue: true,
    awaitPromise: true,
  })
  if (response.result?.exceptionDetails) {
    throw new Error(JSON.stringify(response.result.exceptionDetails))
  }
  return response.result?.result?.value
}

async function waitFor(ws, state, expression, label, timeoutMs = 12000) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    if (await evalJs(ws, state, expression)) return
    await sleep(100)
  }
  const actual = await evalJs(ws, state, `({ url: location.href, text: document.body?.innerText?.slice(0, 300) || '' })`).catch(() => null)
  throw new Error(`等待超时：${label}；实际=${JSON.stringify(actual)}`)
}

function pathExpression(path) {
  return `(location.pathname === ${JSON.stringify(path)} || location.pathname === ${JSON.stringify(path + '/')})`
}

async function navigate(ws, state, path) {
  const result = await rpc(ws, state, 'Page.navigate', { url: BASE + path })
  if (result.result?.errorText) throw new Error(`导航 ${path} 失败：${result.result.errorText}`)
  await waitFor(ws, state, pathExpression(path), `导航到 ${path}`)
}

async function waitForSwitch(ws, state, checked) {
  await waitFor(
    ws,
    state,
    `(() => { const el = document.querySelector('button[role="switch"]'); return !!el && el.getAttribute('aria-checked') === ${JSON.stringify(String(checked))} && !el.disabled })()`,
    `开关=${checked}`,
  )
}

async function clickSwitch(ws, state) {
  const clicked = await evalJs(ws, state, `(() => { const el = document.querySelector('button[role="switch"]'); if (!el) return false; el.click(); return true })()`)
  assert.equal(clicked, true, '必须找到账户页远程开关')
}

async function setNativeValue(ws, state, selector, value) {
  return evalJs(ws, state, `(() => {
    const el = document.querySelector(${JSON.stringify(selector)});
    if (!el) return false;
    const setter = Object.getOwnPropertyDescriptor(el.constructor.prototype, 'value').set;
    setter.call(el, ${JSON.stringify(value)});
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
    return true;
  })()`)
}

async function clickFeedbackSubmit(ws, state) {
  const clicked = await evalJs(ws, state, `(() => {
    const card = document.querySelector('textarea').parentElement;
    const button = card.querySelector('button.mt-3');
    if (!button) return false;
    button.click();
    return true;
  })()`)
  assert.equal(clicked, true, '必须找到反馈提交按钮')
}

async function snapshot(ws, state) {
  return evalJs(ws, state, `({
    calls: window.__SET_CALLS,
    events: window.__CONFIG_EVENTS,
    persisted: localStorage.getItem('__mockRemoteEnabled'),
    checked: document.querySelector('button[role="switch"]')?.getAttribute('aria-checked'),
  })`)
}

async function main() {
  const response = await fetch(BASE + '/account').catch((error) => {
    throw new Error(`dev server 不可达：${BASE}；${error.message}`)
  })
  assert.equal(response.ok, true, `dev server HTTP ${response.status}`)

  const chrome = spawn(CHROME, [
    '--headless=new',
    `--remote-debugging-port=${PORT}`,
    `--user-data-dir=${PROFILE}`,
    '--no-first-run',
    '--no-default-browser-check',
    '--disable-gpu',
    'about:blank',
  ], { stdio: 'ignore' })

  let ws
  const fatalErrors = []
  try {
    let version
    for (let i = 0; i < 40; i++) {
      try {
        version = await (await fetch(`http://127.0.0.1:${PORT}/json/version`)).json()
        break
      } catch { await sleep(250) }
    }
    assert.ok(version, '无头 Chrome CDP 必须就绪')
    const target = await (await fetch(`http://127.0.0.1:${PORT}/json/new?about:blank`, { method: 'PUT' })).json()
    ws = new WebSocket(target.webSocketDebuggerUrl)
    await new Promise((resolve, reject) => { ws.onopen = resolve; ws.onerror = reject })
    ws.addEventListener('message', (event) => {
      const message = JSON.parse(event.data)
      if (message.method === 'Runtime.exceptionThrown') {
        fatalErrors.push(JSON.stringify(message.params.exceptionDetails))
      }
    })

    const state = { id: 0 }
    await rpc(ws, state, 'Runtime.enable', {})
    await rpc(ws, state, 'Page.enable', {})
    await rpc(ws, state, 'Page.addScriptToEvaluateOnNewDocument', { source: MOCK })

    await navigate(ws, state, '/account')
    await waitForSwitch(ws, state, true)

    await clickSwitch(ws, state)
    await waitForSwitch(ws, state, false)
    let stateNow = await snapshot(ws, state)
    assert.deepEqual(stateNow.calls.map((call) => call.args.enabled), [false])
    assert.equal(stateNow.persisted, 'false')
    assert.equal(stateNow.events, 1)
    console.log('✅ 关闭真实调用 set_remote_enabled({enabled:false})，成功事件仅一次')

    await evalJs(ws, state, `document.querySelector('a[href^="/translate"]').click()`)
    await waitFor(ws, state, pathExpression('/translate'), '客户端切到翻译页')
    await evalJs(ws, state, `document.querySelector('a[href^="/account"]').click()`)
    await waitFor(ws, state, pathExpression('/account'), '客户端返回账户页')
    await waitForSwitch(ws, state, false)
    console.log('✅ 客户端切页往返仍保持关闭')

    await navigate(ws, state, '/account')
    await waitForSwitch(ws, state, false)
    console.log('✅ 整页重载仍从持久状态恢复关闭')

    await clickSwitch(ws, state)
    await waitForSwitch(ws, state, true)
    stateNow = await snapshot(ws, state)
    assert.deepEqual(stateNow.calls.map((call) => call.args.enabled), [false, true])
    assert.equal(stateNow.persisted, 'true')
    assert.equal(stateNow.events, 2)
    console.log('✅ 开启真实调用 set_remote_enabled({enabled:true})')

    await evalJs(ws, state, `window.__FAIL_NEXT_SET = true`)
    await clickSwitch(ws, state)
    await waitFor(
      ws,
      state,
      `window.__SET_CALLS.length === 3 && document.querySelector('button[role="switch"]')?.getAttribute('aria-checked') === 'true' && !document.querySelector('button[role="switch"]')?.disabled`,
      '失败 IPC 已返回且 UI 回滚',
    )
    stateNow = await snapshot(ws, state)
    assert.equal(stateNow.calls.length, 3)
    assert.equal(stateNow.calls[2].args.enabled, false)
    assert.equal(stateNow.persisted, 'true', '失败不得修改后端持久值')
    assert.equal(stateNow.events, 2, '失败不得广播保存成功事件')
    console.log('✅ IPC 失败回滚 UI、不修改持久值、不广播成功事件')

    // ── 反馈草稿与远程地址编辑态（同一账户页真实组件） ──
    await rpc(ws, state, 'DOM.enable', {})
    assert.equal(await setNativeValue(ws, state, 'textarea', 'unsubmitted feedback body'), true)
    assert.equal(await setNativeValue(ws, state, 'input[type="email"]', 'person@example.com'), true)
    assert.equal(await setNativeValue(ws, state, 'select', 'day'), true)
    await evalJs(ws, state, `(() => {
      const checkbox = document.querySelector('input[type="checkbox"]');
      if (checkbox.checked) checkbox.click();
      const fileCard = document.querySelector('input[type="file"]').parentElement;
      fileCard.nextElementSibling.querySelector('button').click();
    })()`)
    mkdirSync(PROFILE, { recursive: true })
    const screenshotPath = join(PROFILE, 'one-pixel.png')
    writeFileSync(screenshotPath, Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=', 'base64'))
    const documentNode = await rpc(ws, state, 'DOM.getDocument', { depth: -1 })
    const fileInput = await rpc(ws, state, 'DOM.querySelector', {
      nodeId: documentNode.result.root.nodeId,
      selector: 'input[accept="image/*"]',
    })
    await rpc(ws, state, 'DOM.setFileInputFiles', {
      nodeId: fileInput.result.nodeId,
      files: [screenshotPath],
    })
    await waitFor(
      ws,
      state,
      `document.querySelector('input[accept="image/*"]').parentElement.querySelectorAll('span').length > 1 && document.querySelector('textarea').parentElement.innerText.includes('a.log')`,
      '截图和手动日志路径已进入草稿',
    )
    console.log('✅ 正文/截图/联系方式/日志开关/范围/手动路径均已填入')

    await evalJs(ws, state, `document.querySelector('a[href^="/translate"]').click()`)
    await waitFor(ws, state, pathExpression('/translate'), '草稿测试切到翻译页')
    await evalJs(ws, state, `document.querySelector('a[href^="/account"]').click()`)
    await waitFor(ws, state, pathExpression('/account'), '草稿测试返回账户页')
    const preserved = await evalJs(ws, state, `({
      body: document.querySelector('textarea').value,
      contact: document.querySelector('input[type="email"]').value,
      range: document.querySelector('select').value,
      attach: document.querySelector('input[type="checkbox"]').checked,
      screenshotSpans: document.querySelector('input[accept="image/*"]').parentElement.querySelectorAll('span').length,
      hasManual: document.querySelector('textarea').parentElement.innerText.includes('a.log'),
    })`)
    assert.equal(preserved.body, 'unsubmitted feedback body')
    assert.equal(preserved.contact, 'person@example.com')
    assert.equal(preserved.range, 'day')
    assert.equal(preserved.attach, false)
    assert.ok(preserved.screenshotSpans > 1)
    assert.equal(preserved.hasManual, true)
    console.log('✅ 六类反馈草稿在真实客户端切页往返后全部保留')

    await evalJs(ws, state, `window.__FAIL_FEEDBACK = true`)
    await clickFeedbackSubmit(ws, state)
    await waitFor(ws, state, `window.__FEEDBACK_CALLS.length === 1`, '失败反馈请求已返回')
    assert.equal(await evalJs(ws, state, `document.querySelector('textarea').value`), 'unsubmitted feedback body')
    assert.equal(await evalJs(ws, state, `document.querySelector('input[type="email"]').value`), 'person@example.com')
    assert.equal(await evalJs(ws, state, `document.querySelector('textarea').parentElement.innerText.includes('a.log')`), true)
    assert.ok(await evalJs(ws, state, `document.querySelector('input[accept="image/*"]').parentElement.querySelectorAll('span').length`) > 1)
    console.log('✅ 提交失败不清正文、截图、联系方式或日志路径')

    await clickFeedbackSubmit(ws, state)
    await waitFor(ws, state, `window.__FEEDBACK_CALLS.length === 2 && document.querySelector('textarea').value === ''`, '成功反馈后清理')
    assert.equal(await evalJs(ws, state, `document.querySelector('input[type="email"]').value`), '')
    assert.equal(await evalJs(ws, state, `document.querySelector('textarea').parentElement.innerText.includes('a.log')`), false)
    console.log('✅ 只有提交成功后才清理本次反馈草稿')

    await evalJs(ws, state, `document.querySelector('button:has(svg.lucide-pencil)').click()`)
    assert.equal(await setNativeValue(ws, state, 'input.h-8.text-xs', 'https://draft.invalid'), true)
    await evalJs(ws, state, `document.querySelector('button:has(svg.lucide-refresh-cw)').click()`)
    await sleep(800)
    assert.equal(await evalJs(ws, state, `document.querySelector('input.h-8.text-xs')?.value`), 'https://draft.invalid')
    console.log('✅ 远程地址编辑中刷新数据不重挂载、不丢 draft')

    assert.deepEqual(fatalErrors, [], '页面不得有未捕获异常')
    console.log('✅ ui-remote-toggle 全部断言通过')
  } finally {
    if (ws) ws.close()
    if (chrome.exitCode === null && chrome.signalCode === null) {
      chrome.kill()
      await Promise.race([
        new Promise((resolve) => chrome.once('exit', resolve)),
        sleep(2000),
      ])
    }
    rmSync(PROFILE, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
  }
}

main().catch((error) => {
  console.error(`❌ ui-remote-toggle：${error.stack || error}`)
  process.exitCode = 1
})
