#!/bin/sh
# Make the stand-in's certificate and the folder it files mail in, then start
# Postfix as the other instances do.
set -eu
openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj /CN=mail.provider.test \
  -keyout /tmp/key.pem -out /tmp/cert.pem 2>/dev/null
(umask 077; cat /tmp/key.pem /tmp/cert.pem > /etc/postfix/stand-in.pem)
rm /tmp/key.pem /tmp/cert.pem
mkdir -p /var/mail
chown 65534:65534 /var/mail
exec /usr/local/bin/entrypoint.sh
