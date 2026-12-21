# scripts/

Read-only checks; none of them change anything.

| Script | Checks |
|---|---|
| `check-igpu.sh` | Whether a Proxmox host's integrated GPU is ready for hardware encoding |
| `check-alert-rules.sh` | That the alert rules in `monitoring/` are valid |
| `check-html-cache.sh` | That nginx never caches the HTML pages (so updates show up at once) |
