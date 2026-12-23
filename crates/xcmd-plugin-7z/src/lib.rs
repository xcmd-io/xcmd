//! 7z archive indexing and transactional rewriting.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

use sevenz_rust2::encoder_options::Lzma2Options;
use sevenz_rust2::{ArchiveReader, ArchiveWriter, BlockDecoder, EncoderConfiguration, EncoderMethod, Password};
use xcmd_container::{EditPlan, Origin, Output, Source};
use xcmd_protocol::{level, ContainerOptions};

mod provider;
pub use provider::{info as plugin_info, run};

const MEMORY_LIMIT_KB: usize = 256 * 1024;

#[derive(Clone)]
struct Entry {
    path: String,
    directory: bool,
    size: u64,
    index: Option<usize>,
    link: bool,
    readable: bool,
    mtime: Option<i64>,
    mode: Option<u32>,
    hidden: Option<bool>,
}

/// Windows attributes: hidden, and the flag saying the top 16 bits hold
/// a Unix mode (as p7zip writes them).
const HIDDEN: u32 = 0x2;
const UNIX_EXTENSION: u32 = 0x8000;

/// A 7z (Windows FILETIME) time as Unix seconds.
fn unix_time(time: sevenz_rust2::NtTime) -> i64 {
    const SECONDS_FROM_1601_TO_1970: i64 = 11_644_473_600;
    (u64::from(time) / 10_000_000) as i64 - SECONDS_FROM_1601_TO_1970
}

/// An entry's time, permissions and hidden attribute.
fn meta(item: &sevenz_rust2::ArchiveEntry) -> (Option<i64>, Option<u32>, Option<bool>) {
    let mtime = item.has_last_modified_date.then(|| unix_time(item.last_modified_date));
    let attr = item.windows_attributes;
    let mode = (item.has_windows_attributes && attr & UNIX_EXTENSION != 0).then_some((attr >> 16) & 0o7777);
    (mtime, mode, item.has_windows_attributes.then_some(attr & HIDDEN != 0))
}

pub struct Archive {
    source: Mutex<Box<dyn Source>>,
    metadata: sevenz_rust2::Archive,
    entries: BTreeMap<String, Entry>,
    identity: Arc<()>,
    /// Made from an empty snapshot (Pack): nothing to keep of an original.
    new: bool,
}

/// The coders for new and replaced files: LZMA2 at the level's preset,
/// or stored. None: the writer's default (LZMA2 at 7-Zip's normal level).
fn content_methods(options: &ContainerOptions) -> io::Result<Option<Vec<EncoderConfiguration>>> {
    let preset = match options.level.as_deref() {
        None => return Ok(None),
        Some(level::STORE) => return Ok(Some(vec![EncoderConfiguration::new(EncoderMethod::COPY)])),
        Some(level::FAST) => 1,
        Some(level::NORMAL) => 6,
        Some(level::BEST) => 9,
        Some(other) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Unknown compression level \"{other}\""),
            ))
        }
    };
    Ok(Some(vec![Lzma2Options::from_level(preset).into()]))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn unsupported(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message.into())
}

fn convert(error: sevenz_rust2::Error) -> io::Error {
    match error {
        sevenz_rust2::Error::Io(error, context) if !context.is_empty() => {
            let error = restore_interrupt(error);
            io::Error::new(error.kind(), format!("{context}: {error}"))
        }
        sevenz_rust2::Error::FileOpen(error, context) => {
            io::Error::new(error.kind(), format!("{context}: {error}"))
        }
        sevenz_rust2::Error::Io(error, _) | sevenz_rust2::Error::MaybeBadPassword(error) => {
            restore_interrupt(error)
        }
        sevenz_rust2::Error::UnsupportedCompressionMethod(_)
        | sevenz_rust2::Error::Unsupported(_)
        | sevenz_rust2::Error::PasswordRequired
        | sevenz_rust2::Error::MaxMemLimited { .. } => unsupported(format!("7z: {error}")),
        other => invalid(format!("7z: {other}")),
    }
}

