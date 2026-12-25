//! Writing a replacement ZIP without modifying the source.

use std::collections::BTreeMap;
use std::io::{self, Seek, SeekFrom, Write};

use rawzip::ReaderAt;
use xcmd_protocol::{level, ContainerOptions, EntryMeta};

use crate::{invalid, Archive, EditPlan, Origin};

const LOCAL: u32 = 0x04034b50;
const CENTRAL: u32 = 0x02014b50;
const END: u32 = 0x06054b50;
const ZIP64_END: u32 = 0x06064b50;
const ZIP64_LOCATOR: u32 = 0x07064b50;
const DESCRIPTOR: u32 = 0x08074b50;
const UTF8: u16 = 1 << 11;
const HAS_DESCRIPTOR: u16 = 1 << 3;
const COMPRESSION_OPTIONS: u16 = (1 << 1) | (1 << 2);
const STORED: u16 = 0;
const DEFLATED: u16 = 8;
/// Extended timestamp extra field (`UT`).
const TIMESTAMP: u16 = 0x5455;
/// Compressed entries are spooled in memory up to this size, then on disk.
const SPOOL_MEMORY: usize = 4 * 1024 * 1024;

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("fixed header"))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("fixed header"))
}

fn put16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn name_len(name: &str) -> io::Result<u16> {
    u16::try_from(name.len()).map_err(|_| invalid("ZIP name is too long"))
}

struct Original {
    central: Vec<u8>,
    local: Vec<u8>,
    data_start: u64,
    data_len: u64,
    encrypted: bool,
    size: u64,
    compressed_size: u64,
}

fn read_at<R: ReaderAt>(source: &R, offset: u64, length: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; length];
    source.read_exact_at(&mut bytes, offset)?;
    Ok(bytes)
}

fn copy_at<R: ReaderAt, W: Write>(
    source: &R,
    mut offset: u64,
    mut length: u64,
    out: &mut W,
) -> io::Result<()> {
    let mut buffer = [0; 64 * 1024];
    while length > 0 {
        let count = length.min(buffer.len() as u64) as usize;
        source.read_exact_at(&mut buffer[..count], offset)?;
        out.write_all(&buffer[..count])?;
        offset += count as u64;
        length -= count as u64;
    }
    Ok(())
}

fn split_zip64(extra: &[u8]) -> io::Result<(Option<&[u8]>, Vec<u8>)> {
    let mut cursor = extra;
    let mut zip64 = None;
    let mut other = Vec::new();
    while !cursor.is_empty() {
        if cursor.len() < 4 {
            return Err(invalid("Malformed ZIP extra field"));
        }
        let id = u16_at(cursor, 0);
        let len = u16_at(cursor, 2) as usize;
        if cursor.len() < 4 + len {
            return Err(invalid("Malformed ZIP extra field"));
        }
        if id == 1 {
            if zip64.replace(&cursor[4..4 + len]).is_some() {
                return Err(invalid("Duplicate ZIP64 extra field"));
            }
        } else {
            other.extend_from_slice(&cursor[..4 + len]);
        }
        cursor = &cursor[4 + len..];
    }
    Ok((zip64, other))
}

fn zip64_values(extra: &[u8], sizes: (bool, bool), offset: bool) -> io::Result<(Option<u64>, Option<u64>, Option<u64>)> {
    let (zip64, _) = split_zip64(extra)?;
    let mut bytes = zip64.unwrap_or_default();
    let mut take = |required: bool| -> io::Result<Option<u64>> {
        if !required { return Ok(None); }
        if bytes.len() < 8 { return Err(invalid("Missing ZIP64 field")); }
        let value = u64_at(bytes, 0);
        bytes = &bytes[8..];
        Ok(Some(value))
    };
    Ok((take(sizes.0)?, take(sizes.1)?, take(offset)?))
}

fn add_zip64(extra: &mut Vec<u8>, values: &[u64]) -> io::Result<()> {
    if values.is_empty() { return Ok(()); }
    let len = values.len() * 8;
    if extra.len() + 4 + len > u16::MAX as usize {
        return Err(invalid("ZIP extra fields are too long"));
    }
    extra.extend_from_slice(&1u16.to_le_bytes());
    extra.extend_from_slice(&(len as u16).to_le_bytes());
    for value in values { extra.extend_from_slice(&value.to_le_bytes()); }
    Ok(())
}

