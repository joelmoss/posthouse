//! Downloading what the server names by an `ETag`, and not by a hash of its own: one attachment, or
//! a message without what its attachments hold (docs/engine.md, "Attachments of a Message").
//!
//! It is written to a partial file as it comes. What it was called is in a file beside that, so one
//! that is cut off, even by a restart, goes on from there for as long as the server has the same.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

use crate::sync::client::{Failure, Session};

/// What a file is called while it downloads: its own name, then this.
pub(crate) const PARTIAL: &str = ".part";

/// The same, for what the server calls what is in the partial file, and how long all of it is.
pub(crate) const TAG: &str = ".tag";

/// How long a download may go on with nothing coming. The connection has gone by then, though
/// nobody may have said so.
const STALL: Duration = Duration::from_secs(30);

/// Whether a download is to stop.
#[derive(Clone)]
pub(crate) struct Quit {
    /// The engine is dropped or signed out, so no file is touched from then on.
    halted: Arc<AtomicBool>,
    /// Nobody wants this one any more.
    cancelled: watch::Receiver<bool>,
}

impl Quit {
    pub(crate) fn new(halted: Arc<AtomicBool>, cancelled: watch::Receiver<bool>) -> Quit {
        Quit { halted, cancelled }
    }

    /// For what is stopped by the engine alone.
    pub(crate) fn when_halted(halted: Arc<AtomicBool>) -> Quit {
        Quit::new(halted, watch::channel(false).1)
    }

    /// `Stopped` once halted: checked before every file is touched.
    fn check(&self) -> Result<(), Failure> {
        if self.halted.load(Ordering::SeqCst) {
            return Err(Failure::Stopped);
        }
        Ok(())
    }

    /// Returns once it is cancelled.
    pub(crate) async fn cancelled(&self) {
        let mut cancelled = self.cancelled.clone();
        if cancelled.wait_for(|is| *is).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// A file call that failed: once halted, its folder may be gone.
    fn io_failure(&self, error: std::io::Error) -> Failure {
        if self.halted.load(Ordering::SeqCst) {
            return Failure::Stopped;
        }
        io_failure(&error)
    }
}

/// What a file call that failed says, with nothing of the file's name.
pub(crate) fn io_failure(error: &std::io::Error) -> Failure {
    match error.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => Failure::DiskFull,
        kind => Failure::Bug(format!("a downloaded file failed ({kind:?})")),
    }
}

pub(crate) fn with_suffix(file: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(file);
    name.push(suffix);
    name.into()
}

/// One download, to a file.
pub(crate) struct Download<'a> {
    pub(crate) session: &'a Session,
    /// Where it is on the server.
    pub(crate) path: String,
    pub(crate) file: PathBuf,
    pub(crate) quit: Quit,
}

/// What came of asking for it.
struct Begun {
    file: tokio::fs::File,
    have: u64,
    total: Option<u64>,
    body: futures::stream::BoxStream<'static, Result<Vec<u8>, Failure>>,
}

