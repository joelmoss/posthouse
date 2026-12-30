//! The store, through its public API (docs/engine.md, "The store").

use std::sync::{Arc, mpsc};
use std::time::Duration;

use posthouse_engine::store::{DraftContent, Error, LabelChange, Row, Store, View};
use posthouse_protocol::{
    Attachment, Deleted, DeletedKind, Flag, Label, LabelRole, MailboxSummary, Message, Person,
};
use tempfile::TempDir;
use uuid::Uuid;

const INBOX: Uuid = Uuid::from_u128(0x1);
const WORK: Uuid = Uuid::from_u128(0x2);

struct Fixture {
    _dir: TempDir,
    path: std::path::PathBuf,
    store: Store,
    mailbox: Uuid,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let store = Store::open(&path).unwrap();
    let mailbox = Uuid::now_v7();
    store
        .write(move |w| w.put_mailbox(&summary(mailbox)))
        .unwrap();
    Fixture {
        _dir: dir,
        path,
        store,
        mailbox,
    }
}

fn summary(id: Uuid) -> MailboxSummary {
    MailboxSummary {
        id,
        workspace_id: Uuid::from_u128(0x99),
        primary_address: Some("joel@example.com".into()),
        name: None,
        addresses: Vec::new(),
        version: 10,
    }
}

fn person(address: &str) -> Person {
    Person {
        name: None,
        address: address.into(),
    }
}

fn message(thread_id: Uuid, version: i64, received_at: &str, labels: &[Uuid]) -> Message {
    Message {
        id: Uuid::now_v7(),
        thread_id,
        version,
        raw: "0".repeat(64),
        size: 1024,
        received_at: received_at.into(),
        date: None,
        from: vec![person("ann@example.com")],
        to: vec![person("joel@example.com")],
        cc: vec![],
        reply_to: vec![],
        subject: "Lunch".into(),
        message_id: None,
        snippet: format!("Sent at {received_at}"),
        attachments: vec![],
        labels: labels.to_vec(),
        flags: vec![Flag::Read],
        was_sent: None,
    }
}

impl Fixture {
    fn apply(&self, message: &Message) {
        let (mailbox, message) = (self.mailbox, message.clone());
        self.store
            .write(move |w| w.apply_message(mailbox, &message))
            .unwrap();
    }

    fn delete(&self, kind: DeletedKind, id: Uuid, version: i64) {
        let mailbox = self.mailbox;
        self.store
            .write(move |w| w.apply_deleted(mailbox, &Deleted { kind, id, version }))
            .unwrap();
    }

    fn view(&self, label_id: Uuid) -> View {
        View {
            mailbox_id: self.mailbox,
            label_id,
        }
    }

    fn rows(&self, label_id: Uuid) -> Vec<Row> {
        self.store.rows(self.view(label_id), 0, 100).unwrap()
    }

    fn thread(&self, thread_id: Uuid) -> Vec<Message> {
        self.store.thread(self.mailbox, thread_id).unwrap()
    }
}

#[test]
fn applied_message_reads_back_in_its_thread() {
    let f = fixture();
    let thread = Uuid::now_v7();
    let mut m = message(thread, 3, "2026-12-01T09:00:00Z", &[INBOX, WORK]);
    m.flags = vec![Flag::Read, Flag::Starred];
    m.cc = vec![Person {
        name: Some("Bo".into()),
        address: "bo@example.com".into(),
    }];
    f.apply(&m);

    assert_eq!(f.thread(thread), vec![m]);
}

#[test]
fn message_with_lower_version_than_held_is_ignored() {
    let f = fixture();
    let thread = Uuid::now_v7();
    let mut held = message(thread, 5, "2026-12-01T09:00:00Z", &[INBOX]);
    held.subject = "Held".into();
    f.apply(&held);

    let mut older = held.clone();
    older.version = 4;
    older.subject = "Older".into();
    f.apply(&older);

    assert_eq!(f.thread(thread), vec![held.clone()]);

    let mut newer = held.clone();
    newer.version = 6;
    newer.subject = "Newer".into();
    f.apply(&newer);

    assert_eq!(f.thread(thread), vec![newer]);
}

