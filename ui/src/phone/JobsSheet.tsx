import { useEffect, useState } from 'react'
import Icon from '../Icon'
import { type JobLogLine, jobLogText, jobSourceName, isUnfinished } from '../lib/shared'
import { useJobs } from '../lib/useJobs'

/**
 * The phone's view of the job queue and each job's log. Read-only by design:
 * stopping and clearing jobs is the desktop's business, and a stray thumb on a
 * job list is how an hour of conversion gets cancelled.
 */

const STATUS_COLOUR: Record<string, string> = {
  done: 'text-emerald-300',
  failed: 'text-red-300',
  interrupted: 'text-amber-300',
  running: 'text-indigo-300',
}

export default function JobsSheet({ onClose, say }: { onClose: () => void; say: (m: string) => void }) {
  const { jobs } = useJobs()
  const [open, setOpen] = useState<string | null>(null)
  const [lines, setLines] = useState<JobLogLine[] | null>(null)
  const [err, setErr] = useState<string | null>(null)
  const job = jobs.find((j) => j.id === open) ?? null
  const live = !!job && isUnfinished(job.status)

  useEffect(() => {
    if (!open) { setLines(null); return }
    let off = false
    const load = () =>
      fetch(`/api/jobs/${encodeURIComponent(open)}/log`)
        .then((r) => (r.ok ? r.json() : Promise.reject(new Error(`HTTP ${r.status}`))))
        .then((d) => { if (!off) { setLines(d.lines ?? []); setErr(null) } })
        .catch((e) => { if (!off) setErr(String(e.message ?? e)) })
    load()
    if (!live) return () => { off = true }
    const t = setInterval(load, 2000)
    return () => { off = true; clearInterval(t) }
  }, [open, live])

  const copy = async () => {
    if (!job || !lines) return
    try { await navigator.clipboard.writeText(jobLogText(job, lines)); say('Copied') }
    catch { say('Clipboard blocked by the browser') }
  }

  return (
    <div className="pad-x-safe fixed inset-0 z-50 flex flex-col bg-[#141416] md:inset-y-8 md:left-1/2 md:w-[36rem] md:max-w-[92vw] md:-translate-x-1/2 md:rounded-xl md:border md:border-white/15 md:shadow-2xl">
      <header className="pad-top-safe flex shrink-0 items-center gap-2 border-b border-white/10 px-3 py-2 md:pt-2">
        <div className="min-w-0 flex-1 truncate text-sm font-medium">
          {job ? jobSourceName(job) : 'Jobs'}
        </div>
        {job && lines && (
          <button onClick={copy} className="min-h-[44px] rounded-lg px-3 text-xs text-white/60 active:bg-white/10">Copy</button>
        )}
        <button onClick={() => (open ? setOpen(null) : onClose())}
          className="min-h-[44px] min-w-[44px] rounded-lg px-3 active:bg-white/10"
          aria-label={open ? 'Back to the list' : 'Close'}>
          <Icon name="close" size={16} />
        </button>
      </header>

      <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain text-xs">
        {!open ? (
          jobs.length ? jobs.map((j) => (
            <button key={j.id} onClick={() => setOpen(j.id)}
              className="block min-h-[52px] w-full border-b border-white/[0.06] px-3 py-2 text-left active:bg-white/10">
              <div className="flex items-center gap-2">
                <span className="min-w-0 flex-1 truncate text-white/80">{jobSourceName(j)}</span>
                <span className={`shrink-0 ${STATUS_COLOUR[j.status] ?? 'text-white/45'}`}>
                  {j.status === 'running' ? `${Math.round(j.progress * 100)}%` : j.status}
                </span>
              </div>
              {j.message && <div className="mt-0.5 truncate text-white/35">{j.message}</div>}
            </button>
          )) : <div className="p-6 text-center text-white/30">No jobs yet.</div>
        ) : (
          <div className="p-3 font-mono leading-relaxed">
            {job && <div className="mb-2 font-sans text-white/45">{job.status}{job.message ? ` · ${job.message}` : ''}</div>}
            {err && <div className="text-red-300">{err}</div>}
            {lines?.map((l, i) => (
              <div key={i} className="flex gap-2 py-0.5">
                <span className="shrink-0 text-white/30">
                  {new Date(l.ts * 1000).toLocaleTimeString(undefined, { hour12: false })}
                </span>
                <span className={`min-w-0 flex-1 break-words ${
                  l.level === 'error' ? 'text-red-300' : l.level === 'warn' ? 'text-amber-300' : 'text-white/70'}`}>
                  {l.msg}
                </span>
              </div>
            ))}
            {lines && !lines.length && <div className="text-white/30">No log lines.</div>}
          </div>
        )}
      </div>
    </div>
  )
}