impl<R: ReaderAt> Archive<R> {
    /// Writes a replacement to an empty, independent seekable destination.
    /// The caller must discard it on error and commit it only after success.
    ///
    /// Split archives, preambles, trailing data and non-contiguous
    /// records are rejected. Renaming encrypted entries or entries with extra
    /// fields is rejected because their metadata may depend on the name.
    /// Replacing file contents also rejects extra fields and unsupported flags.
    /// Added and replaced files are deflated at the plan's level, or stored
    /// when that doesn't make them smaller.
    pub fn rewrite<W, F>(&self, plan: &EditPlan, out: &mut W, mut write_file: F) -> io::Result<()>
    where
        W: Write + Seek,
        F: FnMut(u64, &mut dyn Write) -> io::Result<()>,
    {
        if !plan.belongs_to(&self.identity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ZIP edit plan belongs to another archive",
            ));
        }
        if out.seek(SeekFrom::End(0))? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ZIP replacement destination must be empty",
            ));
        }
        let deflate = deflate_level(plan.options())?;
        let now = now();
        let source = self.archive.get_ref();
        let directory = self.archive.directory_offset();
        let eocd = self.archive.eocd_offset();
        let end = read_at(source, eocd, 22)?;
        let count = self.archive.entries_hint();
        if u32_at(&end, 0) != END || u16_at(&end, 4) != 0 || u16_at(&end, 6) != 0
            || self.archive.end_offset() != self.source_len {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Split or nonstandard ZIP layouts cannot be rewritten",
            ));
        }
        let locator = if eocd >= 20 { read_at(source, eocd - 20, 20)? } else { Vec::new() };
        let central_end = if locator.len() == 20 && u32_at(&locator, 0) == ZIP64_LOCATOR {
            let position = u64_at(&locator, 8);
            if u32_at(&locator, 4) != 0 || u32_at(&locator, 16) != 1
                || position.checked_add(56) != Some(eocd - 20) {
                return Err(invalid("Unsupported ZIP64 locator"));
            }
            let record = read_at(source, position, 56)?;
            if u32_at(&record, 0) != ZIP64_END || u64_at(&record, 4) != 44
                || u32_at(&record, 16) != 0 || u32_at(&record, 20) != 0
                || u64_at(&record, 24) != count || u64_at(&record, 32) != count
                || u64_at(&record, 48) != directory
                || directory.checked_add(u64_at(&record, 40)) != Some(position) {
                return Err(invalid("Invalid or unsupported ZIP64 end record"));
            }
            let classic = |value: u64, sentinel: u64, actual: u64| value == sentinel || value == actual;
            if !classic(u16_at(&end, 8) as u64, u16::MAX as u64, count)
                || !classic(u16_at(&end, 10) as u64, u16::MAX as u64, count)
                || !classic(u32_at(&end, 12) as u64, u32::MAX as u64, u64_at(&record, 40))
                || !classic(u32_at(&end, 16) as u64, u32::MAX as u64, directory) {
                return Err(invalid("ZIP64 and ZIP end records disagree"));
            }
            position
        } else {
            if u16_at(&end, 8) as u64 != count || u16_at(&end, 10) as u64 != count
                || u32_at(&end, 16) as u64 != directory
                || u32_at(&end, 12) as u64 != eocd.saturating_sub(directory) {
                return Err(invalid("Invalid ZIP end record"));
            }
            eocd
        };
        let comment = read_at(source, eocd + 22, u16_at(&end, 20) as usize)?;
        let mut originals = BTreeMap::new();
        let mut central_ranges = Vec::new();
        let mut local_ranges = Vec::new();
        for entry in self
            .entries
            .values()
            .filter(|entry| entry.wayfinder.is_some())
        {
            let fixed = read_at(source, entry.central_offset, 46)?;
            if u32_at(&fixed, 0) != CENTRAL
                || u16_at(&fixed, 34) != 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Unsupported ZIP entry layout",
                ));
            }
            let name_len = u16_at(&fixed, 28) as usize;
            let extra_len = u16_at(&fixed, 30) as usize;
            let comment_len = u16_at(&fixed, 32) as usize;
            let central_len = 46 + name_len + extra_len + comment_len;
            let central = read_at(source, entry.central_offset, central_len)?;
            let original_name = if entry.directory {
                format!("{}/", entry.path)
            } else {
                entry.path.clone()
            };
            if central[46..46 + name_len] != *original_name.as_bytes() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "ZIP entry has a nonstandard directory name",
                ));
            }
            let size64 = u32_at(&fixed, 24) == u32::MAX;
            let compressed64 = u32_at(&fixed, 20) == u32::MAX;
            let offset64 = u32_at(&fixed, 42) == u32::MAX;
            let (size, compressed, offset) = zip64_values(
                &central[46 + name_len..46 + name_len + extra_len],
                (size64, compressed64), offset64,
            )?;
            if size.unwrap_or(u32_at(&fixed, 24) as u64) != entry.size
                || compressed.unwrap_or(u32_at(&fixed, 20) as u64) != entry.compressed_size
                || offset.unwrap_or(u32_at(&fixed, 42) as u64) != entry.local_offset {
                return Err(invalid("ZIP64 entry metadata disagrees"));
            }
            let local_fixed = read_at(source, entry.local_offset, 30)?;
            if u32_at(&local_fixed, 0) != LOCAL
                || u16_at(&local_fixed, 6) != u16_at(&fixed, 8)
                || u16_at(&local_fixed, 8) != u16_at(&fixed, 10)
            {
                return Err(invalid("ZIP local and central headers disagree"));
            }
            let local_name_len = u16_at(&local_fixed, 26) as usize;
            let local_extra_len = u16_at(&local_fixed, 28) as usize;
            let local = read_at(
                source,
                entry.local_offset,
                30 + local_name_len + local_extra_len,
            )?;
            if local[30..30 + local_name_len] != central[46..46 + name_len] {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "ZIP entry names cannot be safely rewritten",
                ));
            }
            let local_extra = &local[30 + local_name_len..];
            split_zip64(local_extra)?;
            let data_start = entry
                .local_offset
                .checked_add(local.len() as u64)
                .ok_or_else(|| invalid("ZIP offset overflow"))?;
            let data_len = entry.compressed_size;
            let mut end_offset = data_start
                .checked_add(data_len)
                .ok_or_else(|| invalid("ZIP offset overflow"))?;
            if end_offset > directory {
                return Err(invalid("ZIP entry overlaps the central directory"));
            }
            if u16_at(&fixed, 8) & HAS_DESCRIPTOR != 0 {
                let zip64_sizes = size64 || compressed64;
                let available = (directory - end_offset).min(if zip64_sizes { 24 } else { 16 }) as usize;
                let descriptor = read_at(source, end_offset, available)?;
                let matches = |at: usize| {
                    let length = if zip64_sizes { 20 } else { 12 };
                    descriptor.len() >= at + length
                        && u32_at(&descriptor, at) == u32_at(&fixed, 16)
                        && if zip64_sizes {
                            u64_at(&descriptor, at + 4) == entry.compressed_size
                                && u64_at(&descriptor, at + 12) == entry.size
                        } else {
                            u32_at(&descriptor, at + 4) as u64 == entry.compressed_size
                                && u32_at(&descriptor, at + 8) as u64 == entry.size
                        }
                };
                let len =
                    if descriptor.len() >= 4 && u32_at(&descriptor, 0) == DESCRIPTOR && matches(4) {
                        if zip64_sizes { 24 } else { 16 }
                    } else if matches(0) {
                        if zip64_sizes { 20 } else { 12 }
                    } else {
                        return Err(invalid("Invalid ZIP data descriptor"));
                    };
                end_offset += len;
            } else {
                let (size, compressed, _) = zip64_values(
                    local_extra,
                    (u32_at(&local, 22) == u32::MAX, u32_at(&local, 18) == u32::MAX),
                    false,
                )?;
                if u32_at(&local, 14) != u32_at(&fixed, 16)
                    || compressed.unwrap_or(u32_at(&local, 18) as u64) != entry.compressed_size
                    || size.unwrap_or(u32_at(&local, 22) as u64) != entry.size {
                    return Err(invalid("ZIP local and central sizes disagree"));
                }
            }
            central_ranges.push((
                entry.central_offset,
                entry.central_offset + central_len as u64,
            ));
            local_ranges.push((entry.local_offset, end_offset));
            originals.insert(
                entry.path.clone(),
                Original {
                    central,
                    local,
                    data_start,
                    data_len: end_offset - data_start,
                    encrypted: entry.encrypted,
                    size: entry.size,
                    compressed_size: entry.compressed_size,
                },
            );
        }
        central_ranges.sort_unstable();
        let mut position = directory;
        for (start, end) in central_ranges {
            if start != position || end > central_end {
                return Err(invalid("ZIP central directory has gaps or overlaps"));
            }
            position = end;
        }
        if position != central_end {
            return Err(invalid(
                "ZIP central directory has unsupported trailing records",
            ));
        }
        local_ranges.sort_unstable();
        let prefix = local_ranges.first().map_or(directory, |range| range.0);
        if prefix != 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "ZIP archives with a preamble cannot be rewritten",
            ));
        }
        position = prefix;
        for (start, end) in local_ranges {
            if start != position || end > directory {
                return Err(invalid("ZIP local records have gaps or overlaps"));
            }
            position = end;
        }
        if position != directory {
            return Err(invalid(
                "ZIP has unsupported data before the central directory",
            ));
        }

        struct Written {
            name: String,
            origin: Origin,
            offset: u64,
            crc: u32,
            size: u64,
            compressed_size: u64,
            zip64_sizes: bool,
            /// Compression method of a new or replaced entry.
            method: u16,
            /// New entries: MS-DOS time and date, modification time, what
            /// they keep of their source.
            time: (u16, u16),
            mtime: i64,
            meta: EntryMeta,
            /// `set_meta` on an existing entry: its new MS-DOS time and
            /// time, and its new "version made by" and external attributes.
            new_time: Option<((u16, u16), i64)>,
            new_attributes: Option<(u16, u32)>,
        }
        let mut written = Vec::new();
        copy_at(source, 0, prefix, out)?;
        for entry in plan.entries() {
            if entry.origin == Origin::ImplicitDirectory {
                continue;
            }
            let name = if entry.directory {
                format!("{}/", entry.path)
            } else {
                entry.path.clone()
            };
            let len = name_len(&name)?;
            let offset = out.stream_position()?;
            let mtime = entry.meta.mtime.unwrap_or(now);
            let time = dos_time(mtime);
            let mut method = STORED;
            let mut new_time = None;
            let mut new_attributes = None;
            let (crc, size, compressed_size, zip64_sizes) = match &entry.origin {
                Origin::Existing(original_name)
                | Origin::Replacement {
                    original: original_name,
                    ..
                } => {
                    let original = originals
                        .get(original_name)
                        .ok_or_else(|| invalid("ZIP edit refers to a missing source"))?;
                    let old_len = u16_at(&original.local, 26) as usize;
                    let old_name = &original.local[30..30 + old_len];
                    let renamed = old_name != name.as_bytes();
                    let replacing = matches!(entry.origin, Origin::Replacement { .. });
                    let (_, local_other) = split_zip64(&original.local[30 + old_len..])?;
                    let central_name_len = u16_at(&original.central, 28) as usize;
                    let central_extra_len = u16_at(&original.central, 30) as usize;
                    let (_, central_other) = split_zip64(&original.central[46 + central_name_len..46 + central_name_len + central_extra_len])?;
                    // `set_meta`: the entry's own values, changed.
                    if let Some(change) = entry.changed {
                        let own = self.entries.get(original_name).ok_or_else(|| invalid("ZIP edit refers to a missing source"))?;
                        let (mtime, mode, hidden) = change.apply(own.mtime, own.mode, own.hidden.unwrap_or(false), entry.directory);
                        if let (Some(_), Some(mtime)) = (change.mtime, mtime) {
                            // Old-style encryption checks its header against the time.
                            if original.encrypted {
                                return Err(io::Error::new(
                                    io::ErrorKind::Unsupported,
                                    "Cannot change the time of an encrypted ZIP entry",
                                ));
                            }
                            new_time = Some((dos_time(mtime), mtime));
                        }
                        if change.mode.is_some() || change.hidden.is_some() {
                            new_attributes = Some(changed_attributes(
                                u16_at(&original.central, 4),
                                u32_at(&original.central, 38),
                                entry.directory,
                                mode.filter(|_| change.mode.is_some()),
                                change.hidden.map(|_| hidden),
                            ));
                        }
                    }
                    let local_other = match new_time {
                        Some((_, mtime)) => with_timestamp(&local_other, mtime)?,
                        None => local_other,
                    };
                    if renamed
                        && (original.encrypted
                            || !only_timestamps(&local_other)
                            || !only_timestamps(&central_other))
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Cannot safely rename this ZIP entry's metadata",
                        ));
                    }
                    if replacing
                        && (original.encrypted
                            || !only_timestamps(&local_other)
                            || !only_timestamps(&central_other)
                            || u16_at(&original.local, 6)
                                & !(UTF8 | HAS_DESCRIPTOR | COMPRESSION_OPTIONS)
                                != 0)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Cannot safely replace this ZIP entry's metadata",
                        ));
                    }
                    if renamed
                        && !name.is_ascii()
                        && std::str::from_utf8(&original.central[46 + central_name_len + central_extra_len..]).is_err()
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Cannot change ZIP filename encoding without changing its comment",
                        ));
                    }
                    let mut header = original.local[..30].to_vec();
                    put16(&mut header, 26, len);
                    if renamed && !name.is_ascii() {
                        let flags = u16_at(&header, 6) | UTF8;
                        put16(&mut header, 6, flags);
                    }
                    if replacing {
                        let flags = u16_at(&header, 6) & !(HAS_DESCRIPTOR | COMPRESSION_OPTIONS);
                        put16(&mut header, 6, flags);
                        put16(&mut header, 4, u16_at(&original.local, 4).max(45));
                        put16(&mut header, 8, 0);
                        put32(&mut header, 14, 0);
                        put32(&mut header, 18, u32::MAX);
                        put32(&mut header, 22, u32::MAX);
                        put16(&mut header, 28, 20 + local_other.len() as u16);
                    }
                    // The extra fields as they were, with a new time if it changes.
                    let kept_extra = match new_time {
                        Some((_, mtime)) => with_timestamp(&original.local[30 + old_len..], mtime)?,
                        None => original.local[30 + old_len..].to_vec(),
                    };
                    if let Some((dos, _)) = new_time {
                        put16(&mut header, 10, dos.0);
                        put16(&mut header, 12, dos.1);
                        if !replacing {
                            put16(&mut header, 28, u16::try_from(kept_extra.len()).map_err(|_| invalid("ZIP extra fields are too long"))?);
                        }
                    }
                    out.write_all(&header)?;
                    out.write_all(name.as_bytes())?;
                    if let Origin::Replacement { source, .. } = entry.origin {
                        let extra_offset = out.stream_position()?;
                        let mut extra = Vec::new();
                        add_zip64(&mut extra, &[0, 0])?;
                        // Its time stays (the only other field allowed).
                        extra.extend_from_slice(&local_other);
                        out.write_all(&extra)?;
                        let payload = write_entry_payload(out, offset, extra_offset + 4, source, &mut write_file, deflate)?;
                        method = payload.method;
                        (payload.crc, payload.size, payload.compressed, true)
                    } else {
                        out.write_all(&kept_extra)?;
                        copy_at(source, original.data_start, original.data_len, out)?;
                        (u32_at(&original.central, 16), original.size, original.compressed_size,
                            u32_at(&original.central, 20) == u32::MAX || u32_at(&original.central, 24) == u32::MAX)
                    }
                }
                Origin::File(_) | Origin::Directory => {
                    let mut header = [0u8; 30];
                    let zip64_sizes = matches!(entry.origin, Origin::File(_));
                    put32(&mut header, 0, LOCAL);
                    put16(&mut header, 4, if zip64_sizes { 45 } else { 20 });
                    put16(&mut header, 6, UTF8);
                    put16(&mut header, 10, time.0);
                    put16(&mut header, 12, time.1);
                    put16(&mut header, 26, len);
                    // ZIP64 sizes first: filled in after the data.
                    let mut extra = Vec::new();
                    if zip64_sizes {
                        put32(&mut header, 18, u32::MAX);
                        put32(&mut header, 22, u32::MAX);
                        add_zip64(&mut extra, &[0, 0])?;
                    }
                    add_timestamp(&mut extra, mtime)?;
                    put16(&mut header, 28, extra.len() as u16);
                    out.write_all(&header)?;
                    out.write_all(name.as_bytes())?;
                    let sizes_offset = out.stream_position()? + 4;
                    out.write_all(&extra)?;
                    match entry.origin {
                        Origin::File(id) => {
                            let payload = write_entry_payload(out, offset, sizes_offset, id, &mut write_file, deflate)?;
                            method = payload.method;
                            (payload.crc, payload.size, payload.compressed, true)
                        }
                        // A folder: no data, CRC and sizes stay zero.
                        _ => (0, 0, 0, false),
                    }
                }
                Origin::ImplicitDirectory => unreachable!(),
            };
            written.push(Written {
                name,
                origin: entry.origin.clone(),
                offset,
                crc,
                size,
                compressed_size,
                zip64_sizes,
                method,
                time,
                mtime,
                meta: entry.meta.clone(),
                new_time,
                new_attributes,
            });
        }
        let central_start = out.stream_position()?;
        let mut has_zip64 = false;
        for entry in &written {
            let name_len = name_len(&entry.name)?;
            match &entry.origin {
                Origin::Existing(original_name)
                | Origin::Replacement {
                    original: original_name,
                    ..
                } => {
                    let original = originals.get(original_name).expect("validated origin");
                    let old_len = u16_at(&original.central, 28) as usize;
                    let old_extra_len = u16_at(&original.central, 30) as usize;
                    let renamed = &original.central[46..46 + old_len] != entry.name.as_bytes();
                    let mut header = original.central[..46].to_vec();
                    let (_, mut extra) = split_zip64(&original.central[46 + old_len..46 + old_len + old_extra_len])?;
                    if let Some(((time, date), mtime)) = entry.new_time {
                        extra = with_timestamp(&extra, mtime)?;
                        put16(&mut header, 12, time);
                        put16(&mut header, 14, date);
                    }
                    if let Some((made_by, external)) = entry.new_attributes {
                        put16(&mut header, 4, made_by);
                        put32(&mut header, 38, external);
                    }
                    let large_offset = entry.offset >= u32::MAX as u64;
                    let mut values = Vec::new();
                    if entry.zip64_sizes {
                        values.push(entry.size);
                        values.push(entry.compressed_size);
                    }
                    if large_offset { values.push(entry.offset); }
                    add_zip64(&mut extra, &values)?;
                    has_zip64 |= !values.is_empty();
                    put16(&mut header, 28, name_len);
                    put16(&mut header, 30, extra.len() as u16);
                    put32(&mut header, 42, if large_offset { u32::MAX } else { entry.offset as u32 });
                    if !values.is_empty() {
                        put16(&mut header, 6, u16_at(&original.central, 6).max(45));
                    }
                    if entry.zip64_sizes {
                        put32(&mut header, 20, u32::MAX);
                        put32(&mut header, 24, u32::MAX);
                    }
                    if renamed && !entry.name.is_ascii() {
                        let flags = u16_at(&header, 8) | UTF8;
                        put16(&mut header, 8, flags);
                    }
                    if matches!(entry.origin, Origin::Replacement { .. }) {
                        let flags = u16_at(&header, 8) & !(HAS_DESCRIPTOR | COMPRESSION_OPTIONS);
                        put16(&mut header, 8, flags);
                        put16(&mut header, 10, entry.method);
                        put32(&mut header, 16, entry.crc);
                        put32(&mut header, 20, u32::MAX);
                        put32(&mut header, 24, u32::MAX);
                    }
                    out.write_all(&header)?;
                    out.write_all(entry.name.as_bytes())?;
                    out.write_all(&extra)?;
                    out.write_all(&original.central[46 + old_len + old_extra_len..])?;
                }
                Origin::File(_) | Origin::Directory => {
                    let mut header = [0u8; 46];
                    let large_offset = entry.offset >= u32::MAX as u64;
                    let mut extra = Vec::new();
                    let mut values = Vec::new();
                    if entry.zip64_sizes {
                        values.push(entry.size);
                        values.push(entry.compressed_size);
                    }
                    if large_offset { values.push(entry.offset); }
                    add_zip64(&mut extra, &values)?;
                    has_zip64 |= !values.is_empty();
                    add_timestamp(&mut extra, entry.mtime)?;
                    let directory = matches!(entry.origin, Origin::Directory);
                    let (made_by, external) = attributes(&entry.meta, directory);
                    put32(&mut header, 0, CENTRAL);
                    put16(&mut header, 4, made_by);
                    put16(&mut header, 6, if values.is_empty() { 20 } else { 45 });
                    put16(&mut header, 8, UTF8);
                    put16(&mut header, 10, entry.method);
                    put16(&mut header, 12, entry.time.0);
                    put16(&mut header, 14, entry.time.1);
                    put32(&mut header, 16, entry.crc);
                    put32(&mut header, 20, if entry.zip64_sizes { u32::MAX } else { entry.compressed_size as u32 });
                    put32(&mut header, 24, if entry.zip64_sizes { u32::MAX } else { entry.size as u32 });
                    put16(&mut header, 28, name_len);
                    put16(&mut header, 30, extra.len() as u16);
                    put32(&mut header, 38, external);
                    put32(&mut header, 42, if large_offset { u32::MAX } else { entry.offset as u32 });
                    out.write_all(&header)?;
                    out.write_all(entry.name.as_bytes())?;
                    out.write_all(&extra)?;
                }
                Origin::ImplicitDirectory => unreachable!(),
            }
        }
        let central_end = out.stream_position()?;
        let count = written.len() as u64;
        let size = central_end - central_start;
        if has_zip64 || count >= u16::MAX as u64 || size >= u32::MAX as u64 || central_start >= u32::MAX as u64 {
            let mut record = [0u8; 56];
            put32(&mut record, 0, ZIP64_END);
            record[4..12].copy_from_slice(&44u64.to_le_bytes());
            put16(&mut record, 12, 45);
            put16(&mut record, 14, 45);
            record[24..32].copy_from_slice(&count.to_le_bytes());
            record[32..40].copy_from_slice(&count.to_le_bytes());
            record[40..48].copy_from_slice(&size.to_le_bytes());
            record[48..56].copy_from_slice(&central_start.to_le_bytes());
            out.write_all(&record)?;
            let mut locator = [0u8; 20];
            put32(&mut locator, 0, ZIP64_LOCATOR);
            locator[8..16].copy_from_slice(&central_end.to_le_bytes());
            put32(&mut locator, 16, 1);
            out.write_all(&locator)?;
        }
        let mut end = end;
        put16(&mut end, 8, count.min(u16::MAX as u64) as u16);
        put16(&mut end, 10, count.min(u16::MAX as u64) as u16);
        put32(&mut end, 12, size.min(u32::MAX as u64) as u32);
        put32(&mut end, 16, central_start.min(u32::MAX as u64) as u32);
        out.write_all(&end)?;
        out.write_all(&comment)?;
        Ok(())
    }
}

