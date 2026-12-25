use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use xcmd_container::{ArchiveEntry, ContainerArchive, ContainerStaging, OwnedArchiveEntry, Source};
use xcmd_protocol::{
    op, ColumnDef, ColumnType, ContainerChange, ContainerOptions, NameRules, PluginInfo,
    PROTOCOL_VERSION,
};

use crate::disk::Volume;
use crate::filesystem::Format;
use crate::live::LiveArchive;
use crate::{disk, filesystem};

const ARCHIVES: &str = include_str!("../../../packages/archives/plugin.json");

pub fn info() -> PluginInfo {
    PluginInfo {
        props: xcmd_container::props_decls(false, true, true),
        layouts: Vec::new(),
        root_item_icon: None,
        root_columns: Vec::new(),
        name: "VHDX disk image".into(),
        version: Some(
            option_env!("XCMD_BUILD_VERSION")
                .unwrap_or(env!("CARGO_PKG_VERSION"))
                .into(),
        ),
        protocol: PROTOCOL_VERSION,
        sep: "/".into(),
        home: "/".into(),
        root_name: None,
        root_icon: None,
        columns: vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef::new("ext", "Ext", ColumnType::Ext),
            ColumnDef::new("size", "Size", ColumnType::Size),
        ],
        ops: vec![op::READ.into(), op::PROPS.into()],
        names: NameRules::basic("/"),
        local: false,
        container: Some(xcmd_protocol::manifest::container_rules(ARCHIVES, "vhdx")),
        package: Some("archives".into()),
        contribution: Some("vhdx".into()),
        roles: vec!["container".into()],
        actions: Vec::new(),
    }
}

struct Partition {
    volume: Volume,
    format: Format,
}

pub struct Archive {
    partitions: Vec<Partition>,
    cached_directory: Mutex<Option<(String, Arc<Directory>)>>,
}

struct Directory {
    entries: Vec<OwnedArchiveEntry>,
    index: HashMap<String, usize>,
}

pub(crate) fn open(source: Box<dyn Source>) -> io::Result<Archive> {
    let partitions = disk::open(source)?
        .into_iter()
        .map(|volume| {
            let format = filesystem::detect(volume.clone())?;
            Ok(Partition { volume, format })
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok(Archive {
        partitions,
        cached_directory: Mutex::new(None),
    })
}

impl Archive {
    fn partition<'a, 'b>(&'a self, path: &'b str) -> io::Result<(&'a Partition, &'b str, String)> {
        if self.partitions.len() == 1 {
            return Ok((&self.partitions[0], path, String::new()));
        }
        let (head, rest) = path.split_once('/').unwrap_or((path, ""));
        let index = head
            .strip_prefix("Partition ")
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .and_then(|n| self.partitions.get(n - 1))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "VHDX partition not found"))?;
        Ok((index, rest, head.to_owned()))
    }

    fn listing(&self, path: &str) -> io::Result<Arc<Directory>> {
        {
            let cache = self
                .cached_directory
                .lock()
                .map_err(|_| io::Error::other("VHDX directory cache failed"))?;
            if let Some((cached_path, directory)) = cache.as_ref() {
                if cached_path == path {
                    return Ok(Arc::clone(directory));
                }
            }
        }
        let entries = self.read_directory(path)?;
        let mut index = HashMap::with_capacity(entries.len());
        for (position, entry) in entries.iter().enumerate() {
            if index.insert(entry.path.clone(), position).is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Duplicate filesystem names cannot be represented",
                ));
            }
        }
        let directory = Arc::new(Directory { entries, index });
        *self
            .cached_directory
            .lock()
            .map_err(|_| io::Error::other("VHDX directory cache failed"))? =
            Some((path.to_owned(), Arc::clone(&directory)));
        Ok(directory)
    }

    fn read_directory(&self, path: &str) -> io::Result<Vec<OwnedArchiveEntry>> {
        if self.partitions.len() > 1 && path.is_empty() {
            return Ok((1..=self.partitions.len())
                .map(|index| OwnedArchiveEntry {
                    path: format!("Partition {index}"),
                    directory: true,
                    size: 0,
                    link: false,
                    readable: false,
                    mtime: None,
                    mode: None,
                    hidden: None,
                })
                .collect());
        }
        let (partition, inner, prefix) = self.partition(path)?;
        let mut entries = filesystem::list(partition.volume.clone(), partition.format, inner)?;
        if !prefix.is_empty() {
            for entry in &mut entries {
                entry.path = format!("{prefix}/{}", entry.path);
            }
        }
        Ok(entries)
    }
}

