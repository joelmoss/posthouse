# Mail edge

Postfix (SMTP) and Rspamd (spam scoring, SPF, DKIM, DMARC), in front of the
Posthouse server. Rspamd checks what comes in through Postfix. What goes out, the
server signs, and gives Rspamd a copy to score.

There are two Postfix instances. `postfix/` takes mail from the internet
([docs/receiving-mail.md](../docs/receiving-mail.md)), and `postfix-outbound/`
sends the server's mail to it ([docs/sending-mail.md](../docs/sending-mail.md)).

The files here are the **shared base**, used unchanged in every environment.
Each environment layers its own settings on top:

| Layer | Local (`bin/dev`) | Production |
| --- | --- | --- |
| Postfix, inbound | `infra/local/postfix/local.cf`, applied with `postconf -e` | the Ansible edge role |
| Postfix, outbound | `infra/local/postfix/outbound.cf`, applied the same way | the Ansible edge role |
| Rspamd | `infra/local/rspamd/override.d/` | the Ansible edge role, and posthouse-ops' `rspamd/` in `override.d/` |

The outbound Postfix's base sends its log to standard output, where
`log-filter` takes every address out of it. An overlay sets its two names, and,
where they differ from the base's, where it listens, and where the server answers
its lookups and takes its reports. On a machine that runs the inbound one too, it
also gives this one folders of its own, `queue_directory` and `data_directory`. It
must never set `maillog_file`, or the log would hold addresses again. The service
must run Postfix as `log-filter postfix start-fg`:
Postfix writes its log to standard output only when run in the foreground.

The edge role is described in `infra/ansible/README.md`. Spam thresholds,
custom rules and abuse limits belong in the production overlay, in the
private posthouse-ops repository, never in this public one.