#[test]
fn deletion_marker_below_held_version_leaves_message_in_place() {
    let f = fixture();
    let thread = Uuid::now_v7();
    let m = message(thread, 5, "2026-12-01T09:00:00Z", &[INBOX]);
    f.apply(&m);

    f.delete(DeletedKind::Message, m.id, 4);
    assert_eq!(f.thread(thread), vec![m.clone()]);
    assert_eq!(f.rows(INBOX).len(), 1);

    f.delete(DeletedKind::Message, m.id, 6);
    assert_eq!(f.thread(thread), vec![]);
    assert_eq!(f.store.row_count(f.view(INBOX)).unwrap(), 0);
}

#[test]
fn labels_follow_the_higher_version_rule() {
    let f = fixture();
    let mailbox = f.mailbox;
    let inbox = Label {
        id: INBOX,
        version: 5,
        name: "Inbox".into(),
        role: Some(LabelRole::Inbox),
    };
    let work = Label {
        id: WORK,
        version: 5,
        name: "Work".into(),
        role: None,
    };
    let (a, b) = (inbox.clone(), work.clone());
    f.store
        .write(move |w| {
            w.apply_label(mailbox, &a)?;
            w.apply_label(mailbox, &b)
        })
        .unwrap();

    let older = Label {
        version: 4,
        name: "Jobs".into(),
        ..work.clone()
    };
    f.store
        .write(move |w| w.apply_label(mailbox, &older))
        .unwrap();
    f.delete(DeletedKind::Label, WORK, 5);
    assert_eq!(f.store.labels(mailbox).unwrap(), vec![inbox.clone(), work]);

    f.delete(DeletedKind::Label, WORK, 6);
    assert_eq!(f.store.labels(mailbox).unwrap(), vec![inbox]);
}

#[test]
fn thread_shows_in_a_view_by_its_messages_carrying_that_label() {
    let f = fixture();
    let thread = Uuid::now_v7();
    let in_inbox = message(thread, 1, "2026-12-01T09:00:00Z", &[INBOX]);
    let mut later = message(thread, 2, "2026-12-03T09:00:00Z", &[WORK]);
    later.subject = "Re: Lunch".into();
    f.apply(&in_inbox);
    f.apply(&later);

    // Another Thread whose Inbox Message falls between the two.
    let other = Uuid::now_v7();
    f.apply(&message(other, 3, "2026-12-02T09:00:00Z", &[INBOX]));

    let rows = f.rows(INBOX);
    let order: Vec<Uuid> = rows.iter().map(|r| r.thread_id).collect();
    assert_eq!(order, vec![other, thread]);

    // The row still describes the whole Thread.
    let row = &rows[1];
    assert_eq!(row.sorted_at, "2026-12-01T09:00:00Z");
    assert_eq!(row.received_at, "2026-12-03T09:00:00Z");
    assert_eq!(row.subject, "Re: Lunch");
    assert_eq!(row.snippet, "Sent at 2026-12-03T09:00:00Z");
    assert_eq!(row.message_count, 2);
    assert_eq!(f.store.row_count(f.view(INBOX)).unwrap(), 2);
    assert_eq!(f.store.row_count(f.view(WORK)).unwrap(), 1);
}

/// As when a Label the store holds becomes the Trash.
#[test]
fn a_label_that_becomes_the_trash_takes_its_messages_out_of_every_other_view() {
    const TRASH: Uuid = Uuid::from_u128(0x3);
    let f = fixture();
    let mailbox = f.mailbox;
    let thread = Uuid::now_v7();
    f.apply(&message(thread, 1, "2026-12-01T09:00:00Z", &[INBOX]));
    f.apply(&message(thread, 2, "2026-12-02T09:00:00Z", &[INBOX, TRASH]));
    assert_eq!(f.rows(INBOX)[0].message_count, 2);

    let trash = Label {
        id: TRASH,
        version: 3,
        name: "Trash".into(),
        role: Some(LabelRole::Trash),
    };
    f.store
        .write(move |w| w.apply_label(mailbox, &trash))
        .unwrap();

    for (label, received_at) in [
        (INBOX, "2026-12-01T09:00:00Z"),
        (TRASH, "2026-12-02T09:00:00Z"),
    ] {
        let rows = f.rows(label);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].message_count, 1);
        assert_eq!(rows[0].received_at, received_at);
        assert_eq!(rows[0].snippet, format!("Sent at {received_at}"));
    }
}

