#!/bin/sh
# Demo payment service. /control/payment.fail controls failure:
#   a number N  - the next N starts fail (and a running instance crashes)
#   "always"    - every start fails (shows that Kiri reports failed recovery)
FAIL=/control/payment.fail

crash() {
  echo "$(date -u +%FT%TZ) ERROR database connection timeout after 5000ms (host=postgres:5432 db=payments)"
  echo "$(date -u +%FT%TZ) FATAL could not initialise the connection pool; exiting with status 1"
  exit 1
}

echo "$(date -u +%FT%TZ) INFO payment-service starting (pid $$)"
echo "$(date -u +%FT%TZ) INFO connecting to postgres:5432 as app"
if [ -f "$FAIL" ]; then
  n=$(cat "$FAIL")
  if [ "$n" = "always" ]; then
    sleep 2; crash
  elif [ "$n" -gt 0 ] 2>/dev/null; then
    echo $((n - 1)) > "$FAIL"
    sleep 2; crash
  fi
fi
nc -w 3 postgres 5432 </dev/null && echo "$(date -u +%FT%TZ) INFO connected to postgres:5432" \
  || echo "$(date -u +%FT%TZ) WARN postgres:5432 not reachable yet"
mkdir -p /www && echo ok > /www/health
httpd -p 8080 -h /www
echo "$(date -u +%FT%TZ) INFO payment-service ready on :8080"
# A failure triggered while running crashes this instance too.
while true; do
  if [ -f "$FAIL" ] && [ "$(cat "$FAIL")" != "0" ]; then
    crash
  fi
  sleep 1
done
