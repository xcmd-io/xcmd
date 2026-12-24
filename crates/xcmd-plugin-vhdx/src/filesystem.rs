use std::io::{self, Read, Seek, SeekFrom};

use ext4_view::{Ext4, Ext4Error, Ext4Read};
use ntfs::structured_values::NtfsFileAttributeFlags;
use ntfs::{Ntfs, NtfsAttribute, NtfsAttributeFlags, NtfsFile, NtfsFileReference};
use xcmd_container::OwnedArchiveEntry;

use crate::disk::Volume;

#[derive(Clone, Copy)]
pub(crate) enum Format {
    Ntfs,
    Fat,
    Ext4,
    Unsupported,
    Encrypted,
}

pub(crate) fn detect(mut volume: Volume) -> io::Result<Format> {
    let len = volume.seek(SeekFrom::End(0))?;
    if len < 512 {
        return Ok(Format::Unsupported);
    }
    volume.seek(SeekFrom::Start(0))?;
    let mut boot = [0; 512];
    volume.read_exact(&mut boot)?;
    if &boot[3..11] == b"-FVE-FS-" || &boot[..6] == b"LUKS\xba\xbe" {
        return Ok(Format::Encrypted);
    }
    if &boot[3..11] == b"NTFS    " {
        return Ok(Format::Ntfs);
    }
    if is_fat_boot(&boot) {
        return Ok(Format::Fat);
    }
    let mut magic = [0; 2];
    if len >= 1082 {
        volume.seek(SeekFrom::Start(1080))?;
        volume.read_exact(&mut magic)?;
    }
    if magic == [0x53, 0xef] {
        return Ok(Format::Ext4);
    }
    Ok(Format::Unsupported)
}

pub(crate) fn is_fat_boot(boot: &[u8; 512]) -> bool {
    let sector = u16::from_le_bytes([boot[11], boot[12]]);
    let clusters = boot[13];
    let reserved = u16::from_le_bytes([boot[14], boot[15]]);
    let sectors = u16::from_le_bytes([boot[19], boot[20]]) != 0
        || u32::from_le_bytes(boot[32..36].try_into().expect("four bytes")) != 0;
    &boot[3..11] != b"EXFAT   "
        && boot[510..] == [0x55, 0xaa]
        && matches!(sector, 512 | 1024 | 2048 | 4096)
        && clusters.is_power_of_two()
        && clusters <= 128
        && reserved != 0
        && matches!(boot[16], 1 | 2)
        && sectors
}

fn unsupported(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}

fn valid_name(name: &str) -> io::Result<()> {
    if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\\', '\0']) {
        return Err(unsupported(
            "A filesystem name cannot be represented by the container protocol",
        ));
    }
    Ok(())
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn push_entry(
    entries: &mut Vec<OwnedArchiveEntry>,
    name_bytes: &mut usize,
    entry: OwnedArchiveEntry,
) -> io::Result<()> {
    *name_bytes = name_bytes
        .checked_add(entry.path.len())
        .ok_or_else(|| unsupported("VHDX directory names exceed the size limit"))?;
    if entries.len() >= 1_000_000 || *name_bytes > 64 * 1024 * 1024 {
        return Err(unsupported("VHDX directory exceeds the listing limit"));
    }
    entries.push(entry);
    Ok(())
}

fn ext_error(error: Ext4Error) -> io::Error {
    let kind = match error {
        Ext4Error::NotFound => io::ErrorKind::NotFound,
        Ext4Error::Encrypted | Ext4Error::Incompatible(_) => io::ErrorKind::Unsupported,
        _ => io::ErrorKind::InvalidData,
    };
    io::Error::new(kind, error)
}

struct ExtReader(Volume);

impl Ext4Read for ExtReader {
    fn read(
        &mut self,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.0.seek(SeekFrom::Start(offset))?;
        self.0.read_exact(buf)?;
        Ok(())
    }
}

fn ext_open(volume: Volume) -> io::Result<Ext4> {
    Ext4::load(Box::new(ExtReader(volume))).map_err(ext_error)
}

fn ext_path(fs: &Ext4, path: &str) -> io::Result<String> {
    let mut absolute = String::new();
    for part in path.split('/').filter(|part| !part.is_empty()) {
        absolute.push('/');
        absolute.push_str(part);
        let meta = fs.symlink_metadata(absolute.as_str()).map_err(ext_error)?;
        if meta.is_symlink() {
            return Err(unsupported("Following filesystem links is not supported"));
        }
    }
    if absolute.is_empty() {
        absolute.push('/');
    }
    Ok(absolute)
}

