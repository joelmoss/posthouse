# Mail edge

Postfix (SMTP) and Rspamd (spam scoring, SPF, DKIM, DMARC), in front of the
Posthouse server.

The files here are the **shared base**, used unchanged in every environment.
Each environment layers its own settings on top:

| Layer | Local (`bin/dev`) | Production |
| --- | --- | --- |
| Postfix | `infra/local/postfix/local.cf`, applied with `postconf -e` | the Ansible edge role |
| Rspamd | `infra/local/rspamd/override.d/` | a private overlay installed by Ansible |

Spam thresholds, custom rules and abuse limits belong in the production
overlay, never in this public repository.
