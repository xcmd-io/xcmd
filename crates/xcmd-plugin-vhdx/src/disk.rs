use std::collections::HashSet;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

use vhdkit::disk::{Image, OpenOptions};
use xcmd_container::Source;

struct ImageSource {
    source: Arc<Mutex<SourceState>>,
    len: u64,
}

struct SourceState {
    reader: Box<dyn Source>,
    last_error: Option<io::Error>,
}

impl vhdkit::ByteSource for ImageSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), vhdkit::Error> {
        if offset
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > self.len)
        {
            return Err(vhdkit::Error::Truncated);
        }
        let mut source = self.source.lock().map_err(|_| vhdkit::Error::Source)?;
        let result = source
            .reader
            .seek(SeekFrom::Start(offset))
            .and_then(|_| source.reader.read_exact(buf));
        if let Err(error) = result {
            source.last_error = Some(error);
            return Err(vhdkit::Error::Source);
        }
        Ok(())
    }
}

type SharedImage = Arc<Image<ImageSource>>;

/// One bounded view of a virtual disk. Writes are never permitted.
#[derive(Clone)]
pub(crate) struct Volume {
    disk: SharedImage,
    source: Arc<Mutex<SourceState>>,
    start: u64,
    len: u64,
    position: u64,
}

impl Read for Volume {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = usize::try_from(self.len.saturating_sub(self.position))
            .unwrap_or(usize::MAX)
            .min(buf.len());
        if n == 0 {
            return Ok(0);
        }
        self.disk
            .read_at(self.start + self.position, &mut buf[..n])
            .map_err(|error| image_error(error, &self.source))?;
        self.position += n as u64;
        Ok(n)
    }
}

impl Seek for Volume {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid disk seek"))?;
        self.position = position;
        Ok(position)
    }
}

impl Write for Volume {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "VHDX images are read-only",
        ))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn image_error(error: vhdkit::Error, source: &Mutex<SourceState>) -> io::Error {
    if error == vhdkit::Error::Source {
        return match source.lock() {
            Ok(mut state) => state
                .last_error
                .take()
                .unwrap_or_else(|| io::Error::other("VHDX source failed")),
            Err(_) => io::Error::other("VHDX source lock failed"),
        };
    }
    let kind = match error {
        vhdkit::Error::Unsupported(_) | vhdkit::Error::Limit(_) => io::ErrorKind::Unsupported,
        vhdkit::Error::Truncated => io::ErrorKind::UnexpectedEof,
        _ => io::ErrorKind::InvalidData,
    };
    io::Error::new(kind, format!("Cannot read VHDX: {error}"))
}

pub(crate) fn open(mut source: Box<dyn Source>) -> io::Result<Vec<Volume>> {
    let len = source.seek(SeekFrom::End(0))?;
    let source = Arc::new(Mutex::new(SourceState {
        reader: source,
        last_error: None,
    }));
    // A disk in use (or not closed cleanly) has changes that are only in its
    // log. They are applied in memory; the file is never written.
    let image = Image::open(
        ImageSource {
            source: source.clone(),
            len,
        },
        &OpenOptions::new().with_log_replay(true),
    )
    .map_err(|error| image_error(error, &source))?;
    if image.has_parent() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Differencing VHDX images are not supported",
        ));
    }
    let size = image.virtual_size();
    let sector = u64::from(image.logical_sector_size());
    let image = Arc::new(image);
    let mut whole = Volume {
        disk: image.clone(),
        source: source.clone(),
        start: 0,
        len: size,
        position: 0,
    };
    let ranges = partitions(&mut whole, size, sector)?;
    Ok(ranges
        .into_iter()
        .map(|(start, len)| Volume {
            disk: image.clone(),
            source: source.clone(),
            start,
            len,
            position: 0,
        })
        .collect())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn read_at(reader: &mut impl ReadSeek, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    reader.seek(SeekFrom::Start(offset))?;
    reader.read_exact(bytes)
}

trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

fn u32le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().expect("four bytes"))
}

fn u64le(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().expect("eight bytes"))
}

fn range(first: u64, count: u64, sector: u64, disk_len: u64) -> io::Result<(u64, u64)> {
    let start = first
        .checked_mul(sector)
        .ok_or_else(|| invalid("Partition offset overflow"))?;
    let len = count
        .checked_mul(sector)
        .ok_or_else(|| invalid("Partition size overflow"))?;
    if len == 0 || start.checked_add(len).is_none_or(|end| end > disk_len) {
        return Err(invalid("Partition extends beyond the virtual disk"));
    }
    Ok((start, len))
}

fn partitions(
    reader: &mut impl ReadSeek,
    disk_len: u64,
    sector: u64,
) -> io::Result<Vec<(u64, u64)>> {
    let mut mbr = [0; 512];
    read_at(reader, 0, &mut mbr)?;
    if &mbr[3..11] == b"NTFS    " || crate::filesystem::is_fat_boot(&mbr) {
        return Ok(vec![(0, disk_len)]);
    }
    if mbr[510..] != [0x55, 0xaa] {
        return Ok(vec![(0, disk_len)]);
    }
    let entries = &mbr[446..510];
    if entries.chunks_exact(16).any(|entry| entry[4] == 0xee) {
        return gpt(reader, disk_len, sector);
    }
    let mut found = Vec::new();
    for entry in entries.chunks_exact(16) {
        let kind = entry[4];
        if kind == 0 {
            continue;
        }
        let first = u64::from(u32le(&entry[8..]));
        let count = u64::from(u32le(&entry[12..]));
        if matches!(kind, 0x05 | 0x0f | 0x85) {
            found.extend(extended_partitions(reader, first, count, sector, disk_len)?);
        } else {
            found.push(range(first, count, sector, disk_len)?);
        }
    }
    if found.is_empty() {
        Ok(vec![(0, disk_len)])
    } else {
        Ok(found)
    }
}

fn extended_partitions(
    reader: &mut impl ReadSeek,
    first: u64,
    count: u64,
    sector: u64,
    disk_len: u64,
) -> io::Result<Vec<(u64, u64)>> {
    let (_, container_len) = range(first, count, sector, disk_len)?;
    let last = first
        .checked_add(container_len / sector)
        .ok_or_else(|| invalid("Extended partition overflow"))?;
    let mut current = first;
    let mut visited = HashSet::new();
    let mut found = Vec::new();
    loop {
        if current < first || current >= last || !visited.insert(current) || visited.len() > 4096 {
            return Err(invalid("Invalid or cyclic extended partition chain"));
        }
        let mut ebr = [0; 512];
        read_at(
            reader,
            current
                .checked_mul(sector)
                .ok_or_else(|| invalid("Extended partition overflow"))?,
            &mut ebr,
        )?;
        if ebr[510..] != [0x55, 0xaa] {
            return Err(invalid("Invalid extended partition record"));
        }
        let data = &ebr[446..462];
        if data[4] != 0 {
            if matches!(data[4], 0x05 | 0x0f | 0x85) {
                return Err(invalid("Invalid logical partition type"));
            }
            let start = current
                .checked_add(u64::from(u32le(&data[8..])))
                .ok_or_else(|| invalid("Logical partition overflow"))?;
            let count = u64::from(u32le(&data[12..]));
            if start < first || start.checked_add(count).is_none_or(|end| end > last) {
                return Err(invalid("Logical partition extends beyond its container"));
            }
            found.push(range(start, count, sector, disk_len)?);
        }
        let next = &ebr[462..478];
        if next[4] == 0 {
            break;
        }
        if !matches!(next[4], 0x05 | 0x0f | 0x85) {
            return Err(invalid("Invalid extended partition link"));
        }
        current = first
            .checked_add(u64::from(u32le(&next[8..])))
            .ok_or_else(|| invalid("Extended partition overflow"))?;
    }
    Ok(found)
}

