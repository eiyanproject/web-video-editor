# ui/

Two front ends in one React + TypeScript project, built with Vite and served
by nginx.

| Path | Purpose |
|---|---|
| `index.html`, `src/App.tsx` | Desktop UI: Timeline, Scrubber, SegmentList, ExportPanel, Batch, Jobs, SavedCuts, Settings, Logs |
| `phone.html`, `src/phone/` | Phone UI on its own port: touch scrub pad, timecode wheels, jobs sheet |
| `src/lib/` | Shared logic: playback, job store, error handling, telemetry |
| `tests/` | Unit tests for the job store and error handling |
| `entrypoint.sh` | Writes the nginx config at start-up: proxying to the API, optional TLS and login, no caching of HTML (`nginx.conf` is an unused leftover) |

Both front ends read and write the same cut lists, so an edit started on one
continues on the other.