fn write_payload<W, F>(
    out: &mut W,
    offset: u64,
    zip64_size_offset: Option<u64>,
    id: Option<u64>,
    write_file: &mut F,
) -> io::Result<(u32, u64)>
where
    W: Write + Seek,
    F: FnMut(u64, &mut dyn Write) -> io::Result<()>,
{
    let mut sink = CountingWriter {
        out,
        crc: rawzip::Crc32::new(),
        size: 0,
    };
    if let Some(id) = id {
        write_file(id, &mut sink)?;
    }
    let crc = sink.crc.checksum();
    let size = sink.size;
    let end = sink.out.stream_position()?;
    sink.out.seek(SeekFrom::Start(offset + 14))?;
    sink.out.write_all(&crc.to_le_bytes())?;
    if let Some(position) = zip64_size_offset {
        sink.out.seek(SeekFrom::Start(position))?;
        sink.out.write_all(&size.to_le_bytes())?;
        sink.out.write_all(&size.to_le_bytes())?;
    } else {
        let size = u32::try_from(size).map_err(|_| invalid("ZIP entry size exceeds its header"))?;
        sink.out.write_all(&size.to_le_bytes())?;
        sink.out.write_all(&size.to_le_bytes())?;
    }
    sink.out.seek(SeekFrom::Start(end))?;
    Ok((crc, size))
}