fn gpt(reader: &mut impl ReadSeek, disk_len: u64, sector: u64) -> io::Result<Vec<(u64, u64)>> {
    let mut header = vec![0; usize::try_from(sector).map_err(|_| invalid("Invalid sector size"))?];
    read_at(reader, sector, &mut header)?;
    if &header[..8] != b"EFI PART" {
        return Err(invalid("Invalid GPT header"));
    }
    let size = u32le(&header[12..]) as usize;
    if !(92..=header.len()).contains(&size) {
        return Err(invalid("Invalid GPT header size"));
    }
    let expected = u32le(&header[16..]);
    header[16..20].fill(0);
    if crc32fast::hash(&header[..size]) != expected {
        return Err(invalid("Invalid GPT header checksum"));
    }
    let offset = u64le(&header[72..])
        .checked_mul(sector)
        .ok_or_else(|| invalid("GPT offset overflow"))?;
    let count = u32le(&header[80..]) as usize;
    let entry_size = u32le(&header[84..]) as usize;
    let bytes = count
        .checked_mul(entry_size)
        .filter(|n| *n <= 16 * 1024 * 1024)
        .ok_or_else(|| invalid("GPT partition table is too large"))?;
    if count == 0
        || entry_size < 128
        || entry_size % 8 != 0
        || offset
            .checked_add(bytes as u64)
            .is_none_or(|end| end > disk_len)
    {
        return Err(invalid("Invalid GPT partition table"));
    }
    let mut table = vec![0; bytes];
    read_at(reader, offset, &mut table)?;
    if crc32fast::hash(&table) != u32le(&header[88..]) {
        return Err(invalid("Invalid GPT partition table checksum"));
    }
    let mut found = Vec::new();
    for entry in table.chunks_exact(entry_size) {
        if entry[..16].iter().all(|byte| *byte == 0) {
            continue;
        }
        let first = u64le(&entry[32..]);
        let last = u64le(&entry[40..]);
        let count = last
            .checked_sub(first)
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| invalid("Invalid GPT partition range"))?;
        found.push(range(first, count, sector, disk_len)?);
    }
    if found.is_empty() {
        return Err(invalid("The GPT disk has no partitions"));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn mbr_partitions_use_logical_sectors_and_check_bounds() {
        let mut disk = vec![0; 32 * 4096];
        disk[510..512].copy_from_slice(&[0x55, 0xaa]);
        disk[450] = 0x07;
        disk[454..458].copy_from_slice(&3u32.to_le_bytes());
        disk[458..462].copy_from_slice(&5u32.to_le_bytes());
        let len = disk.len() as u64;
        assert_eq!(
            partitions(&mut Cursor::new(&disk), len, 4096).unwrap(),
            [(3 * 4096, 5 * 4096)]
        );
        disk[458..462].copy_from_slice(&30u32.to_le_bytes());
        assert!(partitions(&mut Cursor::new(&disk), len, 4096).is_err());
    }

    #[test]
    fn extended_mbr_follows_relative_links_and_rejects_cycles() {
        let mut disk = vec![0; 64 * 512];
        disk[510..512].copy_from_slice(&[0x55, 0xaa]);
        disk[450] = 0x0f;
        disk[454..458].copy_from_slice(&4u32.to_le_bytes());
        disk[458..462].copy_from_slice(&50u32.to_le_bytes());
        let first = 4 * 512;
        disk[first + 510..first + 512].copy_from_slice(&[0x55, 0xaa]);
        disk[first + 450] = 0x83;
        disk[first + 454..first + 458].copy_from_slice(&1u32.to_le_bytes());
        disk[first + 458..first + 462].copy_from_slice(&5u32.to_le_bytes());
        disk[first + 466] = 0x0f;
        disk[first + 470..first + 474].copy_from_slice(&10u32.to_le_bytes());
        let second = 14 * 512;
        disk[second + 510..second + 512].copy_from_slice(&[0x55, 0xaa]);
        disk[second + 450] = 0x83;
        disk[second + 454..second + 458].copy_from_slice(&1u32.to_le_bytes());
        disk[second + 458..second + 462].copy_from_slice(&6u32.to_le_bytes());
        let size = disk.len() as u64;
        assert_eq!(
            partitions(&mut Cursor::new(&disk), size, 512).unwrap(),
            [(5 * 512, 5 * 512), (15 * 512, 6 * 512)]
        );
        disk[second + 466] = 0x0f;
        assert!(partitions(&mut Cursor::new(&disk), size, 512).is_err());
    }

    #[test]
    fn unpartitioned_filesystems_remain_accessible() {
        let mut disk = vec![0; 4096];
        disk[3..11].copy_from_slice(b"NTFS    ");
        disk[510..512].copy_from_slice(&[0x55, 0xaa]);
        disk[450] = 0x07;
        assert_eq!(
            partitions(&mut Cursor::new(&disk), 4096, 512).unwrap(),
            [(0, 4096)]
        );
        disk[3..11].fill(0);
        disk[11..13].copy_from_slice(&512u16.to_le_bytes());
        disk[13] = 4;
        disk[14..16].copy_from_slice(&1u16.to_le_bytes());
        disk[16] = 2;
        disk[19..21].copy_from_slice(&8u16.to_le_bytes());
        assert_eq!(
            partitions(&mut Cursor::new(disk), 4096, 512).unwrap(),
            [(0, 4096)]
        );
    }

    #[test]
    fn gpt_checks_both_header_and_table_and_rejects_bad_ranges() {
        for sector in [512usize, 4096] {
            let mut disk = vec![0; 64 * sector];
            disk[510..512].copy_from_slice(&[0x55, 0xaa]);
            disk[450] = 0xee;
            let header = sector;
            disk[header..header + 8].copy_from_slice(b"EFI PART");
            disk[header + 12..header + 16].copy_from_slice(&92u32.to_le_bytes());
            disk[header + 72..header + 80].copy_from_slice(&2u64.to_le_bytes());
            disk[header + 80..header + 84].copy_from_slice(&1u32.to_le_bytes());
            disk[header + 84..header + 88].copy_from_slice(&128u32.to_le_bytes());
            let entry = 2 * sector;
            disk[entry] = 1;
            disk[entry + 32..entry + 40].copy_from_slice(&8u64.to_le_bytes());
            disk[entry + 40..entry + 48].copy_from_slice(&15u64.to_le_bytes());
            let table_crc = crc32fast::hash(&disk[entry..entry + 128]);
            disk[header + 88..header + 92].copy_from_slice(&table_crc.to_le_bytes());
            let header_crc = crc32fast::hash(&disk[header..header + 92]);
            disk[header + 16..header + 20].copy_from_slice(&header_crc.to_le_bytes());
            let len = disk.len() as u64;
            assert_eq!(
                partitions(&mut Cursor::new(&disk), len, sector as u64).unwrap(),
                [(8 * sector as u64, 8 * sector as u64)]
            );
            disk[entry + 40] ^= 1;
            assert!(partitions(&mut Cursor::new(&disk), len, sector as u64).is_err());
            disk[entry + 40] ^= 1;
            disk[header + 16] ^= 1;
            assert!(partitions(&mut Cursor::new(&disk), len, sector as u64).is_err());
        }
    }

    #[test]
    fn source_read_errors_are_reported() {
        struct Failing;
        impl Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("source revision changed"))
            }
        }
        impl Seek for Failing {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                Ok(match position {
                    SeekFrom::End(_) => 8 * 1024 * 1024,
                    _ => 0,
                })
            }
        }
        let error = match open(Box::new(Failing)) {
            Ok(_) => panic!("unexpected success"),
            Err(error) => error,
        };
        assert_eq!(error.to_string(), "source revision changed");
    }
}
