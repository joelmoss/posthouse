//! The recipient check: Postfix asks the server, through a socketmap, whether
//! each recipient's Domain and Address exist (docs/receiving-mail.md).

mod common;

use common::checks::{StandIns, verified_by_a_check};
use common::mail::{mailbox, primary_address, workspace};
use common::setup;
use posthouse_server::socketmap;
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// A socketmap listener on a port of its own, and a connection to it, as
/// Postfix holds one.
struct Postfix {
    conn: TcpStream,
    _stop: watch::Sender<bool>,
}

impl Postfix {
    async fn connect(db: PgPool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopping) = watch::channel(false);
        tokio::spawn(socketmap::serve(listener, db, stopping));
        let conn = TcpStream::connect(address).await.unwrap();
        Self { conn, _stop: stop }
    }

    /// Sends one request, such as `domain example.com`, as a netstring, and
    /// returns the reply netstring's contents.
    async fn ask(&mut self, request: &str) -> String {
        let netstring = format!("{}:{request},", request.len());
        self.conn.write_all(netstring.as_bytes()).await.unwrap();
        read_netstring(&mut self.conn).await
    }
}

async fn read_netstring(conn: &mut TcpStream) -> String {
    let mut length = Vec::new();
    loop {
        let byte = conn.read_u8().await.unwrap();
        if byte == b':' {
            break;
        }
        length.push(byte);
    }
    let length: usize = String::from_utf8(length).unwrap().parse().unwrap();
    let mut data = vec![0; length + 1];
    conn.read_exact(&mut data).await.unwrap();
    assert_eq!(data.pop(), Some(b','), "a netstring ends with a comma");
    String::from_utf8(data).unwrap()
}

