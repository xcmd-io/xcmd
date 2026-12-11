use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use xcmd_protocol::{ContainerChange, ContainerOptions, MAX_WRITE_BYTES};

use crate::{ContainerArchive, ContainerStaging, EditPlan, Origin};

pub trait Output: Write + Seek {}
impl<T: Write + Seek> Output for T {}

pub trait EditableArchive: ContainerArchive {
    fn edit(&self) -> EditPlan;
    fn write_replacement(
        &self,
        plan: &EditPlan,
        output: &mut dyn Output,
        input: &mut dyn FnMut(u64, &mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()>;
}

pub struct Staging {
    changes: Vec<ContainerChange>,
    options: ContainerOptions,
    inputs: Vec<(u64, u64)>,
    data: std::fs::File,
    total: u64,
    offset: u64,
}

fn check(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Container rewrite cancelled",
        ))
    } else {
        Ok(())
    }
}

impl Staging {
    pub fn new(changes: Vec<ContainerChange>, sizes: Vec<u64>, options: ContainerOptions) -> io::Result<Self> {
        let mut total = 0u64;
        let mut inputs = Vec::with_capacity(sizes.len());
        for size in sizes {
            let start = total;
            total = total
                .checked_add(size)
                .filter(|n| *n <= i64::MAX as u64)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "Inputs are too large")
                })?;
            inputs.push((start, size));
        }
        for change in &changes {
            let valid = |index: &u64| {
                usize::try_from(*index)
                    .ok()
                    .is_some_and(|i| i < inputs.len())
            };
            match change {
                ContainerChange::AddFile { input, .. } if !valid(input) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Invalid input index",
                    ))
                }
                ContainerChange::ReplaceFile {
                    input, expected, ..
                } if !valid(input) || !valid(expected) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Invalid input index",
                    ))
                }
                _ => {}
            }
        }
        Ok(Self {
            changes,
            options,
            inputs,
            data: tempfile::tempfile()?,
            total,
            offset: 0,
        })
    }

    pub fn chunk(&mut self, offset: u64, encoded: &str) -> io::Result<u64> {
        if offset != self.offset || encoded.len() > (MAX_WRITE_BYTES as usize).div_ceil(3) * 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid container input chunk",
            ));
        }
        let bytes = STANDARD.decode(encoded).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Invalid input data: {error}"),
            )
        })?;
        let end = offset
            .checked_add(bytes.len() as u64)
            .filter(|end| *end <= self.total)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Container input exceeds declared size",
                )
            })?;
        if bytes.is_empty() || bytes.len() as u64 > MAX_WRITE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid input chunk size",
            ));
        }
        self.data.write_all(&bytes)?;
        self.offset = end;
        Ok(end)
    }

    fn input(&self, index: u64) -> io::Result<(std::fs::File, u64)> {
        let (offset, size) = self
            .inputs
            .get(index as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid input index"))?;
        let mut file = self.data.try_clone()?;
        file.seek(SeekFrom::Start(*offset))?;
        Ok((file, *size))
    }

    fn compare_inputs(&self, first: u64, second: u64, cancelled: &AtomicBool) -> io::Result<bool> {
        let &(a, size) = self
            .inputs
            .get(first as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid input index"))?;
        let &(b, other_size) = self
            .inputs
            .get(second as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid input index"))?;
        if size != other_size {
            return Ok(false);
        }
        let mut file = self.data.try_clone()?;
        let mut first_bytes = [0; 65536];
        let mut second_bytes = [0; 65536];
        let mut offset = 0;
        while offset < size {
            check(cancelled)?;
            let count = (size - offset).min(first_bytes.len() as u64) as usize;
            file.seek(SeekFrom::Start(a + offset))?;
            file.read_exact(&mut first_bytes[..count])?;
            file.seek(SeekFrom::Start(b + offset))?;
            file.read_exact(&mut second_bytes[..count])?;
            if first_bytes[..count] != second_bytes[..count] {
                return Ok(false);
            }
            offset += count as u64;
        }
        Ok(true)
    }

    pub fn rewrite<A: EditableArchive>(
        &self,
        archive: &A,
        cancelled: &AtomicBool,
    ) -> io::Result<std::fs::File> {
        if self.offset != self.total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Incomplete container inputs",
            ));
        }
        let mut plan = archive.edit();
        plan.set_options(self.options.clone());
        for change in &self.changes {
            check(cancelled)?;
            match change {
                ContainerChange::Mkdir {
                    path,
                    parents: false,
                    meta,
                } => plan.add_directory_with(path, meta.clone())?,
                ContainerChange::Mkdir {
                    path,
                    parents: true,
                    meta,
                } => {
                    let mut current = String::new();
                    for part in path.split('/') {
                        if part.is_empty() || matches!(part, "." | "..") {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "Invalid archive folder",
                            ));
                        }
                        if !current.is_empty() {
                            current.push('/');
                        }
                        current.push_str(part);
                        let existing = plan
                            .entries()
                            .find(|entry| entry.path == current)
                            .map(|entry| entry.directory);
                        if let Some(directory) = existing {
                            if !directory || current == *path {
                                return Err(io::Error::new(
                                    io::ErrorKind::AlreadyExists,
                                    "Archive destination already exists",
                                ));
                            }
                        } else if current == *path {
                            plan.add_directory_with(&current, meta.clone())?;
                        } else {
                            plan.add_directory(&current)?;
                        }
                    }
                }
                ContainerChange::SetMeta { path, mtime, mode, hidden, recurse } => {
                    plan.set_meta(path, crate::MetaChange { mtime: *mtime, mode: *mode, hidden: *hidden }, *recurse)?
                }
                ContainerChange::Rename { from, to } => plan.rename(from, to)?,
                ContainerChange::Delete { path } => plan.remove(path)?,
                ContainerChange::Copy { from, to } => plan.copy(from, to)?,
                ContainerChange::AddFile { path, input, meta } => {
                    plan.add_file_with(path, *input, meta.clone())?
                }
                ContainerChange::ReplaceFile {
                    path,
                    input,
                    expected,
                } => {
                    let origin = plan
                        .entries()
                        .find(|entry| entry.path == *path && !entry.directory)
                        .map(|entry| entry.origin.clone())
                        .ok_or_else(|| {
                            io::Error::other("File changed in the archive since it was opened")
                        })?;
                    let matches = match origin {
                        Origin::Existing(original) => {
                            let (file, length) = self.input(*expected)?;
                            if !archive.entry(&original).is_some_and(|entry| !entry.directory && entry.size == length) {
                                false
                            } else {
                                let mut comparison = Compare {
                                    file,
                                    remaining: length,
                                    cancelled,
                                };
                                archive.read_file(&original, &mut comparison, length)?;
                                comparison.remaining == 0
                            }
                        }
                        Origin::Replacement { source, .. } | Origin::File(source) => {
                            self.compare_inputs(source, *expected, cancelled)?
                        }
                        Origin::Directory | Origin::ImplicitDirectory => false,
                    };
                    if !matches {
                        return Err(io::Error::other(
                            "File changed in the archive since it was opened",
                        ));
                    }
                    plan.replace_file(path, *input)?;
                }
            }
        }
        let mut output = tempfile::tempfile()?;
        archive.write_replacement(
            &plan,
            &mut CheckedOutput {
                file: &mut output,
                cancelled,
            },
            &mut |source, sink| {
                let (file, length) = self.input(source)?;
                let mut file = file.take(length);
                let mut checked = CheckedInput { sink, cancelled };
                let mut buffer = [0; 65536];
                let mut count = 0;
                loop {
                    check(cancelled)?;
                    let read = file.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    let mut written = 0;
                    while written < read {
                        let n = checked.write(&buffer[written..read])?;
                        if n == 0 {
                            return Err(io::Error::from(io::ErrorKind::WriteZero));
                        }
                        written += n;
                    }
                    count += read as u64;
                }
                if count != length {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Incomplete container input",
                    ));
                }
                Ok(())
            },
        )?;
        output.flush()?;
        Ok(output)
    }
}