#[test]
fn rows_page_newest_first() {
    let f = fixture();
    let threads: Vec<Uuid> = (1..=5).map(|_| Uuid::now_v7()).collect();
    for (i, thread) in threads.iter().enumerate() {
        f.apply(&message(
            *thread,
            1,
            &format!("2026-12-0{}T09:00:00Z", i + 1),
            &[INBOX],
        ));
    }

    let page = f.store.rows(f.view(INBOX), 1, 2).unwrap();
    let ids: Vec<Uuid> = page.iter().map(|r| r.thread_id).collect();
    assert_eq!(ids, vec![threads[3], threads[2]]);
}

#[test]
fn a_threads_index_is_where_rows_list_it() {
    let f = fixture();
    // Two share a time, so the order between them comes from their IDs.
    let times = ["2026-12-01", "2026-12-02", "2026-12-02", "2026-12-03"];
    let threads: Vec<Uuid> = times.iter().map(|_| Uuid::now_v7()).collect();
    for (thread, day) in threads.iter().zip(times) {
        f.apply(&message(*thread, 1, &format!("{day}T09:00:00Z"), &[INBOX]));
    }

    let rows = f.rows(INBOX);
    for (index, row) in rows.iter().enumerate() {
        let found = f.store.thread_index(f.view(INBOX), row.thread_id).unwrap();
        assert_eq!(found, Some(index as u32));
    }
    let elsewhere = f.store.thread_index(f.view(WORK), threads[0]).unwrap();
    assert_eq!(elsewhere, None);
}

#[test]
fn row_lists_everyone_in_the_thread_once() {
    let f = fixture();
    let thread = Uuid::now_v7();
    let first = message(thread, 1, "2026-12-01T09:00:00Z", &[INBOX]);
    let mut reply = message(thread, 2, "2026-12-02T09:00:00Z", &[INBOX]);
    reply.from = vec![Person {
        name: Some("Joel".into()),
        address: "JOEL@example.com".into(),
    }];
    reply.to = vec![person("ann@example.com")];
    reply.cc = vec![person("bo@example.com")];
    f.apply(&first);
    f.apply(&reply);

    let people: Vec<String> = f.rows(INBOX)[0]
        .people
        .iter()
        .map(|p| p.address.clone())
        .collect();
    assert_eq!(
        people,
        vec!["ann@example.com", "joel@example.com", "bo@example.com"]
    );
}

#[test]
fn moving_a_message_to_another_thread_updates_both() {
    let f = fixture();
    let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
    let stays = message(a, 1, "2026-12-01T09:00:00Z", &[INBOX]);
    let moves = message(a, 2, "2026-12-02T09:00:00Z", &[INBOX]);
    f.apply(&stays);
    f.apply(&moves);

    let mut moved = moves.clone();
    moved.thread_id = b;
    moved.version = 3;
    f.apply(&moved);

    let rows = f.rows(INBOX);
    let summary: Vec<(Uuid, i64, &str)> = rows
        .iter()
        .map(|r| (r.thread_id, r.message_count, r.received_at.as_str()))
        .collect();
    assert_eq!(
        summary,
        vec![
            (b, 1, "2026-12-02T09:00:00Z"),
            (a, 1, "2026-12-01T09:00:00Z")
        ]
    );

    // The last Message leaves Thread A, which disappears.
    let mut last = stays.clone();
    last.thread_id = b;
    last.version = 4;
    f.apply(&last);

    let rows = f.rows(INBOX);
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].thread_id, rows[0].message_count), (b, 2));
    assert_eq!(f.thread(a), vec![]);
}

#[test]
fn losing_a_label_takes_the_thread_out_of_that_view() {
    let f = fixture();
    let thread = Uuid::now_v7();
    let m = message(thread, 1, "2026-12-01T09:00:00Z", &[INBOX, WORK]);
    f.apply(&m);

    let mut archived = m.clone();
    archived.version = 2;
    archived.labels = vec![WORK];
    f.apply(&archived);

    assert_eq!(f.store.row_count(f.view(INBOX)).unwrap(), 0);
    assert_eq!(f.store.row_count(f.view(WORK)).unwrap(), 1);
}

