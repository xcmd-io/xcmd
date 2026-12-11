//! RAR archive indexing and conservative transactional rewriting.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use rars::{ArchiveMember, ArchiveMemberDetail, ArchiveReadOptions, AttrSource, EntrySource};
use xcmd_container::{EditPlan, Origin, Output, Source};

mod provider;
pub use provider::{info as plugin_info, run};

const MEMORY_LIMIT: u64 = 256 * 1024 * 1024;
const COMMENT_LIMIT: u64 = 16 * 1024 * 1024;
const HEADER_COUNT_LIMIT: u64 = 1_000_000;
const REWRITE_MEMBER_LIMIT: usize = 10_000;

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

pub struct Archive {
    archive: rars::Archive,
    entries: BTreeMap<String, Entry>,
    identity: Arc<()>,
    source_len: u64,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn unsupported(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message.into())
}

fn convert(error: rars::Error) -> io::Error {
    let kind = match error.kind() {
        rars::ErrorKind::Cancelled => io::ErrorKind::Interrupted,
        rars::ErrorKind::UnsupportedFormat
        | rars::ErrorKind::UnsupportedFeature
        | rars::ErrorKind::PasswordRequired
        | rars::ErrorKind::BadPassword
        | rars::ErrorKind::ResourceLimit => io::ErrorKind::Unsupported,
        rars::ErrorKind::EntryNotFound => io::ErrorKind::NotFound,
        rars::ErrorKind::DuplicateEntry => io::ErrorKind::AlreadyExists,
        rars::ErrorKind::Io => match error.root_cause() {
            rars::Error::Io(error) => error.kind,
            _ => io::ErrorKind::Other,
        },
        _ => io::ErrorKind::InvalidData,
    };
    io::Error::new(kind, format!("RAR: {error}"))
}

fn options(cancel: &rars::ReadCancellation) -> ArchiveReadOptions<'_> {
    let mut options = ArchiveReadOptions::new().with_cancellation(cancel);
    options.max_header_count = Some(HEADER_COUNT_LIMIT);
    options.max_header_bytes = Some(MEMORY_LIMIT);
    options.max_reader_workspace_bytes = Some(MEMORY_LIMIT);
    options.rar50_dictionary_size_limit = Some(MEMORY_LIMIT);
    options.strict_member_sizes = true;
    options.solid_skip_budget = Some(u64::MAX);
    options.threads = Some(1);
    options
}

fn metadata_options(cancel: &rars::ReadCancellation) -> ArchiveReadOptions<'_> {
    let mut options = options(cancel);
    options.max_member_output_bytes = Some(COMMENT_LIMIT);
    options.max_total_output_bytes = Some(COMMENT_LIMIT);
    options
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
            .ok_or_else(|| invalid("RAR size overflow"))?;
    }
}

fn path(member: &ArchiveMember) -> io::Result<String> {
    let decoded = member.decoded_name(None).map_err(convert)?;
    let name = std::str::from_utf8(&decoded)
        .map_err(|_| unsupported("RAR member name is not UTF-8"))?
        .replace('\\', "/");
    let path = if member.meta.is_directory {
        name.trim_end_matches('/')
    } else {
        &name
    };
    if path.is_empty()
        || path.starts_with('/')
        || path
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | "..") || part.contains(['\0', ':']))
    {
        return Err(invalid(format!("RAR contains an unsafe path: {name:?}")));
    }
    Ok(path.to_owned())
}

fn ordinary(member: &ArchiveMember) -> bool {
    let meta = &member.meta;
    if meta.is_redirection || meta.is_encrypted || meta.is_split_before || meta.is_split_after {
        return false;
    }
    match meta.attr_source() {
        AttrSource::Unix => {
            let kind = meta.file_attr & 0o170000;
            kind == 0
                || (kind == 0o100000 && !meta.is_directory)
                || (kind == 0o040000 && meta.is_directory)
        }
        AttrSource::Dos => meta.file_attr & 0x400 == 0,
        _ => false,
    }
}