struct CountingWriter<'a, W> {
    out: &'a mut W,
    crc: rawzip::Crc32,
    size: u64,
}

impl<W: Write> Write for CountingWriter<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.size.checked_add(data.len() as u64).ok_or_else(|| invalid("ZIP entry size overflow"))?;
        let count = self.out.write(data)?;
        self.crc.update(&data[..count]);
        self.size += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Whether these extra fields (other than ZIP64) are only `UT` times,
/// which stay valid whatever an entry's name and data.
/// Extra fields with the `UT` timestamp replaced by one holding `mtime`
/// (or left out when the time doesn't fit it); the other fields as they were.
fn with_timestamp(mut extra: &[u8], mtime: i64) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(extra.len() + 9);
    while extra.len() >= 4 {
        let len = u16_at(extra, 2) as usize;
        if extra.len() < 4 + len {
            return Err(invalid("Malformed ZIP extra field"));
        }
        if u16_at(extra, 0) != TIMESTAMP {
            out.extend_from_slice(&extra[..4 + len]);
        }
        extra = &extra[4 + len..];
    }
    if !extra.is_empty() {
        return Err(invalid("Malformed ZIP extra field"));
    }
    add_timestamp(&mut out, mtime)?;
    Ok(out)
}

/// "Version made by" and external attributes of an existing entry with new
/// permissions (stored as Unix ones, keeping its file type) and hidden.
fn changed_attributes(made_by: u16, external: u32, directory: bool, mode: Option<u32>, hidden: Option<bool>) -> (u16, u32) {
    let (mut made_by, mut external) = (made_by, external);
    if let Some(mode) = mode {
        let unix = matches!(made_by >> 8, 3 | 19);
        let kind = match (external >> 16) & 0o170000 {
            kind if unix && kind != 0 => kind,
            _ if directory => 0o040000,
            _ => 0o100000,
        };
        external = (external & 0xFFFF) | ((kind | (mode & 0o7777)) << 16);
        if !unix {
            made_by = (3 << 8) | (made_by & 0xFF);
        }
    }
    if let Some(hidden) = hidden {
        external = if hidden { external | 0x2 } else { external & !0x2 };
    }
    (made_by, external)
}

