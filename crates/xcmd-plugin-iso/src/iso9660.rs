//! ISO 9660 directories, with Rock Ridge (SUSP) and Joliet names.

use std::collections::HashSet;
use std::io;

use xcmd_container::Source;

use crate::{entry_name, invalid, read_at, u16_le, u32_le, unix_time, Data, Extent, Node};
use crate::{MAX_DEPTH, MAX_DIRECTORY, MAX_ENTRIES, SECTOR};

/// The volume descriptors found from sector 16 on.
pub(crate) struct Descriptors {
    pub primary: Option<Vec<u8>>,
    pub joliet: Option<Vec<u8>>,
    /// An NSR descriptor of a UDF volume recognition sequence.
    pub nsr: bool,
}

pub(crate) fn descriptors(source: &mut dyn Source) -> io::Result<Descriptors> {
    let mut found = Descriptors { primary: None, joliet: None, nsr: false };
    for sector in 16..16 + 256u64 {
        let Ok(block) = read_at(source, sector * SECTOR, SECTOR as usize) else { break };
        match &block[1..6] {
            b"CD001" => match block[0] {
                1 if found.primary.is_none() => found.primary = Some(block),
                // A supplementary descriptor with a UCS-2 escape sequence.
                2 if found.joliet.is_none() && matches!(&block[88..91], b"%/@" | b"%/C" | b"%/E") => {
                    found.joliet = Some(block)
                }
                _ => {}
            },
            b"NSR02" | b"NSR03" => found.nsr = true,
            b"BEA01" | b"BOOT2" | b"CDW02" => {}
            b"TEA01" => break,
            // The end of the descriptors (a blank sector).
            _ => break,
        }
    }
    Ok(found)
}

/// Which names and metadata a tree is read with.
#[derive(Clone, Copy)]
enum Names {
    Plain,
    Joliet,
    /// Rock Ridge, with the bytes to skip at the start of each system use
    /// area (SUSP's `SP` LEN_SKP).
    RockRidge(usize),
}

/// The tree of the best of the image's ISO 9660 descriptors.
pub(crate) fn read(source: &mut dyn Source, found: &Descriptors) -> io::Result<(Vec<Node>, &'static str)> {
    let primary = found.primary.as_ref().ok_or_else(|| invalid("No ISO 9660 primary volume descriptor"))?;
    let block = u64::from(u16_le(primary, 128)).max(1);
    let root = &primary[156..190];
    if let Some(skip) = rock_ridge(source, root, block)? {
        return Ok((walk(source, root, block, Names::RockRidge(skip))?, "Rock Ridge"));
    }
    if let Some(joliet) = &found.joliet {
        let block = u64::from(u16_le(joliet, 128)).max(1);
        return Ok((walk(source, &joliet[156..190], block, Names::Joliet)?, "Joliet"));
    }
    Ok((walk(source, root, block, Names::Plain)?, "ISO 9660"))
}

/// Rock Ridge's `SP` entry in the root's `.` record: its LEN_SKP.
fn rock_ridge(source: &mut dyn Source, root: &[u8], block: u64) -> io::Result<Option<usize>> {
    let start = u64::from(u32_le(root, 2)) * block;
    let first = read_at(source, start, SECTOR as usize)?;
    let length = first[0] as usize;
    if length < 34 || length > first.len() {
        return Ok(None);
    }
    let record = &first[..length];
    let use_area = &record[system_use(record)..];
    Ok((use_area.len() >= 7 && &use_area[..2] == b"SP" && use_area[4] == 0xbe && use_area[5] == 0xef)
        .then(|| use_area[6] as usize))
}

/// Where a directory record's system use area starts.
fn system_use(record: &[u8]) -> usize {
    let name = record[32] as usize;
    (33 + name + usize::from(name.is_multiple_of(2))).min(record.len())
}