pub struct ReadOnly;
impl<A: ContainerArchive> ContainerStaging<A> for ReadOnly {
    fn new(_: Vec<ContainerChange>, _: Vec<u64>, _: ContainerOptions) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "VHDX images are read-only",
        ))
    }
    fn chunk(&mut self, _: u64, _: &str) -> io::Result<u64> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "VHDX images are read-only",
        ))
    }
    fn rewrite(&self, _: &A, _: &AtomicBool) -> io::Result<File> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "VHDX images are read-only",
        ))
    }
}

impl ContainerArchive for Archive {
    type Staging = ReadOnly;

    fn entries_from<'a>(&'a self, _: &str) -> Box<dyn Iterator<Item = ArchiveEntry<'a>> + 'a> {
        Box::new(std::iter::empty())
    }

    fn entry(&self, _: &str) -> Option<ArchiveEntry<'_>> {
        None
    }

    fn lookup(&self, path: &str) -> io::Result<Option<OwnedArchiveEntry>> {
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        let directory = self.listing(parent)?;
        Ok(directory
            .index
            .get(path)
            .map(|index| directory.entries[*index].clone()))
    }

    fn list_directory(&self, path: &str) -> io::Result<Option<Vec<OwnedArchiveEntry>>> {
        self.listing(path)
            .map(|directory| Some(directory.entries.clone()))
    }

    fn read_file(&self, path: &str, output: &mut dyn Write, limit: u64) -> io::Result<u64> {
        let entry = self
            .lookup(path)?
            .filter(|item| item.readable && !item.directory)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "VHDX file not found"))?;
        if entry.size > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "File exceeds read limit",
            ));
        }
        let mut offset = 0;
        let mut buf = vec![0; 64 * 1024];
        while offset < entry.size {
            let count = (entry.size - offset).min(buf.len() as u64) as usize;
            self.read_range(path, offset, &mut buf[..count])?;
            output.write_all(&buf[..count])?;
            offset += count as u64;
        }
        Ok(offset)
    }

    fn read_range(&self, path: &str, offset: u64, buf: &mut [u8]) -> io::Result<bool> {
        let (partition, inner, _) = self.partition(path)?;
        filesystem::read_range(
            partition.volume.clone(),
            partition.format,
            inner,
            offset,
            buf,
        )?;
        Ok(true)
    }
}

