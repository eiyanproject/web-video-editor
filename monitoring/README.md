# monitoring/

`web-video-editor.rules.yml`: the alert rules for this app (API down, share
unmounted, export queue stalled). They are written here, next to the metrics
they use, and deployed by copying them into
[homelab-monitoring](https://github.com/eiyanproject/homelab-monitoring).
Nothing in this repo loads the file. See [docs/MONITORING.md](../docs/MONITORING.md).