/// A recording date of 7 bytes (directory records, Rock Ridge's short form).
fn short_time(b: &[u8]) -> Option<i64> {
    let offset = i64::from(b[6] as i8) * 15;
    unix_time(1900 + i64::from(b[0]), b[1].into(), b[2].into(), b[3].into(), b[4].into(), b[5].into(), offset)
}

/// A date of 17 bytes (`YYYYMMDDHHMMSScc` and the offset).
fn long_time(b: &[u8]) -> Option<i64> {
    let digits = std::str::from_utf8(&b[..16]).ok()?;
    let field = |at: usize, len: usize| digits.get(at..at + len)?.parse::<i64>().ok();
    let year = field(0, 4)?;
    if year == 0 {
        return None;
    }
    unix_time(year, field(4, 2)?, field(6, 2)?, field(8, 2)?, field(10, 2)?, field(12, 2)?, i64::from(b[16] as i8) * 15)
}

/// What Rock Ridge says of one item.
#[derive(Default)]
struct Susp {
    name: Vec<u8>,
    mode: Option<u32>,
    mtime: Option<i64>,
    link: bool,
    /// Relocated here by `CL` (deep directories): its real place.
    child: Option<u32>,
    /// The relocated copy (`RE`), listed in its real place instead.
    relocated: bool,
}

fn susp(source: &mut dyn Source, area: &[u8], block: u64) -> io::Result<Susp> {
    let mut found = Susp::default();
    let mut area = area.to_vec();
    // Continuation areas (`CE`), at most a few.
    for _ in 0..16 {
        let mut next = None;
        let mut at = 0;
        while at + 4 <= area.len() {
            let length = area[at + 2] as usize;
            if length < 4 || at + length > area.len() {
                break;
            }
            let entry = &area[at..at + length];
            match &entry[..2] {
                b"NM" if length >= 5 && entry[4] & 0x06 == 0 => found.name.extend_from_slice(&entry[5..]),
                b"PX" if length >= 8 => found.mode = Some(u32_le(entry, 4)),
                b"TF" if length >= 5 => {
                    let flags = entry[4];
                    let size = if flags & 0x80 != 0 { 17 } else { 7 };
                    // The modification time follows the creation time, if any.
                    if flags & 0x02 != 0 {
                        let at = 5 + if flags & 0x01 != 0 { size } else { 0 };
                        if let Some(stamp) = entry.get(at..at + size) {
                            found.mtime = if size == 17 { long_time(stamp) } else { short_time(stamp) };
                        }
                    }
                }
                b"SL" => found.link = true,
                b"CL" if length >= 8 => found.child = Some(u32_le(entry, 4)),
                b"RE" => found.relocated = true,
                b"CE" if length >= 28 => {
                    next = Some((u64::from(u32_le(entry, 4)) * block + u64::from(u32_le(entry, 12)), u32_le(entry, 20)));
                }
                b"ST" => break,
                _ => {}
            }
            at += length;
        }
        match next {
            Some((offset, length)) if length > 0 && length <= SECTOR as u32 * 4 => {
                area = read_at(source, offset, length as usize)?;
            }
            _ => break,
        }
    }
    Ok(found)
}

/// A name of a directory record, decoded: Joliet's UCS-2, and without the
/// version (`;1`) and the dot of a name with no extension (`NOEXT.`).
fn record_name(bytes: &[u8], names: Names) -> String {
    let mut name = match names {
        Names::Joliet => {
            let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|&c| u16::from_be_bytes(c)).collect();
            String::from_utf16_lossy(&units)
        }
        _ => bytes.iter().map(|&b| b as char).collect(),
    };
    if let Some(at) = name.rfind(';') {
        if name[at + 1..].bytes().all(|b| b.is_ascii_digit()) {
            name.truncate(at);
        }
    }
    if name.ends_with('.') && name.len() > 1 {
        name.pop();
    }
    name
}

