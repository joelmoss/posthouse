# Posthouse

Posthouse is an email service for people with their own domain: we receive,
store and send their mail, and they use it only through our apps.

## People and Workspaces

**Workspace**:
What a household, team or business has on Posthouse: it owns their domains
and mailboxes, and it is what pays.
_Avoid_: Account, customer, organisation, tenant, team

**User**:
A person who signs in to Posthouse, with their own passkeys and devices. A
User can be a member of several Workspaces.
_Avoid_: Member, account, login

**Device**:
One installed app signed in as one User, with its own refresh token, which can
be revoked from the website.
_Avoid_: Client, session, install

**Website session**:
A User signed in to posthouse.email in a browser. It can be signed out from
the website, like a Device, but it is not one.
_Avoid_: Web Device

**Sign-in address**:
The Address a User signed up with, which they sign in with when using a
password. It belongs to one User only, and stays theirs if the Address is
later removed.
_Avoid_: Username, login, email

**Recovery address**:
An optional email address outside all of a User's Workspaces, which gets them
back in when they can't sign in.

## Domains and addresses

**Domain**:
A domain name a Workspace brings to Posthouse, such as `example.com`. It
belongs to exactly one Workspace; a Workspace can have several.
_Avoid_: Custom domain (every domain is one), site

**Unverified** (Domain stage):
A Domain just brought to Posthouse, whose ownership isn't proven yet. Nothing
can be done with it until it is.
_Avoid_: Pending

**Verified** (Domain stage):
The Domain's ownership is proven. Addresses can be created, old mail
imported, and mail received once the domain's MX points to Posthouse, but
nothing is sent yet.

**Sending-ready** (Domain stage):
A Verified Domain whose records let Posthouse send mail as it. Sending still
waits for payment.

**Receiving** (Domain stage):
A Sending-ready Domain whose mail now arrives at Posthouse directly. The last
step of a switch-over.
_Avoid_: Live, active

**Ownership record**:
The DNS record that proves a Workspace controls a Domain: a TXT record at
`_posthouse.<domain>`, whose value holds a code that is that Domain's own.
It is needed only once: when it is found, the Domain becomes Verified, and
removing it later changes nothing.
_Avoid_: Verification record

**Check**:
One look at a Domain's DNS records, asking its own nameservers, which moves
the Domain to the stage its records earn, or back after records stop being
right. Run when the records page loads, on "Check now", and by a Job hourly
then daily. Only the Job's Checks move a Domain back.
_Avoid_: Verification, scan, poll

**Review**:
Something the domain checks found about a Domain that a person should look
at: a blocklist listing, a blocklist lookup that kept failing, or a domain
registered recently or at a date its registry won't say. Raised at sign-up
or by a Job, and decided by Posthouse's staff: it is open until they clear it or
decide against the Domain. A Domain with an open one is **in review**, and with
one decided against it is **refused**. Neither can send. A listing as an abused
legitimate domain doesn't stop a Domain becoming Verified. A listing as spam,
phishing, malware or botnet does until it is cleared. A lookup that kept failing
does until a later one is clean, or it is cleared.
_Avoid_: Flag (that is on Messages), report, alert

**Address**:
An email address at a Domain, such as `joel@example.com`: something mail is
sent to. It delivers into exactly one Mailbox in the same Workspace. It never
contains a `+`: mail to `joel+anything@example.com` is delivered as if sent
to `joel@example.com`.
_Avoid_: Email, alias, inbox

**Mailbox**:
Where mail is kept: its messages, threads and labels. It belongs to a
Workspace, and one or more Users have access to it.
_Avoid_: Inbox, account, folder

**Mailbox name**:
What people see beside the Address on mail sent from a Mailbox, such as `Joel Moss`. It belongs to
the Mailbox, not to a User, so everyone who sends from it sends with the same one. Only a Mailbox
from before there were names can have none.
_Avoid_: Display name, sender name, full name

**Primary address**:
The one Address a Mailbox sends from by default.

**Home domain**:
The Domain of a Mailbox's primary address, under which the Mailbox is listed.

**Required address**:
`postmaster@` or `abuse@` at a Domain. It is created when the Domain is
Verified, can be moved to any Mailbox in the Workspace, and is never deleted
while its Domain exists
([ADR 0021](docs/adr/0021-required-addresses.md)).
_Avoid_: Role address, system address

## Mail

**Message**:
One email, as sent or received.
_Avoid_: Email, mail item

**Draft**:
A Message still being written, which carries the Drafts label. Each save gives it a new
raw message.
_Avoid_: Unsent mail, outgoing message

