# Asterisk PBX for Kiri VoiceOps' self-hosted phone channel.
FROM alpine:3.22
RUN apk add --no-cache asterisk asterisk-sounds-en
COPY conf/ /opt/kiri-asterisk/
COPY entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh
EXPOSE 5060/udp 5060/tcp 8088/tcp 10000-10019/udp
ENTRYPOINT ["/entrypoint.sh"]
