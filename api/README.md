# api/

The Rust back end (Axum + SQLite).

| File | Responsibility |
|---|---|
| `src/main.rs` | Server set-up, routes, settings, SMB share |
| `src/media.rs` | `ffprobe` metadata cache, keyframe index, thumbnails and scrub sprites |
| `src/edit.rs` | Segments and saved cut lists |
| `src/export.rs` | The export engine: keyframe-snap copy, smart-cut, joins, remux, job queue and logs |
| `src/db.rs` | SQLite storage |
| `src/errors.rs` | Error types turned into clear API responses |
| `src/obs.rs` | Health, readiness and `/metrics` for homelab-monitoring |
| `tests/log_hygiene.rs` | Fails the build if any log line could include a file name |

`Dockerfile` builds the production image; `Dockerfile.dev` is for local work.