fn has_checksum(member: &ArchiveMember) -> bool {
    match &member.detail {
        ArchiveMemberDetail::Rar50Plus { crc32, hash, .. } => {
            crc32.is_some() || matches!(hash, Some(rars::ArchiveMemberHash::Blake2sp(_)))
        }
        _ => true,
    }
}

/// Indexes an immutable RAR source by its headers without extracting its contents.
pub fn open(mut source: impl Source + 'static) -> io::Result<Archive> {
    let source_len = source.seek(SeekFrom::End(0))?;
    source.seek(SeekFrom::Start(0))?;
    let cancel = rars::ReadCancellation::new();
    let archive =
        rars::ArchiveReader::read_reader_with_options(source, options(&cancel)).map_err(convert)?;
    let mut entries = BTreeMap::<String, Entry>::new();
    let mut explicit = HashSet::new();
    for (index, member) in archive.members().enumerate() {
        let name = path(&member)?;
        if !explicit.insert(name.clone()) {
            return Err(invalid(format!("RAR contains duplicate paths: {name:?}")));
        }
        for (at, _) in name.match_indices('/') {
            let parent = &name[..at];
            if entries.get(parent).is_some_and(|entry| !entry.directory) {
                return Err(invalid(format!(
                    "RAR has a file and directory named {parent:?}"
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
        if entries.contains_key(&name) && !member.meta.is_directory {
            return Err(invalid(format!(
                "RAR has a file and directory named {name:?}"
            )));
        }
        let link = member.meta.is_redirection
            || member.is_legacy_unix_symlink()
            || (member.meta.attr_source() == AttrSource::Dos && member.meta.file_attr & 0x400 != 0);
        let readable = !member.meta.is_directory && ordinary(&member) && has_checksum(&member);
        // Shown only: RAR entries are copied as they are.
        let attr = member.meta.file_attr;
        let (mode, hidden) = match member.meta.attr_source() {
            AttrSource::Unix => (Some(attr as u32 & 0o7777), None),
            AttrSource::Dos => (None, Some(attr & 0x2 != 0)),
            _ => (None, None),
        };
        let mtime = member.meta.modification_time().map(|t| t.unix_seconds());
        entries.insert(
            name.clone(),
            Entry {
                path: name,
                directory: member.meta.is_directory,
                size: member.meta.unpacked_size,
                index: Some(index),
                link,
                readable,
                mtime,
                mode,
                hidden,
            },
        );
    }
    Ok(Archive {
        archive,
        entries,
        identity: Arc::new(()),
        source_len,
    })
}

// The library accepts owned cancellation tokens; poll the protocol writer while
// it decodes solid predecessors or compresses without producing output.
fn checked<T: Send>(
    check: &mut dyn Write,
    work: impl FnOnce(&rars::ReadCancellation, &rars::WriteCancellation) -> io::Result<T> + Send,
) -> io::Result<T> {
    check.flush()?;
    std::thread::scope(|scope| {
        let read = rars::ReadCancellation::new();
        let write = rars::WriteCancellation::new();
        let (sender, receiver) = mpsc::sync_channel(1);
        let read_worker = read.clone();
        let write_worker = write.clone();
        let worker = std::thread::Builder::new()
            .name("rar-operation".into())
            .spawn_scoped(scope, move || {
                let _ = sender.send(work(&read_worker, &write_worker));
            })?;
        let mut failure = None;
        let result = loop {
            match receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => break Some(result),
                Err(mpsc::RecvTimeoutError::Disconnected) => break None,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if failure.is_none() {
                        if let Err(error) = check.flush() {
                            read.cancel();
                            write.cancel();
                            failure = Some(error);
                        }
                    }
                }
            }
        };
        worker
            .join()
            .map_err(|_| io::Error::other("RAR worker panicked"))?;
        if let Some(error) = failure {
            return Err(error);
        }
        check.flush()?;
        result.ok_or_else(|| io::Error::other("RAR worker terminated without a result"))?
    })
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
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "RAR file not found"))?;
        if !entry.readable {
            return Err(unsupported("Reading this RAR entry is not supported"));
        }
        if entry.size > limit {
            return Err(invalid("RAR entry exceeds the read limit"));
        }
        let index = entry.index.expect("file has a stored record");
        let dir = tempfile::tempdir()?;
        let mut sources = checked(output, |cancel, _| {
            let staging = rars::RewriteStaging {
                directory: dir.path().to_owned(),
                max_staged_bytes: entry.size,
            };
            self.archive
                .stage_rewrite_sources(&[index], options(cancel), &staging)
                .map_err(convert)
        })?;
        let source = sources
            .pop()
            .ok_or_else(|| invalid("RAR member was not extracted"))?;
        let mut reader = source.open().map_err(convert)?;
        let count = copy(&mut reader, output)?;
        if count != entry.size {
            return Err(invalid("Incomplete RAR entry"));
        }
        Ok(count)
    }

    pub fn rewrite(
        &self,
        plan: &EditPlan,
        output: &mut dyn Output,
        input: &mut dyn FnMut(u64, &mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        if plan.entries().any(|entry| entry.changed.is_some()) {
            return Err(unsupported("RAR entries' times and attributes can't be changed"));
        }
        if !plan.belongs_to(&self.identity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Edit plan belongs to another RAR",
            ));
        }
        output.flush()?;
        if self.archive.members().count() > REWRITE_MEMBER_LIMIT
            || plan.entries().count() > REWRITE_MEMBER_LIMIT
        {
            return Err(unsupported("RAR has too many entries to safely rewrite"));
        }
        let issues = self.archive.rewrite_preservation_issues();
        if !issues.is_empty() {
            return Err(unsupported(format!(
                "Cannot safely rewrite RAR: {}",
                issues.join("; ")
            )));
        }
        let rars::Archive::Rar50Plus(raw) = &self.archive else {
            return Err(unsupported(
                "Editing legacy RAR archives is not yet supported",
            ));
        };
        if !matches!(raw.blocks.last(), Some(rars::rar50::Block::End(end)) if end.block.data_range.end as u64 == self.source_len)
        {
            return Err(unsupported(
                "Cannot safely rewrite RAR with trailing or missing data",
            ));
        }
        if raw.main.is_locked() {
            return Err(unsupported("Cannot rewrite a locked RAR archive"));
        }
        if raw.blocks.iter().any(|block| {
            matches!(block, rars::rar50::Block::Service(service) if service.name == b"QO" || service.name == b"RR")
        }) {
            return Err(unsupported("Cannot safely rewrite RAR quick-open or recovery records"));
        }
        if self.entries.values().any(|entry| {
            entry.link || (entry.index.is_some() && !entry.directory && !entry.readable)
        }) {
            return Err(unsupported(
                "Cannot safely rewrite RAR with encrypted, special, split or unchecked entries",
            ));
        }
        let dir = tempfile::tempdir()?;
        let mut inputs = HashMap::new();
        for item in plan.entries() {
            let id = match item.origin {
                Origin::File(id) | Origin::Replacement { source: id, .. } => id,
                _ => continue,
            };
            if let std::collections::hash_map::Entry::Vacant(slot) = inputs.entry(id) {
                let mut file = tempfile::NamedTempFile::new_in(dir.path())?;
                input(id, &mut file)?;
                file.flush()?;
                slot.insert(file);
            }
        }
        let mut result = checked(output, |cancel, write_cancel| {
            self.build_replacement(plan, &inputs, dir.path(), cancel, write_cancel)
        })?;
        result.seek(SeekFrom::Start(0))?;
        copy(&mut result, output)?;
        Ok(())
    }
}

