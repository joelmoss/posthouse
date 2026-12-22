//! What sending logs: never an address, a subject or anything a message says,
//! and an alert, once, for each thing Joel must know. Warnings and errors
//! reach him through Sentry. In a test binary of its own, as the job queue's
//! log tests are.

mod common;

use common::postfix::OnData;
use common::sender::Sender;
use posthouse_server::cleanup;
use posthouse_server::db::MIGRATOR;
use sqlx::PgPool;
use std::sync::{Arc, Mutex};

const MESSAGE: &str = "From: joel@example.com\r\nTo: ann@example.org\r\n\
    Subject: Zebra\r\nMessage-ID: <giraffe@example.com>\r\n\r\nElephant\r\n";

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    /// Catches what this thread logs while the guard lives.
    fn catch(&self) -> tracing::subscriber::DefaultGuard {
        let subscriber = tracing_subscriber::fmt()
            .with_writer({
                let logs = self.clone();
                move || logs.clone()
            })
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_default(subscriber)
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// The errors about Deliveries since the last call. Sentry emails Joel
    /// about these, and not about warnings.
    fn alerts(&self) -> Vec<String> {
        let text = self.text();
        self.0.lock().unwrap().clear();
        text.lines()
            .filter(|line| line.contains(" ERROR "))
            .filter(|line| line.contains("posthouse_server::deliver"))
            .map(str::to_owned)
            .collect()
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn logs_hold_no_address_subject_or_content(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let logs = Logs::default();
    let _logging = logs.catch();

    // Refused, then dead, then handed over, then uncertain.
    joel.send(MESSAGE).await.unwrap();
    joel.postfix.refuse(Some(("ann@example.org", "550 5.1.1")));
    joel.work().await;
    joel.last_attempt().await;
    joel.work().await;
    joel.postfix.refuse(None);
    joel.send(MESSAGE).await.unwrap();
    joel.work().await;
    joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::CloseAfter);
    joel.work().await;

    let text = logs.text();
    for said in [
        "a Delivery is waiting",
        "550 5.1.1",
        "dead",
        "handed over",
        "uncertain",
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
    for secret in ["@", "example", "Zebra", "giraffe", "Elephant"] {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn joel_is_told_once_after_an_hour_and_when_it_fails(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.refuse(Some(("ann@example.org", "450 4.2.0")));
    let logs = Logs::default();
    let _logging = logs.catch();

    joel.waited(delivery, "50 minutes").await;
    joel.work().await;
    assert_eq!(logs.alerts(), Vec::<String>::new());

    joel.waited(delivery, "10 minutes").await;
    joel.work_again().await;
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(
        alerts[0].contains("hasn't gone after an hour"),
        "{alerts:?}"
    );
    assert!(alerts[0].contains(&delivery.to_string()), "{alerts:?}");

    joel.waited(delivery, "1 day").await;
    joel.work_again().await;
    assert_eq!(logs.alerts(), Vec::<String>::new());

    joel.waited(delivery, "4 days").await;
    joel.work_again().await;
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains(" ERROR "), "{alerts:?}");
    assert!(alerts[0].contains("couldn't go for 5 days"), "{alerts:?}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn joel_is_told_of_each_uncertain_failed_or_jobless_delivery(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let logs = Logs::default();
    let _logging = logs.catch();

    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::CloseAfter);
    joel.work().await;
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains("a Delivery is uncertain"), "{alerts:?}");
    assert!(alerts[0].contains(&delivery.to_string()), "{alerts:?}");

    joel.send(MESSAGE).await.unwrap();
    joel.postfix.refuse(Some(("ann@example.org", "550 5.1.1")));
    joel.last_attempt().await;
    joel.work().await;
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains("its job is dead"), "{alerts:?}");

    joel.send(MESSAGE).await.unwrap();
    joel.sql("DELETE FROM jobs").await;
    cleanup::run(&db).await.unwrap();
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains("lost their jobs"), "{alerts:?}");
}
