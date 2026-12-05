import { useEffect, useMemo, useState } from 'react'
import {
  type Job, type JobLogLine, isUnfinished, jobLogText, jobSourceName,
} from './lib/shared'
import { refreshJobs, useJobs } from './lib/useJobs'

/**
 * Every job, in one place.
 *
 * What happened to one job used to be spread over the editor's list, the
 * Activity panel, the Batch and Saved cuts tabs, the phone, and lines buried in
 * the app log. This is the full history - it survives a restart and is not
 * capped at the editor's newest 50 - and clicking a job shows its own log: each
 * step, what ffmpeg actually said if it failed, the output check, the outcome.
 *
 * The rest of the app keeps its short status and links here.
 */

const STATUS_STYLE: Record<string, string> = {
  done: 'text-emerald-300',
  failed: 'text-red-300',
  interrupted: 'text-amber-300',
  cancelled: 'text-white/40',
  running: 'text-indigo-300',
  queued: 'text-white/50',
}

const LEVEL_STYLE: Record<string, string> = {
  error: 'text-red-300',
  warn: 'text-amber-300',
  info: 'text-white/70',
}

const fmtWhen = (t: number) =>
  t ? new Date(t * 1000).toLocaleString(undefined, { hour12: false }) : '-'
const fmtClock = (t: number) => new Date(t * 1000).toLocaleTimeString(undefined, { hour12: false })

