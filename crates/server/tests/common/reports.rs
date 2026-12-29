//! The outbound Postfix's reports that it gave up on a message, and the way it
//! brings them.

use super::sender::{FROM, Sender};
use posthouse_server::delivery_report::Reports;
use posthouse_server::lmtp::Lmtp;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use uuid::Uuid;

/// A recipient in a report: its address, status and diagnostic.
pub type Failed<'a> = (&'a str, &'a str, &'a str);

/// What another server says of an address it doesn't have. Postfix folds it.
pub const NO_SUCH: &str = "smtp; 550 5.1.1 <ann@example.org>: Recipient\r\n    address rejected";

/// What Postfix calls the commands that a server may refuse, in the part of a report for people.
pub const RCPT: &str = "RCPT TO command";
pub const END_OF_DATA: &str = "end of DATA command";

/// A report as Postfix writes it, with this envelope ID, about a message with
/// this header, which any recipient has seen. Any other server refused each by name.
pub fn postfix_report(envelope_id: &str, header: &str, failed: &[Failed<'_>]) -> String {
    let said: Vec<String> = failed.iter().map(|one| for_people(one, RCPT)).collect();
    report_saying(envelope_id, header, &said, failed)
}

/// What Postfix tells people of a recipient, given which command got the reply.
pub fn for_people((address, _, said): &Failed<'_>, command: &str) -> String {
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    let (kind, reply) = said.split_once("; ").unwrap();
    if kind != "smtp" {
        return format!("<{address}>: {reply}");
    }
    format!("<{address}>: host mail.example.org[192.0.2.25] said: {reply} (in reply to {command})")
}

/// Breaks a paragraph as Postfix does: at a space before column 80, with 4 more on later lines.
pub fn wrapped(text: &str) -> String {
    let mut lines = vec![String::new()];
    for word in text.split(' ') {
        let line = lines.last_mut().unwrap();
        if line.trim().is_empty() || line.chars().count() + 1 + word.chars().count() <= 79 {
            if !line.trim().is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        } else {
            lines.push(format!("    {word}"));
        }
    }
    lines.join("\r\n")
}

/// As [`postfix_report`], with these paragraphs for people.
pub fn report_saying(
    envelope_id: &str,
    header: &str,
    for_people: &[String],
    failed: &[Failed<'_>],
) -> String {
    let for_people: String = for_people
        .iter()
        .map(|text| format!("\r\n{}\r\n", wrapped(text)))
        .collect();
    let groups: String = failed
        .iter()
        .map(|(address, status, said)| {
            format!(
                "\r\nFinal-Recipient: rfc822; {address}\r\n\
                 Original-Recipient: rfc822;{address}\r\n\
                 Action: failed\r\n\
                 Status: {status}\r\n\
                 Remote-MTA: dns; mail.example.org\r\n\
                 Diagnostic-Code: {said}\r\n"
            )
        })
        .collect();
    format!(
        "Received: by out.posthouse.test (Postfix)\r\n\
         \tid 4jwFZM0V73zBtWf; Thu, 24 Dec 2026 17:03:55 +0000 (UTC)\r\n\
         Date: Thu, 24 Dec 2026 17:03:55 +0000 (UTC)\r\n\
         From: Mail Delivery System <MAILER-DAEMON@out.posthouse.test>\r\n\
         Subject: Undelivered Mail Returned to Sender\r\n\
         To: joel@example.com\r\n\
         Auto-Submitted: auto-replied\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/report; report-type=delivery-status;\r\n\
         \tboundary=\"4jwFZM0MQtz67Vc.1798131835/out.posthouse.test\"\r\n\
         Content-Transfer-Encoding: 8bit\r\n\
         Message-Id: <4jwFZM0V73zBtWf@out.posthouse.test>\r\n\
         \r\n\
         This is a MIME-encapsulated message.\r\n\
         \r\n\
         --4jwFZM0MQtz67Vc.1798131835/out.posthouse.test\r\n\
         Content-Description: Notification\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Transfer-Encoding: 8bit\r\n\
         \r\n\
         This is the mail system at host out.posthouse.test.\r\n\
         {for_people}\
         \r\n\
         --4jwFZM0MQtz67Vc.1798131835/out.posthouse.test\r\n\
         Content-Description: Delivery report\r\n\
         Content-Type: message/delivery-status\r\n\
         \r\n\
         Reporting-MTA: dns; out.posthouse.test\r\n\
         Original-Envelope-Id: {envelope_id}\r\n\
         X-Postfix-Queue-ID: 4jwFZM0MQtz67Vc\r\n\
         X-Postfix-Sender: rfc822; joel@example.com\r\n\
         Arrival-Date: Thu, 24 Dec 2026 17:03:55 +0000 (UTC)\r\n\
         {groups}\
         \r\n\
         --4jwFZM0MQtz67Vc.1798131835/out.posthouse.test\r\n\
         Content-Description: Undelivered Message\r\n\
         Content-Type: message/rfc822\r\n\
         Content-Transfer-Encoding: 8bit\r\n\
         \r\n\
         Return-Path: <joel@example.com>\r\n\
         X-Posthouse-Delivery: {header}\r\n\
         From: Joel <joel@example.com>\r\n\
         Subject: Lunch\r\n\
         \r\n\
         Hello\r\n\
         \r\n\
         --4jwFZM0MQtz67Vc.1798131835/out.posthouse.test--\r\n"
    )
}

/// Postfix's report that it gave up on these recipients of a Delivery's first
/// handover.
pub fn report_on(delivery: Uuid, failed: &[Failed<'_>]) -> String {
    let id = format!("{delivery}:1");
    postfix_report(&id, &id, failed)
}

/// Where the server takes reports.
pub struct Listening {
    address: SocketAddr,
    _stop: watch::Sender<bool>,
}

impl Listening {
    pub async fn start(joel: &Sender) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopping) = watch::channel(false);
        let reports = Reports::new(joel.db.clone(), joel.stand_ins.storage());
        tokio::spawn(Lmtp::for_reports(reports).serve(listener, stopping));
        Self {
            address,
            _stop: stop,
        }
    }

    /// Brings it a report as Postfix does, and gives its answer.
    pub async fn bring(&self, report: &str) -> String {
        self.bring_from("", report).await
    }

    /// The same, with this sender on the envelope. All of it is sent at once,
    /// and the answer is the last reply but the goodbye.
    pub async fn bring_from(&self, sender: &str, report: &str) -> String {
        let mut stream = TcpStream::connect(self.address).await.unwrap();
        let said = format!(
            "LHLO out.test\r\nMAIL FROM:<{sender}>\r\nRCPT TO:<{FROM}>\r\nDATA\r\n{report}.\r\nQUIT\r\n"
        );
        stream.write_all(said.as_bytes()).await.unwrap();
        let mut replies = String::new();
        stream.read_to_string(&mut replies).await.unwrap();
        replies.lines().rev().nth(1).unwrap().to_owned()
    }
}
