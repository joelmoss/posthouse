#!/bin/sh
# Install the shared base config, layer the local settings on top if there are
# any, then run Postfix in the foreground.
set -eu
cp /edge/postfix/main.cf /edge/postfix/master.cf /etc/postfix/
if [ -f /local/local.cf ]; then
  grep -Ev '^[[:space:]]*(#|$)' /local/local.cf | while IFS= read -r line; do
    case "${line%%=*}" in
      */*) postconf -P "$line" ;;  # service/type/parameter
      *) postconf -e "$line" ;;
    esac
  done
fi
# On a network with no way out, Docker's own DNS won't ask another server, so
# an instance that needs one asks it directly.
if [ -n "${MAIL_DNS:-}" ]; then
  echo "nameserver $MAIL_DNS" > /etc/resolv.conf
fi
postfix check
exec postfix start-fg