impl Archive {
    fn build_replacement(
        &self,
        plan: &EditPlan,
        inputs: &HashMap<u64, tempfile::NamedTempFile>,
        dir: &std::path::Path,
        cancel: &rars::ReadCancellation,
        write_cancel: &rars::WriteCancellation,
    ) -> io::Result<File> {
        let members: Vec<_> = self.archive.members().collect();
        let (mut builder, payloads) = self
            .archive
            .rewrite_builder(&[], metadata_options(cancel), true)
            .map_err(convert)?;
        let ids: Vec<_> = builder.member_ids().collect();
        let indices: Vec<_> = payloads.iter().map(|payload| payload.index).collect();
        let staging = rars::RewriteStaging {
            directory: dir.to_owned(),
            max_staged_bytes: u64::MAX,
        };
        let sources = self
            .archive
            .stage_rewrite_sources(&indices, options(cancel), &staging)
            .map_err(convert)?;
        let original_sources: HashMap<_, _> = indices.into_iter().zip(sources).collect();
        let comments = self
            .archive
            .member_comments_with_options(metadata_options(cancel))
            .map_err(convert)?;

        let mut used = HashSet::new();
        let mut originals = HashMap::new();
        for item in plan.entries() {
            let original = match &item.origin {
                Origin::Existing(name) | Origin::Replacement { original: name, .. } => name,
                _ => continue,
            };
            let index = self
                .entries
                .get(original)
                .and_then(|e| e.index)
                .ok_or_else(|| invalid("Missing RAR member metadata"))?;
            originals.insert(item.path.clone(), index);
            used.insert(index);
        }
        for (index, id) in ids.iter().enumerate() {
            if !used.contains(&index) {
                builder.remove_by_id(*id).map_err(convert)?;
            }
        }
        let mut reserved: HashSet<Vec<u8>> = members.iter().map(|m| m.meta.name.clone()).collect();
        reserved.extend(plan.entries().map(|e| e.path.as_bytes().to_vec()));
        for &index in &used {
            let mut n = index;
            let temporary = loop {
                let name = format!(".xcmd-rar-staging-{n}").into_bytes();
                if reserved.insert(name.clone()) {
                    break name;
                }
                n += members.len().max(1);
            };
            builder
                .rename_by_id(ids[index], temporary)
                .map_err(convert)?;
        }
        let mut assigned = HashSet::new();
        for item in plan.entries() {
            if matches!(item.origin, Origin::ImplicitDirectory) {
                continue;
            }
            let original = originals.get(&item.path).copied();
            let source = match &item.origin {
                Origin::Existing(_) if !item.directory => Some(
                    original_sources
                        .get(&original.expect("original"))
                        .cloned()
                        .ok_or_else(|| invalid("Missing RAR member data"))?,
                ),
                Origin::File(id) | Origin::Replacement { source: id, .. } => {
                    Some(EntrySource::from_path(
                        inputs
                            .get(id)
                            .ok_or_else(|| invalid("Missing RAR input"))?
                            .path(),
                    ))
                }
                _ => None,
            };
            let name = match &item.origin {
                Origin::Existing(original) | Origin::Replacement { original, .. }
                    if original == &item.path =>
                {
                    members[originals[&item.path]].meta.name.clone()
                }
                _ => item.path.as_bytes().to_vec(),
            };
            if let Some(index) = original.filter(|index| assigned.insert(*index)) {
                let id = ids[index];
                builder.rename_by_id(id, name).map_err(convert)?;
                if let Some(source) = source {
                    builder.set_source_by_id(id, source).map_err(convert)?;
                }
            } else if let Some(index) = original {
                let member = &members[index];
                let mode = (member.meta.attr_source() == AttrSource::Unix)
                    .then_some(member.meta.file_attr as u32);
                if item.directory {
                    builder.add_directory(name, None, mode).map_err(convert)?;
                } else {
                    builder
                        .add_source(
                            name,
                            source.ok_or_else(|| invalid("Missing RAR copy data"))?,
                            None,
                            mode,
                        )
                        .map_err(convert)?;
                }
                let id = builder
                    .member_ids()
                    .last()
                    .ok_or_else(|| invalid("Missing RAR copy"))?;
                builder.copy_times_by_id(id, member).map_err(convert)?;
                builder
                    .set_file_comment_by_id(id, comments[index].clone())
                    .map_err(convert)?;
                if member.meta.attr_source() == AttrSource::Dos {
                    builder
                        .set_dos_attributes_by_id(id, member.meta.file_attr)
                        .map_err(convert)?;
                }
            } else {
                // New entries keep their source's modification time.
                let mtime = item.meta.mtime.map(rars::Timestamp::from_unix_seconds);
                if item.directory {
                    builder.add_directory(name, mtime, None).map_err(convert)?;
                } else {
                    builder
                        .add_source(
                            name,
                            source.ok_or_else(|| invalid("Missing RAR input"))?,
                            mtime,
                            None,
                        )
                        .map_err(convert)?;
                }
            }
        }
        let mut result = tempfile::tempfile()?;
        let resources = rars::WriterResources::new(MEMORY_LIMIT)
            .with_temp_dir(dir)
            .with_cancellation(write_cancel.clone());
        builder
            .write_to(&mut result, &resources, None)
            .map_err(convert)?;
        result.flush()?;
        result.seek(SeekFrom::Start(0))?;
        let rewritten =
            rars::ArchiveReader::read_reader_with_options(result.try_clone()?, options(cancel))
                .map_err(convert)?;
        let issues = rewritten.rewrite_preservation_issues();
        if !issues.is_empty() {
            return Err(unsupported(format!(
                "RAR rewrite produced unsupported metadata: {}",
                issues.join("; ")
            )));
        }
        let (rars::Archive::Rar50Plus(before), rars::Archive::Rar50Plus(after)) =
            (&self.archive, &rewritten)
        else {
            return Err(invalid("RAR rewrite changed archive format"));
        };
        let original_producer = producer(before)?;
        if before.main.archive_flags != after.main.archive_flags
            || before.main.extras != after.main.extras
            || (original_producer.is_some() && original_producer != producer(after)?)
            || self
                .archive
                .comment_with_options(metadata_options(cancel))
                .map_err(convert)?
                != rewritten
                    .comment_with_options(metadata_options(cancel))
                    .map_err(convert)?
        {
            return Err(unsupported(
                "RAR rewrite could not preserve archive metadata",
            ));
        }
        let output_members: HashMap<_, _> = rewritten
            .members()
            .map(|member| Ok((path(&member)?, member)))
            .collect::<io::Result<_>>()?;
        let output_comments = rewritten
            .member_comments_with_options(metadata_options(cancel))
            .map_err(convert)?;
        let comments_by_name: HashMap<_, _> = rewritten
            .members()
            .zip(output_comments)
            .map(|(member, comment)| Ok((path(&member)?, comment)))
            .collect::<io::Result<_>>()?;
        let expected_count = plan
            .entries()
            .filter(|e| !matches!(e.origin, Origin::ImplicitDirectory))
            .count();
        if output_members.len() != expected_count || rewritten.members().count() != expected_count {
            return Err(invalid("RAR rewrite produced an unexpected entry set"));
        }
        for item in plan
            .entries()
            .filter(|e| !matches!(e.origin, Origin::ImplicitDirectory))
        {
            let after = output_members
                .get(&item.path)
                .ok_or_else(|| invalid("RAR rewrite lost an entry"))?;
            if after.meta.is_directory != item.directory {
                return Err(invalid("RAR rewrite changed an entry type"));
            }
            if let Some(&index) = originals.get(&item.path) {
                let before = &members[index];
                let expected_name = match &item.origin {
                    Origin::Existing(original) | Origin::Replacement { original, .. }
                        if original == &item.path =>
                    {
                        before.meta.name.as_slice()
                    }
                    _ => item.path.as_bytes(),
                };
                if before.meta.file_attr != after.meta.file_attr
                    || before.meta.host_os != after.meta.host_os
                    || expected_name != after.meta.name
                    || before.times().map_err(convert)? != after.times().map_err(convert)?
                    || comments[index] != comments_by_name[&item.path]
                    || !same_metadata(&before.detail, &after.detail)
                {
                    return Err(unsupported("RAR rewrite could not preserve entry metadata"));
                }
            }
        }
        let output_files: Vec<_> = rewritten
            .members()
            .enumerate()
            .filter(|(_, member)| !member.meta.is_directory)
            .map(|(index, member)| Ok((index, path(&member)?)))
            .collect::<io::Result<_>>()?;
        let output_indices: Vec<_> = output_files.iter().map(|(index, _)| *index).collect();
        let verified = rewritten
            .stage_rewrite_sources(&output_indices, options(cancel), &staging)
            .map_err(convert)?;
        let planned: HashMap<_, _> = plan
            .entries()
            .map(|item| (item.path.as_str(), item))
            .collect();
        for ((_, name), actual) in output_files.into_iter().zip(verified) {
            let item = planned
                .get(name.as_str())
                .copied()
                .ok_or_else(|| invalid("Unexpected RAR output member"))?;
            let expected = match &item.origin {
                Origin::Existing(_) => original_sources
                    .get(&originals[&name])
                    .cloned()
                    .ok_or_else(|| invalid("Missing RAR original data"))?,
                Origin::File(id) | Origin::Replacement { source: id, .. } => {
                    EntrySource::from_path(
                        inputs
                            .get(id)
                            .ok_or_else(|| invalid("Missing RAR input"))?
                            .path(),
                    )
                }
                _ => return Err(invalid("Invalid RAR output member")),
            };
            if expected.len().map_err(convert)? != actual.len().map_err(convert)? {
                return Err(invalid("RAR rewrite changed file contents"));
            }
            let mut expected = expected.open().map_err(convert)?;
            let mut actual = actual.open().map_err(convert)?;
            let mut first = [0; 65536];
            let mut second = [0; 65536];
            loop {
                if cancel.is_cancelled() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "RAR rewrite cancelled",
                    ));
                }
                let count = expected.read(&mut first)?;
                actual.read_exact(&mut second[..count])?;
                if first[..count] != second[..count] {
                    return Err(invalid("RAR rewrite changed file contents"));
                }
                if count == 0 {
                    if actual.read(&mut second[..1])? != 0 {
                        return Err(invalid("RAR rewrite changed file contents"));
                    }
                    break;
                }
            }
        }
        result.seek(SeekFrom::Start(0))?;
        Ok(result)
    }
}

