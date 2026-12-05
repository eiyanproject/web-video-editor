// Run with `npm test`. Node strips the types, so the store is exercised as
// shipped, with a fake network and a fake clock.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { createJobStore, POLL_BUSY_MS, POLL_IDLE_MS } from '../src/lib/jobStore.ts'

const job = (id, status) => ({ id, status })

function rig(answers) {
  let calls = 0
  const queue = [...answers]
  const pending = []
  const timers = {
    set: (fn, ms) => { const t = { fn, ms, live: true }; pending.push(t); return t },
    clear: (t) => { t.live = false },
  }
  const store = createJobStore(async () => {
    calls++
    const a = queue.length > 1 ? queue.shift() : queue[0]
    if (a instanceof Error) throw a
    return a
  }, timers)
  const live = () => pending.filter((t) => t.live)
  const fire = async () => {
    const t = live().at(-1)
    t.live = false
    await t.fn()
    await new Promise((r) => setImmediate(r))
  }
  return { store, live, fire, calls: () => calls }
}
const tick = () => new Promise((r) => setImmediate(r))

test('many subscribers share one request and one timer', async () => {
  const r = rig([[job('a', 'done')]])
  const off = [r.store.subscribe(() => {}), r.store.subscribe(() => {}), r.store.subscribe(() => {})]
  await tick()
  assert.equal(r.calls(), 1)
  assert.equal(r.live().length, 1)
  assert.equal(r.store.getSnapshot().loaded, true)
  off.forEach((f) => f())
})

test('polls fast while a job is unfinished and lazily when idle', async () => {
  const r = rig([[job('a', 'running')], [job('a', 'done')]])
  r.store.subscribe(() => {})
  await tick()
  assert.equal(r.live()[0].ms, POLL_BUSY_MS)
  await r.fire()
  assert.equal(r.live()[0].ms, POLL_IDLE_MS)
})

test('a queued job counts as busy', async () => {
  const r = rig([[job('a', 'queued')]])
  r.store.subscribe(() => {})
  await tick()
  assert.equal(r.live()[0].ms, POLL_BUSY_MS)
})

test('stops polling when the last subscriber leaves, and restarts for the next', async () => {
  const r = rig([[job('a', 'done')]])
  const off = r.store.subscribe(() => {})
  await tick()
  off()
  assert.equal(r.live().length, 0)
  const before = r.calls()
  r.store.subscribe(() => {})
  await tick()
  assert.equal(r.calls(), before + 1)
  assert.equal(r.live().length, 1)
})

test('a failed poll keeps the last good list and keeps polling', async () => {
  const r = rig([[job('a', 'running')], new Error('network')])
  r.store.subscribe(() => {})
  await tick()
  await r.fire()
  assert.deepEqual(r.store.getSnapshot().jobs, [job('a', 'running')])
  assert.equal(r.live().length, 1)
})

test('an answer that is not a list is ignored', async () => {
  const r = rig([[job('a', 'done')], { error: 'nope' }])
  r.store.subscribe(() => {})
  await tick()
  await r.fire()
  assert.equal(r.store.getSnapshot().jobs.length, 1)
})

test('before the first answer the list is empty but not "loaded"', () => {
  const r = rig([[]])
  assert.equal(r.store.getSnapshot().loaded, false)
})

test('refresh waits out a request already in flight and returns fresh data', async () => {
  const r = rig([[job('a', 'done')], [job('a', 'done'), job('b', 'queued')]])
  r.store.subscribe(() => {})
  const got = await r.store.refresh()
  assert.equal(got.length, 2)
  assert.equal(r.live().length, 1)
  assert.equal(r.live()[0].ms, POLL_BUSY_MS)
})
