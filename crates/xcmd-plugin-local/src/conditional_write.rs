use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use tempfile::NamedTempFile;
use xcmd_protocol::MAX_WRITE_BYTES;

pub struct StagedWrite {
    path: PathBuf,
    expected: File,
    replacement: File,
    expected_size: u64,
    total: u64,
    offset: u64,
}

fn check(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Write cancelled",
        ))
    } else {
        Ok(())
    }
}

impl StagedWrite {
    pub fn new(path: &str, expected_size: u64, size: u64) -> io::Result<Self> {
        let total = expected_size
            .checked_add(size)
            .filter(|total| *total <= i64::MAX as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Write is too large"))?;
        let path = PathBuf::from(path);
        if !path.is_absolute() || path.file_name().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid destination path",
            ));
        }
        let parent = path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Destination has no parent")
        })?;
        Ok(Self {
            replacement: tempfile::tempfile_in(parent)?,
            expected: tempfile::tempfile()?,
            path,
            expected_size,
            total,
            offset: 0,
        })
    }

    pub fn chunk(&mut self, offset: u64, encoded: &str) -> io::Result<u64> {
        if offset != self.offset || encoded.len() > (MAX_WRITE_BYTES as usize).div_ceil(3) * 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid write chunk",
            ));
        }
        let data = STANDARD.decode(encoded).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Invalid write data: {error}"),
            )
        })?;
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|end| *end <= self.total)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "Write exceeds declared size")
            })?;
        if data.is_empty() || data.len() as u64 > MAX_WRITE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid write chunk size",
            ));
        }
        let expected = self
            .expected_size
            .saturating_sub(offset)
            .min(data.len() as u64) as usize;
        self.expected.write_all(&data[..expected])?;
        self.replacement.write_all(&data[expected..])?;
        self.offset = end;
        Ok(end)
    }

    pub fn commit(mut self, cancelled: &AtomicBool) -> io::Result<()> {
        if self.offset != self.total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Incomplete staged write",
            ));
        }
        let parent = self.path.parent().expect("destination parent checked");
        let mut staged = NamedTempFile::new_in(parent)?;
        self.replacement.seek(SeekFrom::Start(0))?;
        let mut buffer = [0; 65536];
        loop {
            check(cancelled)?;
            let count = self.replacement.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            staged.write_all(&buffer[..count])?;
        }
        staged.as_file_mut().sync_all()?;
        check(cancelled)?;
        let original = xcmd_core::local_move::stage_source(&self.path)?;
        let result = self.replace_original(&original, staged, cancelled);
        if let Err(error) = result {
            let message = match xcmd_core::local_move::rename_without_replace(&original, &self.path)
            {
                Ok(()) => format!("{error}; the original was restored"),
                Err(restore) => format!(
                    "{error}; the original remains at {}; restore it manually ({restore})",
                    original.display()
                ),
            };
            return Err(io::Error::new(error.kind(), message));
        }
        fs::remove_file(&original).map_err(|error| {
            io::Error::other(format!(
                "File was saved, but its temporary original could not be removed at {}: {error}",
                original.display()
            ))
        })?;
        Ok(())
    }

    fn replace_original(
        &mut self,
        original: &Path,
        staged: NamedTempFile,
        cancelled: &AtomicBool,
    ) -> io::Result<()> {
        let metadata = fs::symlink_metadata(original)?;
        if !metadata.file_type().is_file() {
            return Err(io::Error::other("Source is not a regular file"));
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1);
        }
        let mut actual = options.open(original)?;
        self.expected.seek(SeekFrom::Start(0))?;
        let mut expected = [0; 65536];
        let mut found = [0; 65536];
        loop {
            check(cancelled)?;
            let count = self.expected.read(&mut expected)?;
            if let Err(error) = actual.read_exact(&mut found[..count]) {
                return Err(if error.kind() == io::ErrorKind::UnexpectedEof {
                    io::Error::other("File changed since it was opened")
                } else {
                    error
                });
            }
            if expected[..count] != found[..count] {
                return Err(io::Error::other("File changed since it was opened"));
            }
            if count == 0 {
                if actual.read(&mut found[..1])? != 0 {
                    return Err(io::Error::other("File changed since it was opened"));
                }
                break;
            }
        }
        staged.as_file().set_permissions(metadata.permissions())?;
        check(cancelled)?;
        staged
            .persist_noclobber(&self.path)
            .map_err(|error| error.error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_exact_bytes_and_restores_changed_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let mut write = StagedWrite::new(path.to_str().unwrap(), 3, 3).unwrap();
        assert_eq!(write.chunk(0, &STANDARD.encode(b"oldnew")).unwrap(), 6);
        write.commit(&AtomicBool::new(false)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");

        let mut write = StagedWrite::new(path.to_str().unwrap(), 3, 1).unwrap();
        write.chunk(0, &STANDARD.encode(b"OLDx")).unwrap();
        assert!(write
            .commit(&AtomicBool::new(false))
            .unwrap_err()
            .to_string()
            .contains("changed"));
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn rejects_invalid_or_incomplete_writes_without_changing_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let mut write = StagedWrite::new(path.to_str().unwrap(), 3, 1).unwrap();
        assert!(write.chunk(1, &STANDARD.encode(b"old")).is_err());
        assert!(write.commit(&AtomicBool::new(false)).is_err());
        let mut write = StagedWrite::new(path.to_str().unwrap(), 3, 1).unwrap();
        write.chunk(0, &STANDARD.encode(b"oldx")).unwrap();
        assert_eq!(
            write.commit(&AtomicBool::new(true)).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
