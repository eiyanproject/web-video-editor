# Web Video Editor

A self-hosted, browser-based video trimmer for my network media library. Cut a
long video into segments, drop the ones you don't want, and export the rest,
with **frame-exact cut points and almost no re-encoding**. Built with Claude Code.

## The idea: smart-cut

Video can only be copied losslessly from a keyframe, usually every 2–10
seconds, so a plain `ffmpeg -c copy` cut lands at the nearest keyframe, not
where you asked. This project **re-encodes only the second or two at each cut
boundary** and copies everything else byte for byte. In a measured 119 s
export, only 7.3 s (6%) was re-encoded. The timeline shows keyframe ticks and
labels each cut `lossless` or `exact · re-encodes 1.8s` before you export.

## What it does

- Browse an SMB share, play and scrub on a zoomable timeline, step frame by frame.
- Export as one joined file, one file per segment, or a "safe join".
- Remux between MP4, MKV, TS and MOV, in bulk from a Batch tab.
- Saved cut lists (SQLite) with a searchable library and queued conversion.
- A log for every job, kept across restarts.
- A separate **phone front end** with touch scrubbing; edits carry over
  between desktop and phone.
- Works entirely from the keyboard.

```
 browser (desktop UI :80 / phone UI :8081, nginx)
        │
        ▼
 Rust API ── ffprobe / ffmpeg ── SMB share on the NAS
        │
     SQLite (settings, cut lists, job logs)
```

**Stack:** Rust (Axum) · TypeScript · React · Vite · FFmpeg · SQLite · nginx ·
Docker Compose · Proxmox LXC · GitHub Actions

## Repository layout

| Folder | What's in it |
|---|---|
| [`api/`](api/) | The Rust back end: media probing, edits, export engine |
| [`ui/`](ui/) | Desktop and phone front ends |
| [`scripts/`](scripts/) | Read-only checks: GPU readiness, alert rules, HTML caching |
| [`monitoring/`](monitoring/) | Alert rules for homelab-monitoring |
| [`spike/`](spike/) | The proof-of-concept that validated smart-cut before building |
| [`docs/`](docs/) | Monitoring guide and the full write-up |
| `PLAN.md` | Architecture and the smart-cut algorithm |
| `HANDOVER.md` | Deployment, design decisions, known limits, what's next |
| `SETUP-LXC.md` | Running it in a Proxmox container |
| `docker-compose*.yml`, `install.sh` | Running and installing it |

Full technical details: [docs/DETAILS.md](docs/DETAILS.md).
