//! What makes a draft a reply (docs/engine.md, "Replies"): whom it goes to, what it answers, and
//! the original quoted under it. A forward ("Forwarding") answers nothing, and has the original's
//! files.
//!
//! All of it is in `replies`, by what the app calls the draft, and none of it changes. So nothing
//! that writes a draft can lose it.

use std::collections::HashSet;
use std::path::PathBuf;

use posthouse_mime::{
    Draft, DraftFile, Picture, forward_subject, list_people, named_in, reply_subject, subject_key,
};
use posthouse_protocol::{LabelRole, Message, Person};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::drafts::{DraftContent, OpenDraft, Written, new_header, waiting_for};
use super::files::{Kept, Staged, dir_of};
use super::reads::{synced_history, system_label};
use super::{Error, Result, Store, Writes};

/// In SQL, the Message that the server puts the draft of the row `d` of `outbox_drafts` beside.
/// That is the one the first save still here joins, since later ones leave a draft in the Thread it
/// has.
pub(super) const FIRST_JOINS: &str = "(SELECT f.joins FROM outbox_drafts f
    WHERE f.mailbox_id = d.mailbox_id AND f.message_id = d.message_id
    ORDER BY f.position LIMIT 1)";

/// Whom a reply goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyTo {
    /// Whoever sent the original.
    Sender,
    /// Everyone else it went to as well.
    Everyone,
}

/// What a draft is that quotes a Message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answering {
    Reply(ReplyTo),
    /// It goes to nobody yet, and begins a Thread of its own.
    Forward,
}

/// A file of the original that a forward was begun without.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftOut {
    pub name: String,
    /// In bytes.
    pub size: u64,
    pub why: WhyLeftOut,
}

/// Why a forward was begun without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WhyLeftOut {
    /// The message would be too large to send with it.
    TooLarge,
    /// As many as a forward begins with came before it.
    TooMany,
}

/// The original under a reply or a forward, to be shown and never changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quote {
    /// Such as `On 28 Dec 2026 at 10:04, Grace Hopper <grace@example.org> wrote:`. For a forward it
    /// is several lines: that it is one, then who the original is from, when, its subject and to whom.
    pub attribution: String,
    /// A whole sanitised document, without the attribution. Its CSP blocks remote content. Its own
    /// pictures are `posthouse-part:` URLs that name the draft, or `data:` ones.
    pub html: String,
    pub has_remote_content: bool,
    /// Whether some of the original was left out, since the message would be too large to send with
    /// it. It isn't in the message, so for a reply opened from that it is false.
    pub is_shortened: bool,
}

impl Quote {
    pub(super) fn of(quote: &posthouse_mime::Quote, draft: Uuid, is_shortened: bool) -> Quote {
        let shown = crate::quote::show(quote, draft);
        Quote {
            attribution: quote.attribution.clone(),
            html: shown.html,
            has_remote_content: shown.has_remote_content,
            is_shortened,
        }
    }
}

/// Who a message is from, and who it went to.
#[derive(Clone, Debug, Default)]
pub(crate) struct People {
    pub(crate) from: Vec<Person>,
    pub(crate) reply_to: Vec<Person>,
    pub(crate) to: Vec<Person>,
    pub(crate) cc: Vec<Person>,
}

/// A Mailbox's Addresses, in lower case, and its name.
#[derive(Default)]
pub(crate) struct Own {
    pub(crate) primary: Option<String>,
    all: HashSet<String>,
    name: Option<String>,
}