#[derive(Debug)]
struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Container operation cancelled")
    }
}

impl std::error::Error for Cancelled {}

fn prevent_retry(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::Interrupted {
        io::Error::other(Cancelled)
    } else {
        error
    }
}

fn restore_interrupt(error: io::Error) -> io::Error {
    if error.get_ref().is_some_and(|inner| inner.is::<Cancelled>()) {
        io::Error::new(io::ErrorKind::Interrupted, error)
    } else {
        error
    }
}

fn copy(source: &mut dyn Read, output: &mut dyn Write) -> io::Result<u64> {
    let mut buffer = [0; 65536];
    let mut total = 0u64;
    loop {
        let count = source.read(&mut buffer)?;
        if count == 0 {
            return Ok(total);
        }
        let mut written = 0;
        while written < count {
            let n = output.write(&buffer[written..count])?;
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero));
            }
            written += n;
        }
        total = total
            .checked_add(count as u64)
            .ok_or_else(|| invalid("7z entry size overflow"))?;
    }
}

fn path(name: &str, directory: bool) -> io::Result<String> {
    let path = if directory {
        name.trim_end_matches('/')
    } else {
        name
    };
    if path.is_empty()
        || path.starts_with('/')
        || path.split('/').any(|part| {
            part.is_empty() || matches!(part, "." | "..") || part.contains(['\\', '\0'])
        })
    {
        return Err(invalid(format!("7z contains an unsafe path: {name:?}")));
    }
    Ok(path.to_owned())
}

fn file_type(entry: &sevenz_rust2::ArchiveEntry) -> (bool, bool) {
    let attr = entry.windows_attributes;
    let mode = if entry.has_windows_attributes && attr & 0x8000 != 0 {
        attr >> 16
    } else {
        0
    };
    let kind = mode & 0o170000;
    let link = kind == 0o120000 || (entry.has_windows_attributes && attr & 0x400 != 0);
    let ordinary = kind == 0
        || (kind == 0o100000 && !entry.is_directory)
        || (kind == 0o040000 && entry.is_directory);
    (link, ordinary && !link)
}

/// Indexes an immutable 7z source by its header without extracting its contents.
pub fn open(source: impl Source + 'static) -> io::Result<Archive> {
    let mut source: Box<dyn Source> = Box::new(source);
    // Empty: a new archive (`container.create`).
    if source.seek(SeekFrom::End(0))? == 0 {
        return Ok(Archive {
            source: Mutex::new(source),
            metadata: sevenz_rust2::Archive::default(),
            entries: BTreeMap::new(),
            identity: Arc::new(()),
            new: true,
        });
    }
    source.seek(SeekFrom::Start(0))?;
    let reader =
        ArchiveReader::new_with_memory_limit(&mut source, Password::empty(), MEMORY_LIMIT_KB)
            .map_err(convert)?;
    let metadata = reader.archive().clone();
    drop(reader);
    let mut entries = BTreeMap::<String, Entry>::new();
    let mut explicit = HashSet::new();
    for (index, item) in metadata.files.iter().enumerate() {
        if item.is_anti_item {
            return Err(unsupported("7z anti-items are not supported"));
        }
        if item.is_directory && item.has_stream {
            return Err(invalid("7z directory has a data stream"));
        }
        let name = path(&item.name, item.is_directory)?;
        if !explicit.insert(name.clone()) {
            return Err(invalid(format!("7z contains duplicate paths: {name:?}")));
        }
        for (index, _) in name.match_indices('/') {
            let parent = &name[..index];
            if entries.get(parent).is_some_and(|entry| !entry.directory) {
                return Err(invalid(format!(
                    "7z has a file and directory named {parent:?}"
                )));
            }
            entries.entry(parent.to_owned()).or_insert_with(|| Entry {
                path: parent.into(),
                directory: true,
                size: 0,
                index: None,
                link: false,
                readable: false,
                mtime: None,
                mode: None,
                hidden: None,
            });
        }
        if entries.contains_key(&name) && !item.is_directory {
            return Err(invalid(format!(
                "7z has a file and directory named {name:?}"
            )));
        }
        let (link, ordinary) = file_type(item);
        let (mtime, mode, hidden) = meta(item);
        let verified = !item.has_stream
            || item.has_crc
            || metadata.stream_map.file_block_index[index]
                .is_some_and(|block| metadata.blocks[block].has_crc);
        entries.insert(
            name.clone(),
            Entry {
                path: name,
                directory: item.is_directory,
                size: item.size,
                index: Some(index),
                link,
                readable: !item.is_directory
                    && ordinary
                    && verified
                    && !metadata.is_file_encrypted(index),
                mtime,
                mode,
                hidden,
            },
        );
    }
    Ok(Archive {
        source: Mutex::new(source),
        metadata,
        entries,
        identity: Arc::new(()),
        new: false,
    })
}

