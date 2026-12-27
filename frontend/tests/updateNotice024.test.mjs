import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { stripTypeScriptTypes } from 'node:module'
import { SETTINGS_MESSAGES } from '../src/i18n/areas/settings.ts'
import { pickLangSegment } from '../src/lib/langSegment.ts'
import { compareSemver } from '../src/lib/semver.ts'

const LANGS = ['en', 'zh', 'zh-Hant', 'ko', 'ja']

function readSource(relativePath) {
  return readFileSync(new URL(relativePath, import.meta.url), 'utf8')
}

/**
 * 提取 .tsx 文件中某个不含 JSX 的纯函数源码并执行（不做文本断言式的“替身实现”，直接跑真实代码）。
 */
function loadPureFunction(relativePath, functionName, endMarker) {
  const raw = readSource(relativePath)
  const start = raw.indexOf(`export function ${functionName}(`)
  assert.notEqual(start, -1, `missing export function ${functionName} in ${relativePath}`)
  const end = raw.indexOf(endMarker, start)
  assert.notEqual(end, -1, `missing end marker for ${functionName}`)
  const js = stripTypeScriptTypes(raw.slice(start, end), { mode: 'strip' }).replace(/\bexport\s+/g, '')
  return new Function(`${js}\nreturn ${functionName};`)()
}

/**
 * 在 Node 中直接执行真实的 useAppUpdater.ts（剥离类型、移除 import，注入 React hooks 运行时与 Tauri/guard mock）。
 */
function evaluateUseAppUpdaterModule(deps) {
  const raw = readSource('../src/hooks/useAppUpdater.ts')
  const stripped = stripTypeScriptTypes(raw, { mode: 'strip' })
  const js = stripped.replace(/^import[^\n]*(?:\r?\n|$)/gm, '').replace(/\bexport\s+/g, '')
  const paramNames = [
    'useCallback',
    'useEffect',
    'useRef',
    'useState',
    'check',
    'relaunch',
    'LATEST_DOWNLOAD_URL',
    'OFFICIAL_WEBSITE_URL',
    'compareSemver',
    'appUpdateGuard',
    'openExternalUrl',
  ]
  const paramValues = [
    deps.useCallback,
    deps.useEffect,
    deps.useRef,
    deps.useState,
    deps.check,
    deps.relaunch,
    deps.LATEST_DOWNLOAD_URL,
    deps.OFFICIAL_WEBSITE_URL,
    deps.compareSemver,
    deps.appUpdateGuard,
    deps.openExternalUrl,
  ]
  const factory = new Function(...paramNames, `${js}\nreturn { useAppUpdater, progressPercent, isSameAppVersion };`)
  return factory(...paramValues)
}

/**
 * 最小 React hooks 模拟器：支持 useState/useRef/useMemo/useCallback/useEffect 的插槽索引、依赖比较与卸载清理。
 * 只用于驱动真实的 useAppUpdater hook，不模拟 DOM。
 */
