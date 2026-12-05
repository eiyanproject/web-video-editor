/**
 * The one place `/api/jobs` is polled.
 *
 * Before this, six components each ran their own timer against the same
 * endpoint at their own cadence - the editor's job list, the Activity panel,
 * the Batch tab, the Saved cuts tab, the phone, and the shell's busy flag - so
 * a quiet box was asked six questions every few seconds and a busy one dozens
 * a second. Here there is one request in flight at a time, one timer, and
 * every subscriber reads the same answer.
 *
 * Framework-free on purpose (`useJobs.ts` is the React side): the timing
 * rules are the part worth testing, and they are tested in `tests/` without a
 * browser.
 */

import type { Job } from './shared'

export type JobsSnapshot = {
  jobs: Job[]
  /** False until the first answer arrives. Until then an empty list means
   *  "not known yet", not "no jobs". */
  loaded: boolean
}

/** Fast while anything is queued or running, lazy otherwise. */
export const POLL_BUSY_MS = 1000
export const POLL_IDLE_MS = 8000

type Timers = {
  set: (fn: () => void, ms: number) => unknown
  clear: (h: unknown) => void
}

const realTimers: Timers = {
  set: (fn, ms) => setTimeout(fn, ms),
  clear: (h) => clearTimeout(h as ReturnType<typeof setTimeout>),
}

export function createJobStore(fetchJobs: () => Promise<unknown>, timers: Timers = realTimers) {
  let snap: JobsSnapshot = { jobs: [], loaded: false }
  const subs = new Set<() => void>()
  let timer: unknown = null
  let inflight: Promise<Job[]> | null = null

  const fetchNow = (): Promise<Job[]> => {
    if (inflight) return inflight
    inflight = fetchJobs()
      .then((js) => {
        if (Array.isArray(js)) {
          snap = { jobs: js as Job[], loaded: true }
          subs.forEach((f) => f())
        }
        return snap.jobs
      })
      // A failed poll keeps the last good answer: one dropped request must not
      // blank every panel and re-enable the Convert button.
      .catch(() => snap.jobs)
      .finally(() => { inflight = null })
    return inflight
  }

  const schedule = () => {
    if (timer !== null || subs.size === 0) return
    const busy = snap.jobs.some((j) => j.status === 'queued' || j.status === 'running')
    timer = timers.set(async () => {
      timer = null
      await fetchNow()
      schedule()
    }, busy ? POLL_BUSY_MS : POLL_IDLE_MS)
  }

  return {
    getSnapshot: (): JobsSnapshot => snap,

    subscribe(fn: () => void): () => void {
      subs.add(fn)
      if (subs.size === 1) fetchNow().then(schedule)
      return () => {
        subs.delete(fn)
        if (subs.size === 0 && timer !== null) {
          timers.clear(timer)
          timer = null
        }
      }
    },

    /**
     * Ask now, e.g. right after posting a job. Waits out a request already in
     * flight first: it was sent before the change, so its answer would not
     * include it.
     */
    async refresh(): Promise<Job[]> {
      if (inflight) await inflight.catch(() => {})
      const js = await fetchNow()
      if (timer !== null) { timers.clear(timer); timer = null }
      schedule()
      return js
    },
  }
}
