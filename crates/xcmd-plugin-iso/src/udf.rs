//! UDF (ECMA-167 / OSTA UDF 1.02–2.60): type 1, sparable and metadata
//! partitions; not virtual (VAT) ones of packet-written discs.

use std::collections::HashSet;
use std::io;

use xcmd_container::Source;

use crate::{entry_name, invalid, read_at, u16_le, u32_le, u64_le, unix_time, unsupported, Data, Extent, Node};
use crate::{MAX_DEPTH, MAX_DIRECTORY, MAX_ENTRIES, SECTOR};

const ANCHOR: u16 = 2;
const PARTITION: u16 = 5;
const LOGICAL_VOLUME: u16 = 6;
const TERMINATING: u16 = 8;
const FILE_SET: u16 = 256;
const FILE_IDENTIFIER: u16 = 257;
const ALLOCATION_EXTENT: u16 = 258;
const INDIRECT: u16 = 259;
const FILE_ENTRY: u16 = 261;
const EXTENDED_FILE_ENTRY: u16 = 266;

/// A descriptor's tag id, if its checksum holds.
fn tag(b: &[u8]) -> Option<u16> {
    if b.len() < 16 {
        return None;
    }
    let sum = b[..16].iter().enumerate().filter(|(i, _)| *i != 4).fold(0u8, |s, (_, &v)| s.wrapping_add(v));
    (sum == b[4]).then(|| u16_le(b, 0))
}

/// A partition map: where its logical blocks are.
enum Map {
    /// Blocks from a sector of the image on.
    Physical { start: u64 },
    /// Blocks of the metadata file (UDF 2.50+), itself in a physical
    /// partition: (first block, blocks, where in that partition).
    Metadata { start: u64, extents: Vec<(u64, u64, u64)> },
}

struct Volume {
    block: u64,
    maps: Vec<Map>,
}

impl Volume {
    /// Where block `lbn` of partition `part` is, in bytes.
    fn offset(&self, part: u16, lbn: u32) -> io::Result<u64> {
        let lbn = u64::from(lbn);
        match self.maps.get(part as usize) {
            Some(Map::Physical { start }) => Ok((start + lbn) * self.block),
            Some(Map::Metadata { start, extents }) => {
                let &(first, _, at) = extents
                    .iter()
                    .find(|(first, count, _)| lbn >= *first && lbn < first + count)
                    .ok_or_else(|| invalid("A UDF metadata block is outside the metadata file"))?;
                Ok((start + at + lbn - first) * self.block)
            }
            None => Err(invalid("A UDF address names a partition the volume doesn't have")),
        }
    }

    fn read(&self, source: &mut dyn Source, part: u16, lbn: u32) -> io::Result<Vec<u8>> {
        read_at(source, self.offset(part, lbn)?, self.block as usize)
    }
}