**Reply**:
A Draft that answers a Message, or the Message it becomes once it is sent. It names what it answers
in its headers, which puts it in the same Thread while its subject stays the same.
_Avoid_: Response

**Forward**:
A Draft that passes a Message on, with its files, or the Message it becomes once it is sent. It
answers nothing, so it is in a Thread of its own.
_Avoid_: Redirect, share

**Quote**:
The original under what is typed in a Reply or a Forward, below a line that says who wrote it and
when. In a Forward several lines say that, and whom it went to. It can't be changed.
_Avoid_: Quoted text, citation

**Thread**:
The Messages in one Mailbox that belong to one conversation.
_Avoid_: Conversation, chain

**Label**:
A tag on a Message that says where it shows. A Message carries at least one and can
carry several, and a Thread shows the labels of all its Messages. One in Trash shows only as Trash,
whatever else it carries.
_Avoid_: Folder, tag, category

**System label**:
A label every Mailbox has and no one can delete: Inbox, Archive, Sent, Drafts,
Junk and Trash.

**Flag**:
A yes-or-no fact about a Message: Read, Starred or Answered. Unlike a Label, it
says nothing about where the Message shows.
_Avoid_: Label (for these), status

**Junk**:
The system label for mail judged to be spam, by us as it arrives or by a person
later. A Message in Junk is alone in its Thread.
_Avoid_: Spam folder

**Delivery**:
The sending of one Message to its recipients outside the Mailbox. It is
waiting, handing over, handed over, uncertain or failed. Mail coming in is
never a Delivery, though an Address delivers into a Mailbox.
_Avoid_: Send (that is the Action), dispatch

**Report**:
A Message we put in the sender's Inbox when a Delivery fails, or when our own mail
server gives up on some of the recipients of one it was handed, saying who didn't
get the message. It is in the Thread of the message it is about, or starts one if
that has been deleted or is in Junk. One that another server sends, or that someone forges, is
ordinary mail.
_Avoid_: Bounce (for ours), notification, failure notice

**Suppressed address**:
An email address a Workspace can't send to, because our own mail server
reported that it doesn't exist.
_Avoid_: Blocked address, blacklist

**Daily limit**:
How many recipients a Workspace can send to in one day, in UTC. A message to 20
people counts as 20. It is lower for the first 14 days after the Workspace is
first allowed to send.
_Avoid_: Quota, rate limit (that is on requests)

## Moving in

**Switch-over**:
The staged move of a Domain to Posthouse, in which mail keeps arriving at the
old provider until MX is moved last.
_Avoid_: Migration, cut-over

**Import**:
Copying a Mailbox's old mail in from another provider, and fetching new mail
from it until the switch-over ends.

## Running Posthouse

**Audit trail**:
The record of who created, changed or removed a Workspace's people and setup,
of sign-ins and sign-outs, and of what Posthouse's staff did to a Delivery or a
Job, kept for security and support for a limited time. It never holds anything
a Message says, or who it is to.
_Avoid_: Audit log, activity log, change log (that is a Mailbox's history for
sync)

**Job**:
A piece of work the server does in the background, such as checking a
Domain's records, queued to run now or later and tried again if it fails.
After failing too many times it is dead, and kept for a while so someone can
see why.
_Avoid_: Task, cron job, background worker (the worker is what runs a Job)

## Sync

**Version**:
A Mailbox's change counter. It only goes up; every Message and Label records
the version at which it last changed.

**History**:
The run of versions between one restore from a backup and the next. The same
Version in two Histories can mean different changes.
_Avoid_: Epoch, generation, timeline (that is Postgres's)

**Deletion marker**:
A record that something was removed from a Mailbox, and at which version, so
devices that have been away learn of it. Kept for a limited time.
_Avoid_: Tombstone

**Resync**:
Fetching a Mailbox's metadata again in full, because a device has been away
longer than its deletion markers are kept. Bodies already on the device are
kept.
_Avoid_: Reset, full sync

**Action**:
Something a User does to mail on a device (archive, label, delete, send),
applied there at once and sent to the server later.

**Outbox**:
The queue of a device's Actions waiting to reach the server.
_Avoid_: Queue (alone), pending changes

**Nudge**:
A signal to an app that something it syncs has changed, so it fetches it now.
_Avoid_: Notification (that means an alert the person sees), ping

**View**:
One Label of one Mailbox, as an app lists it: the Threads in which any Message
carries that Label, newest first. A Message in Trash counts only towards the
Trash View.
_Avoid_: Folder, list, filter
