# Web Video Editor — handover

**Status: V1, production ready.** Phases 0–5 are complete and measured against a real
NAS. This document is the context doc: what it is, how it is deployed, why the awkward
parts are the way they are, what is still rough, and what is planned next.

Repository: <https://github.com/eiyanproject/web-video-editor> (public, MIT)

---

## 1. What it does

Cut a long video into segments, drop the ones you don't want, and export the rest —
merged, separate, or joined the safe way — with **cuts landing exactly where you put
them** and only a second or two around each one re-encoded. Everything else is copied
byte for byte, so a 25-minute export finishes in seconds and loses no quality.

Built for a home server: point it at an SMB share, edit in the browser, write the result
back to the share.

| Capability | Notes |
|---|---|
| Library over SMB | shares configured and mounted from the UI, credentials stored server-side |
| Playback | byte-range served, native seeking, no transcode |
| Analysis | ffprobe cache, keyframe index, sprite thumbnails, audio waveform |
| Cutting | canvas timeline, frame stepping, typed timecode, undo/redo |
| Export | frame-exact or keyframe-snap; single / separate / safe join; container remux |
| Saved cut lists | one SQLite database beside the settings, keyed by title |
| Cut-list library | the *Saved cuts* tab: search, open, JSON export/import, database download, bulk delete |
| Batch convert | tick saved cut lists (or *Select ready*), convert them as one queue - same export path, one shared set of settings; editing carries on meanwhile |
| Batch remux | whole-file container conversion with poster thumbnails |
| Keyboard | the entire flow; press `?` or `F1` in the app |
| Job history and logs | every export and repair keeps a log (steps, ffmpeg's real error, the output check, the outcome), saved in SQLite; the *Jobs* page shows all of it, the phone shows it read-only |
| Phone UI | a separate front end on its own port — §6 |

**Primary target is MP4 / H.264 / AAC**, which is the best-supported path throughout.
HEVC, MKV and AC3 all export fine; only in-browser *preview* is limited for them.

---

## 2. Deploying

```bash
curl -fsSL https://raw.githubusercontent.com/eiyanproject/web-video-editor/main/install.sh | bash
```

Serves on **port 80** so a bare IP works. Re-run the same script to update — it pulls,
rebuilds, restarts, and never touches settings, credentials or saved cut lists.

| Flag | Purpose |
|---|---|
| `--port 8088` | move HTTP, e.g. when a reverse proxy owns 80 |
| `--https-port 8443` | move HTTPS |
| `--phone-port 8081` | move the phone UI's port (§6) |
| `--auth user:password` | basic auth in front of everything |
| `--no-auth` | remove it |
| `--self-signed` | throwaway certificate on 443 |
| `--dir`, `--no-pull`, `--uninstall` | as they sound |

Real certificates go in `./certs` as `fullchain.pem` / `privkey.pem`; 443 is only
listened on when they exist. Behind a reverse proxy, terminate TLS at the proxy and
point it at port 80 — `X-Forwarded-For`, `X-Forwarded-Proto` and `Range` all pass
through, so streaming and seeking survive the hop.

### Error reporting (GlitchTip)

Added 2026-12-13. Off unless `SENTRY_DSN` is set in `.env` (the installer keeps
`.env` across updates, and `docker-compose.yml` passes it to the API). The DSN is
in GlitchTip (`http://192.168.0.117:8000`) -> the `web-video-editor` project ->
Settings -> Client Keys. After adding it, re-run `./install.sh` (or
`docker compose up -d api`). `SENTRY_ENVIRONMENT` defaults to `production`; the
dev compose file sends `dev`.

- **Server** (`api/src/errors.rs`): the Rust `sentry` SDK. Every `tracing::error!`
  and every panic is an issue; this crate's `info!`/`warn!` lines are breadcrumbs.
  Lines from other crates are dropped (they can carry request URIs), and
  `/api/client-log` lines are breadcrumbs only - a browser that cannot decode a
  file is not a bug here. The log-hygiene test already keeps file paths out.
- **Browser** (`ui/src/lib/errors.ts`, both front ends): asks
  `GET /api/error-report/config`; when reporting is off the Sentry SDK is never
  downloaded (it is a separate ~157 kB gzipped chunk). When on, uncaught errors,
  unhandled rejections and uncaught React render errors are sent to
  `POST /api/error-report` on this server, which forwards them to GlitchTip's
  envelope endpoint - always the project in `SENTRY_DSN`, whatever the envelope
  says, capped at 512 kB. So it works wherever the UI is opened from, and
  GlitchTip never needs to be reachable from the browser.
- **Privacy**: no user info, cookies, headers, bodies or query strings; every URL
  is cut back to its path (file paths only ever travel in query strings) and
  console lines are not kept. Errors only: no tracing, sessions or replays.
- **Not done**: source maps are not uploaded, so browser stack traces show
  minified names. GlitchTip must be plain `http` - the API's HTTP client is
  built without TLS.

### Verifying a deployment

```bash
curl -s -o /dev/null -w '%{http_code}\n' http://SERVER/api/health          # 200, always open
curl -s -o /dev/null -w '%{http_code}\n' http://SERVER/api/settings        # 401 when auth is on
curl -s -o /dev/null -w '%{http_code}\n' -u user:pass http://SERVER/api/settings   # 200
```

The health endpoint is deliberately exempt from auth so uptime checks and the
installer's own verify step work without credentials.

> Testing this on a Windows workstation is unreliable — Docker Desktop's handling of
> port 80 and WSL routing gets in the way. Verify on the server it will actually run on.

### Proxmox

`SETUP-LXC.md` covers the container, iGPU passthrough and mounts. The one thing that
catches people: **an unprivileged LXC cannot mount CIFS internally**, regardless of
capabilities — the kernel forbids it. There, mount the share on the host and add it as a
plain library folder instead. The app says so if you hit it.

---

## 3. Where things live

```
api/          Rust + Axum
  main.rs     settings, SMB mounting, browse/resolve/stream, logs, path handling
  media.rs    probe, keyframe index, sprites, poster, waveform  (all cached)
  edit.rs     saved cut lists
  db.rs       the SQLite store they live in: cut lists, job history, job logs
  export.rs   the export engine, including smart-cut
ui/           React 19 + Vite + Tailwind — TWO front ends, one bundle
  index.html  → src/main.tsx → App.tsx          the desktop editor
  phone.html  → src/phone/main.tsx → PhoneApp.tsx   the phone editor (§6)
  App.tsx     shell, both players, keyboard, session persistence
  Timeline.tsx / SegmentList.tsx / segments.ts   the edit model and its views
  ExportPanel.tsx / Batch.tsx / Settings.tsx / Logs.tsx / FolderPicker.tsx
  Jobs.tsx    the Jobs page: full history and each job's log
  phone/      PhoneApp.tsx, JobsSheet.tsx, ScrubPad.tsx, TimeWheel.tsx
  lib/shared.ts   types and formatters BOTH front ends import
  lib/useJobs.ts  the ONE poller of /api/jobs (store logic in jobStore.ts)
  entrypoint.sh   renders the nginx config at start: ports, TLS, auth, no-cache on the HTML pages
spike/        the experiments that settled the smart-cut design
monitoring/   alert rules (web-video-editor.rules.yml), deployed from homelab-monitoring - docs/MONITORING.md
scripts/      check-*.sh helpers; check-alert-rules.sh guards the rules against metric renames
```

`segments.ts` and `lib/shared.ts` are the shared floor: the edit model, the timecode
format and the `Entry`/`Probe` types are defined once and imported by both front ends,
so they cannot drift on what a cut list means. Everything above that line is separate
on purpose — see §6.

### Data

| What | Where | Survives a rebuild? |
|---|---|---|
| Settings, SMB credentials | `./config/settings.json` (0600) | yes |
| Analysis cache | `./cache/<hash>/` | yes, and regenerable |
| Saved cut lists, job history, job logs | `./config/edits.db` (SQLite) | yes |
| Exports | wherever you point them | yes |

Cache keys are `path + size + mtime`, so a changed file is re-analysed automatically and
an unchanged one never is.

**Cut lists moved from files on the share into SQLite** (2026-11-24). They used to be one
`<title>.wve.json` per clip beside the media, which meant they travelled with the library;
they now travel with `config/` instead. ⚠ The database must stay on local disk — SQLite's
locking is not honoured reliably over SMB/CIFS and a database opened over a share can be
corrupted by two writes landing together. `rusqlite`'s bundled feature compiles SQLite into
the binary, so the runtime image needs no package and a backup is one file copy.

That migration imported the old files once, at first start, newest winning where several
shared a title, and **left every original file untouched**. The import and the Settings
field naming the folder to read were both removed on 2026-11-25, once the result had been
checked against the files: **nothing on the share is read or written for cut lists any
more**, and there is no import interface because there is no longer anything to import
from.

⚠ The consequence for anyone upgrading from a `.wve.json` install: that import only
exists in the 2026-11-24 release. Run it once before moving past that commit, or copy an
`edits.db` in instead. The old files were never modified, so neither route loses
anything.

---

## 4. Decisions worth knowing

These are the ones that will look wrong until you know why. Each came out of a
measurement, not a preference.

**Smart-cut joins through MPEG-TS, using the concat protocol.** Joining MP4 fragments
through the concat *demuxer* produces a file whose stored timestamps look perfect — zero
non-monotonic DTS — and which throws 370+ errors on a full decode. Only the all-TS route
decodes clean. And it must be the concat *protocol*, not the demuxer: the demuxer
positions each file by the previous one's reported duration, and a TS piece reports its
standard 1.4 s start offset as part of that, so every join opened a gap and a 119 s cut
came out 368 s long.

**Fragments are driven by `-frames:v`, not `-t`.** Duration rounding added one frame per
boundary.

**Audio in a rebuilt fragment is re-encoded, not copied.** The fragment's video is
regenerated from zero while copied audio keeps the source's timestamps, so the output's
video ran 119 s while its audio spanned the 360 s between the original cut points.
Copied pieces keep their audio untouched, so this is a couple of seconds per cut.

**Pixel aspect is set with `-aspect`, not `-vf setsar`.** The filter sets the frame
property but never reaches the encoder's VUI, so it silently did nothing. Files stored
854×480 with a 1280:1281 sample aspect came out subtly stretched.

**One job at a time, enforced in the API rather than the UI.** Every export used to
be `tokio::spawn`ed the instant it was posted - "queued" was a label nothing acted on.
Batch remux posts one job per file, so selecting forty files started forty ffmpeg
processes at once, each streaming a whole file over the same share, and the box fell
over. A queued job now waits for a free slot before it runs, capped by
`max_parallel_jobs` (default 1, Settings). The cap lives on the server because the queue
is shared: three browsers and a phone all post to the same endpoint, so a limit enforced
in any one of them is not a limit. Default 1 because this work is I/O bound on a network
share - a second concurrent job does not finish the pair sooner, it just makes both
slower.

**The queue is first in, first out.** Each job takes a `seq` as it is posted and is
admitted only when no queued job has a lower one. Until batch convert nobody
relied on order, and the waiters simply raced: the third of three ran second.
`GET /api/jobs` lists every unfinished job plus the newest 50 finished - a flat
newest 50 hid the running job behind a long batch.

The claim is guarded by a mutex, because counting the running jobs and then marking
yourself running has to be indivisible or two jobs admitted in the same instant both see
the same free slot. And `run_export` runs inside its own task, so a panic cannot leave a
job marked running forever, holding a slot and silently wedging everything behind it.

**Only the Convert button waits while a job runs.** Both front ends used to lock
editing and loading for the length of a job; with batch convert that meant no editing
for a whole batch, so on 2026-12-04 the lock went. Loading, cutting, undo/redo,
keep/drop and Fix audio all work; Convert (desktop) and Export (phone) stay disabled,
with a banner naming the job. An export carries its own copy of the cut list from the
moment it is queued, so editing one that is waiting cannot change its output -
measured. The price is speed: loading a clip builds a keyframe index over the share
the job is reading. Both read the queue even when they started nothing, since a job
launched from any device has to disable the others' Convert - through one shared poller
(`lib/useJobs`), not a timer per component.

**Every job keeps a log, in SQLite** (2026-12-05). What happened to one job used to be
spread over six places and partly thrown away - ffmpeg's stderr tail was kept and only
its last line shown, which is why a failed frame-exact export said nothing but
`Conversion failed!`. Now each job writes queued / admitted / each step / the stderr tail
on failure / the output check / the outcome to `job_log`, and its row to `jobs`
(schema v2). History is bounded (500 finished jobs, 90 days, 500 lines a job).
`GET /api/jobs/:id/log` serves it; `GET /api/jobs` keeps its shape, and `?history=N`
reads the saved history. **Log lines carry no file names or paths** - `export::scrub`
enforces it on anything that came from ffmpeg. A job that was queued or running when
the process stopped is marked `interrupted` at the next start, and the `.part` file
*recorded in its own row* is deleted - never "any `.part` in the folder". Nothing is
resumed.

**Analysis is capped too, not just exports.** The keyframe index, sprite sheets, the
waveform and the deep check all read a file end to end, and they were completely
ungoverned: every tab and phone pointed at the server could start its own ffmpeg over
the same share, on top of whatever was exporting. They now queue behind
`max_parallel_analysis` (default 1). Each one re-checks its cache *after* taking a slot,
which makes the gate a deduplicator for free - three devices opening the same clip at
once produce one ffmpeg run and three cache hits, measured.

**The queue has a depth ceiling as well as a width one.** Concurrency caps what runs;
nothing capped the list itself, so a retrying client or a double-fired batch could pile
up thousands of pending jobs. Past `MAX_PENDING_JOBS` a new export is refused with an
error the caller sees immediately.

**Queued jobs wait on a notification, not a timer.** They used to re-check twice a
second, each taking the jobs lock and counting - at the 250-job ceiling that is 125k
comparisons a second to learn nothing changed. A `Notify` woken when any job ends
replaces it, with a 5s timeout as a backstop so a lost wake-up cannot strand the queue.

**Nothing expensive happens by accident.** Selecting a file costs a header read.
Anything that reads the whole file — keyframe index, thumbnails, waveform — needs an
explicit action: the index waits for *Load into editor*, thumbnails for a button, the
waveform for a switch (and even then only after the selection settles for a couple of
seconds, so clicking down a folder starts nothing).

**No storage by default.** No library root, no export destination, nothing mounted until
configured. A default writable folder nobody chose is how a volume quietly fills.

**Shares are attempted once, never polled.** A sleeping NAS is reported offline with the
real error and left alone until you press Reconnect.

**Every capability has a visible control**, and every empty state says what happened and
offers the button that fixes it. See `PLAN.md` §3.3–3.6.

**The key the user TYPED wins; the physical position is only a fallback.** `e.key` is
what the layout produced, `e.code` is where the key sits, and the position is consulted
only when `e.key` is not a shortcut character at all. Taking either one unconditionally
breaks every non-QWERTY Latin layout: on Dvorak the key that types `u` sits at QWERTY's
`KeyF`, so `u` (unload) jumped into the file list instead; on QWERTZ the y/z swap made
`Ctrl+Y` fire undo. The fallback still rescues what it was added for - a kana IME and a
JIS key pressed under a US layout both produce characters that are no shortcut.

**AltGr is composing a character, not asking for a shortcut.** Windows reports it as
Ctrl+Alt, so without an explicit bail-out `AltGr+S` on a German or Polish layout reached
the Ctrl+S branch and saved instead of typing. Linux sets a real `AltGraph` modifier;
both are checked.

**Shortcuts match `e.key` OR the US-QWERTY character for `e.code`, and bail out while an
IME is composing.** `e.key` is what the layout produced; `e.code` is where the key sits.
They agree on US QWERTY and come apart on a JIS keyboard, where the punctuation
shortcuts move, and under a kana IME, where letters arrive as kana and match nothing.
Related: the shortcuts that touch no player — `F`, `/`, `P`, `L`, `?`, the export modes —
must stay above the "is there a `<video>`" check. They are what *finds* the clip that
creates the player, and gating them behind it left a fresh page with a dead keyboard.

---

## 5. Known limitations

Nothing here breaks MP4 trimming; they are the honest edges.

- **No login by default.** On a LAN that is fine. Anything reachable from outside needs
  `--auth` at minimum; a VPN or Tailscale is better.
- **Frame-exact does not apply to preview**, only to what is exported — the browser
  player is approximate by nature.
- **Variable-frame-rate sources fall back to keyframe-snap.** Detected and reported.
- **AV1 and VP9 cannot be smart-cut** — no MPEG-TS route. They snap to keyframes.
- **Rebuilt audio bitrate is derived from the file's overall bitrate**, an estimate
  rather than the true audio rate, which ffprobe does not always expose per stream.
- **HEVC and AC3 may not preview in the browser.** Export is unaffected; the media panel
  says which is which.
- **Single-user assumptions.** No accounts, no per-user state, one job queue.
- **An interrupted job is not resumed**, and its smart-cut scratch folder
  (`.<stem>.smartcut`) and `.concat.txt` / `.join.txt` lists are not cleaned up - only
  the recorded `.part` is.
- **Not tested on very long files** beyond ~2.5 hours, or on 8-bit-plus-HDR sources.

---

## 6. The phone UI

A **separate front end on its own port**, not a responsive mode of the desktop app.
Point a phone at `http://<server>:8081`; the desktop header has a 📱 button, and
opening the desktop URL on a phone offers a banner, because that is the address people
actually bookmark.

### Why separate rather than responsive

The desktop editor assumes a mouse, a keyboard and two side-by-side panes. Threading
`isPhone &&` through an 1800-line component to undo those assumptions produces one tree
that serves neither end well and cannot be changed without testing both. Two front ends
over one shared floor — `segments.ts` for the edit model, `lib/shared.ts` for types and
formatters, and the same HTTP API — means the phone layout is single-column by
construction and nothing done for touch can regress the desktop.

The cost is real and worth naming: a feature that belongs in both has to be added
twice. That is the trade accepted here, and it is why anything shareable belongs below
the line rather than in either app.

### How it is served

One Vite build, two entry points (`index.html`, `phone.html`). nginx renders a second
server block on `PHONE_PORT` whose index is `phone.html`; the `/api` block is shared, so
both get identical streaming and range behaviour. `VITE_PHONE_PORT` is baked into the
desktop bundle at build time for its 📱 link, which is why changing the port needs a
rebuild — `install.sh --phone-port` does exactly that.

In dev, a second Vite server on 5274 with its own `cacheDir`; two dev servers sharing
`node_modules/.vite` fight over the optimised deps and each restart invalidates the
other.

### What it does

Single column: player on top, editor below, file browser as a full-screen sheet one tap
from a persistent button. Drag-to-scrub via **Pointer Events** — one code path for
finger, stylus and mouse, with pointer capture so a drag that leaves the short bar keeps
scrubbing. `touch-action: none` is the part that makes it work at all; without it the
browser claims the gesture for scrolling before the first `pointermove` arrives.

The timecode field is replaced by **alarm-clock wheels**, hh : mm : ss : ff, plus ±1
frame buttons and a nearest-keyframe button. The point is not novelty: focusing a text
timecode field on a phone summons the OS keyboard, which covers the video you are trying
to cut. The wheels never do.

The last column counts **frames, not milliseconds**. Milliseconds were built first and
were miserable to use - a thousand stops is 32000px of scrolling, and almost every one
of them is a position no cut can land on. Frames are the real resolution of the job:
25 or 30 stops, one flick end to end, every stop reachable. It is also what broadcast
timecode has always been. Two details that bit: each wheel must compose its new time
from the LATEST time rather than the render it was drawn in, or moving two wheels in
quick succession throws away the first; and the frame index must round rather than
floor, because setting frame 7 puts the video at 0.23333 which it reports back as
0.2333, and flooring that jumps visibly back to frame 6.

While an export is running only **Export** waits; cut, uncut, undo/redo, keep/drop and
loading another clip all work (they were held until 2026-12-04 - see §4). The job list
is read even when this phone started nothing, because the queue is shared - an
export launched from the desktop has to disable the phone's Export too. A read-only
*Jobs* sheet shows each job's log.

Everything tappable is at least 44px, nothing depends on hover, and the layout is
`100dvh` rather than `100vh` so the mobile URL bar does not crop it.

Cut lists go through the same `/api/edit` endpoint with the same autosave, so an edit
started on the desktop continues on the phone and back.

### Still missing

- **No sprite thumbnails on the scrub bar.** Tap-and-hold to preview is not wired up.
- **The scrub bar is coarse by nature**: ~330px across a 2.5-hour film is roughly 27
  seconds per pixel. The wheels and frame buttons carry fine positioning. A zoomed bar
  covering ±30s around the playhead is the obvious next step.
- **No Screen Wake Lock during export**, so a phone can sleep mid-job.
- **No PWA manifest**, so it does not install to the home screen.
- **Settings, the app Log and Batch are desktop-only** (job logs are on the phone, read-only). The phone reads the export folder but
  cannot set it; shares are configured on the desktop.

---

## 7. Planned: subtitles and TTS

A new tab beside *Trim*, *Saved cuts* and *Batch remux*. Three related jobs, in
increasing difficulty.

### 7a. Subtitle editing and muxing

A cue list beside the timeline: start, end, text. Cues drawn on the timeline like
segments, draggable, with the waveform underneath for timing — which is exactly what the
waveform was built for.

- **Import** SRT, VTT and ASS. **Export** the same.
- **Soft subtitles** are a *stream copy*: mux the track alongside untouched video. MKV
  takes SRT and ASS natively; MP4 takes `mov_text`. This belongs in the existing remux
  path and preserves the project's whole promise.
- **Burned-in subtitles are a full re-encode of the entire video.** There is no
  stream-copy path for drawing pixels. It can be offered, but must be labelled loudly as
  what it is — the opposite of everything else the app does.
- Cue timings shift with the edit: a cue inside a dropped segment disappears, and later
  cues move earlier. That bookkeeping is the real work here, not the file formats.

### 7b. Generating speech from subtitles (TTS)

Turn a subtitle track into an audio track — dubbing, or narration for a silent clip.

- **Engine: Piper** is the right fit. It is offline, CPU-only, fast enough on a small
  box, has decent voices, and ships as a single binary with downloadable models. Coqui
  or XTTS sound better and want a GPU and far more memory than this box has.
- **Pipeline:** each cue → a WAV via Piper → placed at the cue's start time → mixed into
  one track → muxed as an *additional* audio track, or replacing the original. Video is
  copied throughout; only audio is encoded.
- **The hard part is timing.** Synthesised speech rarely matches its cue's duration. The
  options are to pad with silence when short, and when long either let it overrun the
  cue, or compress with `atempo` — which is audible past about 1.2×. A per-cue indicator
  showing "1.4× to fit" lets the user rewrite the line instead, which is usually the
  better answer.
- Voice, rate and pitch per track; a preview button per cue so nobody renders twenty
  minutes to discover the voice is wrong.

### 7c. Importing outside audio

Attach an existing audio file — a dub, a commentary, a TTS file made elsewhere — as an
additional track.

- Straightforward mux, plus an **offset control** for alignment, and a check that sample
  rate and channel count are compatible with the target container.
- Same waveform view, so the imported track can be aligned against the original audio by
  eye rather than by guessing.

### Sequencing

7a first: it is self-contained, useful alone, and builds the cue model the other two
need. 7c next, being mostly muxing on top of that model. 7b last — it is the only part
needing a new dependency in the image, and the only one where output quality is a matter
of taste rather than correctness.

---

## 8. Working on this

```bash
docker compose -f docker-compose.dev.yml up      # UI on 5273, API on 8180
```

Source is bind-mounted; no toolchain on the host. Unit tests: `cd api && cargo test`
(needs a C compiler, for bundled SQLite) and `cd ui && npm test`.

**CI.** `.github/workflows/ci.yml` runs the shared homelab checks on every push and pull
request, on the homelab runner: for `api/` rustfmt, clippy with warnings as errors, the
tests with a line-coverage gate (18%, today's number rounded down - raise it as tests
grow), `cargo audit` and Semgrep; for `ui/` eslint (`ui/eslint.config.js`: `any` and
missing hook dependencies are warnings only), `tsc -b`, the build, `npm test`,
`npm audit` and Semgrep. `mutation.yml` (cargo-mutants over `api/`) runs only by hand,
from the Actions tab. The three Dockerfiles carry a `nosemgrep` marker for running as
root, with the reason beside it.

Two environment quirks on Windows
hosts: Vite's module cache lives in the `node_modules` volume and survives restarts, and
bind mounts do not deliver inotify events. If the UI looks stale after an edit:

```bash
docker exec wve-ui-dev sh -c 'rm -rf /app/node_modules/.vite' && docker compose -f docker-compose.dev.yml restart ui
```

The dev and production stacks carry **explicit, different compose project names**.
Without that they derive the same name from the folder, and starting one adopts and
recreates the other's containers.

**There is a fourth document, and it is not in this repository.** An Obsidian vault at
`C:\Users\USERR\Documents\AI Things\Web Video Editor\` holds 33 notes — one per concern
— explaining the reasoning behind the awkward parts in more depth than this document has
room for, plus eight that describe the code itself (routes, data shapes, function maps,
build and test recipes) so a session can orient without re-reading the source. It is part of the deliverable, not a side note: **updating it is part of
finishing a change**, in the same pass, and `CLAUDE.md` says how to check it. Because
nothing in the code points at it, it goes stale without anyone noticing. When it
disagrees with this document, this document wins.

**A note on how this was built, because it matters for whatever comes next.** Every
non-obvious behaviour in section 4 was found by measuring output, not by reasoning about
it — and in several cases the measurement contradicted a plan that looked sound. The
concat-demuxer route produced perfect-looking timestamps and a broken file. `-vf setsar`
appeared to work and did nothing. A saved position restored itself as zero while every
code path ran without error. If you change the export engine, verify the *output*:
duration, frame count, a decode pass, and a PSNR check against the source frame. The
tooling for all four is in `spike/`.
