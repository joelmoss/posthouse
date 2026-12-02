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

**Recovery address**:
An email address outside all of a User's Workspaces, used to get back in when
they can't sign in.

## Domains and addresses

**Domain**:
A domain name a Workspace brings to Posthouse, such as `example.com`. It
belongs to exactly one Workspace; a Workspace can have several.
_Avoid_: Custom domain (every domain is one), site

**Verified** (Domain stage):
The Domain's ownership is proven. Addresses can be created and old mail
imported, but nothing is sent or received yet.

**Sending-ready** (Domain stage):
A Verified Domain whose records let Posthouse send mail as it. Sending still
waits for payment.

**Receiving** (Domain stage):
A Sending-ready Domain whose mail now arrives at Posthouse directly. The last
step of a switch-over.
_Avoid_: Live, active

**Address**:
An email address at a Domain, such as `joel@example.com`: something mail is
sent to. It delivers into exactly one Mailbox in the same Workspace.
_Avoid_: Email, alias, inbox

**Mailbox**:
Where mail is kept: its messages, threads and labels. It belongs to a
Workspace, and one or more Users have access to it.
_Avoid_: Inbox, account, folder

**Primary address**:
The one Address a Mailbox sends from by default.

**Home domain**:
The Domain of a Mailbox's primary address, under which the Mailbox is listed.

## Mail

**Message**:
One email, as sent or received.
_Avoid_: Email, mail item

**Thread**:
The Messages in one Mailbox that belong to one conversation.
_Avoid_: Conversation, chain

**Label**:
A tag on a Message that says where it shows. A Message can carry several, and
a Thread shows the labels of all its Messages.
_Avoid_: Folder, tag, category

**System label**:
A label every Mailbox has and no one can delete: Inbox, Sent, Drafts, Junk and
Trash.

**Junk**:
The system label for mail judged to be spam.
_Avoid_: Spam folder

## Moving in

**Switch-over**:
The staged move of a Domain to Posthouse, in which mail keeps arriving at the
old provider until MX is moved last.
_Avoid_: Migration, cut-over

**Import**:
Copying a Mailbox's old mail in from another provider, and fetching new mail
from it until the switch-over ends.

## Sync

**Version**:
A Mailbox's change counter. It only goes up; every change to the Mailbox
records the version at which it happened.

**Action**:
Something a User does to mail on a device (archive, label, delete, send),
applied there at once and sent to the server later.

**Outbox**:
The queue of a device's Actions waiting to reach the server.
_Avoid_: Queue (alone), pending changes

**Nudge**:
A signal to an app that a Mailbox has a new version, so it syncs now.
_Avoid_: Notification (that means an alert the person sees), ping
