// Shared by the desktop app (App.tsx) and the phone app (phone/PhoneApp.tsx).
//
// These were all defined inside App.tsx. They moved here unchanged when the
// phone UI arrived, so the two front ends cannot drift on what a timecode is,
// how a size is rounded, or what shape a clip displays at. Pure functions and
// types only - nothing here touches React or the DOM.

/** A row in the file browser. Paths are absolute container paths throughout. */
export type Entry = {
  name: string
  abs: string
  is_dir: boolean
  size: number
  mtime: number
  is_video: boolean
  problem?: string
}

export const fmtSize = (n: number) => {
  if (!n) return ''
  const u = ['B', 'KB', 'MB', 'GB', 'TB']
  const i = Math.floor(Math.log(n) / Math.log(1024))
  return `${(n / 1024 ** i).toFixed(i ? 1 : 0)} ${u[i]}`
}

export const fmtDate = (ts: number) =>
  ts ? new Date(ts * 1000).toLocaleDateString(undefined, { year: '2-digit', month: 'short', day: 'numeric' }) : ''

/** Accepts `1:02:03.500`, `02:03.5`, or plain seconds. Returns null if it is
 *  not a time at all, so a typo does not silently seek to zero. */
export function parseTimecode(s: string): number | null {
  const str = s.trim()
  if (!str) return null
  if (/^\d+(\.\d+)?$/.test(str)) return parseFloat(str)
  const m = str.match(/^(?:(\d+):)?(\d{1,2}):(\d{1,2}(?:\.\d+)?)$/)
  if (!m) return null
  const h = m[1] ? parseInt(m[1], 10) : 0
  const min = parseInt(m[2], 10)
  const sec = parseFloat(m[3])
  if (min > 59 || sec >= 60) return null
  return h * 3600 + min * 60 + sec
}

// HH:MM:SS.mmm - millisecond precision, which is what a cut point needs.
export const fmtTimecode = (t: number) => {
  if (!isFinite(t) || t < 0) t = 0
  const h = Math.floor(t / 3600)
  const m = Math.floor((t % 3600) / 60)
  const s = Math.floor(t % 60)
  const ms = Math.round((t - Math.floor(t)) * 1000)
  const p = (n: number, w = 2) => String(n).padStart(w, '0')
  return `${p(h)}:${p(m)}:${p(s)}.${p(ms, 3)}`
}

/**
 * Display aspect of a clip, honouring non-square pixels.
 *
 * Stored width over height is not the shape you see: a 854x480 file with a
 * 1280:1281 sample aspect displays as 16:9. Portrait phone footage is the case
 * that makes this visible - forcing everything into a 16:9 box would show it as
 * a sliver between two black slabs.
 */
export function displayAspect(p: { width: number; height: number; sar?: string } | null): number | null {
  if (!p?.width || !p?.height) return null
  let num = 1, den = 1
  const m = (p.sar ?? '').match(/^(\d+):(\d+)$/)
  if (m) { num = Number(m[1]); den = Number(m[2]) }
  if (!num || !den) { num = 1; den = 1 }
  return (p.width * num) / (p.height * den)
}

/** One job, as `/api/jobs` returns it. */
export type Job = {
  id: string
  source: string
  /** merge | separate | separate_merge | repair */
  mode: string
  /** queued | running | done | failed | cancelled | interrupted */
  status: string
  progress: number
  message: string
  outputs: string[]
  started_at: number
  finished_at: number
  total_seconds: number
  verified: boolean
  snapped: { requested_start: number; requested_end: number; actual_start: number; actual_end: number }[]
  seq: number
}

/** One line of a job's saved log (`GET /api/jobs/:id/log`). */
export type JobLogLine = { ts: number; level: string; msg: string }

/** The name to show for a job's source: never the folder it came from. */
export const jobSourceName = (j: Pick<Job, 'source'>) => j.source.split(/[\\/]/).pop() || j.source

/** A job and its log as plain text, for copy and download. Names the source
 *  once, in the header; the log lines themselves carry no file names. */
export function jobLogText(job: Job, lines: JobLogLine[]): string {
  const when = (t: number) => (t ? new Date(t * 1000).toISOString() : '-')
  const head = [
    `job ${job.id}`,
    `source   ${jobSourceName(job)}`,
    `kind     ${job.mode}`,
    `status   ${job.status}${job.message ? ` - ${job.message}` : ''}`,
    `queued   ${when(job.started_at)}`,
    `finished ${when(job.finished_at)}`,
    '',
  ]
  return head
    .concat(lines.map((l) => `${when(l.ts).slice(11, 19)} ${l.level.toUpperCase().padEnd(5)} ${l.msg}`))
    .join('\n')
}

export const isUnfinished = (status: string) => status === 'queued' || status === 'running'

/**
 * The job worth showing from `/api/jobs`: the one running, else the next to.
 *
 * The list comes newest first, so "the first running-or-queued job" is the
 * LAST one queued. With one export at a time that never mattered; with a
 * batch queued behind it, every progress bar showed a job that had not
 * started, and its stop button cancelled that one instead of the one running.
 */
export function activeJob<J extends { status: string }>(jobs: J[]): J | undefined {
  return jobs.find((j) => j.status === 'running')
    ?? [...jobs].reverse().find((j) => j.status === 'queued')
}

/** The port the phone UI is served on. The desktop header links to it, and the
 *  dev stack and nginx both listen there. One number, one place. */
export const PHONE_PORT = Number(import.meta.env.VITE_PHONE_PORT ?? 5274)

/**
 * The palette, for the canvases.
 *
 * CSS classes get their colour from the `@theme` block in styles.css, but a
 * canvas takes a string - so the timeline was still painting the OLD indigo
 * blue and a green playhead long after the rest of the app turned purple.
 * Nothing on a canvas may hardcode a colour; it comes from here, and this is
 * the same set of values the stylesheet declares.
 */
export const PALETTE = {
  /** systemPurple. Selection, the playhead, anything the user is acting on. */
  accent: 'rgb(255, 46, 91)',
  accentSoft: 'rgba(255, 46, 91, 0.30)',
  accentStrong: 'rgba(255, 46, 91, 0.52)',
  accentLight: 'rgb(255, 125, 158)',
  /** systemGreen. Reserved for "this is free / this succeeded" and nothing else. */
  ok: 'rgb(48, 209, 88)',
  /** systemOrange. A cost, not an error. */
  warn: 'rgb(255, 159, 10)',
  /** A kept segment. Neutral on purpose: the timeline should read as film,
   *  and the accent is reserved for the one segment you have selected. */
  keep: 'rgba(255, 255, 255, 0.13)',
  /** Structure: grid lines, dropped regions, separators. */
  ink: 'rgba(255, 255, 255, 0.45)',
  inkSoft: 'rgba(255, 255, 255, 0.16)',
  inkFaint: 'rgba(255, 255, 255, 0.04)',
} as const
