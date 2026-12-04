#!/bin/sh
# Install the shared base config, layer the local settings on top, then run
# Postfix in the foreground.
set -eu
cp /edge/postfix/main.cf /edge/postfix/master.cf /etc/postfix/
grep -Ev '^[[:space:]]*(#|$)' /local/local.cf | while IFS= read -r line; do
  case "${line%%=*}" in
    */*) postconf -P "$line" ;;  # service/type/parameter
    *) postconf -e "$line" ;;
  esac
done
postfix check
exec postfix start-fg