#[test]
fn row_is_unread_while_any_message_lacks_read() {
    let f = fixture();
    let thread = Uuid::now_v7();
    let read = message(thread, 1, "2026-12-02T09:00:00Z", &[INBOX]);
    let mut unread = message(thread, 2, "2026-12-01T09:00:00Z", &[INBOX]);
    unread.flags = vec![Flag::Starred];
    f.apply(&read);
    f.apply(&unread);

    assert!(f.rows(INBOX)[0].unread);

    let mut now_read = unread.clone();
    now_read.version = 3;
    now_read.flags = vec![Flag::Read, Flag::Starred];
    f.apply(&now_read);

    assert!(!f.rows(INBOX)[0].unread);
}

#[test]
fn reads_return_while_a_long_write_is_in_progress() {
    let f = fixture();
    let thread = Uuid::now_v7();
    f.apply(&message(thread, 1, "2026-12-01T09:00:00Z", &[INBOX]));

    let (started_tx, started_rx) = mpsc::channel();
    let (finish_tx, finish_rx) = mpsc::channel::<()>();
    let (mailbox, pending) = (
        f.mailbox,
        message(Uuid::now_v7(), 2, "2026-12-02T09:00:00Z", &[INBOX]),
    );
    let f = &f;
    std::thread::scope(|scope| {
        let writing = scope.spawn(move || {
            f.store.write(move |w| {
                w.apply_message(mailbox, &pending)?;
                started_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
                Ok(())
            })
        });
        started_rx.recv().unwrap();

        // Read on another thread, so a read that waits fails the test
        // rather than hanging it.
        let (read_tx, read_rx) = mpsc::channel();
        let reading = scope.spawn(move || {
            let count = f.store.row_count(f.view(INBOX)).unwrap();
            let rows = f.rows(INBOX).len();
            read_tx.send((count, rows)).unwrap();
        });
        let read = read_rx.recv_timeout(Duration::from_secs(10));
        finish_tx.send(()).unwrap();
        reading.join().unwrap();
        writing.join().unwrap().unwrap();

        // The read saw the store as it was before the write.
        assert_eq!(read, Ok((1, 1)));
    });
    assert_eq!(f.store.row_count(f.view(INBOX)).unwrap(), 2);
}

#[test]
fn removing_a_mailbox_deletes_everything_in_it() {
    let f = fixture();
    let mailbox = f.mailbox;
    let other = Uuid::now_v7();
    f.store
        .write(move |w| {
            w.put_mailbox(&summary(other))?;
            w.apply_label(
                mailbox,
                &Label {
                    id: INBOX,
                    version: 1,
                    name: "Inbox".into(),
                    role: Some(LabelRole::Inbox),
                },
            )?;
            w.set_synced_version(mailbox, 9)
        })
        .unwrap();
    let thread = Uuid::now_v7();
    f.apply(&message(thread, 1, "2026-12-01T09:00:00Z", &[INBOX]));

    f.store.write(move |w| w.remove_mailbox(mailbox)).unwrap();

    assert_eq!(f.store.mailboxes().unwrap(), vec![summary(other)]);
    assert_eq!(f.store.labels(mailbox).unwrap(), vec![]);
    assert_eq!(f.thread(thread), vec![]);
    assert_eq!(f.store.row_count(f.view(INBOX)).unwrap(), 0);
    assert_eq!(f.store.synced_version(mailbox).unwrap(), None);
}

#[test]
fn applying_to_a_mailbox_not_in_the_store_fails() {
    let f = fixture();
    let unknown = Uuid::now_v7();
    let m = message(Uuid::now_v7(), 1, "2026-12-01T09:00:00Z", &[INBOX]);
    let result = f.store.write(move |w| w.apply_message(unknown, &m));
    assert!(result.is_err());
}

#[test]
fn putting_a_mailbox_again_keeps_its_synced_version() {
    let f = fixture();
    let mailbox = f.mailbox;
    f.store
        .write(move |w| {
            w.set_synced_version(mailbox, 7)?;
            w.put_mailbox(&MailboxSummary {
                version: 12,
                ..summary(mailbox)
            })
        })
        .unwrap();

    assert_eq!(f.store.synced_version(mailbox).unwrap(), Some(7));
    assert_eq!(f.store.mailboxes().unwrap()[0].version, 12);
}