fn only_timestamps(mut extra: &[u8]) -> bool {
    while extra.len() >= 4 {
        let len = u16_at(extra, 2) as usize;
        if u16_at(extra, 0) != TIMESTAMP || extra.len() < 4 + len {
            return false;
        }
        extra = &extra[4 + len..];
    }
    extra.is_empty()
}

/// The Deflate level for a plan's options; None: store. Without a level,
/// files are compressed as at Normal.
fn deflate_level(options: &ContainerOptions) -> io::Result<Option<u32>> {
    match options.level.as_deref() {
        None | Some(level::NORMAL) => Ok(Some(6)),
        Some(level::STORE) => Ok(None),
        Some(level::FAST) => Ok(Some(1)),
        Some(level::BEST) => Ok(Some(9)),
        Some(other) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Unknown compression level \"{other}\""),
        )),
    }
}

/// Unix seconds now, for new entries without a time.
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| i64::try_from(time.as_secs()).unwrap_or(i64::MAX))
}

/// MS-DOS time and date (local time, 2 s steps), clamped to the years the
/// format has (1980 to 2107).
fn dos_time(mtime: i64) -> (u16, u16) {
    let Ok(at) = jiff::Timestamp::from_second(mtime) else {
        return (0, (1 << 5) | 1);
    };
    let local = jiff::tz::TimeZone::system().to_datetime(at);
    if local.year() < 1980 {
        return (0, (1 << 5) | 1);
    }
    if local.year() > 2107 {
        return ((23 << 11) | (59 << 5) | 29, (127 << 9) | (12 << 5) | 31);
    }
    // (None is negative.)
    let time = ((local.hour() as u16) << 11) | ((local.minute() as u16) << 5) | (local.second() as u16 / 2);
    let date = ((local.year() as u16 - 1980) << 9) | ((local.month() as u16) << 5) | local.day() as u16;
    (time, date)
}

