# 0031. Deleted mail is kept 15 days, so it can be brought back

Accepted, 2026-12-24. It supersedes one consequence of
[ADR 0018](0018-stored-mail-encrypted-per-workspace.md): that deleting a
Workspace's key makes its mail unreadable at once, in any copy of the storage.
The rest of it stands.

The mail bucket has versioning on, and removes a deleted object for good 15 days
after its deletion. Until then the object is hidden, and can be brought back.

From M2 the server deletes stored messages, so a bug or a mistake there could
lose mail that exists nowhere else. A database restored from a backup also names
messages deleted since that backup, and would show mail that won't open. The
database's backups go back about 14 days, so 15 days of hidden objects covers
any of them.

## Considered options

- **Delete at once.** Deleted mail would be gone sooner, but a bug could lose
  mail for good, and a restore would bring back Messages without their content.
- **Keep hidden objects longer than the backups.** An object can only be found
  through its Message's row and its Workspace's key, so once no backup holds
  those, the object is no use to anyone.
- **Hold deletions back in the server instead.** The same bugs could then undo
  the protection, and a restored database wouldn't know what had been held.

## Consequences

- Deleting a Workspace's key still stops the server reading its mail at once.
  But the key stays in the database's backups, so someone with the bucket, a
  backup, the backups' passphrase and the master key could read that mail until
  its hidden objects go.
- Deleted mail outlasts its deletion: a message by 15 days and a day or two more,
  and its addresses, subject and snippet by up to about 32 days, in the backups.
  The privacy policy must say so. [Deleted mail](../deleted-mail.md) holds the
  current times.
- It doesn't guard against a stolen key: whoever holds the bucket's key can erase
  the hidden objects too.
- Restoring the database undoes the deletions people made since the backup, so
  they must be told.