struct CheckedWriter<'a> {
    output: &'a mut dyn Write,
    check: &'a mut dyn Write,
}

impl Write for CheckedWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.check.flush()?;
        self.output.write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.check.flush()?;
        self.output.flush()
    }
}

impl Archive {
    pub fn edit(&self) -> EditPlan {
        EditPlan::from_entries(
            self.entries
                .values()
                .map(|e| (e.path.as_str(), e.directory, e.index.is_some())),
            self.identity.clone(),
        )
    }

    pub fn read_file(&self, name: &str, output: &mut dyn Write, limit: u64) -> io::Result<u64> {
        let entry = self
            .entries
            .get(name)
            .filter(|entry| !entry.directory)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "7z file not found"))?;
        if !entry.readable {
            return Err(unsupported("Reading this 7z entry is not supported"));
        }
        if entry.size > limit {
            return Err(invalid("7z entry exceeds the read limit"));
        }
        let index = entry.index.expect("file has a stored record");
        let Some(block) = self.metadata.stream_map.file_block_index[index] else {
            if entry.size != 0 {
                return Err(invalid("7z entry has no data stream"));
            }
            return Ok(0);
        };
        let mut source = self
            .source
            .lock()
            .map_err(|_| io::Error::other("7z source lock failed"))?;
        let password = Password::empty();
        let decoder = BlockDecoder::new_with_memory_limit(
            1,
            MEMORY_LIMIT_KB,
            block,
            &self.metadata,
            &password,
            &mut *source,
        );
        let verify_block = !self.metadata.files[index].has_crc;
        let mut found = false;
        decoder
            .for_each_entries(&mut |item, input| {
                if found && !verify_block {
                    return Ok(false);
                }
                if !found && item.name == self.metadata.files[index].name {
                    let count = copy(input, output)?;
                    if count != entry.size {
                        return Err(invalid("Incomplete 7z entry").into());
                    }
                    found = true;
                } else {
                    let mut sink = io::sink();
                    copy(
                        input,
                        &mut CheckedWriter {
                            output: &mut sink,
                            check: output,
                        },
                    )?;
                }
                Ok(true)
            })
            .map_err(convert)?;
        if !found {
            return Err(invalid("7z entry is missing from its block"));
        }
        Ok(entry.size)
    }

    fn verify_rewrite_safe(&self, source: &mut Box<dyn Source>, check: &mut dyn Output) -> io::Result<()> {
        if self.metadata.files.iter().any(|entry| !file_type(entry).1)
            || self.entries.values().any(|entry| {
                entry.link || (entry.index.is_some() && !entry.directory && !entry.readable)
            })
        {
            return Err(unsupported(
                "Cannot safely rewrite 7z with encrypted, special, or unchecked entries",
            ));
        }
        // The reader discards unknown header properties. An exact round trip proves
        // that this particular archive has no discarded bytes or metadata.
        let mut canonical = tempfile::tempfile()?;
        {
            let mut writer = ArchiveWriter::new(CheckedTemp {
                file: &mut canonical,
                check,
            })
            .map_err(convert)?;
            let mut blocks = HashSet::new();
            for (index, item) in self.metadata.files.iter().enumerate() {
                if item.has_stream {
                    let block = self.metadata.stream_map.file_block_index[index]
                        .ok_or_else(|| invalid("7z stream has no block"))?;
                    if blocks.insert(block) {
                        writer
                            .push_raw_block(&self.metadata, block, source, |entry| {
                                entry.name.clone()
                            })
                            .map_err(convert)?;
                    }
                } else {
                    writer
                        .push_archive_entry(item.clone(), None::<&[u8]>)
                        .map_err(convert)?;
                }
            }
            writer.finish().map_err(restore_interrupt)?;
        }
        source.seek(SeekFrom::Start(0))?;
        canonical.seek(SeekFrom::Start(0))?;
        let mut a = [0; 65536];
        let mut b = [0; 65536];
        loop {
            check.flush()?;
            let count = source.read(&mut a)?;
            let mut other = 0;
            while other < count {
                let n = canonical.read(&mut b[other..count])?;
                if n == 0 {
                    break;
                }
                other += n;
            }
            if count != other || a[..count] != b[..other] {
                return Err(unsupported(
                    "Cannot safely rewrite this 7z: its metadata is not verified as preservable",
                ));
            }
            if count == 0 {
                if canonical.read(&mut b[..1])? != 0 {
                    return Err(unsupported("Cannot safely rewrite this 7z: its metadata is not verified as preservable"));
                }
                break;
            }
        }
        Ok(())
    }

    pub fn rewrite(
        &self,
        plan: &EditPlan,
        output: &mut dyn Output,
        input: &mut dyn FnMut(u64, &mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        if !plan.belongs_to(&self.identity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Edit plan belongs to another 7z",
            ));
        }
        let methods = content_methods(plan.options())?;
        let mut source = self
            .source
            .lock()
            .map_err(|_| io::Error::other("7z source lock failed"))?;
        // Decode solid blocks once rather than starting over for every member.
        let mut data = tempfile::tempfile()?;
        let mut offsets = BTreeMap::new();
        if !self.new {
            self.verify_rewrite_safe(&mut source, output)?;
            source.seek(SeekFrom::Start(0))?;
            let mut reader =
                ArchiveReader::new_with_memory_limit(&mut *source, Password::empty(), MEMORY_LIMIT_KB)
                    .map_err(convert)?;
            reader.set_thread_count(1);
            reader
                .for_each_entries(|entry, contents| {
                    let start = data.stream_position()?;
                    let count = copy(
                        contents,
                        &mut CheckedWriter {
                            output: &mut data,
                            check: output,
                        },
                    )?;
                    if count != entry.size {
                        return Err(invalid("Incomplete 7z entry").into());
                    }
                    offsets.insert(path(&entry.name, entry.is_directory)?, (start, count));
                    Ok(true)
                })
                .map_err(convert)?;
            drop(reader);
        }
        let mut writer = ArchiveWriter::new(InterruptibleOutput(output)).map_err(convert)?;
        if let Some(methods) = methods {
            writer.set_content_methods(methods);
        }
        for planned in plan.entries() {
            if matches!(planned.origin, Origin::ImplicitDirectory) {
                continue;
            }
            let original = match &planned.origin {
                Origin::Existing(name) | Origin::Replacement { original: name, .. } => Some(name),
                _ => None,
            };
            let mut entry = if let Some(name) = original {
                let index = self.entries[name]
                    .index
                    .ok_or_else(|| invalid("Missing 7z metadata"))?;
                self.metadata.files[index].clone()
            } else {
                sevenz_rust2::ArchiveEntry::default()
            };
            entry.name = planned.path.clone();
            entry.is_directory = planned.directory;
            if original.is_none() {
                // New entries keep their source's modification time.
                if let Some(time) = planned.meta.mtime.and_then(nt_time) {
                    entry.last_modified_date = time;
                    entry.has_last_modified_date = true;
                }
            }
            // `set_meta`: the entry's own time, permissions and hidden
            // attribute, changed.
            if let Some(change) = planned.changed {
                let (mtime, mode, hidden) = meta(&entry);
                let (mtime, mode, hidden) = change.apply(mtime, mode, hidden.unwrap_or(false), planned.directory);
                if let Some(time) = mtime.and_then(nt_time) {
                    entry.last_modified_date = time;
                    entry.has_last_modified_date = true;
                }
                let mut attr = if entry.has_windows_attributes { entry.windows_attributes } else if planned.directory { 0x10 } else { 0x20 };
                attr = if hidden { attr | HIDDEN } else { attr & !HIDDEN };
                if let Some(mode) = mode {
                    // Keep the file type bits of the old Unix mode.
                    let kind = if attr & UNIX_EXTENSION != 0 { (attr >> 16) & 0o170000 } else if planned.directory { 0o040000 } else { 0o100000 };
                    attr = (attr & 0xFFFF) | UNIX_EXTENSION | ((kind | mode) << 16);
                }
                entry.windows_attributes = attr;
                entry.has_windows_attributes = true;
            }
            if planned.directory {
                writer
                    .push_archive_entry(entry, None::<&[u8]>)
                    .map_err(convert)?;
                continue;
            }
            match &planned.origin {
                Origin::Existing(name) => {
                    let &(offset, size) = offsets
                        .get(name)
                        .ok_or_else(|| invalid("Missing 7z content"))?;
                    data.seek(SeekFrom::Start(offset))?;
                    writer
                        .push_archive_entry(entry, Some((&mut data).take(size)))
                        .map_err(convert)?;
                }
                Origin::File(id) | Origin::Replacement { source: id, .. } => {
                    let mut staged = tempfile::tempfile()?;
                    input(*id, &mut staged)?;
                    staged.seek(SeekFrom::Start(0))?;
                    writer
                        .push_archive_entry(entry, Some(&mut staged))
                        .map_err(convert)?;
                }
                _ => return Err(invalid("Invalid 7z file origin")),
            }
        }
        writer.finish().map_err(restore_interrupt)?;
        Ok(())
    }
}