/// An OSTA compressed Unicode d-string or name.
fn ostachar(b: &[u8]) -> String {
    match b.split_first() {
        Some((8 | 254, rest)) => rest.iter().map(|&c| c as char).collect(),
        Some((16 | 255, rest)) => {
            let units: Vec<u16> = rest.as_chunks::<2>().0.iter().map(|&c| u16::from_be_bytes(c)).collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::new(),
    }
}

/// A UDF timestamp (12 bytes) as Unix seconds.
fn timestamp(b: &[u8]) -> Option<i64> {
    let kind = u16_le(b, 0);
    let year = i64::from(i16::from_le_bytes([b[2], b[3]]));
    if year == 0 {
        return None;
    }
    // A local time with its offset in minutes (12-bit, signed), or none.
    let zone = i64::from(((kind & 0x0fff) as i16) << 4 >> 4);
    let offset = if kind >> 12 == 1 && zone != -2047 { zone } else { 0 };
    unix_time(year, b[4].into(), b[5].into(), b[6].into(), b[7].into(), b[8].into(), offset)
}

/// UDF permissions (owner, group and others, five bits each) as Unix bits.
fn unix_mode(permissions: u32) -> u32 {
    ((permissions >> 10) & 7) << 6 | ((permissions >> 5) & 7) << 3 | (permissions & 7)
}

/// A file entry, read.
struct File {
    kind: u8,
    size: u64,
    mtime: Option<i64>,
    mode: u32,
    data: Data,
}

/// Allocation descriptors of partition `part` (short ones) or any (long
/// ones), following continuation extents.
fn extents(source: &mut dyn Source, volume: &Volume, part: u16, long: bool, mut ads: Vec<u8>) -> io::Result<Vec<Extent>> {
    let mut found = Vec::new();
    let step = if long { 16 } else { 8 };
    for _ in 0..4096 {
        let mut next = None;
        for ad in ads.chunks_exact(step) {
            let raw = u32_le(ad, 0);
            let length = u64::from(raw & 0x3fff_ffff);
            let kind = raw >> 30;
            let (lbn, part) = if long { (u32_le(ad, 4), u16_le(ad, 8)) } else { (u32_le(ad, 4), part) };
            if length == 0 && kind == 0 {
                break;
            }
            if kind == 3 {
                next = Some((part, lbn));
                break;
            }
            // Allocated but not recorded, or neither: zeros.
            let recorded = kind == 0;
            let offset = if recorded { volume.offset(part, lbn)? } else { 0 };
            found.push(Extent { offset, length, recorded });
            if found.len() > 1_000_000 {
                return Err(invalid("A UDF file has too many extents"));
            }
        }
        let Some((part, lbn)) = next else { return Ok(found) };
        let block = volume.read(source, part, lbn)?;
        if tag(&block) != Some(ALLOCATION_EXTENT) {
            return Err(invalid("A UDF allocation extent is damaged"));
        }
        let length = (u32_le(&block, 20) as usize).min(block.len() - 24);
        ads = block[24..24 + length].to_vec();
    }
    Err(invalid("A UDF file's allocation extents loop"))
}

fn file_entry(source: &mut dyn Source, volume: &Volume, part: u16, lbn: u32) -> io::Result<File> {
    let (mut part, mut lbn) = (part, lbn);
    for _ in 0..8 {
        let block = volume.read(source, part, lbn)?;
        let (info, mtime, ea_at, ea, ad) = match tag(&block) {
            Some(FILE_ENTRY) => (56, 84, 176, 168, 172),
            Some(EXTENDED_FILE_ENTRY) => (56, 92, 216, 208, 212),
            // Strategy 4096: an indirect entry names the current one.
            Some(INDIRECT) => {
                lbn = u32_le(&block, 40);
                part = u16_le(&block, 44);
                continue;
            }
            _ => return Err(invalid("A UDF file entry is damaged")),
        };
        let flags = u16_le(&block, 34);
        let ea_length = u32_le(&block, ea) as usize;
        let ad_length = u32_le(&block, ad) as usize;
        let start = ea_at + ea_length;
        let ads = block.get(start..start + ad_length).ok_or_else(|| invalid("A UDF file entry is damaged"))?.to_vec();
        let size = u64_le(&block, info);
        let data = match flags & 7 {
            0 => Data::Extents(extents(source, volume, part, false, ads)?),
            1 => Data::Extents(extents(source, volume, part, true, ads)?),
            3 => Data::Inline(ads[..ads.len().min(size as usize)].to_vec()),
            _ => return Err(unsupported("UDF extended allocation descriptors are not supported")),
        };
        return Ok(File {
            kind: block[27],
            size,
            mtime: timestamp(&block[mtime..mtime + 12]),
            mode: unix_mode(u32_le(&block, 44)),
            data,
        });
    }
    Err(invalid("UDF indirect entries loop"))
}

/// The bytes of a directory (or the metadata file's allocation).
fn contents(source: &mut dyn Source, file: &File) -> io::Result<Vec<u8>> {
    if file.size > MAX_DIRECTORY {
        return Err(invalid("A UDF directory is too large"));
    }
    match &file.data {
        Data::Inline(bytes) => Ok(bytes.clone()),
        Data::Extents(extents) => {
            let mut bytes = Vec::with_capacity(file.size as usize);
            for extent in extents {
                let length = extent.length.min(file.size - bytes.len() as u64) as usize;
                if extent.recorded {
                    bytes.extend(read_at(source, extent.offset, length)?);
                } else {
                    bytes.resize(bytes.len() + length, 0);
                }
            }
            Ok(bytes)
        }
    }
}

fn volume(source: &mut dyn Source) -> io::Result<(Volume, (u16, u32))> {
    let end = source.seek(io::SeekFrom::End(0))? / SECTOR;
    let anchor = [256, end.saturating_sub(1), end.saturating_sub(257)]
        .into_iter()
        .filter(|&sector| sector > 0 && sector < end)
        .find_map(|sector| read_at(source, sector * SECTOR, SECTOR as usize).ok().filter(|b| tag(b) == Some(ANCHOR)))
        .ok_or_else(|| invalid("No UDF anchor"))?;
    let (length, location) = (u64::from(u32_le(&anchor, 16)), u64::from(u32_le(&anchor, 20)));
    let mut partitions = Vec::new();
    let mut logical = None;
    for sector in location..location + (length / SECTOR).min(256) {
        let block = read_at(source, sector * SECTOR, SECTOR as usize)?;
        match tag(&block) {
            Some(PARTITION) => partitions.push((u16_le(&block, 22), u64::from(u32_le(&block, 188)))),
            Some(LOGICAL_VOLUME) if logical.is_none() => logical = Some(block),
            Some(TERMINATING) | None => break,
            _ => {}
        }
    }
    let logical = logical.ok_or_else(|| invalid("No UDF logical volume"))?;
    let block = u64::from(u32_le(&logical, 212));
    if block != SECTOR {
        return Err(unsupported("UDF volumes with blocks other than 2048 bytes are not supported"));
    }
    let start_of = |number: u16| {
        partitions.iter().find(|(n, _)| *n == number).map(|(_, s)| *s).ok_or_else(|| invalid("A UDF partition is missing"))
    };
    let mut maps = Vec::new();
    let mut metadata = Vec::new();
    let count = u32_le(&logical, 268) as usize;
    let mut at = 440;
    for _ in 0..count.min(64) {
        let (kind, length) = (logical[at], logical[at + 1] as usize);
        let map = logical.get(at..at + length).ok_or_else(|| invalid("A UDF partition map is damaged"))?;
        match (kind, length) {
            (1, 6) => maps.push(Map::Physical { start: start_of(u16_le(map, 4))? }),
            (2, 64) => {
                let id = &map[5..28];
                let start = start_of(u16_le(map, 38))?;
                if id.starts_with(b"*UDF Metadata Partition") {
                    metadata.push((maps.len(), u32_le(map, 40)));
                    maps.push(Map::Metadata { start, extents: Vec::new() });
                } else if id.starts_with(b"*UDF Sparable Partition") {
                    // Images have no defects to spare: read in place.
                    maps.push(Map::Physical { start });
                } else {
                    return Err(unsupported("UDF virtual partitions (packet-written discs) are not supported"));
                }
            }
            _ => return Err(invalid("A UDF partition map is damaged")),
        }
        at += length.max(1);
    }
    let mut volume = Volume { block, maps };
    // The metadata file: a file entry in the physical partition, whose
    // extents are the metadata partition's blocks in order.
    for (index, location) in metadata {
        let Map::Metadata { start, .. } = volume.maps[index] else { unreachable!() };
        let physical = Volume { block, maps: vec![Map::Physical { start }] };
        let file = file_entry(source, &physical, 0, location)?;
        let Data::Extents(found) = file.data else { return Err(unsupported("Inline UDF metadata files are not supported")) };
        let mut next = 0;
        let mut table = Vec::new();
        for extent in found.iter().filter(|e| e.recorded) {
            let blocks = extent.length.div_ceil(block);
            table.push((next, blocks, extent.offset / block - start));
            next += blocks;
        }
        volume.maps[index] = Map::Metadata { start, extents: table };
    }
    let fsd = (u16_le(&logical, 256), u32_le(&logical, 252));
    Ok((volume, fsd))
}

pub(crate) fn read(source: &mut dyn Source) -> io::Result<Vec<Node>> {
    let (volume, (part, lbn)) = volume(source)?;
    let fsd = volume.read(source, part, lbn)?;
    if tag(&fsd) != Some(FILE_SET) {
        return Err(invalid("No UDF file set"));
    }
    let root = (u16_le(&fsd, 408), u32_le(&fsd, 404));
    let mut nodes = Vec::new();
    let mut seen = HashSet::new();
    let mut pending = vec![(root, String::new(), 0usize)];
    while let Some(((part, lbn), path, depth)) = pending.pop() {
        if !seen.insert((part, lbn)) || depth > MAX_DEPTH {
            continue;
        }
        let directory = file_entry(source, &volume, part, lbn)?;
        let bytes = contents(source, &directory)?;
        let mut at = 0;
        while at + 38 <= bytes.len() {
            let fid = &bytes[at..];
            if tag(fid) != Some(FILE_IDENTIFIER) {
                return Err(invalid("A UDF directory is damaged"));
            }
            let characteristics = fid[18];
            let name_length = fid[19] as usize;
            let use_length = u16_le(fid, 36) as usize;
            let total = (38 + use_length + name_length).div_ceil(4) * 4;
            let name = fid.get(38 + use_length..38 + use_length + name_length).ok_or_else(|| invalid("A UDF directory is damaged"))?;
            let icb = (u16_le(fid, 28), u32_le(fid, 24));
            at += total;
            // Deleted entries and the parent.
            if characteristics & 0x0c != 0 {
                continue;
            }
            let Some(name) = entry_name(&ostachar(name)) else { continue };
            let full = if path.is_empty() { name } else { format!("{path}/{name}") };
            let file = file_entry(source, &volume, icb.0, icb.1)?;
            let is_directory = file.kind == 4 || characteristics & 0x02 != 0;
            if is_directory {
                pending.push((icb, full.clone(), depth + 1));
            }
            let link = file.kind == 12;
            nodes.push(Node {
                path: full,
                directory: is_directory,
                size: if is_directory { 0 } else { file.size },
                regular: !is_directory && !link && matches!(file.kind, 0 | 5),
                data: if is_directory { Data::Extents(Vec::new()) } else { file.data },
                link,
                mtime: file.mtime,
                mode: Some(file.mode),
                hidden: Some(characteristics & 0x01 != 0),
            });
            if nodes.len() > MAX_ENTRIES {
                return Err(invalid("The disc image has too many entries"));
            }
        }
    }
    Ok(nodes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_and_names() {
        // Owner rwx, group rx, others r (and the delete and chattr bits).
        assert_eq!(unix_mode(0b11111_01101_00100), 0o754);
        assert_eq!(ostachar(b"\x08abc"), "abc");
        assert_eq!(ostachar(b"\x10\x00a\x01\x0d"), "a\u{10d}");
        assert_eq!(ostachar(b""), "");
    }

    #[test]
    fn timestamps_with_and_without_a_zone() {
        // 2023-11-14 23:13:20 at UTC+1 (type 1, offset 60).
        let mut b = [0u8; 12];
        b[..2].copy_from_slice(&(0x1000u16 | 60).to_le_bytes());
        b[2..4].copy_from_slice(&2023i16.to_le_bytes());
        b[4..9].copy_from_slice(&[11, 14, 23, 13, 20]);
        assert_eq!(timestamp(&b), Some(1_700_000_000));
        b[..2].copy_from_slice(&(0x1000u16 | 0x0801).to_le_bytes()); // -2047: no zone
        assert_eq!(timestamp(&b), Some(1_700_003_600));
    }
}