impl Own {
    pub(super) fn of(conn: &Connection, mailbox_id: Uuid) -> Result<Own> {
        let found: Option<(Option<String>, String, Option<String>)> = conn
            .prepare_cached("SELECT primary_address, addresses, name FROM mailboxes WHERE id = ?1")?
            .query_row([mailbox_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        let Some((primary, addresses, name)) = found else {
            return Ok(Own::default());
        };
        let addresses: Vec<String> = serde_json::from_str(&addresses)?;
        let all = addresses.iter().chain(&primary).map(|a| a.to_lowercase());
        Ok(Own {
            all: all.collect(),
            primary,
            name,
        })
    }

    /// Who a new draft is from, as [`Draft::from`] has it: the primary Address, with the Mailbox's
    /// name if it has one. `""` if it has no Address, or has gone.
    pub(super) fn sender(&self) -> String {
        let address = self.primary.clone().unwrap_or_default();
        self.named(&address).unwrap_or(address)
    }

    /// `from` with the name that the Mailbox has now, if it is one of its own Addresses. `None` if
    /// it isn't, or the Mailbox has no name: then a draft's `From` stays as it is.
    pub(super) fn named(&self, from: &str) -> Option<String> {
        let name = self.name.as_ref()?;
        let [Ok(address)] = &named_in(from)[..] else {
            return None;
        };
        let person = Person {
            name: Some(name.clone()),
            address: address.clone(),
        };
        self.has(&person).then(|| list_people(&[person]))
    }

    /// Whether mail to this comes to the Mailbox. What follows a `+` before the `@` isn't looked
    /// at, as when mail is delivered.
    fn has(&self, person: &Person) -> bool {
        let address = person.address.trim().to_lowercase();
        let plain = address.split_once('@').map(|(local, domain)| {
            let name = local.split('+').next().unwrap_or_default();
            format!("{name}@{domain}")
        });
        self.all.contains(&address) || plain.is_some_and(|plain| self.all.contains(&plain))
    }
}

/// Whom a reply to a message goes to, in To and in Cc. Nobody is there twice, nor is the Mailbox,
/// unless that leaves nobody.
pub(crate) fn recipients(
    people: &People,
    own: &Own,
    reply_to: ReplyTo,
) -> (Vec<Person>, Vec<Person>) {
    let is_ours = people.from.iter().any(|person| own.has(person));
    let is_to_all = reply_to == ReplyTo::Everyone;
    let mut to: Vec<&Person> = Vec::new();
    if is_ours {
        to.extend(&people.to);
    } else {
        let has_reply_to = !people.reply_to.is_empty();
        to.extend(if has_reply_to {
            &people.reply_to
        } else {
            &people.from
        });
        if is_to_all {
            to.extend(&people.to);
        }
    }
    let cc: Vec<&Person> = people.cc.iter().filter(|_| is_to_all).collect();
    let mut named = HashSet::new();
    let mut others = |list: &[&Person]| -> Vec<Person> {
        let others = list.iter().filter(|person| !own.has(person));
        let others = others.filter(|person| named.insert(person.address.trim().to_lowercase()));
        others.map(|person| (*person).clone()).collect()
    };
    let found = (others(&to), others(&cc));
    if !found.0.is_empty() || !found.1.is_empty() {
        return found;
    }
    // It went from us to us alone.
    let ourselves = to.into_iter().chain(cc).chain(&people.from).next();
    (ourselves.into_iter().cloned().collect(), Vec::new())
}

/// What a reply is begun from, besides the original's raw message.
pub(crate) struct Answered {
    pub(crate) own: Own,
    /// When the server got it, in RFC 3339, if it says nothing of its date itself.
    pub(crate) received_at: String,
}

/// A reply or a forward about to be begun.
pub(crate) struct Begun {
    pub(crate) people: People,
    pub(crate) answering: Answering,
    /// The subject of what it answers.
    pub(crate) subject: String,
    pub(crate) in_reply_to: String,
    pub(crate) references: Vec<String>,
    pub(crate) quote: posthouse_mime::Quote,
    /// Whether some of the original is left out of that for its size.
    pub(crate) is_shortened: bool,
    /// What each of the quote's pictures holds, in order.
    pub(crate) pictures: Vec<Staged>,
    /// The original's files, if it is forwarded, in order.
    pub(crate) files: Vec<(DraftFile, Staged)>,
    /// Those that there is no room for.
    pub(crate) left_out: Vec<LeftOut>,
}

/// A row of `replies`.
pub(super) struct Reply {
    pub(super) as_begun: DraftContent,
    pub(super) in_reply_to: String,
    pub(super) references: Vec<String>,
    /// The Message it was begun from, if it was begun here.
    answers: Option<Uuid>,
    pub(super) quote: Option<posthouse_mime::Quote>,
    pub(super) is_shortened: bool,
    pub(super) left_out: Vec<LeftOut>,
    /// What each of the quote's pictures holds, in order.
    pub(super) pictures: Vec<Kept>,
}

impl Reply {
    pub(super) fn by_id(conn: &Connection, mailbox_id: Uuid, id: Uuid) -> Result<Option<Reply>> {
        let found = conn
            .prepare_cached(
                r#"SELECT "to", cc, subject, in_reply_to, "references", attribution, quoted_text,
                     quoted_html, is_shortened, answers, is_forward, left_out
                   FROM replies WHERE id = ?1 AND mailbox_id = ?2"#,
            )?
            .query_row([id, mailbox_id], |row| {
                let references: String = row.get(4)?;
                let attribution: Option<String> = row.get(5)?;
                let quote = match attribution {
                    Some(attribution) => Some(posthouse_mime::Quote {
                        is_forward: row.get(10)?,
                        attribution,
                        text: row.get(6)?,
                        html: row.get(7)?,
                        pictures: Vec::new(),
                    }),
                    None => None,
                };
                let left_out: String = row.get(11)?;
                let reply = Reply {
                    as_begun: DraftContent {
                        to: row.get(0)?,
                        cc: row.get(1)?,
                        subject: row.get(2)?,
                        ..DraftContent::default()
                    },
                    in_reply_to: row.get(3)?,
                    references: references.split_whitespace().map(str::to_owned).collect(),
                    quote,
                    is_shortened: row.get(8)?,
                    answers: row.get(9)?,
                    left_out: Vec::new(),
                    pictures: Vec::new(),
                };
                Ok((reply, left_out))
            })
            .optional()?;
        let Some((mut reply, left_out)) = found else {
            return Ok(None);
        };
        reply.left_out = serde_json::from_str(&left_out)?;
        let Some(quote) = &mut reply.quote else {
            return Ok(Some(reply));
        };
        let mut pictures = conn.prepare_cached(
            "SELECT content_id, content_type, hash, size FROM reply_pictures
             WHERE reply = ?1 ORDER BY place",
        )?;
        let mut rows = pictures.query([id])?;
        while let Some(row) = rows.next()? {
            let content_type: String = row.get(1)?;
            quote.pictures.push(Picture {
                content_id: row.get(0)?,
                content_type: content_type.clone(),
            });
            reply.pictures.push(Kept {
                id: Uuid::nil(),
                hash: row.get(2)?,
                file: DraftFile {
                    name: String::new(),
                    content_type,
                    size: row.get(3)?,
                },
            });
        }
        Ok(Some(reply))
    }

    /// The draft that it begins, from this Address.
    pub(super) fn draft(self, from: String) -> (Draft, Vec<Kept>) {
        let DraftContent {
            to, cc, subject, ..
        } = self.as_begun;
        let draft = Draft {
            message_id: new_header(&from),
            from,
            to,
            cc,
            subject,
            in_reply_to: self.in_reply_to,
            references: self.references,
            quote: self.quote,
            ..Draft::default()
        };
        (draft, self.pictures)
    }
}

/// Whether the Message can be replied to: it is here, isn't in Trash, and isn't a draft, nor one
/// that waits to be sent.
fn is_answerable(conn: &Connection, mailbox_id: Uuid, message_id: Uuid) -> Result<bool> {
    let Some(shown) = super::outbox::shown(conn, mailbox_id, message_id)? else {
        return Ok(false);
    };
    for role in [LabelRole::Drafts, LabelRole::Trash] {
        let label = system_label(conn, mailbox_id, role)?;
        if label.is_some_and(|label| shown.labels.contains(&label)) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Who the Message is from and went to, and when the server got it.
fn people_of(
    conn: &Connection,
    mailbox_id: Uuid,
    message_id: Uuid,
) -> Result<Option<(People, String)>> {
    if let Some(sent) = waiting_for(conn, mailbox_id, message_id)? {
        let people = People {
            from: sent.from,
            reply_to: sent.reply_to,
            to: sent.to,
            cc: sent.cc,
        };
        return Ok(Some((people, sent.received_at)));
    }
    let found: Option<([String; 4], String)> = conn
        .prepare_cached(
            r#"SELECT "from", reply_to, "to", cc, received_at
               FROM messages WHERE mailbox_id = ?1 AND id = ?2"#,
        )?
        .query_row([mailbox_id, message_id], |row| {
            let lists = [row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?];
            Ok((lists, row.get(4)?))
        })
        .optional()?;
    let Some(([from, reply_to, to, cc], received_at)) = found else {
        return Ok(None);
    };
    let people = People {
        from: serde_json::from_str(&from)?,
        reply_to: serde_json::from_str(&reply_to)?,
        to: serde_json::from_str(&to)?,
        cc: serde_json::from_str(&cc)?,
    };
    Ok(Some((people, received_at)))
}

/// The Threads that drafts of this Message show in until the server has it.
pub(super) fn threads_joined(
    conn: &Connection,
    mailbox_id: Uuid,
    message_id: Uuid,
) -> Result<Vec<Uuid>> {
    Ok(conn
        .prepare_cached(
            "SELECT DISTINCT j.thread_id FROM outbox_drafts d
             JOIN messages j ON j.mailbox_id = d.mailbox_id AND j.id = d.joins
             WHERE d.mailbox_id = ?1 AND d.message_id = ?2",
        )?
        .query_map([mailbox_id, message_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

impl Store {
    /// Whether a reply to everyone would reach anyone that a reply to the sender doesn't. Not if
    /// the Message can't be replied to.
    pub fn can_reply_to_everyone(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<bool> {
        self.readers.read(|conn| {
            let conn = conn.unchecked_transaction()?;
            if !is_answerable(&conn, mailbox_id, message_id)? {
                return Ok(false);
            }
            let Some((people, _)) = people_of(&conn, mailbox_id, message_id)? else {
                return Ok(false);
            };
            let own = Own::of(&conn, mailbox_id)?;
            let reached = |reply_to| -> HashSet<String> {
                let (to, cc) = recipients(&people, &own, reply_to);
                let people = to.iter().chain(&cc);
                people.map(|person| person.address.to_lowercase()).collect()
            };
            let by_one = reached(ReplyTo::Sender);
            Ok(!reached(ReplyTo::Everyone).is_subset(&by_one))
        })
    }

    /// What a reply to this Message, or a forward of it, is begun from. Fails with
    /// [`Error::DraftGone`] if it can't be replied to.
    pub(crate) fn answered(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<Answered> {
        self.readers.read(|conn| {
            let conn = conn.unchecked_transaction()?;
            if !is_answerable(&conn, mailbox_id, message_id)? {
                return Err(Error::DraftGone);
            }
            let people = people_of(&conn, mailbox_id, message_id)?;
            let (_, received_at) = people.ok_or(Error::DraftGone)?;
            Ok(Answered {
                own: Own::of(&conn, mailbox_id)?,
                received_at,
            })
        })
    }

    /// Where what a picture of a reply's quote holds is, and its type. They are numbered from 1.
    pub(crate) fn quoted_picture(
        &self,
        mailbox_id: Uuid,
        reply: Uuid,
        number: &str,
    ) -> Result<Option<(PathBuf, String)>> {
        let Ok(place) = number.parse::<i64>() else {
            return Ok(None);
        };
        self.readers.read(|conn| {
            let found: Option<(String, String)> = conn
                .prepare_cached(
                    "SELECT p.hash, p.content_type FROM reply_pictures p
                     JOIN replies r ON r.id = p.reply
                     WHERE r.id = ?1 AND r.mailbox_id = ?2 AND p.place = ?3",
                )?
                .query_row(params![reply, mailbox_id, place], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?;
            Ok(found.map(|(hash, content_type)| (dir_of(conn).join(hash), content_type)))
        })
    }
}

impl Writes<'_> {
    /// Begins a reply to the Message or a forward of it, which the app calls `id`. It is no draft
    /// until something in it changes.
    pub(crate) fn begin_answer(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        message_id: Uuid,
        begun: Begun,
    ) -> Result<OpenDraft> {
        // It may have gone while it was downloaded.
        if !is_answerable(self.tx, mailbox_id, message_id)? {
            return Err(Error::DraftGone);
        }
        let quote = Some(begun.quote);
        let (draft, answers) = match begun.answering {
            Answering::Reply(reply_to) => {
                let own = Own::of(self.tx, mailbox_id)?;
                let (to, cc) = recipients(&begun.people, &own, reply_to);
                let draft = Draft {
                    to: list_people(&to),
                    cc: list_people(&cc),
                    subject: reply_subject(&begun.subject),
                    in_reply_to: begun.in_reply_to,
                    references: begun.references,
                    quote,
                    ..Draft::default()
                };
                (draft, Some(message_id))
            }
            Answering::Forward => {
                let draft = Draft {
                    subject: forward_subject(&begun.subject),
                    quote,
                    ..Draft::default()
                };
                (draft, None)
            }
        };
        self.keep_reply(mailbox_id, id, &draft, answers, begun.pictures)?;
        self.tx
            .prepare_cached("UPDATE replies SET is_shortened = ?2, left_out = ?3 WHERE id = ?1")?
            .execute(params![
                id,
                begun.is_shortened,
                serde_json::to_string(&begun.left_out)?
            ])?;
        self.keep_reply_files(id, begun.files)?;
        let written = Written::begun(self.tx, mailbox_id, id)?;
        Ok(written.ok_or(Error::DraftGone)?.open())
    }

    /// Keeps what makes this draft a reply or a forward, if it is one.
    pub(super) fn keep_reply(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        draft: &Draft,
        answers: Option<Uuid>,
        pictures: Vec<Staged>,
    ) -> Result<()> {
        let quote = draft.quote.as_ref();
        if quote.is_none() && draft.in_reply_to.is_empty() && draft.references.is_empty() {
            return Ok(());
        }
        self.tx
            .prepare_cached(
                r#"INSERT INTO replies (id, mailbox_id, "to", cc, subject, in_reply_to,
                     "references", answers, attribution, quoted_text, quoted_html, is_shortened,
                     is_forward)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0, ?12)"#,
            )?
            .execute(params![
                id,
                mailbox_id,
                draft.to,
                draft.cc,
                draft.subject,
                draft.in_reply_to,
                draft.references.join(" "),
                answers,
                quote.map(|quote| &quote.attribution),
                quote.map(|quote| &quote.text),
                quote.map(|quote| &quote.html),
                quote.is_some_and(|quote| quote.is_forward),
            ])?;
        let named = quote.into_iter().flat_map(|quote| &quote.pictures);
        for (place, (picture, staged)) in (1_i64..).zip(named.zip(pictures)) {
            let (hash, size) = self.settle(staged)?;
            self.tx
                .prepare_cached(
                    "INSERT INTO reply_pictures (reply, place, content_id, content_type, hash, size)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    id,
                    place,
                    picture.content_id,
                    picture.content_type,
                    hash,
                    size
                ])?;
        }
        Ok(())
    }

    /// Notes for the draft `id`, opened from its raw message, what only `begun` tells, if that is
    /// the same reply or forward as it was here before another Device saved it.
    pub(super) fn keep_what_it_answers(
        &self,
        id: Uuid,
        begun: &Reply,
        opened: &Draft,
    ) -> Result<()> {
        let is_same = begun.in_reply_to == opened.in_reply_to
            && begun.references == opened.references
            && begun.quote == opened.quote;
        if is_same {
            self.tx
                .prepare_cached(
                    "UPDATE replies SET answers = ?2, is_shortened = ?3, left_out = ?4
                     WHERE id = ?1",
                )?
                .execute(params![
                    id,
                    begun.answers,
                    begun.is_shortened,
                    serde_json::to_string(&begun.left_out)?
                ])?;
        }
        Ok(())
    }

    /// Makes the draft `to` a reply to what `from` is one to, or a forward of the same.
    pub(super) fn copy_reply(&self, from: Uuid, to: Uuid) -> Result<()> {
        self.tx
            .prepare_cached(
                r#"INSERT INTO replies
                   SELECT ?2, mailbox_id, "to", cc, subject, in_reply_to, "references", answers,
                     attribution, quoted_text, quoted_html, is_shortened, is_forward, left_out
                   FROM replies WHERE id = ?1"#,
            )?
            .execute([from, to])?;
        self.tx
            .prepare_cached(
                "INSERT INTO reply_pictures
                 SELECT ?2, place, content_id, content_type, hash, size
                 FROM reply_pictures WHERE reply = ?1",
            )?
            .execute([from, to])?;
        Ok(())
    }

    /// The Message that the draft answers, if that is known: the one it was begun from here, or for
    /// one opened from its raw message, the one with the Message-ID in its `In-Reply-To`.
    ///
    /// Several can have that ID, as anybody can write it in a message. Then it is the one in the
    /// draft's own Thread, if just one is there. It is never a guess, which would mark the wrong
    /// one as Answered. So neither is one named while a first sync has yet to bring them all.
    pub(super) fn answered_by(&self, mailbox_id: Uuid, id: Uuid) -> Result<Option<Uuid>> {
        let reply: Option<(Option<Uuid>, String)> = self
            .tx
            .prepare_cached("SELECT answers, in_reply_to FROM replies WHERE id = ?1")?
            .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((answers, in_reply_to)) = reply else {
            return Ok(None);
        };
        if answers.is_some()
            || in_reply_to.is_empty()
            || synced_history(self.tx, mailbox_id)?.is_none()
        {
            return Ok(answers);
        }
        let drafts = system_label(self.tx, mailbox_id, LabelRole::Drafts)?;
        let mut named = self
            .tx
            .prepare_cached(
                "SELECT id, thread_id IS (SELECT o.thread_id FROM drafts d
                                          JOIN messages o ON o.mailbox_id = d.mailbox_id
                                            AND o.id = d.message_id
                                          WHERE d.id = ?4)
                 FROM messages m WHERE mailbox_id = ?1 AND message_id = ?2
                   AND NOT EXISTS (SELECT 1 FROM message_labels c
                                   WHERE c.mailbox_id = m.mailbox_id AND c.message_id = m.id
                                     AND c.label_id = ?3)",
            )?
            .query_map(
                params![mailbox_id, format!("<{in_reply_to}>"), drafts, id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<rusqlite::Result<Vec<(Uuid, bool)>>>()?;
        if named.len() > 1 {
            named.retain(|(_, is_in_thread)| *is_in_thread);
        }
        Ok(match named[..] {
            [(only, _)] => Some(only),
            _ => None,
        })
    }

    /// The Message whose Thread the server will put this draft in, as far as can be told here: what
    /// it answers, if that isn't in Junk and the subject is still the same. The server goes by the
    /// headers, so one that names nothing in them joins nothing.
    pub(super) fn joins(&self, written: &Written, message: &Message) -> Result<Option<Uuid>> {
        let mailbox_id = written.mailbox_id;
        if written.draft.in_reply_to.is_empty() && written.draft.references.is_empty() {
            return Ok(None);
        }
        let Some(answered) = self.answered_by(mailbox_id, written.id)? else {
            return Ok(None);
        };
        let subject: Option<String> = self
            .tx
            .prepare_cached("SELECT subject FROM messages WHERE mailbox_id = ?1 AND id = ?2")?
            .query_row([mailbox_id, answered], |row| row.get(0))
            .optional()?;
        let junk = system_label(self.tx, mailbox_id, LabelRole::Junk)?;
        let shown = self.shown(mailbox_id, answered)?;
        let is_junk = junk
            .zip(shown)
            .is_some_and(|(junk, shown)| shown.labels.contains(&junk));
        let is_same = subject.is_some_and(|s| subject_key(&s) == subject_key(&message.subject));
        Ok((is_same && !is_junk).then_some(answered))
    }

    /// Notes the Threads of the drafts that show with this Message, as that comes or goes.
    pub(super) fn touch_joined_to(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<()> {
        let drafts = self
            .tx
            .prepare_cached(
                "SELECT DISTINCT message_id FROM outbox_drafts WHERE mailbox_id = ?1 AND joins = ?2",
            )?
            .query_map([mailbox_id, message_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<Uuid>>>()?;
        for draft in drafts {
            self.touch(mailbox_id, draft);
        }
        Ok(())
    }
}

/// Forgets what each draft was a reply to or a forward of that is no draft, for once nobody can go
/// on with it.
pub(super) const FORGET_REPLIES: &str =
    "DELETE FROM replies WHERE id NOT IN (SELECT id FROM drafts)";

#[cfg(test)]
mod tests {
    use super::*;

    fn people(list: &str) -> Vec<Person> {
        let named = list.split_whitespace().map(|address| Person {
            name: None,
            address: format!("{address}@example.org"),
        });
        named.collect()
    }

    fn addresses(people: &[Person]) -> String {
        let names = people.iter().map(|p| p.address.replace("@example.org", ""));
        names.collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn a_reply_goes_to_whom_it_should() {
        let own = Own {
            name: None,
            primary: Some("me@example.org".into()),
            all: ["me@example.org", "other@example.org"]
                .map(String::from)
                .into(),
        };
        // From, Reply-To, To and Cc. Then to whom a reply goes, and one to everyone, with its Cc.
        for ([from, reply_to, to, cc], one, all) in [
            (["ann", "", "me", ""], "ann", ("ann", "")),
            (["ann", "list", "me", ""], "list", ("list", "")),
            (["ann", "x y", "me bob", "cat"], "x y", ("x y bob", "cat")),
            (
                ["ann", "", "me bob ann", "BOB cat other me+tag"],
                "ann",
                ("ann bob", "cat"),
            ),
            // From the Mailbox itself.
            (["me", "", "ann bob", "cat"], "ann bob", ("ann bob", "cat")),
            (
                ["OTHER", "list", "ann me", "cat ann"],
                "ann",
                ("ann", "cat"),
            ),
            // To nobody else.
            (["me", "", "me", ""], "me", ("me", "")),
            (["me", "", "other", ""], "other", ("other", "")),
            (["me", "", "", ""], "me", ("me", "")),
            (["me", "", "me", "ann"], "me", ("", "ann")),
            (["ann", "other", "me", ""], "other", ("other", "")),
            (["", "", "me", ""], "", ("me", "")),
        ] {
            let people = People {
                from: people(from),
                reply_to: people(reply_to),
                to: people(to),
                cc: people(cc),
            };
            let (to, cc) = recipients(&people, &own, ReplyTo::Sender);
            assert_eq!(
                (&*addresses(&to), &*addresses(&cc)),
                (one, ""),
                "{people:?}"
            );
            let (to, cc) = recipients(&people, &own, ReplyTo::Everyone);
            assert_eq!((&*addresses(&to), &*addresses(&cc)), all, "{people:?}");
        }
    }
}