/// Adds the `UT` extra field with the modification time, when it fits its
/// 32 bits (1901 to 2038); the DOS time stands alone otherwise.
fn add_timestamp(extra: &mut Vec<u8>, mtime: i64) -> io::Result<()> {
    let Ok(seconds) = i32::try_from(mtime) else { return Ok(()) };
    if extra.len() + 9 > u16::MAX as usize {
        return Err(invalid("ZIP extra fields are too long"));
    }
    extra.extend_from_slice(&TIMESTAMP.to_le_bytes());
    extra.extend_from_slice(&5u16.to_le_bytes());
    extra.push(1); // the modification time is present
    extra.extend_from_slice(&seconds.to_le_bytes());
    Ok(())
}

/// "Version made by" and external attributes of a new entry: Unix with
/// its permissions when known (so they are restored), else MS-DOS. The
/// MS-DOS attributes (folder, hidden) are set either way.
fn attributes(meta: &EntryMeta, directory: bool) -> (u16, u32) {
    let dos: u32 = (if directory { 0x10 } else { 0 }) | (if meta.hidden { 0x02 } else { 0 });
    match meta.mode {
        Some(mode) => {
            let kind = if directory { 0o040000 } else { 0o100000 };
            ((3 << 8) | 20, ((kind | (mode & 0o7777)) << 16) | dos)
        }
        None => (20, dos),
    }
}

