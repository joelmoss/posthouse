//! How long the Thread list takes to read at 100,000 Messages, with Actions waiting and without.
//!
//!     cargo run --release --package posthouse-engine --example thread_list
//!
//! Each figure is the median and the slowest of 200 runs. The Mailbox has 40,000 Threads, some of
//! one Message and some of several, all in one View. `queue` is what one key press waits for: the
//! Action joining the outbox and its Thread's row being worked out again. So is `archive`, which
//! moves the Thread between Views too.

use std::time::{Duration, Instant};

use posthouse_engine::store::{LabelChange, Store, View};
use posthouse_protocol::{Attachment, Flag, Label, LabelRole, MailboxSummary, Message, Person};
use uuid::Uuid;

const MESSAGES: u32 = 100_000;
const THREADS: u32 = 40_000;
const RUNS: u32 = 200;

fn attachment() -> Attachment {
    Attachment {
        part: "2".into(),
        filename: Some("Report.pdf".into()),
        content_type: "application/pdf".into(),
        size: 340_000,
    }
}

fn message(n: u32, inbox: Uuid) -> Message {
    let person = |k: u32| Person {
        name: Some(format!("Person {k}")),
        address: format!("person{k}@example.org"),
    };
    let minutes = n % (28 * 24 * 60);
    let (day, hour, minute) = (minutes / 1440 + 1, minutes / 60 % 24, minutes % 60);
    let month = n / (28 * 24 * 60) + 1;
    Message {
        id: Uuid::from_u128(0x1000_0000 + u128::from(n)),
        thread_id: Uuid::from_u128(0x2000_0000 + u128::from(n % THREADS)),
        version: 1,
        raw: format!("{n:064x}"),
        size: 2000,
        received_at: format!("2026-{month:02}-{day:02}T{hour:02}:{minute:02}:00Z"),
        date: None,
        from: vec![person(n % 500)],
        to: vec![person(1000)],
        cc: vec![],
        reply_to: vec![],
        subject: format!("Subject {n}"),
        message_id: None,
        snippet: "Are we still on for Thursday? I've booked the room from two.".into(),
        // A third of them have one, as the larger part of real mail might.
        attachments: n.is_multiple_of(3).then(attachment).into_iter().collect(),
        labels: vec![inbox],
        flags: vec![Flag::Read],
        was_sent: Some(false),
    }
}

fn time(what: &str, mut run: impl FnMut(u32)) {
    let mut times: Vec<Duration> = (0..RUNS)
        .map(|n| {
            let began = Instant::now();
            run(n);
            began.elapsed()
        })
        .collect();
    times.sort_unstable();
    println!(
        "  {what:<28} {:>8.1?}  {:>8.1?}",
        times[times.len() / 2],
        times[times.len() - 1]
    );
}

fn queue(store: &Store, mailbox_id: Uuid, message: Uuid, flag: Flag, set: bool) {
    let changed = store.write(move |w| w.set_flag(mailbox_id, &[message], flag, set, None, 0));
    assert_eq!(changed.unwrap().message_ids, [message]);
}

/// Moves the Message from one Label to the other, as archiving it or undoing that does.
fn relabel(store: &Store, mailbox_id: Uuid, message: Uuid, from: Uuid, to: Uuid) {
    let change = LabelChange {
        message_ids: vec![message],
        add: vec![to],
        remove: vec![from],
    };
    let changes = [change.clone()];
    let done = store.write(move |w| w.change_labels(mailbox_id, &changes, None, 0));
    assert_eq!(done.unwrap().changes, [change]);
}

fn read(store: &Store, view: View) {
    let count = store.row_count(view).unwrap();
    assert_eq!(count, THREADS);
    time("the first 100 rows", |_| {
        assert_eq!(store.rows(view, 0, 100).unwrap().len(), 100);
    });
    time("100 rows, scrolling", |n| {
        store.rows(view, n * 150, 100).unwrap();
    });
    time("the row count", |_| {
        store.row_count(view).unwrap();
    });
    time("a Thread's place", |n| {
        let thread = Uuid::from_u128(0x2000_0000 + u128::from(n * 199));
        assert!(store.thread_index(view, thread).unwrap().is_some());
    });
    time("opening a Thread", |n| {
        let thread = Uuid::from_u128(0x2000_0000 + u128::from(n * 199));
        assert!(!store.thread(view.mailbox_id, thread).unwrap().is_empty());
    });
}

fn main() {
    let dir = std::env::temp_dir().join(format!("posthouse-thread-list-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(dir.join("store.sqlite")).unwrap();
    let view = View {
        mailbox_id: Uuid::from_u128(1),
        label_id: Uuid::from_u128(2),
    };
    let View {
        mailbox_id,
        label_id,
    } = view;
    let (archive, trash) = (Uuid::from_u128(3), Uuid::from_u128(4));
    store
        .write(move |w| {
            w.put_mailbox(&MailboxSummary {
                id: mailbox_id,
                workspace_id: Uuid::nil(),
                primary_address: None,
                name: None,
                addresses: Vec::new(),
                version: 1,
            })?;
            for (id, name, role) in [
                (label_id, "Inbox", LabelRole::Inbox),
                (archive, "Archive", LabelRole::Archive),
                (trash, "Trash", LabelRole::Trash),
            ] {
                let label = Label {
                    id,
                    version: 1,
                    name: name.into(),
                    role: Some(role),
                };
                w.apply_label(mailbox_id, &label)?;
            }
            Ok(())
        })
        .unwrap();
    let began = Instant::now();
    for page in 0..MESSAGES / 500 {
        store
            .write(move |w| {
                for n in page * 500..(page + 1) * 500 {
                    w.apply_message(mailbox_id, &message(n, label_id))?;
                }
                Ok(())
            })
            .unwrap();
    }
    println!("{MESSAGES} Messages stored in {:.1?}", began.elapsed());

    println!("With no Actions waiting          median   slowest");
    read(&store, view);

    for waiting in [1_000, 10_000] {
        let before = store.unsent_actions().unwrap();
        for n in before..waiting {
            // Every ninth Message from the newest, so the first rows are under some.
            let message = Uuid::from_u128(0x1000_0000 + u128::from(MESSAGES - 1 - n * 9));
            queue(&store, mailbox_id, message, Flag::Starred, true);
        }
        assert_eq!(store.unsent_actions().unwrap(), waiting);
        let first = store.rows(view, 0, 100).unwrap();
        let under = first.iter().filter(|row| row.starred).count();
        assert!(under > 0);
        println!("With {waiting} Actions waiting, on {under} of the first 100 rows");
        read(&store, view);
        time("queue", |n| {
            let message = Uuid::from_u128(0x1000_0000 + u128::from(MESSAGES - 1));
            queue(&store, mailbox_id, message, Flag::Read, n % 2 == 1);
        });
        time("archive, or undo it", |n| {
            // Under none of the Actions above.
            let message = Uuid::from_u128(0x1000_0000 + u128::from(MESSAGES - 2));
            let (from, to) = if n % 2 == 0 {
                (label_id, archive)
            } else {
                (archive, label_id)
            };
            relabel(&store, mailbox_id, message, from, to);
        });
    }

    drop(store);
    std::fs::remove_dir_all(&dir).unwrap();
}
