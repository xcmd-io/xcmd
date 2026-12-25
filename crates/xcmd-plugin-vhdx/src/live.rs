//! A local image that can be in use: it is opened again whenever it changed.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

use xcmd_container::{ArchiveEntry, ContainerArchive, OwnedArchiveEntry};

use crate::provider::{self, Archive, ReadOnly};

/// How often a request is tried when the image changes under it. A disk
/// written to all the time gets the last answer.
const ATTEMPTS: usize = 4;
const RETRY_DELAY: Duration = Duration::from_millis(30);

/// The image file's size and modification time.
type Version = (u64, SystemTime);

pub(crate) struct LiveArchive {
    path: PathBuf,
    opened: Mutex<Option<(Version, Arc<Archive>)>>,
}

impl LiveArchive {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let live = Self {
            path: path.to_owned(),
            opened: Mutex::new(None),
        };
        live.with(|_| Ok(()))?;
        Ok(live)
    }

    fn version(&self) -> io::Result<Version> {
        let metadata = std::fs::metadata(&self.path)?;
        Ok((metadata.len(), metadata.modified()?))
    }

    /// The image as of `version`, opened again if it was another one.
    fn archive(&self, version: Version) -> io::Result<Arc<Archive>> {
        let mut opened = self
            .opened
            .lock()
            .map_err(|_| io::Error::other("VHDX image lock failed"))?;
        if let Some((of, archive)) = opened.as_ref() {
            if *of == version {
                return Ok(archive.clone());
            }
        }
        let archive = Arc::new(provider::open(Box::new(File::open(&self.path)?))?);
        *opened = Some((version, archive.clone()));
        Ok(archive)
    }

    /// Runs `work` on the current image, again if the image changed meanwhile:
    /// it may have seen a mix of old and new structures.
    fn with<T>(&self, mut work: impl FnMut(&Archive) -> io::Result<T>) -> io::Result<T> {
        let mut attempt = 1;
        loop {
            // Taken before opening, so that a change while opening is noticed.
            let version = self.version()?;
            let result = self.archive(version).and_then(|archive| work(&archive));
            if attempt == ATTEMPTS || self.version()? == version {
                return result;
            }
            attempt += 1;
            if result.is_err() {
                thread::sleep(RETRY_DELAY);
            }
        }
    }
}

impl ContainerArchive for LiveArchive {
    type Staging = ReadOnly;

    fn entries_from<'a>(&'a self, _: &str) -> Box<dyn Iterator<Item = ArchiveEntry<'a>> + 'a> {
        Box::new(std::iter::empty())
    }

    fn entry(&self, _: &str) -> Option<ArchiveEntry<'_>> {
        None
    }

    fn lookup(&self, path: &str) -> io::Result<Option<OwnedArchiveEntry>> {
        self.with(|archive| archive.lookup(path))
    }

    fn list_directory(&self, path: &str) -> io::Result<Option<Vec<OwnedArchiveEntry>>> {
        self.with(|archive| archive.list_directory(path))
    }

    /// Not tried again: part of the file may already be in `output`.
    fn read_file(&self, path: &str, output: &mut dyn Write, limit: u64) -> io::Result<u64> {
        self.archive(self.version()?)?.read_file(path, output, limit)
    }

    fn read_range(&self, path: &str, offset: u64, buf: &mut [u8]) -> io::Result<bool> {
        self.with(|archive| archive.read_range(path, offset, buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_is_repeated_when_the_image_changes_under_it() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), provider::tests::image("fat")).unwrap();
        let live = LiveArchive::open(file.path()).unwrap();
        let start = live.version().unwrap().1;
        let touch = |seconds| {
            let file = File::options().write(true).open(file.path()).unwrap();
            file.set_modified(start + Duration::from_secs(seconds)).unwrap();
        };
        let mut runs = 0;
        live.with(|_| {
            runs += 1;
            if runs == 1 {
                touch(10);
                return Err(io::Error::other("torn"));
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(runs, 2);
        // Changing all the time: the last answer is used.
        let mut runs = 0;
        live.with(|_| {
            runs += 1;
            touch(10 + 10 * runs);
            Ok(())
        })
        .unwrap();
        assert_eq!(runs, ATTEMPTS as u64);
        // An error of an image that didn't change is reported at once.
        let mut runs = 0;
        let error = live.with(|_| -> io::Result<()> {
            runs += 1;
            Err(io::Error::other("damaged"))
        });
        assert_eq!((runs, error.unwrap_err().to_string().as_str()), (1, "damaged"));
    }
}