/// Bytes of one entry while it is compressed: in memory, then in a
/// temporary file once they are many.
enum Spool {
    Memory(Vec<u8>),
    File(std::fs::File, u64),
}

impl Spool {
    fn len(&self) -> u64 {
        match self {
            Spool::Memory(bytes) => bytes.len() as u64,
            Spool::File(_, len) => *len,
        }
    }

    fn copy_to<W: Write>(self, out: &mut W) -> io::Result<()> {
        match self {
            Spool::Memory(bytes) => out.write_all(&bytes),
            Spool::File(mut file, len) => {
                file.seek(SeekFrom::Start(0))?;
                let copied = io::copy(&mut io::Read::take(&mut file, len), out)?;
                if copied != len {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Compressed ZIP entry was truncated"));
                }
                Ok(())
            }
        }
    }
}

impl Write for Spool {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if let Spool::Memory(bytes) = self {
            if bytes.len() + data.len() > SPOOL_MEMORY {
                let mut file = tempfile::tempfile()?;
                file.write_all(bytes)?;
                *self = Spool::File(file, bytes.len() as u64);
            }
        }
        match self {
            Spool::Memory(bytes) => {
                bytes.extend_from_slice(data);
                Ok(data.len())
            }
            Spool::File(file, len) => {
                let count = file.write(data)?;
                *len += count as u64;
                Ok(count)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Spool::Memory(_) => Ok(()),
            Spool::File(file, _) => file.flush(),
        }
    }
}

