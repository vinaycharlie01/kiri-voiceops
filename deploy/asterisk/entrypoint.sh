#!/bin/sh
# Fills the config templates from the environment, then runs Asterisk.
set -eu
: "${EXTERNAL_IP:?set EXTERNAL_IP to this computer's Wi-Fi address}"
: "${SIP_PASSWORD:?set SIP_PASSWORD}"
: "${ARI_PASSWORD:?set ARI_PASSWORD}"
esc() { printf '%s' "$1" | sed 's/[\/&|]/\\&/g'; }
for f in /opt/kiri-asterisk/*.conf; do
  sed -e "s|@EXTERNAL_IP@|$(esc "$EXTERNAL_IP")|g" \
      -e "s|@SIP_PASSWORD@|$(esc "$SIP_PASSWORD")|g" \
      -e "s|@ARI_PASSWORD@|$(esc "$ARI_PASSWORD")|g" \
      "$f" > "/etc/asterisk/$(basename "$f")"
done
chmod 600 /etc/asterisk/pjsip.conf /etc/asterisk/ari.conf
exec asterisk -f -vvv
