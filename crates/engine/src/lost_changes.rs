//! How many unsent Actions went with a store that was deleted, kept until the next sign-in so that
//! the person is told whatever happens to the app meanwhile. It is a file beside the data directory
//! with a number in it, or `some` when nobody could count them, and nothing about the mail.

use std::ffi::OsString;
use std::fs::File;
use std::io::{ErrorKind, Result, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LostChanges {
    /// `None` if they couldn't be counted, so some may have been lost.
    pub count: Option<u32>,
}

impl LostChanges {
    /// Both, where the same Action may be in each: a delete cut short leaves the store to be
    /// counted again.
    pub(crate) fn or_more(self, other: LostChanges) -> LostChanges {
        let count = self.count.zip(other.count).map(|(a, b)| a.max(b));
        LostChanges { count }
    }
}

/// What was lost since the last sign-in, or `None` if nothing was. A file that can't be read still
/// says that something may have been.
pub fn read(data_dir: &Path) -> Option<LostChanges> {
    match std::fs::read_to_string(file(data_dir)) {
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        text => {
            let count = text.ok().and_then(|text| text.parse().ok());
            Some(LostChanges { count })
        }
    }
}

/// Returns once it is on the disk, in place of what was there.
pub fn keep(data_dir: &Path, lost: LostChanges) -> Result<()> {
    let text = lost.count.map_or("some".into(), |count| count.to_string());
    let new = beside(data_dir, ".lost-changes.new");
    let mut writing = File::create(&new)?;
    writing.write_all(text.as_bytes())?;
    writing.sync_all()?;
    std::fs::rename(new, file(data_dir))
}

/// The person has signed in again, or knew already.
pub fn forget(data_dir: &Path) -> Result<()> {
    match std::fs::remove_file(file(data_dir)) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn file(data_dir: &Path) -> PathBuf {
    beside(data_dir, ".lost-changes")
}

fn beside(data_dir: &Path, suffix: &str) -> PathBuf {
    let mut path = OsString::from(data_dir);
    path.push(suffix);
    path.into()
}
