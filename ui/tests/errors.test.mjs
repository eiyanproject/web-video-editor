// Run with `npm test`. Exercises the scrubbing and start-up logic in
// src/lib/errors.ts with a fake SDK, so no network and no Sentry download.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  scrubUrl,
  scrubBreadcrumb,
  scrubEvent,
  startErrorReporting,
  reportReactError,
  _reset,
} from '../src/lib/errors.ts'

test('scrubUrl cuts the query and fragment, keeps the path', () => {
  assert.equal(
    scrubUrl('http://box/api/stream?path=%2Fmnt%2Fsmb%2Fholiday.mp4&root=a#t=3'),
    'http://box/api/stream',
  )
  assert.equal(scrubUrl('/api/probe?path=x'), '/api/probe')
  assert.equal(scrubUrl('/api/jobs'), '/api/jobs')
  assert.equal(scrubUrl('/#settings'), '/')
})

test('console breadcrumbs are dropped', () => {
  assert.equal(scrubBreadcrumb({ category: 'console', message: 'opened /mnt/x.mp4' }), null)
})

test('fetch and navigation breadcrumbs lose their query strings', () => {
  const f = scrubBreadcrumb({
    category: 'fetch',
    data: { url: '/api/sprites?path=/mnt/smb/a.mp4', method: 'GET', status_code: 200 },
  })
  assert.deepEqual(f.data, { url: '/api/sprites', method: 'GET', status_code: 200 })

  const n = scrubBreadcrumb({
    category: 'navigation',
    message: '/?file=/mnt/a.mp4',
    data: { from: '/?file=/mnt/a.mp4', to: '/?file=/mnt/b.mp4' },
  })
  assert.equal(n.message, '/')
  assert.deepEqual(n.data, { from: '/', to: '/' })
})

test('scrubEvent keeps only the cut URL of the request and scrubs breadcrumbs', () => {
  const e = scrubEvent({
    request: {
      url: 'http://box/?file=/mnt/a.mp4',
      query_string: 'file=/mnt/a.mp4',
      headers: { Referer: 'http://box/?file=/mnt/a.mp4' },
      cookies: { a: 'b' },
    },
    breadcrumbs: [
      { category: 'console', message: '/mnt/a.mp4' },
      { category: 'xhr', data: { url: '/api/poster?path=/mnt/a.mp4' } },
    ],
  })
  assert.deepEqual(e.request, { url: 'http://box/' })
  assert.deepEqual(e.breadcrumbs, [{ category: 'xhr', data: { url: '/api/poster' } }])
  assert.ok(!JSON.stringify(e).includes('/mnt/'))
})

function fakeSdk() {
  const calls = { init: [], captured: [] }
  return {
    calls,
    sdk: {
      init: (o) => calls.init.push(o),
      captureException: (err, hint) => calls.captured.push({ err, hint }),
    },
  }
}

test('reporting off: the SDK is never loaded', async () => {
  _reset()
  let loaded = false
  const on = await startErrorReporting(
    'desktop',
    async () => { loaded = true; return {} },
    async () => ({ enabled: false, dsn: null, environment: 'production', release: 'r' }),
  )
  assert.equal(on, false)
  assert.equal(loaded, false)
})

test('a failing config request leaves the app alone', async () => {
  _reset()
  const on = await startErrorReporting(
    'desktop',
    async () => { throw new Error('should not load') },
    async () => { throw new Error('offline') },
  )
  assert.equal(on, false)
})

test('reporting on: init uses the tunnel, no PII, no sessions, surface tag', async () => {
  _reset()
  const { sdk, calls } = fakeSdk()
  const on = await startErrorReporting('phone', async () => sdk, async () => ({
    enabled: true,
    dsn: 'http://k@glitchtip.lan:8000/2',
    environment: 'dev',
    release: 'web-video-editor@0.1.0+abc',
  }))
  assert.equal(on, true)
  const o = calls.init[0]
  assert.equal(o.tunnel, '/api/error-report')
  assert.equal(o.dsn, 'http://k@glitchtip.lan:8000/2')
  assert.equal(o.environment, 'dev')
  assert.equal(o.release, 'web-video-editor@0.1.0+abc')
  assert.deepEqual(o.dataCollection, {
    userInfo: false,
    cookies: false,
    httpHeaders: false,
    httpBodies: [],
    urlQueryParams: false,
    stackFrameVariables: false,
  })
  assert.deepEqual(o.initialScope, { tags: { surface: 'phone' } })
  const kept = o.integrations([{ name: 'GlobalHandlers' }, { name: 'BrowserSession' }])
  assert.deepEqual(kept, [{ name: 'GlobalHandlers' }])
  assert.equal(o.beforeBreadcrumb({ category: 'console' }), null)
})

test('reportReactError sends the component stack once the SDK is up', async () => {
  _reset()
  const { sdk, calls } = fakeSdk()
  const quiet = console.error
  console.error = () => {}
  try {
    reportReactError(new Error('before'), { componentStack: 'x' }) // SDK not loaded: no-op
    await startErrorReporting('desktop', async () => sdk, async () => ({
      enabled: true, dsn: 'http://k@h/2', environment: 'e', release: 'r',
    }))
    reportReactError(new Error('boom'), { componentStack: '\n    at App' })
  } finally {
    console.error = quiet
  }
  assert.equal(calls.captured.length, 1)
  assert.equal(calls.captured[0].err.message, 'boom')
  assert.equal(calls.captured[0].hint.contexts.react.componentStack, '\n    at App')
})
