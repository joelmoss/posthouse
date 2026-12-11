# Mail edge

Postfix (SMTP) and Rspamd (spam scoring, SPF, DKIM, DMARC), in front of the
Posthouse server.

The files here are the **shared base**, used unchanged in every environment.
Each environment layers its own settings on top:

| Layer | Local (`bin/dev`) | Production |
| --- | --- | --- |
| Postfix | `infra/local/postfix/local.cf`, applied with `postconf -e` | the Ansible edge role |
| Rspamd | `infra/local/rspamd/override.d/` | the Ansible edge role, and posthouse-ops' `rspamd/` in `override.d/` |

The edge role is described in `infra/ansible/README.md`. Spam thresholds,
custom rules and abuse limits belong in the production overlay, in the
private posthouse-ops repository, never in this public one.