pub fn run(snapshot: Option<&Path>) -> io::Result<()> {
    match snapshot {
        Some(path) => xcmd_container::run_in_place(info(), || LiveArchive::open(path)),
        None => xcmd_container::run(None, info(), open),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Cursor, Read};

    pub(crate) fn image(name: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(format!("{name}.vhdx.gz"));
        let mut bytes = Vec::new();
        flate2::read::GzDecoder::new(File::open(path).unwrap())
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    }

    #[test]
    fn browses_and_reads_real_filesystems() {
        for name in ["ext4", "fat", "fat32", "ntfs"] {
            let archive = open(Box::new(Cursor::new(image(name)))).unwrap();
            let listing = archive.listing("").unwrap();
            let file = listing
                .entries
                .iter()
                .find(|entry| entry.path.eq_ignore_ascii_case("hello.txt"))
                .unwrap_or_else(|| panic!("{name}: hello.txt missing from {:?}", listing.entries));
            assert!(file.readable, "{name}");
            assert_eq!(file.size, 15, "{name}");
            let mut range = [0; 9];
            assert!(archive.read_range(&file.path, 6, &mut range).unwrap());
            assert_eq!(&range, b"from vhdx", "{name}");
            let mut whole = Vec::new();
            assert_eq!(archive.read_file(&file.path, &mut whole, 15).unwrap(), 15);
            assert_eq!(whole, b"hello from vhdx");
            assert!(archive.read_file(&file.path, &mut Vec::new(), 14).is_err());
            assert!(archive.lookup("missing").unwrap().is_none());
            let big = listing
                .entries
                .iter()
                .find(|entry| entry.path.eq_ignore_ascii_case("big.bin"))
                .unwrap();
            let mut range = [0; 257];
            archive.read_range(&big.path, 4093, &mut range).unwrap();
            assert!(
                range
                    .iter()
                    .enumerate()
                    .all(|(i, value)| *value == ((4093 + i) % 251) as u8),
                "{name}"
            );
        }
    }

    #[test]
    fn rejects_invalid_and_truncated_vhdx() {
        assert!(open(Box::new(Cursor::new(vec![0; 4096]))).is_err());
        let mut image = image("fat");
        image.truncate(1024);
        assert!(open(Box::new(Cursor::new(image))).is_err());
    }

    #[test]
    fn multiple_partitions_remain_visible_and_encrypted_ones_fail_explicitly() {
        let archive = open(Box::new(Cursor::new(image("multi")))).unwrap();
        let root = archive.listing("").unwrap();
        assert_eq!(
            root.entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["Partition 1", "Partition 2", "Partition 3"]
        );
        for partition in ["Partition 1", "Partition 2"] {
            let listing = archive.listing(partition).unwrap();
            let file = listing
                .entries
                .iter()
                .find(|entry| entry.path.to_ascii_lowercase().ends_with("hello.txt"))
                .unwrap();
            let mut data = [0; 15];
            archive.read_range(&file.path, 0, &mut data).unwrap();
            assert_eq!(&data, b"hello from vhdx");
        }
        let error = archive.listing("Partition 3").err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("Encrypted"));
    }

    #[test]
    fn ext4_nested_directories_and_symlinks() {
        let archive = open(Box::new(Cursor::new(image("ext4")))).unwrap();
        let entries = archive.listing("docs").unwrap();
        let file = entries
            .entries
            .iter()
            .find(|entry| entry.path == "docs/nested.bin")
            .unwrap();
        let mut bytes = [0; 8];
        archive.read_range(&file.path, 250, &mut bytes).unwrap();
        assert_eq!(bytes, [250, 0, 1, 2, 3, 4, 5, 6]);
        let link = archive.lookup("alias").unwrap().unwrap();
        assert!(link.link && !link.readable);
        assert_eq!(
            archive.listing("alias").err().unwrap().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            archive
                .read_range("alias/nested.bin", 0, &mut bytes)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn fat_names_that_decode_lossily_are_rejected() {
        let mut bytes = image("fat");
        let offset = bytes
            .windows(11)
            .position(|window| window == b"HELLO   TXT")
            .unwrap();
        bytes[offset] = 0x80;
        let archive = open(Box::new(Cursor::new(bytes))).unwrap();
        let error = archive.listing("").err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("without loss"));
    }

    /// Marks the image as having a log to replay, written under `LOG_GUID`.
    fn set_log_guid(bytes: &mut [u8]) {
        for header in [65536, 131072] {
            bytes[header + 48..header + 64].copy_from_slice(&LOG_GUID);
            seal(&mut bytes[header..header + 4096]);
        }
    }

    const LOG_GUID: [u8; 16] = [7; 16];

    /// Fills in the checksum of a VHDX header or log entry.
    fn seal(bytes: &mut [u8]) {
        bytes[4..8].fill(0);
        let checksum = vhdkit::crc32c::checksum(bytes);
        bytes[4..8].copy_from_slice(&checksum.to_le_bytes());
    }

    /// Moves the 4 KiB sectors at `offsets` into one log entry, leaving
    /// garbage in their place, as if the disk was in use.
    fn move_to_log(bytes: &mut [u8], offsets: &[usize]) {
        const SEQUENCE: u64 = 0x5a3c_91e7_0000_1f42;
        let mut entry = vec![0; 4096 * (1 + offsets.len())];
        let length = entry.len() as u32;
        let file_len = bytes.len() as u64 / (1024 * 1024) * (1024 * 1024);
        entry[..4].copy_from_slice(b"loge");
        entry[8..12].copy_from_slice(&length.to_le_bytes());
        entry[16..24].copy_from_slice(&SEQUENCE.to_le_bytes());
        entry[24..28].copy_from_slice(&(offsets.len() as u32).to_le_bytes());
        entry[32..48].copy_from_slice(&LOG_GUID);
        entry[48..56].copy_from_slice(&file_len.to_le_bytes());
        entry[56..64].copy_from_slice(&file_len.to_le_bytes());
        for (i, &offset) in offsets.iter().enumerate() {
            let sector = &mut bytes[offset..offset + 4096];
            let descriptor = &mut entry[64 + 32 * i..96 + 32 * i];
            descriptor[..4].copy_from_slice(b"desc");
            descriptor[4..8].copy_from_slice(&sector[4092..]);
            descriptor[8..16].copy_from_slice(&sector[..8]);
            descriptor[16..24].copy_from_slice(&(offset as u64).to_le_bytes());
            descriptor[24..32].copy_from_slice(&SEQUENCE.to_le_bytes());
            let data = &mut entry[4096 * (1 + i)..4096 * (2 + i)];
            data[..4].copy_from_slice(b"data");
            data[4..8].copy_from_slice(&((SEQUENCE >> 32) as u32).to_le_bytes());
            data[8..4092].copy_from_slice(&sector[8..4092]);
            data[4092..].copy_from_slice(&(SEQUENCE as u32).to_le_bytes());
            sector.fill(0xff);
        }
        seal(&mut entry);
        let log = u64::from_le_bytes(bytes[65536 + 72..65536 + 80].try_into().unwrap()) as usize;
        bytes[log..log + entry.len()].copy_from_slice(&entry);
        set_log_guid(bytes);
    }

    #[test]
    fn a_disk_in_use_is_read_with_its_log_applied() {
        let mut bytes = image("fat");
        let regions = 196608;
        let bat = (0..2)
            .find_map(|i| {
                let entry = regions + 16 + i * 32;
                (bytes[entry..entry + 16] == *vhdkit::Guid::REGION_BAT.as_bytes()).then(|| {
                    u64::from_le_bytes(bytes[entry + 16..entry + 24].try_into().unwrap()) as usize
                })
            })
            .unwrap();
        let data = bytes
            .windows(15)
            .position(|window| window == b"hello from vhdx")
            .unwrap()
            / 4096
            * 4096;
        move_to_log(&mut bytes, &[bat, data]);
        let archive = open(Box::new(Cursor::new(bytes))).unwrap();
        let listing = archive.listing("").unwrap();
        let file = listing
            .entries
            .iter()
            .find(|entry| entry.path.eq_ignore_ascii_case("hello.txt"))
            .unwrap();
        let mut whole = Vec::new();
        archive.read_file(&file.path, &mut whole, 15).unwrap();
        assert_eq!(whole, b"hello from vhdx");
    }

    #[test]
    fn rejects_a_pending_log_without_valid_entries() {
        let mut bytes = image("fat");
        set_log_guid(&mut bytes);
        let error = match open(Box::new(Cursor::new(bytes))) {
            Ok(_) => panic!("a VHDX with an unreadable log was accepted"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("log"), "{error}");
    }

    #[test]
    fn rejects_differencing_vhdx() {
        let mut bytes = image("fat");
        let regions = 196608;
        let region_count =
            u32::from_le_bytes(bytes[regions + 8..regions + 12].try_into().unwrap()) as usize;
        let metadata = (0..region_count)
            .find_map(|i| {
                let entry = regions + 16 + i * 32;
                (bytes[entry..entry + 16] == *vhdkit::Guid::REGION_METADATA.as_bytes()).then(|| {
                    u64::from_le_bytes(bytes[entry + 16..entry + 24].try_into().unwrap()) as usize
                })
            })
            .unwrap();
        let count =
            u16::from_le_bytes(bytes[metadata + 10..metadata + 12].try_into().unwrap()) as usize;
        let parameters = (0..count)
            .find_map(|i| {
                let entry = metadata + 32 + i * 32;
                (bytes[entry..entry + 16] == *vhdkit::Guid::ITEM_FILE_PARAMETERS.as_bytes()).then(
                    || {
                        u32::from_le_bytes(bytes[entry + 16..entry + 20].try_into().unwrap())
                            as usize
                    },
                )
            })
            .unwrap();
        bytes[metadata + parameters + 4] |= 2;
        let entry = metadata + 32 + count * 32;
        bytes[entry..entry + 32].fill(0);
        bytes[entry..entry + 16].copy_from_slice(vhdkit::Guid::ITEM_PARENT_LOCATOR.as_bytes());
        bytes[entry + 16..entry + 20].copy_from_slice(&0x20000u32.to_le_bytes());
        bytes[entry + 20..entry + 24].copy_from_slice(&20u32.to_le_bytes());
        bytes[entry + 24..entry + 28].copy_from_slice(&4u32.to_le_bytes());
        bytes[metadata + 10..metadata + 12].copy_from_slice(&((count + 1) as u16).to_le_bytes());
        bytes[metadata + 0x20000..metadata + 0x20010]
            .copy_from_slice(vhdkit::Guid::LOCATOR_TYPE_VHDX.as_bytes());
        let error = match open(Box::new(Cursor::new(bytes))) {
            Ok(_) => panic!("a differencing VHDX was accepted"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("Differencing"), "{error}");
    }
}
