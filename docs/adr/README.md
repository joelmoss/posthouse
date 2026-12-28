# Decision records

Short records of decisions that shape the code: what was decided, and why.
Number them in order and never rewrite an accepted one; supersede it with a new
record instead.

| # | Decision |
| --- | --- |
| [0001](0001-one-repository.md) | One repository for the server, engine, apps and mail edge |
| [0002](0002-only-the-server-touches-postgres.md) | Only the server touches Postgres; it also serves the website |
| [0003](0003-public-repository-and-licence.md) | A public repository under FSL-1.1-ALv2, with no secrets in it |
| [0004](0004-local-stack.md) | The local stack, sharing the mail edge config with production |
| [0005](0005-secrets-and-private-config.md) | Secrets in Google Secret Manager, private config in a private repo |
| [0006](0006-workspaces-own-mailboxes.md) | Workspaces own Domains and Mailboxes; Users join them |
| [0007](0007-a-change-log-per-mailbox.md) | One change log per Mailbox |
| [0008](0008-labels-on-messages.md) | Labels on Messages, no folders |
| [0009](0009-changes-return-latest-state.md) | Changes return each object's latest state, not a log of operations |
| [0010](0010-outbox-replayed-over-server-state.md) | Devices replay the outbox over the server's state |
| [0011](0011-sqlx-and-plain-sql.md) | sqlx and plain SQL migrations |
| [0012](0012-mailbox-scoped-keys.md) | Objects in a Mailbox are keyed by Mailbox and ID |
| [0013](0013-passkey-sign-in-without-an-address.md) | Passkey sign-in without an address first |
| [0014](0014-verified-is-the-floor.md) | Verified is the floor: the Ownership record is needed only once |
| [0015](0015-audit-by-trigger.md) | Audit by trigger, with an actor on every write |
| [0016](0016-audit-entries-kept-12-months.md) | Audit entries are kept 12 months, past a deletion |
| [0017](0017-a-job-runs-inside-the-transaction-that-claims-it.md) | A job runs inside the transaction that claims it |
| [0018](0018-stored-mail-encrypted-per-workspace.md) | Stored mail is encrypted per Workspace, in chunks, under hidden names |
| [0019](0019-no-plus-in-addresses.md) | No `+` in Addresses; `+anything` goes to the base Address |
| [0020](0020-migrations-named-by-time.md) | Migrations are named by time; the local stack passes over others' |
| [0021](0021-required-addresses.md) | `postmaster@` and `abuse@` are Required addresses |
| [0022](0022-rusqlite-in-the-engine.md) | `rusqlite` in the engine, with one writer and a pool of readers |
| [0023](0023-tokens-in-the-keychain-after-first-unlock.md) | Tokens in the Keychain after first unlock, on this Device only |
| [0024](0024-ssh-over-tailscale-with-port-22-shut.md) | SSH over Tailscale, with port 22 shut except for a first run or a way back in |
| [0025](0025-archive-is-a-system-label.md) | Archive is a System label, which replaces Inbox |
| [0026](0026-a-restore-begins-a-new-history.md) | A restore begins a new history, and every version belongs to one |
| [0027](0027-keep-the-store-until-someone-says-otherwise.md) | Keep the store until someone says otherwise, superseding a consequence each of 0022 and 0023 |
| [0028](0028-operators-actions-audited-by-code.md) | An operator's action on a Delivery or a job is audited by code, not by trigger |
| [0029](0029-admin-pages-behind-tailscale-serve.md) | The admin pages are on a Unix socket behind `tailscale serve`, which says who is asking |
| [0030](0030-keep-a-store-that-wont-open-or-has-no-history.md) | Keep a store that won't open at launch, or that has no History, superseding part of 0027 |
| [0031](0031-deleted-mail-is-kept-15-days.md) | Deleted mail is kept 15 days, so it can be brought back, superseding a consequence of 0018 |
| [0032](0032-what-outlasts-a-deletion-and-what-a-restore-undoes.md) | What outlasts a deletion, and what a restore undoes, superseding two consequences of 0031, with an exception to 0002 for bringing a message back |
| [0034](0034-reports-come-by-a-path-of-their-own.md) | The outbound Postfix's reports come by a path of their own, tied to their Delivery by the envelope's ID |
| [0035](0035-deleting-adds-trash-and-keeps-the-other-labels.md) | Deleting adds Trash and keeps the other Labels, and mail in Trash counts only towards the Trash View, superseding part of 0008 |
| [0036](0036-junk-keeps-no-other-label-but-sent.md) | Marking mail as Junk takes off every other Label but Sent |
| [0037](0037-a-message-with-no-label-goes-to-the-inbox.md) | A Message that a change would leave with no Label goes to the Inbox, and the server decides, superseding part of 0035 |
| [0038](0038-a-draft-is-kept-where-it-is-written.md) | A draft is kept where it is written until the server has it, and its text is never dropped |
| [0039](0039-unfinished-uploads-on-the-servers-disk.md) | Unfinished uploads are held on the server's own disk, encrypted, and may be lost |