/// A Domain at this stage, with an Address delivering into a Mailbox.
async fn domain_with_address(db: &PgPool, address: &str, stage: &str) {
    let workspace = workspace(db, "Moss household").await;
    let mailbox = mailbox(db, workspace).await;
    primary_address(db, workspace, mailbox, address).await;
    let domain = address.split_once('@').unwrap().1;
    sqlx::query(
        "UPDATE domains SET stage = $3, dbl_clean_at = now()
         WHERE workspace_id = $1 AND name = $2",
    )
    .bind(workspace)
    .bind(domain)
    .bind(stage)
    .execute(&mut setup(db).await)
    .await
    .unwrap();
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn mail_is_taken_for_a_verified_domain(db: PgPool) {
    domain_with_address(&db, "joel@example.com", "verified").await;
    let mut postfix = Postfix::connect(db).await;

    assert_eq!(postfix.ask("domain example.com").await, "OK example.com");
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn an_unverified_or_unknown_domain_is_not_taken(db: PgPool) {
    domain_with_address(&db, "joel@example.com", "unverified").await;
    let mut postfix = Postfix::connect(db).await;

    assert_eq!(postfix.ask("domain example.com").await, "NOTFOUND ");
    assert_eq!(postfix.ask("domain example.org").await, "NOTFOUND ");
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_recipients_plus_part_is_dropped_and_case_ignored(db: PgPool) {
    domain_with_address(&db, "joel@example.com", "receiving").await;
    let mut postfix = Postfix::connect(db).await;

    for key in [
        "joel@example.com",
        "Joel+News@EXAMPLE.com",
        "joel+a+b@example.com",
    ] {
        assert_eq!(
            postfix.ask(&format!("mailbox {key}")).await,
            "OK joel@example.com",
            "{key}"
        );
        assert_eq!(
            postfix.ask(&format!("recipient {key}")).await,
            "NOTFOUND ",
            "{key}"
        );
    }
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn an_unknown_address_at_a_verified_domain_is_refused(db: PgPool) {
    domain_with_address(&db, "joel@example.com", "verified").await;
    let mut postfix = Postfix::connect(db).await;

    for key in [
        "ann@example.com",
        "Ann+news@example.com",
        "+news@example.com",
    ] {
        assert_eq!(
            postfix.ask(&format!("mailbox {key}")).await,
            "NOTFOUND ",
            "{key}"
        );
        assert_eq!(
            postfix.ask(&format!("recipient {key}")).await,
            "OK 550 5.1.1 No such address",
            "{key}"
        );
    }
}

/// A Domain's Required addresses are ordinary Addresses, made when a Check
/// verifies it (docs/adr/0021), so the lookup needs no rule of its own.
#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_domain_verified_by_a_check_takes_mail_to_postmaster_and_abuse(db: PgPool) {
    verified_by_a_check(&db, &StandIns::default(), "example.com").await;
    let mut postfix = Postfix::connect(db).await;

    for key in ["postmaster@example.com", "Abuse@example.com"] {
        assert_eq!(
            postfix.ask(&format!("recipient {key}")).await,
            "NOTFOUND ",
            "{key}"
        );
        assert_eq!(
            postfix.ask(&format!("mailbox {key}")).await,
            format!("OK {}", key.to_lowercase()),
            "{key}"
        );
    }
    assert_eq!(
        postfix.ask("recipient hostmaster@example.com").await,
        "OK 550 5.1.1 No such address"
    );
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn an_unverified_domains_address_is_left_to_the_relay_refusal(db: PgPool) {
    domain_with_address(&db, "joel@example.com", "unverified").await;
    let mut postfix = Postfix::connect(db).await;

    for key in ["joel@example.com", "ann@example.com"] {
        assert_eq!(
            postfix.ask(&format!("mailbox {key}")).await,
            "NOTFOUND ",
            "{key}"
        );
        assert_eq!(
            postfix.ask(&format!("recipient {key}")).await,
            "NOTFOUND ",
            "{key}"
        );
    }
}

/// Postfix also looks up the domain alone, its parents, `@domain` and
/// `user@`, which name no one.
#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn keys_that_arent_addresses_are_never_found(db: PgPool) {
    domain_with_address(&db, "joel@example.com", "verified").await;
    let mut postfix = Postfix::connect(db).await;

    for key in ["example.com", "com", "@example.com", "joel@", "ann@"] {
        assert_eq!(
            postfix.ask(&format!("mailbox {key}")).await,
            "NOTFOUND ",
            "{key}"
        );
        assert_eq!(
            postfix.ask(&format!("recipient {key}")).await,
            "NOTFOUND ",
            "{key}"
        );
    }
    assert_eq!(postfix.ask("unknown joel@example.com").await, "NOTFOUND ");
}

/// The outbound Postfix asks this of each recipient, to know whether mail to
/// them comes back to us or goes to their MX.
#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn only_a_receiving_domains_mail_comes_back_to_us(db: PgPool) {
    domain_with_address(&db, "joel@receiving.example", "receiving").await;
    for stage in ["unverified", "verified", "sending_ready"] {
        let address = format!("joel@{}.example", stage.replace('_', "-"));
        domain_with_address(&db, &address, stage).await;
    }
    let mut postfix = Postfix::connect(db).await;

    // Whatever is before the @, an Address or not: the inbound Postfix says
    // whether there is one.
    for local_part in ["joel", "Joel+news", "nobody", "+news", "\"a@b\""] {
        assert_eq!(
            postfix
                .ask(&format!("receiving {local_part}@Receiving.example"))
                .await,
            "OK receiving.example",
            "{local_part}"
        );
    }
    for key in [
        "joel@unverified.example",
        "joel@verified.example",
        "joel@sending-ready.example",
        "joel@unknown.example",
        "joel@mail.receiving.example",
        // Postfix asks these too, for a recipient it had no answer for.
        ".receiving.example",
        "receiving.example",
        "*",
    ] {
        assert_eq!(
            postfix.ask(&format!("receiving {key}")).await,
            "NOTFOUND ",
            "{key}"
        );
    }
}

/// A refusal would bounce real mail, so when the database can't answer,
/// Postfix is told to try again later.
#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_lookup_that_fails_asks_postfix_to_try_again_later(db: PgPool) {
    domain_with_address(&db, "joel@example.com", "verified").await;
    let mut postfix = Postfix::connect(db.clone()).await;
    db.close().await;

    for request in [
        "domain example.com",
        "mailbox ann@example.com",
        "recipient ann@example.com",
        "receiving ann@example.com",
    ] {
        assert!(postfix.ask(request).await.starts_with("TEMP "), "{request}");
    }
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn one_connection_answers_until_the_server_stops(db: PgPool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopping) = watch::channel(false);
    let server = tokio::spawn(socketmap::serve(listener, db, stopping));
    let mut conn = TcpStream::connect(address).await.unwrap();
    conn.write_all(b"18:domain example.com,").await.unwrap();
    assert_eq!(read_netstring(&mut conn).await, "NOTFOUND ");

    stop.send(true).unwrap();
    server.await.unwrap();
    let mut rest = Vec::new();
    let closed = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        conn.read_to_end(&mut rest),
    )
    .await;
    assert!(matches!(closed, Ok(Ok(0))), "the connection stayed open");
    assert!(
        TcpStream::connect(address).await.is_err(),
        "still listening"
    );
}

/// Postfix waits on each lookup, so a database that is slow to answer, here
/// because its one connection is taken, gives "try again later" quickly.
#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_lookup_the_database_is_slow_to_answer_asks_postfix_to_try_again_later(db: PgPool) {
    domain_with_address(&db, "joel@example.com", "verified").await;
    let busy = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(60))
        .connect_with((*db.connect_options()).clone())
        .await
        .unwrap();
    let _taken = busy.acquire().await.unwrap();
    let mut postfix = Postfix::connect(busy.clone()).await;

    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        postfix.ask("recipient ann@example.com"),
    )
    .await
    .expect("Postfix was kept waiting");
    assert!(reply.starts_with("TEMP "), "{reply}");
}