impl Download<'_> {
    /// Downloads it, from where the last try got to. `note` hears how many bytes are here, and how
    /// many there are in all once that is known.
    ///
    /// The file is complete once it has its own name. Cut off, what came stays for the next try,
    /// even if the caller cancelled it.
    pub(crate) async fn run(&self, note: impl Fn(u64, Option<u64>)) -> Result<(), Failure> {
        self.quit.check()?;
        if tokio::fs::try_exists(&self.file).await.unwrap_or(false) {
            return Ok(());
        }
        let partial = with_suffix(&self.file, PARTIAL);
        let (have, tag, total) = self.held(&partial).await;
        if have > 0 && total == Some(have) {
            // Cut off between its last byte and its rename.
            return self.finish(&partial).await;
        }
        note(have, total);
        let begun = match self.begin(&partial, have, &tag).await {
            // Such as a `416`. The partial file can't be gone on with, so it begins again.
            Err(Failure::Bug(_)) if have > 0 => {
                self.remove(&partial).await?;
                self.begin(&partial, 0, "").await?
            }
            begun => begun?,
        };
        let Begun {
            mut file,
            mut have,
            total,
            mut body,
        } = begun;
        note(have, total);
        let ended = loop {
            let chunk = tokio::select! {
                biased;
                () = self.quit.cancelled() => break Err(Failure::Stopped),
                chunk = tokio::time::timeout(STALL, body.next()) => chunk,
            };
            // A new engine may be using the same files.
            self.quit.check()?;
            let chunk = match chunk {
                Err(_) => break Err(Failure::Offline("the download stopped moving".into())),
                Ok(None) => break Ok(()),
                Ok(Some(Err(failure))) => break Err(failure),
                Ok(Some(Ok(chunk))) => chunk,
            };
            let written = file.write_all(&chunk).await;
            written.map_err(|e| self.quit.io_failure(e))?;
            have += chunk.len() as u64;
            note(have, total);
        };
        let settled = settle(file).await;
        ended?;
        settled.map_err(|e| self.quit.io_failure(e))?;
        self.quit.check()?;
        match total {
            Some(total) if have < total => {
                Err(Failure::Offline("the download was cut short".into()))
            }
            Some(total) if have > total => {
                self.remove(&partial).await?;
                Err(Failure::Bug("a download was longer than it said".into()))
            }
            _ => self.finish(&partial).await,
        }
    }

    /// How much of it is here, what the server called that, and how long all of it is. A partial
    /// file that nothing is known of counts for nothing.
    async fn held(&self, partial: &Path) -> (u64, String, Option<u64>) {
        let Ok(about) = tokio::fs::metadata(partial).await else {
            return (0, String::new(), None);
        };
        let tag = tokio::fs::read_to_string(with_suffix(&self.file, TAG)).await;
        let tag = tag.unwrap_or_default();
        match tag.split_once('\n') {
            Some((tag, total)) if !tag.is_empty() => {
                (about.len(), tag.to_owned(), total.parse().ok())
            }
            _ => (0, String::new(), None),
        }
    }

    /// Asks for it from byte `have` on, and opens the partial file to be added to.
    async fn begin(&self, partial: &Path, have: u64, tag: &str) -> Result<Begun, Failure> {
        let asked = self.session.download(self.path.clone(), have, tag);
        let answer = tokio::select! {
            answer = asked => answer,
            () = self.quit.cancelled() => Err(Failure::Stopped),
        };
        // The answer may come long after a halt.
        self.quit.check()?;
        let answer = answer?;
        let number = |text: Option<&str>| text.and_then(|text| text.trim().parse::<u64>().ok());
        let range = answer.header("content-range").unwrap_or_default().trim();
        let (file, have, total) = match answer.status {
            206 if have > 0 && range.starts_with(&format!("bytes {have}-")) => {
                let mut options = tokio::fs::OpenOptions::new();
                let file = options.append(true).open(partial).await;
                let total = number(range.rsplit_once('/').map(|(_, total)| total));
                (file, have, total)
            }
            200 => {
                let total = number(answer.header("content-length"));
                // What the old bytes were called goes after them, and what the new ones are is
                // there before any of those.
                self.remove(partial).await?;
                let tag = answer.header("etag").unwrap_or_default();
                let total_text = total.map(|total| total.to_string()).unwrap_or_default();
                let about = format!("{tag}\n{total_text}");
                let written = tokio::fs::write(with_suffix(&self.file, TAG), about).await;
                written.map_err(|e| self.quit.io_failure(e))?;
                (tokio::fs::File::create(partial).await, 0, total)
            }
            status => return Err(Failure::Bug(format!("a download answered {status}"))),
        };
        Ok(Begun {
            file: file.map_err(|e| self.quit.io_failure(e))?,
            have,
            total,
            body: answer
                .body
                .map(|chunk| chunk.map_err(|e| Failure::Offline(e.0)))
                .boxed(),
        })
    }

    /// Gives a complete partial file its own name.
    async fn finish(&self, partial: &Path) -> Result<(), Failure> {
        let renamed = tokio::fs::rename(partial, &self.file).await;
        renamed.map_err(|e| self.quit.io_failure(e))?;
        self.remove(&with_suffix(&self.file, TAG)).await
    }

    async fn remove(&self, path: &Path) -> Result<(), Failure> {
        self.quit.check()?;
        match tokio::fs::remove_file(path).await {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(self.quit.io_failure(e)),
            _ => Ok(()),
        }
    }
}

/// Writes out what the file still buffers, then syncs it. Tokio's
/// `sync_all` can succeed while an earlier buffered write failed, so the
/// flush's own result is what says every byte landed.
pub(crate) async fn settle(mut file: tokio::fs::File) -> std::io::Result<()> {
    file.flush().await?;
    file.sync_all().await
}