#[test]
fn a_failed_write_changes_nothing() {
    let f = fixture();
    let (mailbox, thread) = (f.mailbox, Uuid::now_v7());
    let m = message(thread, 1, "2026-12-01T09:00:00Z", &[INBOX]);
    let result = f.store.write(move |w| {
        w.apply_message(mailbox, &m)?;
        w.apply_message(Uuid::now_v7(), &m)
    });

    assert!(result.is_err());
    assert_eq!(f.thread(thread), vec![]);
}

#[test]
fn a_store_keeps_its_contents_when_reopened() {
    let f = fixture();
    let thread = Uuid::now_v7();
    f.apply(&message(thread, 1, "2026-12-01T09:00:00Z", &[INBOX]));
    let Fixture {
        _dir,
        path,
        store,
        mailbox,
    } = f;
    drop(store);

    let store = Store::open(&path).unwrap();
    assert_eq!(store.thread(mailbox, thread).unwrap().len(), 1);
}

#[test]
fn the_store_is_in_wal_mode() {
    // So that a commit, too, never makes a read wait.
    let f = fixture();
    let conn = rusqlite::Connection::open(&f.path).unwrap();
    let mode: String = conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
}

#[test]
fn one_write_of_many_messages_leaves_the_thread_row_right() {
    let f = fixture();
    let (mailbox, thread) = (f.mailbox, Uuid::now_v7());
    let messages: Vec<Message> = (1..=50)
        .map(|i| {
            let mut m = message(thread, i, &format!("2026-12-01T09:{:02}:00Z", i), &[INBOX]);
            if i == 7 {
                m.flags = vec![];
            }
            m
        })
        .collect();
    f.store
        .write(move |w| {
            for m in &messages {
                w.apply_message(mailbox, m)?;
            }
            Ok(())
        })
        .unwrap();

    let rows = f.rows(INBOX);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.message_count, 50);
    assert!(row.unread);
    assert_eq!(row.received_at, "2026-12-01T09:50:00Z");
    assert_eq!(row.sorted_at, "2026-12-01T09:50:00Z");
    assert_eq!(row.snippet, "Sent at 2026-12-01T09:50:00Z");
}

#[test]
fn deleting_a_label_takes_it_off_its_messages() {
    let f = fixture();
    let mailbox = f.mailbox;
    let thread = Uuid::now_v7();
    let m = message(thread, 1, "2026-12-01T09:00:00Z", &[INBOX, WORK]);
    f.apply(&m);
    f.store
        .write(move |w| {
            w.apply_label(
                mailbox,
                &Label {
                    id: WORK,
                    version: 5,
                    name: "Work".into(),
                    role: None,
                },
            )
        })
        .unwrap();

    f.delete(DeletedKind::Label, WORK, 6);

    assert_eq!(f.store.row_count(f.view(WORK)).unwrap(), 0);
    assert_eq!(f.store.row_count(f.view(INBOX)).unwrap(), 1);
    assert_eq!(f.thread(thread)[0].labels, vec![INBOX]);
}

/// The Message comes with the server's word for it on a later page, or after a lost connection.
#[test]
fn a_deleted_label_leaves_mail_with_no_other_in_the_inbox_at_once() {
    let f = fixture();
    let mailbox = f.mailbox;
    let thread = Uuid::now_v7();
    f.apply(&message(thread, 1, "2026-12-01T09:00:00Z", &[WORK]));
    f.store
        .write(move |w| {
            for (id, name, role) in [
                (INBOX, "Inbox", Some(LabelRole::Inbox)),
                (WORK, "Work", None),
            ] {
                let name = name.into();
                let version = 1;
                let label = Label {
                    id,
                    version,
                    name,
                    role,
                };
                w.apply_label(mailbox, &label)?;
            }
            Ok(())
        })
        .unwrap();

    f.delete(DeletedKind::Label, WORK, 6);

    assert_eq!(f.thread(thread)[0].labels, vec![INBOX]);
    assert_eq!(f.store.row_count(f.view(INBOX)).unwrap(), 1);
}

#[test]
fn a_write_inside_a_write_fails_rather_than_waiting_forever() {
    let f = fixture();
    let store = Arc::new(f.store);
    let inner = Arc::clone(&store);
    let nested = store.write(move |_| Ok(inner.write(|_| Ok(())))).unwrap();
    assert!(matches!(nested, Err(Error::NestedWrite)));
}