function createHookRuntime() {
  const slots = []
  let cursor = 0
  let pendingEffects = []
  let renderScheduled = false
  let unmounted = false
  let currentResult = null
  let latestHookFn = null
  let latestHookArg

  const scheduleRender = () => {
    if (!unmounted) renderScheduled = true
  }

  const hooksApi = {
    useRef(initial) {
      const i = cursor++
      if (!slots[i]) slots[i] = { kind: 'ref', value: { current: initial } }
      return slots[i].value
    },
    useState(initial) {
      const i = cursor++
      if (!slots[i]) {
        slots[i] = { kind: 'state', value: typeof initial === 'function' ? initial() : initial }
      }
      const slot = slots[i]
      const setState = (next) => {
        const value = typeof next === 'function' ? next(slot.value) : next
        if (!Object.is(slot.value, value)) {
          slot.value = value
          scheduleRender()
        }
      }
      return [slot.value, setState]
    },
    useMemo(factory, deps) {
      const i = cursor++
      const prev = slots[i]
      const changed =
        !prev ||
        !deps ||
        !prev.deps ||
        deps.length !== prev.deps.length ||
        deps.some((d, idx) => !Object.is(d, prev.deps[idx]))
      if (changed) slots[i] = { kind: 'memo', value: factory(), deps }
      return slots[i].value
    },
    useCallback(fn, deps) {
      return hooksApi.useMemo(() => fn, deps)
    },
    useEffect(fn, deps) {
      const i = cursor++
      const prev = slots[i]
      const changed =
        !prev ||
        !deps ||
        !prev.deps ||
        deps.length !== prev.deps.length ||
        deps.some((d, idx) => !Object.is(d, prev.deps[idx]))
      if (changed) {
        slots[i] = { kind: 'effect', deps, cleanup: prev?.cleanup }
        pendingEffects.push({ index: i, fn })
      }
    },
  }

  function renderOnce(hookFn, hookArg) {
    cursor = 0
    currentResult = hookFn(hookArg)
  }

  function flush() {
    if (unmounted) return
    let guard = 0
    do {
      renderScheduled = false
      renderOnce(latestHookFn, latestHookArg)
      while (pendingEffects.length > 0) {
        const batch = pendingEffects
        pendingEffects = []
        for (const { index, fn } of batch) {
          const slot = slots[index]
          if (slot.cleanup) slot.cleanup()
          const cleanup = fn()
          slot.cleanup = typeof cleanup === 'function' ? cleanup : undefined
        }
        if (renderScheduled) {
          renderScheduled = false
          renderOnce(latestHookFn, latestHookArg)
        }
      }
      guard++
      if (guard > 50) throw new Error('hook render did not settle within 50 passes')
    } while (renderScheduled || pendingEffects.length > 0)
  }

  return {
    hooksApi,
    get current() {
      return currentResult
    },
    mount(hookFn, hookArg) {
      latestHookFn = hookFn
      latestHookArg = hookArg
      flush()
    },
    flush,
    async tick() {
      // 连续推进若干轮微任务/宏任务，确保 async hook 函数内的 await 链执行到位
      for (let i = 0; i < 5; i++) {
        await new Promise((resolve) => setImmediate(resolve))
        flush()
      }
    },
    unmount() {
      if (unmounted) return
      unmounted = true
      for (const slot of slots) {
        if (slot && slot.kind === 'effect' && slot.cleanup) {
          slot.cleanup()
          slot.cleanup = undefined
        }
      }
      pendingEffects = []
    },
  }
}