fn walk(source: &mut dyn Source, root: &[u8], block: u64, names: Names) -> io::Result<Vec<Node>> {
    let mut nodes = Vec::new();
    let mut seen = HashSet::new();
    let mut pending = vec![(u32_le(root, 2), u64::from(u32_le(root, 10)), String::new(), 0usize)];
    while let Some((lba, length, path, depth)) = pending.pop() {
        if !seen.insert(lba) || depth > MAX_DEPTH {
            continue;
        }
        if length > MAX_DIRECTORY {
            return Err(invalid("A directory of the disc image is too large"));
        }
        let data = read_at(source, u64::from(lba) * block, length as usize)?;
        // A file in several extents: its records so far (name, extents).
        let mut parts: Option<(String, Vec<Extent>)> = None;
        let mut at = 0;
        while at < data.len() {
            let size = data[at] as usize;
            if size == 0 {
                // Records don't cross sectors: the rest of this one is empty.
                at = (at / SECTOR as usize + 1) * SECTOR as usize;
                continue;
            }
            if size < 34 || at + size > data.len() {
                return Err(invalid("A directory record of the disc image is damaged"));
            }
            let record = &data[at..at + size];
            at += size;
            let name_length = record[32] as usize;
            if 33 + name_length > record.len() {
                return Err(invalid("A directory record of the disc image is damaged"));
            }
            let raw = &record[33..33 + name_length];
            if name_length == 1 && raw[0] <= 1 {
                continue;
            }
            let flags = record[25];
            let directory = flags & 0x02 != 0;
            let extent = Extent {
                offset: u64::from(u32_le(record, 2)) * block,
                length: u64::from(u32_le(record, 10)),
                recorded: true,
            };
            let mut name = record_name(raw, names);
            let mut item = Susp::default();
            if let Names::RockRidge(skip) = names {
                let start = system_use(record) + skip;
                item = susp(source, record.get(start..).unwrap_or_default(), block)?;
                if item.relocated {
                    continue;
                }
                if !item.name.is_empty() {
                    name = String::from_utf8_lossy(&item.name).into_owned();
                }
            }
            // Multi-extent files: every record but the last has the flag.
            let mut extents = vec![extent];
            if let Some((first, mut earlier)) = parts.take() {
                if first == name {
                    earlier.append(&mut extents);
                    extents = earlier;
                }
            }
            if flags & 0x80 != 0 && !directory {
                parts = Some((name, extents));
                continue;
            }
            let Some(name) = entry_name(&name) else { continue };
            let full = if path.is_empty() { name } else { format!("{path}/{name}") };
            let is_directory = directory || item.child.is_some();
            if is_directory {
                let (lba, size) = match item.child {
                    Some(child) => (child, child_size(source, child, block)?),
                    None => (u32_le(record, 2), u64::from(u32_le(record, 10))),
                };
                pending.push((lba, size, full.clone(), depth + 1));
            }
            let size = if is_directory { 0 } else { extents.iter().map(|e| e.length).sum() };
            let mode = item.mode.map(|mode| mode & 0o7777);
            let regular = !is_directory && item.mode.is_none_or(|mode| mode & 0o170000 == 0o100000);
            nodes.push(Node {
                path: full,
                directory: is_directory,
                size,
                data: Data::Extents(if is_directory { Vec::new() } else { extents }),
                link: item.link,
                regular: regular && !item.link,
                mtime: item.mtime.or_else(|| short_time(&record[18..25])),
                mode,
                hidden: Some(flags & 0x01 != 0),
            });
            if nodes.len() > MAX_ENTRIES {
                return Err(invalid("The disc image has too many entries"));
            }
        }
    }
    Ok(nodes)
}

/// The size of a relocated directory, from its own `.` record.
fn child_size(source: &mut dyn Source, lba: u32, block: u64) -> io::Result<u64> {
    let first = read_at(source, u64::from(lba) * block, 34)?;
    Ok(u64::from(u32_le(&first, 10)))
}