/// Unix seconds as a 7z (Windows FILETIME) time; `None` before 1601.
fn nt_time(unix_seconds: i64) -> Option<sevenz_rust2::NtTime> {
    const SECONDS_FROM_1601_TO_1970: i64 = 11_644_473_600;
    let ticks = unix_seconds
        .checked_add(SECONDS_FROM_1601_TO_1970)?
        .checked_mul(10_000_000)?;
    u64::try_from(ticks).ok().map(sevenz_rust2::NtTime::new)
}

struct CheckedTemp<'a> {
    file: &'a mut File,
    check: &'a mut dyn Output,
}
impl Write for CheckedTemp<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.check.flush().map_err(prevent_retry)?;
        self.file.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.check.flush().map_err(prevent_retry)?;
        self.file.flush()
    }
}
impl Seek for CheckedTemp<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.check.flush().map_err(prevent_retry)?;
        self.file.seek(pos)
    }
}

// The 7z writer uses write_all/io::copy, which retry Interrupted indefinitely.
struct InterruptibleOutput<'a>(&'a mut dyn Output);
impl Write for InterruptibleOutput<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes).map_err(prevent_retry)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush().map_err(prevent_retry)
    }
}
impl Seek for InterruptibleOutput<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos).map_err(prevent_retry)
    }
}