fn ext_list(volume: Volume, path: &str) -> io::Result<Vec<OwnedArchiveEntry>> {
    let fs = ext_open(volume)?;
    let absolute = ext_path(&fs, path)?;
    let mut result = Vec::new();
    let mut name_bytes = 0;
    for item in fs.read_dir(absolute.as_str()).map_err(ext_error)? {
        let item = item.map_err(ext_error)?;
        let name_ref = item.file_name();
        let name = name_ref
            .as_str()
            .map_err(|_| unsupported("Non-UTF-8 ext4 names are not supported"))?;
        if matches!(name, "." | "..") {
            continue;
        }
        valid_name(name)?;
        let meta = item.metadata().map_err(ext_error)?;
        let kind = meta.file_type();
        push_entry(
            &mut result,
            &mut name_bytes,
            OwnedArchiveEntry {
                path: join(path, name),
                directory: kind.is_dir(),
                size: meta.len(),
                link: kind.is_symlink(),
                readable: kind.is_regular_file(),
                mtime: Some(meta.modified().seconds()),
                mode: Some(u32::from(meta.mode())),
                hidden: None,
            },
        )?;
    }
    Ok(result)
}

fn fat_open(mut volume: Volume) -> io::Result<fatfs::FileSystem<Volume>> {
    volume.seek(SeekFrom::Start(0))?;
    fatfs::FileSystem::new(volume, fatfs::FsOptions::new())
}

fn fat_list(volume: Volume, path: &str) -> io::Result<Vec<OwnedArchiveEntry>> {
    let fs = fat_open(volume)?;
    let root = fs.root_dir();
    let directory = if path.is_empty() {
        root
    } else {
        root.open_dir(path)?
    };
    let mut result = Vec::new();
    let mut name_bytes = 0;
    for item in directory.iter() {
        let item = item?;
        let name = item.file_name();
        if matches!(name.as_str(), "." | "..") {
            continue;
        }
        if name.contains('\u{fffd}') {
            return Err(unsupported("A FAT name cannot be decoded without loss"));
        }
        valid_name(&name)?;
        push_entry(
            &mut result,
            &mut name_bytes,
            OwnedArchiveEntry {
                path: join(path, &name),
                directory: item.is_dir(),
                size: item.len(),
                link: false,
                readable: item.is_file(),
                mtime: None,
                mode: None,
                hidden: Some(item.attributes().contains(fatfs::FileAttributes::HIDDEN)),
            },
        )?;
    }
    Ok(result)
}

fn ntfs_file<'a>(ntfs: &'a Ntfs, volume: &mut Volume, path: &str) -> io::Result<NtfsFile<'a>> {
    let mut file = ntfs.root_directory(volume).map_err(io::Error::from)?;
    for component in path.split('/').filter(|part| !part.is_empty()) {
        let reference: NtfsFileReference = {
            let index = file.directory_index(volume).map_err(io::Error::from)?;
            let mut entries = index.entries();
            let mut found = None;
            while let Some(entry) = entries.next(volume) {
                let entry = entry.map_err(io::Error::from)?;
                let Some(key) = entry.key() else { continue };
                let key = key.map_err(io::Error::from)?;
                if key
                    .name()
                    .to_string()
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
                    == component
                {
                    if key
                        .file_attributes()
                        .contains(NtfsFileAttributeFlags::REPARSE_POINT)
                    {
                        return Err(unsupported(
                            "Following NTFS reparse points is not supported",
                        ));
                    }
                    found = Some(entry.file_reference());
                    break;
                }
            }
            found.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "NTFS entry not found"))?
        };
        file = reference.to_file(ntfs, volume).map_err(io::Error::from)?;
        if file.sequence_number() != reference.sequence_number() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Stale NTFS file reference",
            ));
        }
        if file
            .info()
            .map_err(io::Error::from)?
            .file_attributes()
            .contains(NtfsFileAttributeFlags::REPARSE_POINT)
        {
            return Err(unsupported(
                "Following NTFS reparse points is not supported",
            ));
        }
    }
    Ok(file)
}

