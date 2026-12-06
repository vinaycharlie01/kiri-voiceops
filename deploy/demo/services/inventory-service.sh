#!/bin/sh
# Demo inventory service: healthy, but holds ~150 MiB so its memory use is visibly high.
echo "$(date -u +%FT%TZ) INFO inventory-service starting"
dd if=/dev/zero of=/dev/shm/cache bs=1M count=150 2>/dev/null
echo "$(date -u +%FT%TZ) INFO warmed 150 MiB product cache"
mkdir -p /www && echo ok > /www/health
echo "$(date -u +%FT%TZ) INFO inventory-service ready on :8081"
exec httpd -f -p 8081 -h /www