#[test]
fn a_closed_store_leaves_no_wal_file() {
    let f = fixture();
    f.apply(&message(
        Uuid::now_v7(),
        1,
        "2026-12-01T09:00:00Z",
        &[INBOX],
    ));
    // A read, so the readers hold the WAL open too.
    assert_eq!(f.rows(INBOX).len(), 1);
    let Fixture {
        _dir, path, store, ..
    } = f;
    drop(store);

    let mut wal = path.into_os_string();
    wal.push("-wal");
    assert!(!std::path::Path::new(&wal).exists());
}

#[test]
fn a_store_that_cant_use_wal_fails_to_open() {
    assert!(matches!(
        Store::open(":memory:"),
        Err(Error::NotWal(mode)) if mode == "memory"
    ));
}

#[test]
fn a_write_names_the_views_of_each_thread_it_changed() {
    let f = fixture();
    let thread = Uuid::now_v7();
    let other = Uuid::now_v7();
    let sent = Uuid::from_u128(0x3);
    let first = message(thread, 1, "2026-12-01T09:00:00Z", &[INBOX]);
    let mut second = message(thread, 2, "2026-12-01T10:00:00Z", &[sent]);
    f.apply(&first);
    f.apply(&second);
    f.apply(&message(other, 3, "2026-12-01T11:00:00Z", &[WORK]));

    // Marking the Sent Message unread changes the Thread's row in the Inbox
    // too, and leaves Work alone.
    second.version = 4;
    second.flags = vec![];
    let mailbox = f.mailbox;
    let ((), views) = f
        .store
        .write_views(move |w| w.apply_message(mailbox, &second))
        .unwrap();

    assert_eq!(views, vec![f.view(INBOX), f.view(sent)]);
}

#[test]
fn a_write_names_the_view_a_message_left_and_a_label_it_changed() {
    let f = fixture();
    let thread = Uuid::now_v7();
    let mut m = message(thread, 1, "2026-12-01T09:00:00Z", &[INBOX]);
    f.apply(&m);

    m.version = 2;
    m.labels = vec![];
    let label = Label {
        id: WORK,
        version: 2,
        name: "Work".into(),
        role: None,
    };
    let mailbox = f.mailbox;
    let ((), views) = f
        .store
        .write_views(move |w| {
            w.apply_message(mailbox, &m)?;
            w.apply_label(mailbox, &label)
        })
        .unwrap();

    assert_eq!(views, vec![f.view(INBOX), f.view(WORK)]);
}

#[test]
fn a_write_that_changes_nothing_names_no_views() {
    let f = fixture();
    let m = message(Uuid::now_v7(), 5, "2026-12-01T09:00:00Z", &[INBOX]);
    f.apply(&m);

    let mailbox = f.mailbox;
    let ((), views) = f
        .store
        .write_views(move |w| w.apply_message(mailbox, &m))
        .unwrap();

    assert_eq!(views, vec![]);
}

#[test]
fn removing_what_a_resync_didnt_return_keeps_the_rest() {
    let f = fixture();
    let kept = message(Uuid::now_v7(), 1, "2026-12-01T09:00:00Z", &[INBOX]);
    let gone = message(Uuid::now_v7(), 2, "2026-12-01T10:00:00Z", &[WORK]);
    f.apply(&kept);
    f.apply(&gone);
    let mailbox = f.mailbox;
    for (id, name) in [(INBOX, "Inbox"), (WORK, "Work")] {
        let label = Label {
            id,
            version: 1,
            name: name.into(),
            role: None,
        };
        f.store
            .write(move |w| w.apply_label(mailbox, &label))
            .unwrap();
    }

    let keep_messages = vec![kept.id];
    let ((), views) = f
        .store
        .write_views(move |w| w.remove_absent(mailbox, &[INBOX], &keep_messages))
        .unwrap();

    assert_eq!(f.thread(kept.thread_id), vec![kept.clone()]);
    assert_eq!(f.thread(gone.thread_id), vec![]);
    let labels: Vec<Uuid> = f
        .store
        .labels(mailbox)
        .unwrap()
        .iter()
        .map(|l| l.id)
        .collect();
    assert_eq!(labels, vec![INBOX]);
    assert_eq!(f.rows(WORK), vec![]);
    assert_eq!(views, vec![f.view(WORK)]);
}

