#!/usr/bin/env bash
# Checks monitoring/web-video-editor.rules.yml: every metric an alert uses is
# one api/src/obs.rs really emits, and every alert has a summary and an Action.
# Uses promtool for the syntax check when it is installed.
set -euo pipefail
cd "$(dirname "$0")/.."
f=monitoring/web-video-editor.rules.yml
fail=0
for m in $(grep -o 'veditor_[a-z_]*' "$f" | sort -u); do
  grep -q "$m" api/src/obs.rs || { echo "FAIL: $f uses $m, not emitted by obs.rs"; fail=1; }
done
n=$(grep -c '^      - alert:' "$f")
[ "$(grep -c 'summary:' "$f")" = "$n" ] || { echo "FAIL: every alert needs a summary"; fail=1; }
[ "$(grep -c 'Action:' "$f")" = "$n" ] || { echo "FAIL: every alert needs an Action"; fail=1; }
if command -v promtool >/dev/null; then promtool check rules "$f" || fail=1
else echo "note: promtool not installed, syntax not checked"; fi
[ $fail = 0 ] && echo "ok: $n alerts"
exit $fail
