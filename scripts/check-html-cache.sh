#!/bin/sh
# Renders ui/entrypoint.sh's nginx config with nginx stubbed out and checks the
# no-cache rule for the HTML pages, with and without basic auth. No Docker needed.
# For the live check use: curl -sI http://HOST/ ; curl -sI http://HOST:8081/
set -eu
SRC="$(cd "$(dirname "$0")/.." && pwd)/ui/entrypoint.sh"
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
mkdir -p "$T/bin"
printf '#!/bin/sh\nexit 0\n' > "$T/bin/nginx"; cp "$T/bin/nginx" "$T/bin/getent"
printf '#!/bin/sh\nexit 0\n' > "$T/bin/htpasswd"
chmod +x "$T/bin/"*
sed "s#/etc/nginx/conf.d/default.conf#$T/default.conf#; s#/etc/nginx/.htpasswd#$T/htpasswd#g" "$SRC" > "$T/e.sh"
fail=0
for auth in "" "u"; do
  if [ -n "$auth" ]; then export AUTH_USER=u AUTH_PASS=p; else unset AUTH_USER AUTH_PASS || true; fi
  PATH="$T/bin:$PATH" sh "$T/e.sh" >/dev/null
  n=$(grep -c 'add_header Cache-Control "no-cache" always;' "$T/default.conf")
  [ "$n" = 2 ] || { echo "FAIL (auth='$auth'): expected 2 no-cache rules (desktop, phone), got $n"; fail=1; }
  grep -q 'location ~\* \\.html\$ {' "$T/default.conf" || { echo "FAIL: html location missing/mangled"; fail=1; }
  grep -q '/assets' "$T/default.conf" && { echo "FAIL: /assets/ must not be touched"; fail=1; }
  if [ -n "$auth" ]; then
    # the html location must keep auth, or it would bypass the login
    awk '/location ~\*/{f=1} f&&/auth_basic /{a++} /}/{f=0} END{exit a==2?0:1}' "$T/default.conf" \
      || { echo "FAIL: html location lost basic auth"; fail=1; }
  fi
done
[ "$fail" = 0 ] && echo "ok: HTML no-cache rendered for both front ends, assets untouched"
exit "$fail"