function deferred() {
  let resolve
  let reject
  const promise = new Promise((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

function makeGuardMock(overrides = {}) {
  const calls = { begin: 0, recheck: 0, end: 0 }
  let locked = false
  const mock = {
    calls,
    get locked() {
      return locked
    },
    begin: async () => {
      calls.begin++
      if (overrides.beginImpl) return overrides.beginImpl(mock)
      if (locked) return { ok: false, blockers: ['update_in_progress'] }
      locked = true
      return { ok: true, mode: 'backend' }
    },
    recheck: async () => {
      calls.recheck++
      if (overrides.recheckImpl) return overrides.recheckImpl()
      return { ok: true }
    },
    end: async () => {
      calls.end++
      locked = false
    },
  }
  return mock
}

function makeUpdateResource(opts = {}) {
  const { version = '0.2.4', available = true, body = null, downloadImpl, installImpl, onEvent } = opts
  const calls = { download: 0, install: 0, close: 0 }
  const res = {
    available,
    version,
    body,
    calls,
    download: async (cb) => {
      calls.download++
      onEvent?.('download')
      if (downloadImpl) {
        await downloadImpl(cb, res)
        return
      }
      cb?.({ event: 'Started', data: { contentLength: 200 } })
      cb?.({ event: 'Progress', data: { chunkLength: 200 } })
    },
    install: async () => {
      calls.install++
      onEvent?.('install')
      if (installImpl) await installImpl()
    },
    close: async () => {
      calls.close++
    },
  }
  return res
}

// 每次 hook 渲染都通过转发器调用当前 runtime 的 hooksApi，避免闭包绑定顺序问题
function createBoundUpdaterHarness(options = {}) {
  let activeHooks = null
  const forward = (name) => (...args) => activeHooks[name](...args)
  const guard = options.guard ?? makeGuardMock()
  const events = options.events ?? []
  let checkCount = 0
  let relaunchCount = 0
  const checkQueue = options.checkQueue ?? []

  const check = async () => {
    checkCount++
    events.push('check')
    if (options.checkImpl) return options.checkImpl(checkCount)
    if (checkQueue.length === 0) throw new Error(`unexpected extra check() call #${checkCount}`)
    const next = checkQueue.shift()
    if (next && typeof next.then === 'function') return next
    if (typeof next === 'function') return next()
    if (next instanceof Error) throw next
    return next
  }
  const relaunch = async () => {
    relaunchCount++
    events.push('relaunch')
  }

  const deps = {
    useCallback: forward('useCallback'),
    useEffect: forward('useEffect'),
    useRef: forward('useRef'),
    useState: forward('useState'),
    check,
    relaunch,
    LATEST_DOWNLOAD_URL: 'https://example.invalid/latest.exe',
    OFFICIAL_WEBSITE_URL: 'https://example.invalid/',
    compareSemver,
    appUpdateGuard: guard,
    openExternalUrl: async () => {},
  }
  const mod = evaluateUseAppUpdaterModule(deps)
  const runtime = createHookRuntime()
  activeHooks = runtime.hooksApi
  runtime.mount(mod.useAppUpdater, options.hookOptions)
  return {
    runtime,
    mod,
    guard,
    events,
    get checkCount() {
      return checkCount
    },
    get relaunchCount() {
      return relaunchCount
    },
    unmount() {
      runtime.unmount()
    },
  }
}

test('isSameAppVersion matches v-prefix and semver, rejects prerelease mismatch and empty values', () => {
  const { isSameAppVersion } = createBoundUpdaterHarness().mod
  assert.equal(isSameAppVersion('0.2.4', '0.2.4'), true)
  assert.equal(isSameAppVersion('v0.2.4', '0.2.4'), true)
  assert.equal(isSameAppVersion('0.2.4', '0.2.3'), false)
  assert.equal(isSameAppVersion('0.2.4-rc.1', '0.2.4'), false)
  assert.equal(isSameAppVersion('0.2.4', ''), false)
  assert.equal(isSameAppVersion('not-semver', 'other'), false)
})

test('progressPercent keeps determinate and indeterminate progress semantics', () => {
  const { progressPercent } = createBoundUpdaterHarness().mod
  assert.equal(progressPercent(50, 200), 25)
  assert.equal(progressPercent(10, undefined), null)
  assert.equal(progressPercent(0, 0), null)
  assert.equal(progressPercent(300, 200), 100)
})

test('useAppUpdater happy path: lock -> download(progress) -> recheck -> install -> relaunch, no leaked lock', async () => {
  const events = []
  const u = makeUpdateResource({
    version: '0.2.4',
    body: '中文说明|English notes|한국어|日本語',
    onEvent: (name) => events.push(name),
  })
  const guard = makeGuardMock()
  const h = createBoundUpdaterHarness({ events, guard, checkQueue: [u] })
  try {
    assert.equal(h.runtime.current.phase.kind, 'idle')
    await h.runtime.current.checkNow()
    h.runtime.flush()
    assert.equal(h.runtime.current.phase.kind, 'available')
    assert.equal(h.runtime.current.phase.version, '0.2.4')
    assert.equal(h.runtime.current.phase.notes, u.body)

    await h.runtime.current.installNow('0.2.4')
    h.runtime.flush()
    assert.equal(h.runtime.current.phase.kind, 'installing')
    assert.equal(u.calls.download, 1)
    assert.equal(u.calls.install, 1)
    assert.equal(h.relaunchCount, 1)
    // 进程未因 relaunch mock 退出时也必须释放后端锁，不能遗留 update_in_progress 锁
    assert.equal(guard.calls.end, 1)
    assert.equal(guard.locked, false)
    assert.equal(u.calls.close, 0, 'mounted hook still holds resource until unmount or replacement')
    const seq = ['download', 'install', 'relaunch']
    assert.deepEqual(events.filter((e) => seq.includes(e)), seq)
    assert.equal(guard.calls.recheck, 1)
  } finally {
    h.unmount()
    h.runtime.flush()
  }
})

test('useAppUpdater installNow is single-flight: double click runs once and blocks concurrent checkNow', async () => {
  const gate = deferred()
  const u = makeUpdateResource({
    version: '0.2.4',
    downloadImpl: async (cb) => {
      cb?.({ event: 'Started', data: { contentLength: 1000 } })
      await gate.promise
      cb?.({ event: 'Progress', data: { chunkLength: 1000 } })
    },
  })
  const guard = makeGuardMock()
  const h = createBoundUpdaterHarness({ guard, checkQueue: [u, u] })

  await h.runtime.current.checkNow()
  h.runtime.flush()

  const p1 = h.runtime.current.installNow('0.2.4')
  const p2 = h.runtime.current.installNow('0.2.4')
  await h.runtime.tick()

  assert.equal(u.calls.download, 1, 'second click must not start a second download')
  assert.equal(guard.calls.begin, 1, 'only one guard session begin')
  assert.equal(h.runtime.current.phase.kind, 'downloading')

  // 下载中调用 checkNow 不得替换或关闭正在下载的资源
  await h.runtime.current.checkNow()
  h.runtime.flush()
  assert.equal(h.checkCount, 1, 'checkNow is ignored during active download')
  assert.equal(u.calls.close, 0)

  gate.resolve()
  await Promise.all([p1, p2])
  h.runtime.flush()
  assert.equal(u.calls.install, 1)
  assert.equal(h.relaunchCount, 1)
  assert.equal(guard.calls.end, 1)
  assert.equal(guard.locked, false)
  h.unmount()
})

test('useAppUpdater re-checks instead of installing when expected version differs from fetched resource', async () => {
  const oldU = makeUpdateResource({ version: '0.2.3' })
  const newU = makeUpdateResource({ version: '0.2.4' })
  const guard = makeGuardMock()
  const h = createBoundUpdaterHarness({ guard, checkQueue: [oldU, newU] })

  await h.runtime.current.checkNow()
  h.runtime.flush()
  assert.equal(h.runtime.current.phase.version, '0.2.3')

  await h.runtime.current.installNow('0.2.4')
  h.runtime.flush()
  assert.equal(oldU.calls.download, 0, 'mismatched old resource must not be downloaded')
  assert.equal(oldU.calls.install, 0)
  assert.equal(guard.calls.begin, 0, 'must not acquire lock to install a mismatched version')
  assert.ok(oldU.calls.close >= 1, 'stale resource is closed before re-check')
  assert.equal(h.checkCount, 2, 're-checked signed manifest after mismatch')
  assert.equal(h.runtime.current.phase.kind, 'available')
  assert.equal(h.runtime.current.phase.version, '0.2.4')

  await h.runtime.current.installNow('0.2.4')
  assert.equal(newU.calls.install, 1)
  assert.equal(h.relaunchCount, 1)
  h.unmount()
})

test('useAppUpdater concurrent checkNow: late older result cannot overwrite newer one or leak its resource', async () => {
  const d1 = deferred()
  const d2 = deferred()
  const oldU = makeUpdateResource({ version: '0.2.3' })
  const newU = makeUpdateResource({ version: '0.2.4' })
  const h = createBoundUpdaterHarness({ checkImpl: (n) => (n === 1 ? d1.promise : d2.promise) })

  const p1 = h.runtime.current.checkNow()
  const p2 = h.runtime.current.checkNow()
  h.runtime.flush()
  assert.equal(h.runtime.current.phase.kind, 'checking')

  d2.resolve(newU)
  await p2
  h.runtime.flush()
  assert.equal(h.runtime.current.phase.kind, 'available')
  assert.equal(h.runtime.current.phase.version, '0.2.4')

  d1.resolve(oldU)
  await p1
  h.runtime.flush()
  assert.equal(h.runtime.current.phase.version, '0.2.4', 'stale check result must not overwrite newer result')
  assert.equal(oldU.calls.close, 1, 'discarded stale Update resource is closed')
  assert.equal(newU.calls.close, 0, 'active Update resource must not be closed')
  h.unmount()
})

test('useAppUpdater never releases a lock it does not own when begin is rejected', async () => {
  const u = makeUpdateResource({ version: '0.2.4' })
  const guard = makeGuardMock({
    beginImpl: async () => ({ ok: false, blockers: ['recovering'] }),
  })
  const h = createBoundUpdaterHarness({ guard, checkQueue: [u] })

  await h.runtime.current.checkNow()
  h.runtime.flush()
  await h.runtime.current.installNow('0.2.4')
  h.runtime.flush()

  assert.equal(h.runtime.current.phase.kind, 'blocked')
  assert.deepEqual([...h.runtime.current.phase.blockers], ['recovering'])
  assert.equal(guard.calls.end, 0, 'rejected begin owns nothing and must not call end()')
  assert.equal(u.calls.download, 0)
  h.unmount()
})

test('useAppUpdater pre-install recheck failure releases own lock and does not install', async () => {
  const u = makeUpdateResource({ version: '0.2.4' })
  const guard = makeGuardMock({
    recheckImpl: async () => ({ ok: false, blockers: ['owner_lost'], message: 'owner lost' }),
  })
  const h = createBoundUpdaterHarness({ guard, checkQueue: [u] })

  await h.runtime.current.checkNow()
  await h.runtime.current.installNow('0.2.4')
  h.runtime.flush()

  assert.equal(h.runtime.current.phase.kind, 'blocked')
  assert.deepEqual([...h.runtime.current.phase.blockers], ['owner_lost'])
  assert.equal(u.calls.download, 1)
  assert.equal(u.calls.install, 0)
  assert.equal(h.relaunchCount, 0)
  assert.equal(guard.calls.end, 1)
  assert.equal(guard.locked, false)
  h.unmount()
})

test('useAppUpdater download failure releases lock and installNow can be retried successfully', async () => {
  let downloadAttempts = 0
  const u = makeUpdateResource({
    version: '0.2.4',
    downloadImpl: async () => {
      downloadAttempts++
      if (downloadAttempts === 1) throw new Error('synthetic network drop')
    },
  })
  const guard = makeGuardMock()
  const h = createBoundUpdaterHarness({ guard, checkQueue: [u] })

  await h.runtime.current.checkNow()
  await h.runtime.current.installNow('0.2.4')
  h.runtime.flush()

  assert.equal(h.runtime.current.phase.kind, 'error')
  assert.equal(h.runtime.current.phase.stage, 'update')
  assert.match(h.runtime.current.phase.message, /synthetic network drop/)
  assert.equal(guard.calls.end, 1)
  assert.equal(guard.locked, false, 'lock released after download failure')
  assert.equal(u.calls.install, 0)

  await h.runtime.current.installNow('0.2.4')
  h.runtime.flush()
  assert.equal(downloadAttempts, 2, 'retry re-runs download on the pending Update')
  assert.equal(u.calls.install, 1)
  assert.equal(h.relaunchCount, 1)
  assert.equal(guard.locked, false)
  h.unmount()
})

test('useAppUpdater check failure surfaces check-stage error and checkNow retry recovers', async () => {
  const u = makeUpdateResource({ version: '0.2.4' })
  let fail = true
  const h = createBoundUpdaterHarness({
    checkImpl: async () => {
      if (fail) throw new Error('manifest unreachable')
      return u
    },
  })
  await h.runtime.current.checkNow()
  h.runtime.flush()
  assert.equal(h.runtime.current.phase.kind, 'error')
  assert.equal(h.runtime.current.phase.stage, 'check')

  fail = false
  await h.runtime.current.checkNow()
  h.runtime.flush()
  assert.equal(h.runtime.current.phase.kind, 'available')
  assert.equal(h.runtime.current.phase.version, '0.2.4')
  h.unmount()
})

test('useAppUpdater installNow without prior resource re-checks instead of dead-ending', async () => {
  const u = makeUpdateResource({ version: '0.2.4' })
  const h = createBoundUpdaterHarness({ checkQueue: [u] })
  await h.runtime.current.installNow('0.2.4')
  h.runtime.flush()
  assert.equal(h.checkCount, 1)
  assert.equal(h.guard.calls.begin, 0)
  assert.equal(h.runtime.current.phase.kind, 'available')
  assert.equal(h.runtime.current.phase.version, '0.2.4')
  h.unmount()
})

test('useAppUpdater unmount during download does not close resource mid-flight and never leaks lock', async () => {
  const gate = deferred()
  const u = makeUpdateResource({
    version: '0.2.4',
    downloadImpl: async () => {
      await gate.promise
      throw new Error('synthetic failure after unmount')
    },
  })
  const guard = makeGuardMock()
  const h = createBoundUpdaterHarness({ guard, checkQueue: [u] })

  await h.runtime.current.checkNow()
  h.runtime.flush()
  const p = h.runtime.current.installNow('0.2.4')
  await h.runtime.tick()
  assert.equal(h.runtime.current.phase.kind, 'downloading')
  assert.equal(u.calls.download, 1)

  h.unmount()
  assert.equal(u.calls.close, 0, 'unmount must NOT close Update while download is still running')
  assert.equal(guard.calls.end, 0)

  gate.resolve()
  await p
  h.runtime.flush()
  assert.equal(guard.calls.end, 1, 'in-flight session releases its lock once it settles after unmount')
  assert.equal(guard.locked, false)
  assert.equal(u.calls.close, 1, 'Update resource released after the unmounted flow ends')
})

test('useAppUpdater unmount during install does not interrupt install and still cleans up lock/resource', async () => {
  const installGate = deferred()
  const u = makeUpdateResource({
    version: '0.2.4',
    installImpl: async () => {
      await installGate.promise
    },
  })
  const guard = makeGuardMock()
  const h = createBoundUpdaterHarness({ guard, checkQueue: [u] })

  await h.runtime.current.checkNow()
  h.runtime.flush()
  const p = h.runtime.current.installNow('0.2.4')
  await h.runtime.tick()
  assert.equal(h.runtime.current.phase.kind, 'installing')
  assert.equal(u.calls.install, 1)

  h.unmount()
  assert.equal(u.calls.close, 0, 'unmount must not close Update mid-install')
  installGate.resolve()
  await p
  assert.equal(h.relaunchCount, 1)
  assert.equal(guard.calls.end, 1)
  assert.equal(guard.locked, false)
  assert.equal(u.calls.close, 1)
})

test('shouldApplyNoticeUpdate guards by request generation, updated_at and lets withdrawals through', () => {
  const shouldApply = loadPureFunction(
    '../src/components/ImportantNoticeBanner.tsx',
    'shouldApplyNoticeUpdate',
    '/** 重要信息推送横幅'
  )
  const prev = { text: '中|EN', updated_at: '2026-12-27T09:00:00Z' }

  // 旧代次请求即使 updated_at 更新也不允许覆盖
  assert.equal(
    shouldApply(prev, { text: '新|New', updated_at: '2026-12-27T10:00:00Z' }, 3, 4),
    false
  )
  // 最新一代请求，但 updated_at 严格更旧（后端副本延迟等）→ 不覆盖非空内容
  assert.equal(
    shouldApply(prev, { text: '旧|Old', updated_at: '2026-12-27T08:59:59Z' }, 5, 5),
    false
  )
  // 相同时区偏移解析相等 → 允许（例如仅文本调整或刷新）
  assert.equal(
    shouldApply(prev, { text: '中改|EN2', updated_at: '2026-12-27T17:00:00+08:00' }, 5, 5),
    true
  )
  // 更新 updated_at → 允许
  assert.equal(
    shouldApply(prev, { text: '新|New', updated_at: '2026-12-27T09:00:01Z' }, 5, 5),
    true
  )
  // 撤回（空 text）在最新一代请求中始终生效，即使 updated_at 较旧或缺失
  assert.equal(shouldApply(prev, { text: '   ', updated_at: '2026-12-27T01:00:00Z' }, 5, 5), true)
  assert.equal(shouldApply(prev, { text: '', updated_at: '' }, 5, 5), true)
  // 撤回不能被旧代次响应反转
  assert.equal(shouldApply(null, { text: '旧|Old' }, 4, 5), false)
  // prev 为 null 或 updated_at 无法解析时按最新代次放行
  assert.equal(shouldApply(null, { text: 'A|B', updated_at: '' }, 2, 2), true)
  assert.equal(shouldApply(prev, { text: 'B|C', updated_at: 'not-a-date' }, 2, 2), true)
})

test('local segmentation covers 4-segment notes (zh-Hant fallback), 5-segment and single segment', () => {
  const four = '简体中文说明|English notes|한국어 안내|日本語の説明'
  assert.equal(pickLangSegment(four, 'zh'), '简体中文说明')
  assert.equal(pickLangSegment(four, 'en'), 'English notes')
  assert.equal(pickLangSegment(four, 'ko'), '한국어 안내')
  assert.equal(pickLangSegment(four, 'ja'), '日本語の説明')
  assert.equal(pickLangSegment(four, 'zh-Hant'), '简体中文说明', '四段无繁中段时回退简体而非英文')

  const five = '简体中文公告|English notice|한국어 공지|日本語のお知らせ|繁體中文公告'
  assert.equal(pickLangSegment(five, 'zh'), '简体中文公告')
  assert.equal(pickLangSegment(five, 'en'), 'English notice')
  assert.equal(pickLangSegment(five, 'ko'), '한국어 공지')
  assert.equal(pickLangSegment(five, 'ja'), '日本語のお知らせ')
  assert.equal(pickLangSegment(five, 'zh-Hant'), '繁體中文公告')

  const single = 'Single-language release notes without separators'
  for (const lang of LANGS) {
    assert.equal(pickLangSegment(single, lang), single, `${lang} keeps single-segment text`)
  }

  // 模拟公告五段原文：切语言无需重新拉接口即可切换显示，且撤下后为空
  for (const lang of LANGS) {
    assert.notEqual(pickLangSegment(five, lang), '', `${lang} segment non-empty`)
  }
})

test('settings i18n: all 5 locales have identical keys and localized update/retry labels', () => {
  const baseKeys = Object.keys(SETTINGS_MESSAGES.en).sort()
  for (const lang of LANGS) {
    assert.deepEqual(Object.keys(SETTINGS_MESSAGES[lang]).sort(), baseKeys, `${lang} keys match en`)
  }

  const expectedNow = {
    en: 'Update now and restart',
    zh: '立即更新并重启',
    'zh-Hant': '立即更新並重啟',
    ko: '지금 업데이트하고 다시 시작',
    ja: '今すぐ更新して再起動',
  }
  for (const lang of LANGS) {
    const m = SETTINGS_MESSAGES[lang]
    assert.equal(m.setUpdNow, expectedNow[lang], `${lang} setUpdNow`)
    assert.equal(typeof m.setUpdRetry, 'string')
    assert.ok(m.setUpdRetry.trim().length > 0, `${lang} setUpdRetry non-empty`)
  }
})

test('settings i18n: setUpdBlocked explains recovery waiting, 0.2.3 rescue and safe overwrite rules', () => {
  const patterns = {
    en: [/recovery/i, /0\.2\.3/, /overwrite/i, /uninstall/i, /downgrade/i],
    zh: [/恢复/, /0\.2\.3/, /覆盖/, /无需卸载/, /降级/],
    'zh-Hant': [/復原/, /0\.2\.3/, /覆蓋/, /解除安裝/, /降級/],
    ko: [/복구/, /0\.2\.3/, /덮어써/, /제거/, /다운그레이드/],
    ja: [/復旧/, /0\.2\.3/, /上書き/, /アンインストール/, /ダウングレード/],
  }
  for (const lang of LANGS) {
    const text = SETTINGS_MESSAGES[lang].setUpdBlocked
    for (const re of patterns[lang]) {
      assert.match(text, re, `${lang} setUpdBlocked should match ${re}`)
    }
  }
})

test('settings i18n: setAboutChangelog documents 0.2.4 recovery, notice/update fixes, rescue and keeps history without fabrication', () => {
  const expectedTerms = {
    en: { recovery: /Recovery/i, notice: /Notices/i, update: /Update experience/i, full: /full installer/i },
    zh: { recovery: /【恢复】/, notice: /【公告与多语言】/, update: /【更新体验】/, full: /完整安装包/ },
    'zh-Hant': { recovery: /【復原】/, notice: /【公告與多語言】/, update: /【更新體驗】/, full: /完整安裝套件/ },
    ko: { recovery: /\[복구\]/, notice: /\[공지 및 다국어\]/, update: /\[업데이트 경험\]/, full: /전체 설치 파일/ },
    ja: { recovery: /【復旧】/, notice: /【お知らせと多言語】/, update: /【更新体験】/, full: /完全インストーラー/ },
  }
  for (const lang of LANGS) {
    const m = SETTINGS_MESSAGES[lang]
    const log = m.setAboutChangelog
    assert.ok(m.setAboutChangelogTitle.includes('0.2.4'), `${lang} changelog title mentions 0.2.4`)
    assert.ok(log.includes('0.2.4'), `${lang} changelog mentions 0.2.4`)
    assert.ok(log.includes('0.2.3'), `${lang} changelog includes 0.2.3 rescue/history context`)
    assert.ok(log.includes('0.2.1'), `${lang} changelog retains historical section marker`)
    for (const key of ['recovery', 'notice', 'update', 'full']) {
      assert.match(log, expectedTerms[lang][key], `${lang} changelog matches ${key}`)
    }
    // 历史要点保留（FFmpeg / .archive / MP4 44 字节或对应表述）
    assert.ok(log.includes('FFmpeg'), `${lang} keeps FFmpeg history`)
    assert.ok(log.includes('.archive'), `${lang} keeps archive-on-delete history`)
    assert.ok(log.includes('44'), `${lang} keeps MP4 44-byte fix history`)
    // 不虚构：不得宣称 Authenticode 代码签名已补齐，也不得引导用户卸载或降级
    assert.doesNotMatch(log, /Authenticode/)
  }
})

test('component wiring: banners and settings use local segmentation, generation guards, cleanup and safe retry', () => {
  const notice = readSource('../src/components/ImportantNoticeBanner.tsx')
  assert.match(notice, /fetchImportantNotice\(\)/)
  assert.doesNotMatch(notice, /fetchImportantNotice\(lang\)/)
  assert.match(notice, /pickLangSegment\(notice\.text, lang\)/)
  assert.match(notice, /shouldApplyNoticeUpdate\(/)
  assert.match(notice, /clearInterval\(/)
  assert.match(notice, /pollSeqRef\.current/)

  const banner = readSource('../src/components/UpdateBanner.tsx')
  assert.match(banner, /from '@\/hooks\/useAppUpdater'/)
  assert.match(banner, /pollSeqRef\.current/)
  assert.match(banner, /fetchRemoteMessages\(\)/)
  assert.match(banner, /autoAttempts.current >= 3/)
  assert.match(banner, /clearInterval\(timer\)/)
  assert.match(banner, /setLatest\(null\)/, 'clears stale latestVersion on withdraw or non-newer version')
  assert.match(banner, /isSameAppVersion\(phase\.version, latest\.version\)/)
  assert.match(banner, /installNow\(latest\.version\)/)
  assert.match(banner, /\{t\.setUpdNow\}/)
  assert.match(banner, /\{t\.setUpdRetry\}/)
  assert.match(banner, /openExternalUrl\(latest\.download_url \|\| LATEST_DOWNLOAD_URL\)/)
  assert.match(banner, /blockers\.includes\('owner_lost'\)/)
  assert.match(banner, /pickLangSegment\(latest\.release_notes, lang\)/)
  // 定时轮询 effect 只依赖稳定的 poll，不随 lang 重建定时器
  assert.match(banner, /clearInterval\(timer\)[\s\S]*?\}, \[poll\]\)/)

  const about = readSource('../src/components/settings/AboutSection.tsx')
  assert.match(about, /pickLangSegment\(phase\.notes, lang\)/)
  assert.doesNotMatch(about, />\{phase\.notes\}</, 'raw unsegmented phase.notes must not be rendered directly')
  assert.match(about, /installNow\(phase\.version\)/)
  assert.match(about, /\{t\.setUpdNow\}/)
  assert.match(about, /\{t\.setUpdRetry\}/)
  assert.match(about, /blockers\.includes\('owner_lost'\)/)
  assert.match(about, /updater\.downloadFullInstaller/)
  assert.match(about, /updater\.openWebsite/)
})