fn producer(archive: &rars::rar50::Archive) -> io::Result<Option<Vec<u8>>> {
    let Some(service) = archive.blocks.iter().find_map(|block| match block {
        rars::rar50::Block::Service(service) if service.name == b"RARS" => Some(service),
        _ => None,
    }) else {
        return Ok(None);
    };
    if service.unpacked_size > 128 {
        return Err(unsupported("RAR producer record is too large"));
    }
    let mut data = Vec::new();
    service
        .write_to(archive, None, &mut data)
        .map_err(convert)?;
    Ok(Some(data))
}

fn same_metadata(before: &ArchiveMemberDetail, after: &ArchiveMemberDetail) -> bool {
    match (before, after) {
        (
            ArchiveMemberDetail::Rar50Plus {
                file_times: first,
                crc32: first_crc,
                hash: first_hash,
                ..
            },
            ArchiveMemberDetail::Rar50Plus {
                file_times: second,
                crc32: second_crc,
                hash: second_hash,
                ..
            },
        ) => {
            first == second
                && first_crc.is_some() == second_crc.is_some()
                && first_hash.is_some() == second_hash.is_some()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_interrupts_work_without_output() {
        struct Check(bool);
        impl Write for Check {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                unreachable!()
            }
            fn flush(&mut self) -> io::Result<()> {
                if self.0 {
                    Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
                } else {
                    self.0 = true;
                    Ok(())
                }
            }
        }
        let error = checked(&mut Check(false), |read, write| {
            while !read.is_cancelled() || !write.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err::<(), _>(io::Error::new(
                io::ErrorKind::Interrupted,
                "worker cancelled",
            ))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }
}