impl<A: EditableArchive> ContainerStaging<A> for Staging {
    fn new(changes: Vec<ContainerChange>, inputs: Vec<u64>, options: ContainerOptions) -> io::Result<Self> {
        Self::new(changes, inputs, options)
    }

    fn chunk(&mut self, offset: u64, encoded: &str) -> io::Result<u64> {
        self.chunk(offset, encoded)
    }

    fn rewrite(&self, archive: &A, cancelled: &AtomicBool) -> io::Result<std::fs::File> {
        self.rewrite(archive, cancelled)
    }
}

struct Compare<'a> {
    file: std::fs::File,
    remaining: u64,
    cancelled: &'a AtomicBool,
}

struct CheckedInput<'a> {
    sink: &'a mut dyn Write,
    cancelled: &'a AtomicBool,
}

impl Write for CheckedInput<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        check(self.cancelled)?;
        self.sink.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        check(self.cancelled)?;
        self.sink.flush()
    }
}

impl Write for Compare<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        check(self.cancelled)?;
        if data.len() as u64 > self.remaining {
            return Err(io::Error::other(
                "File changed in the archive since it was opened",
            ));
        }
        let mut bytes = vec![0; data.len()];
        self.file.read_exact(&mut bytes)?;
        if bytes != data {
            return Err(io::Error::other(
                "File changed in the archive since it was opened",
            ));
        }
        self.remaining -= data.len() as u64;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        check(self.cancelled)
    }
}

struct CheckedOutput<'a> {
    file: &'a mut std::fs::File,
    cancelled: &'a AtomicBool,
}

impl Write for CheckedOutput<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        check(self.cancelled)?;
        self.file.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        check(self.cancelled)?;
        self.file.flush()
    }
}

impl Seek for CheckedOutput<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        check(self.cancelled)?;
        self.file.seek(position)
    }
}
