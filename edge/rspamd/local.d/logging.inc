# Rspamd logs to the console, never a file, so systemd puts its lines in the
# journal and Docker in the container's log. Rspamd's own default is a file,
# /var/log/rspamd/rspamd.log. Rspamd's container image already logs to the
# console, through RSPAMD_LOG_TYPE; Debian's package doesn't.
type = "console";

# At its default, "info", Rspamd logs each message's Message-ID and what each
# module looked for. The line below is logged at "notice".
level = "notice";

# One line a scan, with what Postfix's own lines hold: the queue ID, the
# sending server's address, the envelope sender and recipients, and the
# verdict with the symbols' names and scores. Rspamd's default line also
# holds the Message-ID, the header recipients, a digest of the message and
# each symbol's details, such as domains linked from the body and
# attachments' names: logs never hold anything from a message's content
# (docs/architecture.md).
log_format = "$if_qid{qid: <$>, }$if_ip{ip: $, }$if_smtp_from{from: <$>, }$if_smtp_rcpts{rcpts: <$>, }(default: $is_spam ($action): [$scores] [$symbols_scores]), len: $len, time: $time_real, dns req: $dns_req";