fn ntfs_list(mut volume: Volume, path: &str) -> io::Result<Vec<OwnedArchiveEntry>> {
    let ntfs = Ntfs::new(&mut volume).map_err(io::Error::from)?;
    let file = ntfs_file(&ntfs, &mut volume, path)?;
    let index = file.directory_index(&mut volume).map_err(io::Error::from)?;
    let mut entries = index.entries();
    let mut result = Vec::new();
    let mut name_bytes = 0;
    while let Some(entry) = entries.next(&mut volume) {
        let entry = entry.map_err(io::Error::from)?;
        let Some(key) = entry.key() else { continue };
        let key = key.map_err(io::Error::from)?;
        let name = key
            .name()
            .to_string()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if matches!(name.as_str(), "." | "..") {
            continue;
        }
        valid_name(&name)?;
        let child = entry.to_file(&ntfs, &mut volume).map_err(io::Error::from)?;
        if child.sequence_number() != entry.file_reference().sequence_number() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Stale NTFS file reference",
            ));
        }
        let flags = child.info().map_err(io::Error::from)?.file_attributes();
        let link = flags.contains(NtfsFileAttributeFlags::REPARSE_POINT);
        let directory = child.is_directory() && !link;
        let mut size = 0;
        let mut readable = !directory && !link;
        if readable {
            if let Some(item) = child.data(&mut volume, "") {
                let item = item.map_err(io::Error::from)?;
                let attr = item.to_attribute().map_err(io::Error::from)?;
                size = attr.value_length();
                readable = !flags.intersects(
                    NtfsFileAttributeFlags::COMPRESSED | NtfsFileAttributeFlags::ENCRYPTED,
                ) && !attr
                    .flags()
                    .intersects(NtfsAttributeFlags::COMPRESSED | NtfsAttributeFlags::ENCRYPTED);
            } else {
                readable = false;
            }
        }
        push_entry(
            &mut result,
            &mut name_bytes,
            OwnedArchiveEntry {
                path: join(path, &name),
                directory,
                size,
                link,
                readable,
                mtime: None,
                mode: None,
                hidden: Some(flags.contains(NtfsFileAttributeFlags::HIDDEN)),
            },
        )?;
    }
    Ok(result)
}

fn ntfs_initialized_size(
    ntfs: &Ntfs,
    volume: &mut Volume,
    attr: &NtfsAttribute<'_, '_>,
) -> io::Result<u64> {
    if attr.is_resident() {
        return Ok(attr.value_length());
    }
    if attr.attribute_length() < 64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid NTFS data attribute",
        ));
    }
    let start = attr
        .position()
        .value()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid NTFS attribute position",
            )
        })?
        .get();
    let field = start.checked_add(56).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid NTFS attribute position",
        )
    })?;
    let end = field.checked_add(8).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid NTFS attribute position",
        )
    })?;
    let sector = u64::from(ntfs.sector_size());
    let cluster = u64::from(ntfs.cluster_size());
    // Raw record bytes at sector tails contain update-sequence fixups.
    if start / cluster != (end - 1) / cluster
        || field / sector != (end - 1) / sector
        || end % sector > sector - 2
        || end % sector == 0
    {
        return Err(unsupported(
            "Cannot safely inspect the initialized length of this NTFS file",
        ));
    }
    volume.seek(SeekFrom::Start(field))?;
    let mut bytes = [0; 8];
    volume.read_exact(&mut bytes)?;
    let initialized = u64::from_le_bytes(bytes);
    if initialized > attr.value_length() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid NTFS initialized length",
        ));
    }
    Ok(initialized)
}

pub(crate) fn list(
    volume: Volume,
    format: Format,
    path: &str,
) -> io::Result<Vec<OwnedArchiveEntry>> {
    match format {
        Format::Ntfs => ntfs_list(volume, path),
        Format::Fat => fat_list(volume, path),
        Format::Ext4 => ext_list(volume, path),
        Format::Unsupported => Err(unsupported("Unsupported filesystem in VHDX partition")),
        Format::Encrypted => Err(unsupported("Encrypted VHDX partitions are not supported")),
    }
}

