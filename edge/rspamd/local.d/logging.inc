# Rspamd logs to the console, never a file: systemd puts it in the journal,
# under the journal's cap, and Docker in the container's log. Its own default
# is a file, /var/log/rspamd/rspamd.log, which Rspamd's image already
# overrides with RSPAMD_LOG_TYPE and Debian's package doesn't.
type = "console";
