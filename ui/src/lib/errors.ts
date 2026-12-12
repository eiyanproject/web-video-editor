// Browser error reporting to GlitchTip, through this app's own server.
//
// The server says whether reporting is on (GET /api/error-report/config); when
// it is off, the Sentry SDK is never even downloaded. When it is on, the SDK
// posts its reports to /api/error-report on the same origin (its `tunnel`
// option) and the API forwards them, so the browser never has to reach
// GlitchTip itself. See api/src/errors.rs.
//
// Errors only: no performance tracing, no session tracking, no replays. Paths
// to the user's files must never leave the browser, and they appear in exactly
// one kind of place here - URL query strings (/api/stream?path=...) - so every
// URL is cut back to its path before anything is sent, and console lines (which
// can print anything) are not kept as breadcrumbs.

import type { ErrorInfo } from 'react'

type Sentry = typeof import('@sentry/react')

export interface ReportingConfig {
  enabled: boolean
  dsn: string | null
  environment: string
  release: string
}

let sdk: Sentry | null = null

/** `http://host/api/stream?path=/x.mp4#t` -> `http://host/api/stream`. */
export function scrubUrl(url: string): string {
  const cut = url.search(/[?#]/)
  return cut === -1 ? url : url.slice(0, cut)
}

type Crumb = {
  category?: string
  message?: string
  data?: Record<string, unknown>
}

/** Drops console breadcrumbs and cuts every URL a breadcrumb carries. */
export function scrubBreadcrumb<T extends Crumb>(crumb: T): T | null {
  if (crumb.category === 'console') return null
  if (crumb.data) {
    const data = { ...crumb.data }
    for (const k of ['url', 'from', 'to']) {
      if (typeof data[k] === 'string') data[k] = scrubUrl(data[k] as string)
    }
    crumb = { ...crumb, data }
  }
  if (crumb.category === 'navigation' && typeof crumb.message === 'string') {
    crumb = { ...crumb, message: scrubUrl(crumb.message) }
  }
  return crumb
}

type Ev = {
  request?: { url?: string; query_string?: unknown; cookies?: unknown; headers?: unknown }
  breadcrumbs?: Crumb[]
}

/** The last look at an event before it leaves the browser. */
export function scrubEvent<T extends Ev>(event: T): T {
  if (event.request) {
    const { url } = event.request
    event.request = { url: url ? scrubUrl(url) : url }
  }
  if (event.breadcrumbs) {
    event.breadcrumbs = event.breadcrumbs
      .map((b) => scrubBreadcrumb(b))
      .filter((b): b is Crumb => b !== null)
  }
  return event
}

/**
 * Asks the server whether reporting is on and, if so, loads and starts the
 * SDK. Never throws and never delays the app: call it after the first render.
 */
export async function startErrorReporting(
  surface: 'desktop' | 'phone',
  load: () => Promise<Sentry> = () => import('@sentry/react'),
  getConfig: () => Promise<ReportingConfig> = async () => {
    const r = await fetch('/api/error-report/config')
    if (!r.ok) throw new Error(`config ${r.status}`)
    return r.json()
  },
): Promise<boolean> {
  try {
    const cfg = await getConfig()
    if (!cfg.enabled || !cfg.dsn) return false
    const s = await load()
    s.init({
      dsn: cfg.dsn,
      tunnel: '/api/error-report',
      release: cfg.release,
      environment: cfg.environment,
      // The SDK collects most of this by default; none of it is needed to
      // diagnose a crash, and query strings and headers can carry file paths.
      dataCollection: {
        userInfo: false,
        cookies: false,
        httpHeaders: false,
        httpBodies: [],
        urlQueryParams: false,
        stackFrameVariables: false,
      },
      // No session tracking: errors only.
      integrations: (defaults) => defaults.filter((i) => i.name !== 'BrowserSession'),
      beforeBreadcrumb: (b) => scrubBreadcrumb(b),
      beforeSend: (e) => scrubEvent(e),
      initialScope: { tags: { surface } },
    })
    sdk = s
    return true
  } catch {
    // Reporting is a nice-to-have; the editor works the same without it.
    return false
  }
}

/**
 * For React's root error hooks. React 19 still logs to the console by
 * default only when no hook is given, so this logs as well.
 */
export function reportReactError(error: unknown, info: ErrorInfo) {
  console.error(error)
  sdk?.captureException(error, {
    contexts: { react: { componentStack: info.componentStack ?? '' } },
  })
}

/** Test hook: forget the loaded SDK. */
export function _reset() {
  sdk = null
}