#[test]
fn replacing_keeps_the_given_copy_whatever_version_is_held() {
    let f = fixture();
    let mailbox = f.mailbox;
    let thread = Uuid::now_v7();
    let held = message(thread, 8, "2026-12-01T09:00:00Z", &[INBOX]);
    f.apply(&held);
    let work = Label {
        id: WORK,
        version: 8,
        name: "Work".into(),
        role: None,
    };
    let held_label = work.clone();
    f.store
        .write(move |w| w.apply_label(mailbox, &held_label))
        .unwrap();

    let mut restored = held.clone();
    restored.version = 3;
    restored.subject = "Restored".into();
    restored.flags = vec![];
    let restored_label = Label {
        version: 3,
        name: "Jobs".into(),
        ..work
    };
    let (m, l) = (restored.clone(), restored_label.clone());
    f.store
        .write(move |w| {
            w.replace_message(mailbox, &m)?;
            w.replace_label(mailbox, &l)
        })
        .unwrap();

    assert_eq!(f.thread(thread), vec![restored]);
    assert_eq!(f.store.labels(mailbox).unwrap(), vec![restored_label]);
    assert_eq!(f.rows(INBOX)[0].subject, "Restored");
    assert!(f.rows(INBOX)[0].unread);
}

/// A draft saved before the first sync has brought the Labels, and one in a Mailbox whose Drafts a
/// restored server makes again under another ID.
#[test]
fn a_new_draft_shows_once_drafts_comes_or_gets_another_id() {
    let f = fixture();
    let mailbox = f.mailbox;
    let content = DraftContent {
        subject: "Lunch".into(),
        ..DraftContent::default()
    };
    f.store
        .write(move |w| {
            let id = Uuid::now_v7();
            w.write_draft(mailbox, id, &content, 0)?;
            w.save_draft(mailbox, id, 0)
        })
        .unwrap();
    for id in [Uuid::from_u128(0x3), Uuid::from_u128(0x4)] {
        let drafts = Label {
            id,
            version: 1,
            name: "Drafts".into(),
            role: Some(LabelRole::Drafts),
        };
        f.store
            .write(move |w| w.replace_label(mailbox, &drafts))
            .unwrap();
        let subjects: Vec<String> = f.rows(id).into_iter().map(|row| row.subject).collect();
        assert_eq!(subjects, ["Lunch"], "{id}");
    }
}

fn attachment() -> Attachment {
    Attachment {
        part: "2".into(),
        filename: Some("a.pdf".into()),
        content_type: "application/pdf".into(),
        size: 3,
    }
}

/// A Message in Trash counts towards the Trash View alone, for this as for the rest of the row.
#[test]
fn a_thread_has_an_attachment_while_one_of_the_messages_it_shows_does() {
    let f = fixture();
    let trash = Uuid::from_u128(0x3);
    let mailbox = f.mailbox;
    let label = Label {
        id: trash,
        version: 1,
        name: "Trash".into(),
        role: Some(LabelRole::Trash),
    };
    f.store
        .write(move |w| w.apply_label(mailbox, &label))
        .unwrap();
    let thread = Uuid::now_v7();
    let shows = |label| f.rows(label).first().map(|row| row.has_attachments);
    f.apply(&message(thread, 1, "2026-12-01T09:00:00Z", &[INBOX]));
    assert_eq!(shows(INBOX), Some(false));

    let mut with_one = message(thread, 2, "2026-12-01T10:00:00Z", &[INBOX]);
    with_one.attachments = vec![attachment()];
    f.apply(&with_one);
    assert_eq!(shows(INBOX), Some(true));

    // Deleted here, before the server has heard.
    let change = LabelChange {
        message_ids: vec![with_one.id],
        add: vec![trash],
        remove: vec![],
    };
    let deleted = f
        .store
        .write(move |w| w.change_labels(mailbox, &[change], None, 0));
    deleted.unwrap();
    assert_eq!((shows(INBOX), shows(trash)), (Some(false), Some(true)));

    f.delete(DeletedKind::Message, with_one.id, 9);
    assert_eq!((shows(INBOX), shows(trash)), (Some(false), None));
}