pub(crate) fn read_range(
    mut volume: Volume,
    format: Format,
    path: &str,
    offset: u64,
    buf: &mut [u8],
) -> io::Result<()> {
    match format {
        Format::Ext4 => {
            let fs = ext_open(volume)?;
            let path = ext_path(&fs, path)?;
            let mut file = fs.open(path.as_str()).map_err(ext_error)?;
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(buf)
        }
        Format::Fat => {
            let fs = fat_open(volume)?;
            let mut file = fs.root_dir().open_file(path)?;
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(buf)
        }
        Format::Ntfs => {
            let ntfs = Ntfs::new(&mut volume).map_err(io::Error::from)?;
            let file = ntfs_file(&ntfs, &mut volume, path)?;
            let flags = file.info().map_err(io::Error::from)?.file_attributes();
            if flags.intersects(
                NtfsFileAttributeFlags::COMPRESSED
                    | NtfsFileAttributeFlags::ENCRYPTED
                    | NtfsFileAttributeFlags::REPARSE_POINT,
            ) {
                return Err(unsupported(
                    "Compressed, encrypted, or linked NTFS files are not supported",
                ));
            }
            let item = file
                .data(&mut volume, "")
                .ok_or_else(|| unsupported("NTFS file has no data stream"))?
                .map_err(io::Error::from)?;
            let attr = item.to_attribute().map_err(io::Error::from)?;
            if attr
                .flags()
                .intersects(NtfsAttributeFlags::COMPRESSED | NtfsAttributeFlags::ENCRYPTED)
            {
                return Err(unsupported(
                    "Compressed or encrypted NTFS files are not supported",
                ));
            }
            if offset
                .checked_add(buf.len() as u64)
                .is_none_or(|end| end > attr.value_length())
            {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "NTFS read exceeds file size",
                ));
            }
            let initialized = ntfs_initialized_size(&ntfs, &mut volume, &attr)?;
            let initialized_count = usize::try_from(initialized.saturating_sub(offset))
                .unwrap_or(usize::MAX)
                .min(buf.len());
            let value = attr.value(&mut volume).map_err(io::Error::from)?;
            let mut reader = value.attach(&mut volume);
            if initialized_count != 0 {
                reader.seek(SeekFrom::Start(offset))?;
                reader.read_exact(&mut buf[..initialized_count])?;
            }
            buf[initialized_count..].fill(0);
            Ok(())
        }
        Format::Unsupported => Err(unsupported("Unsupported filesystem in VHDX partition")),
        Format::Encrypted => Err(unsupported("Encrypted VHDX partitions are not supported")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn image() -> Vec<u8> {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("ntfs.vhdx.gz");
        let mut bytes = Vec::new();
        flate2::read::GzDecoder::new(std::fs::File::open(fixture).unwrap())
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    }

    #[test]
    fn directory_name_budget_is_enforced() {
        let mut entries = Vec::new();
        let mut name_bytes = 64 * 1024 * 1024 - 1;
        let entry = OwnedArchiveEntry {
            path: "a".into(),
            directory: false,
            size: 0,
            mtime: None,
            readable: true,
            link: false,
            mode: None,
            hidden: None,
        };
        push_entry(&mut entries, &mut name_bytes, entry.clone()).unwrap();
        assert_eq!(
            push_entry(&mut entries, &mut name_bytes, entry)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(entries.len(), 1);
    }

    fn attribute_offset(bytes: &[u8], offset: u64, length: u64) -> usize {
        let mut volume = crate::disk::open(Box::new(Cursor::new(bytes.to_vec())))
            .unwrap()
            .remove(0);
        let ntfs = Ntfs::new(&mut volume).unwrap();
        let file = ntfs_file(&ntfs, &mut volume, "big.bin").unwrap();
        let item = file.data(&mut volume, "").unwrap().unwrap();
        let attr = item.to_attribute().unwrap();
        assert!(!attr.is_resident());
        assert_eq!(
            ntfs_initialized_size(&ntfs, &mut volume, &attr).unwrap(),
            16384
        );
        let virtual_offset = attr.position().value().unwrap().get() + offset;
        let image = vhdkit::disk::Image::open(bytes, &vhdkit::disk::OpenOptions::new()).unwrap();
        let extent = image
            .plan_read(virtual_offset, length)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        match extent {
            vhdkit::disk::Extent::File { offset, len } if len >= length => offset as usize,
            other => panic!("unexpected attribute extent: {other:?}"),
        }
    }

    #[test]
    fn ntfs_uninitialized_data_reads_as_zero() {
        let mut bytes = image();
        let physical_offset = attribute_offset(&bytes, 56, 8);
        bytes[physical_offset..physical_offset + 8].copy_from_slice(&100u64.to_le_bytes());
        let volume = crate::disk::open(Box::new(Cursor::new(bytes)))
            .unwrap()
            .remove(0);
        let mut data = [0xff; 100];
        read_range(volume, Format::Ntfs, "big.bin", 50, &mut data).unwrap();
        assert!(data[..50]
            .iter()
            .enumerate()
            .all(|(i, value)| *value == (50 + i) as u8));
        assert!(data[50..].iter().all(|value| *value == 0));
    }

    #[test]
    fn ntfs_compressed_and_encrypted_attributes_are_rejected() {
        for flag in [0x0001u16, 0x4000] {
            let mut bytes = image();
            let physical_offset = attribute_offset(&bytes, 12, 2);
            bytes[physical_offset..physical_offset + 2].copy_from_slice(&flag.to_le_bytes());
            let volume = crate::disk::open(Box::new(Cursor::new(bytes)))
                .unwrap()
                .remove(0);
            let error = read_range(volume, Format::Ntfs, "big.bin", 0, &mut [0; 8]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        }
    }
}