/// What [`write_entry_payload`] wrote.
struct Payload {
    crc: u32,
    size: u64,
    compressed: u64,
    method: u16,
}

/// Writes input `id` as the data of the entry whose local header starts
/// at `offset`: deflated at `deflate`, or stored when that isn't smaller
/// (the input is then read again) or when `deflate` is None. Fills in the
/// header's method, CRC and its ZIP64 sizes at `zip64_size_offset`.
fn write_entry_payload<W, F>(
    out: &mut W,
    offset: u64,
    zip64_size_offset: u64,
    id: u64,
    write_file: &mut F,
    deflate: Option<u32>,
) -> io::Result<Payload>
where
    W: Write + Seek,
    F: FnMut(u64, &mut dyn Write) -> io::Result<()>,
{
    if let Some(level) = deflate {
        let mut spool = Spool::Memory(Vec::new());
        let mut encoder = flate2::write::DeflateEncoder::new(&mut spool, flate2::Compression::new(level));
        let mut sink = CountingWriter {
            out: &mut encoder,
            crc: rawzip::Crc32::new(),
            size: 0,
        };
        write_file(id, &mut sink)?;
        let (crc, size) = (sink.crc.checksum(), sink.size);
        encoder.finish()?;
        if spool.len() < size {
            let compressed = spool.len();
            spool.copy_to(out)?;
            let end = out.stream_position()?;
            out.seek(SeekFrom::Start(offset + 8))?;
            out.write_all(&DEFLATED.to_le_bytes())?;
            out.seek(SeekFrom::Start(offset + 14))?;
            out.write_all(&crc.to_le_bytes())?;
            out.seek(SeekFrom::Start(zip64_size_offset))?;
            out.write_all(&size.to_le_bytes())?;
            out.write_all(&compressed.to_le_bytes())?;
            out.seek(SeekFrom::Start(end))?;
            return Ok(Payload { crc, size, compressed, method: DEFLATED });
        }
    }
    let (crc, size) = write_payload(out, offset, Some(zip64_size_offset), Some(id), write_file)?;
    let end = out.stream_position()?;
    out.seek(SeekFrom::Start(offset + 8))?;
    out.write_all(&STORED.to_le_bytes())?;
    out.seek(SeekFrom::Start(end))?;
    Ok(Payload { crc, size, compressed: size, method: STORED })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dos_times_are_local_and_kept_within_their_years() {
        let local = |text: &str| text.parse::<jiff::civil::DateTime>().unwrap().to_zoned_datetime(jiff::tz::TimeZone::system()).unwrap().timestamp().as_second();
        assert_eq!(dos_time(local("2026-12-10T22:29:05")), ((22 << 11) | (29 << 5) | 2, (46 << 9) | (12 << 5) | 10));
        let (first, last) = ((0, (1 << 5) | 1), ((23 << 11) | (59 << 5) | 29, (127 << 9) | (12 << 5) | 31));
        assert_eq!((dos_time(local("1979-06-01T12:00:00")), dos_time(local("2108-06-01T12:00:00"))), (first, last));
        assert_eq!(dos_time(i64::MAX), first);
    }

    #[test]
    fn rejects_malformed_zip64_extra_fields() {
        assert!(zip64_values(&[], (true, false), false).is_err());
        assert!(zip64_values(&[1, 0, 8, 0, 0], (true, false), false).is_err());
        assert!(zip64_values(&[1, 0, 0, 0, 1, 0, 0, 0], (false, false), false).is_err());
        let mut extra = Vec::new();
        add_zip64(&mut extra, &[12, 34, 56]).unwrap();
        assert_eq!(zip64_values(&extra, (true, true), true).unwrap(), (Some(12), Some(34), Some(56)));
    }
}
