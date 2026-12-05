import { useSyncExternalStore } from 'react'
import { createJobStore } from './jobStore'
import { activeJob, type Job } from './shared'

/** Shared by every component in this bundle - the desktop and the phone each
 *  have their own bundle, so each gets exactly one poller. */
const store = createJobStore(() =>
  fetch('/api/jobs').then((r) => (r.ok ? r.json() : Promise.reject(new Error(String(r.status))))),
)

/** Ask the queue now (after posting or cancelling something). */
export const refreshJobs = store.refresh

/**
 * The job list, kept fresh by the one shared poller.
 *
 * `/api/jobs` as it always was: every unfinished job plus the newest 50
 * finished, newest first. The full history is the Jobs page's own request.
 */
export function useJobs(): { jobs: Job[]; loaded: boolean; active: Job | undefined; refresh: () => Promise<Job[]> } {
  const s = useSyncExternalStore(store.subscribe, store.getSnapshot)
  return { jobs: s.jobs, loaded: s.loaded, active: activeJob(s.jobs), refresh: store.refresh }
}