export default function Jobs({
  onClose, initialId, onOpenLog,
}: {
  onClose: () => void
  initialId?: string | null
  /** Open the app-wide log filtered to one job. */
  onOpenLog: (jobId: string) => void
}) {
  const { jobs: live } = useJobs()
  const [history, setHistory] = useState<Job[]>([])
  const [selected, setSelected] = useState<string | null>(initialId ?? null)
  const [lines, setLines] = useState<JobLogLine[] | null>(null)
  const [logErr, setLogErr] = useState<string | null>(null)
  const [status, setStatus] = useState('')
  const [text, setText] = useState('')
  const [msg, setMsg] = useState<string | null>(null)

  // The saved history is its own request (the shared poller carries only what
  // `/api/jobs` always has). It is re-read whenever the live list changes, so a
  // job finishing shows up here without a timer of its own.
  const signature = live.map((j) => `${j.id}:${j.status}`).join(',')
  useEffect(() => {
    let off = false
    fetch('/api/jobs?history=500').then((r) => r.json())
      .then((d) => { if (!off && Array.isArray(d)) setHistory(d) })
      .catch(() => {})
    return () => { off = true }
  }, [signature])

  // Memory has the live progress; the database has what came before.
  const rows = useMemo(() => {
    const byId = new Map<string, Job>()
    history.forEach((j) => byId.set(j.id, j))
    live.forEach((j) => byId.set(j.id, j))
    return [...byId.values()].sort((a, b) => b.started_at - a.started_at || b.seq - a.seq)
  }, [live, history])

  const shown = rows.filter((j) =>
    (!status || (status === 'unfinished' ? isUnfinished(j.status) : j.status === status))
    && (!text || jobSourceName(j).toLowerCase().includes(text.toLowerCase())))

  const job = rows.find((j) => j.id === selected) ?? null
  const jobStatus = job?.status

  // A running job's log grows; a finished one is read once.
  useEffect(() => {
    if (!selected) { setLines(null); return }
    let off = false
    const load = () =>
      fetch(`/api/jobs/${encodeURIComponent(selected)}/log`)
        .then((r) => (r.ok ? r.json() : Promise.reject(new Error(r.status === 404 ? 'This job is no longer in the history.' : `HTTP ${r.status}`))))
        .then((d) => { if (!off) { setLines(d.lines ?? []); setLogErr(null) } })
        .catch((e) => { if (!off) setLogErr(String(e.message ?? e)) })
    load()
    if (!jobStatus || !isUnfinished(jobStatus)) return () => { off = true }
    const t = setInterval(load, 1500)
    return () => { off = true; clearInterval(t) }
  }, [selected, jobStatus])

  const say = (m: string) => { setMsg(m); setTimeout(() => setMsg(null), 2500) }
  const copy = async () => {
    if (!job || !lines) return
    try { await navigator.clipboard.writeText(jobLogText(job, lines)); say('Copied to clipboard') }
    catch { say('Clipboard blocked by the browser') }
  }
  const download = () => {
    if (!job || !lines) return
    const a = document.createElement('a')
    a.href = URL.createObjectURL(new Blob([jobLogText(job, lines)], { type: 'text/plain' }))
    a.download = `job-${job.id}.txt`
    a.click()
    URL.revokeObjectURL(a.href)
  }
  const cancel = async () => {
    if (!job) return
    await fetch(`/api/jobs/${encodeURIComponent(job.id)}/cancel`, { method: 'POST' })
    refreshJobs()
  }

  return (
    <div className="flex h-full w-full flex-col">
      <div className="flex flex-wrap items-center gap-2 border-b border-white/10 p-2 text-xs">
        <h1 className="mr-2 text-sm font-semibold">Jobs</h1>
        <select value={status} onChange={(e) => setStatus(e.target.value)}
          className="rounded bg-white/10 px-2 py-1">
          <option value="">All jobs</option>
          <option value="unfinished">Queued and running</option>
          <option value="done">Done</option>
          <option value="failed">Failed</option>
          <option value="interrupted">Interrupted</option>
          <option value="cancelled">Cancelled</option>
        </select>
        <input value={text} onChange={(e) => setText(e.target.value)} placeholder="Filter by file name…"
          className="w-48 rounded bg-white/10 px-2 py-1 outline-none placeholder:text-white/25" />
        <div className="flex-1" />
        <span className="text-white/30">{shown.length} of {rows.length} jobs</span>
        <button onClick={onClose} className="rounded bg-white/10 px-3 py-1 hover:bg-white/20">← Back</button>
      </div>

      {msg && <div className="bg-emerald-500/20 px-3 py-1.5 text-xs text-emerald-100">{msg}</div>}

      <div className="flex min-h-0 flex-1">
        <div className="w-[26rem] shrink-0 overflow-y-auto border-r border-white/10 text-xs">
          {shown.map((j) => (
            <button key={j.id} onClick={() => setSelected(j.id)}
              className={`block w-full border-b border-white/[0.05] px-3 py-1.5 text-left hover:bg-white/[0.06] ${
                j.id === selected ? 'bg-white/[0.09]' : ''}`}>
              <div className="flex items-center gap-2">
                <span className="min-w-0 flex-1 truncate text-white/80">{jobSourceName(j)}</span>
                <span className={`shrink-0 ${STATUS_STYLE[j.status] ?? 'text-white/50'}`}>
                  {j.status === 'running' ? `${Math.round(j.progress * 100)}%` : j.status}
                </span>
              </div>
              <div className="flex gap-2 text-[10px] text-white/30">
                <span>{fmtWhen(j.started_at)}</span>
                <span>{j.mode === 'repair' ? 'audio repair' : j.mode.replace('_', ' ')}</span>
              </div>
            </button>
          ))}
          {!shown.length && (
            <div className="p-6 text-center text-white/30">
              {rows.length ? 'No jobs match this filter.' : 'No jobs yet.'}
            </div>
          )}
        </div>

        <div className="flex min-w-0 flex-1 flex-col">
          {!job ? (
            <div className="p-6 text-center text-xs text-white/30">Pick a job to see what happened to it.</div>
          ) : (
            <>
              <div className="flex flex-wrap items-center gap-2 border-b border-white/10 px-3 py-2 text-xs">
                <div className="min-w-0 flex-1">
                  <div className="truncate text-sm text-white/85">{jobSourceName(job)}</div>
                  <div className="text-white/40">
                    <span className={STATUS_STYLE[job.status] ?? ''}>{job.status}</span>
                    {job.message ? ` · ${job.message}` : ''}
                  </div>
                </div>
                {isUnfinished(job.status) && (
                  <button onClick={cancel}
                    className="rounded bg-red-500/25 px-2 py-1 text-red-100 hover:bg-red-500/40">Stop</button>
                )}
                <button onClick={copy} disabled={!lines}
                  className="rounded bg-white/10 px-2 py-1 hover:bg-white/20 disabled:opacity-30">⧉ Copy</button>
                <button onClick={download} disabled={!lines}
                  className="rounded bg-white/10 px-2 py-1 hover:bg-white/20 disabled:opacity-30">⭳ Download</button>
                <button onClick={() => onOpenLog(job.id)}
                  title="The application log, narrowed to this job"
                  className="rounded bg-white/10 px-2 py-1 hover:bg-white/20">App log →</button>
              </div>
              <div className="min-h-0 flex-1 overflow-auto bg-black/30 p-2 font-mono text-xs leading-relaxed">
                {logErr && <div className="p-3 text-red-300">{logErr}</div>}
                {lines?.map((l, i) => (
                  <div key={i} className="flex gap-2 border-b border-white/[0.04] py-0.5 hover:bg-white/5">
                    <span className="shrink-0 text-white/30">{fmtClock(l.ts)}</span>
                    <span className={`flex-1 whitespace-pre-wrap break-words ${LEVEL_STYLE[l.level] ?? 'text-white/70'}`}>
                      {l.msg}
                    </span>
                  </div>
                ))}
                {lines && !lines.length && (
                  <div className="p-3 text-white/30">This job has no log lines.</div>
                )}
                {job.outputs.length > 0 && (
                  <div className="mt-2 text-white/40">
                    {job.outputs.length} output file{job.outputs.length > 1 ? 's' : ''}: {job.outputs.map((o) => o.split(/[\\/]/).pop()).join(', ')}
                  </div>
                )}
              </div>
            </>
          )}
        </div>
      </div>
    </div>
  )
}
