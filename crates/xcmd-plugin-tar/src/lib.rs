//! TAR archive indexing and transactional rewriting.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

use xcmd_container::{EditPlan, Origin, Source};

mod provider;
pub use provider::{info as plugin_info, run};

#[derive(Clone)]
struct Stored {
    header: tar::Header,
    offset: u64,
    raw_start: u64,
    raw_header: u64,
    raw_end: u64,
    extended: bool,
    replace_safe: bool,
}

#[derive(Clone)]
pub struct Entry {
    pub path: String,
    pub directory: bool,
    pub size: u64,
    pub link: bool,
    stored: Option<Stored>,
}

pub struct Archive {
    source: Mutex<Box<dyn Source>>,
    entries: BTreeMap<String, Entry>,
    root: Option<Stored>,
    identity: Arc<()>,
    rewrite_safe: bool,
}

/// Unix seconds now, for new entries without a time.
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn archive_path(bytes: &[u8]) -> io::Result<Option<String>> {
    let path = std::str::from_utf8(bytes).map_err(|_| invalid("TAR contains a non-UTF-8 path"))?;
    if path.starts_with('/') {
        return Err(invalid(format!("TAR contains an unsafe path: {path:?}")));
    }
    let path = path.trim_end_matches('/');
    let path = path.strip_prefix("./").unwrap_or(path);
    if path == "." || path.is_empty() {
        return Ok(None);
    }
    if path.starts_with('/')
        || path.split('/').any(|part| {
            part.is_empty() || part == "." || part == ".." || part.contains(['\\', '\0'])
        })
    {
        return Err(invalid(format!("TAR contains an unsafe path: {path:?}")));
    }
    Ok(Some(path.to_owned()))
}

/// Indexes an immutable TAR source by its headers, seeking past the contents.
pub fn open(source: impl Source + 'static) -> io::Result<Archive> {
    let mut source: Box<dyn Source> = Box::new(source);
    let length = source.seek(SeekFrom::End(0))?;
    source.seek(SeekFrom::Start(0))?;
    {
        let mut archive = tar::Archive::new(&mut source);
        let mut count = 0usize;
        for item in archive.entries_with_seek()?.raw(true) {
            let item = item?;
            count += 1;
            if count > 2_000_000 {
                return Err(invalid("TAR has too many records"));
            }
            let kind = item.header().entry_type();
            if (kind.is_pax_local_extensions()
                || kind.is_pax_global_extensions()
                || kind.is_gnu_longname()
                || kind.is_gnu_longlink())
                && item.size() > 1024 * 1024
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "TAR extended metadata is too large",
                ));
            }
            let size = item
                .size()
                .checked_add(511)
                .ok_or_else(|| invalid("TAR entry size overflow"))?
                & !511;
            if item
                .raw_file_position()
                .checked_add(size)
                .is_none_or(|end| end > length)
            {
                return Err(invalid("TAR entry exceeds the snapshot"));
            }
        }
    }
    source.seek(SeekFrom::Start(0))?;
    let mut entries = BTreeMap::<String, Entry>::new();
    let mut explicit = HashSet::new();
    let mut root = None;
    let mut rewrite_safe = true;
    let mut next_record = 0u64;
    let mut count = 0usize;
    {
        let mut archive = tar::Archive::new(&mut source);
        for item in archive.entries_with_seek()? {
            let mut item = item?;
            count += 1;
            if count > 1_000_000 {
                return Err(invalid("TAR has too many entries"));
            }
            let kind = item.header().entry_type();
            if kind.is_gnu_sparse() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "GNU sparse TAR entries are not supported",
                ));
            }
            if kind.is_pax_global_extensions() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Global PAX TAR metadata is not supported",
                ));
            }
            let mut replace_safe = true;
            if let Some(extensions) = item.pax_extensions()? {
                for extension in extensions {
                    let extension = extension?;
                    let key = extension.key_bytes();
                    if key.starts_with(b"GNU.sparse.")
                        || key == b"SCHILY.realsize"
                        || key == b"SCHILY.filetype"
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Sparse TAR entries are not supported",
                        ));
                    }
                    if !matches!(
                        key,
                        b"path"
                            | b"linkpath"
                            | b"mtime"
                            | b"atime"
                            | b"ctime"
                            | b"uid"
                            | b"gid"
                            | b"uname"
                            | b"gname"
                            | b"charset"
                            | b"comment"
                    ) {
                        replace_safe = false;
                    }
                }
            }
            let size = item.size();
            let offset = item.raw_file_position();
            let padded = size
                .checked_add(511)
                .ok_or_else(|| invalid("TAR entry size overflow"))?
                & !511;
            let end = offset
                .checked_add(padded)
                .filter(|end| *end <= length)
                .ok_or_else(|| invalid("TAR entry exceeds the snapshot"))?;
            let raw_start = next_record;
            let extended = item.raw_header_position() != raw_start;
            if kind.is_hard_link() {
                rewrite_safe = false;
            }
            next_record = end;
            let Some(name) = archive_path(&item.path_bytes())? else {
                if !kind.is_dir() || size != 0 || root.is_some() {
                    return Err(invalid("Invalid TAR root entry"));
                }
                root = Some(Stored {
                    header: item.header().clone(),
                    offset,
                    raw_start,
                    raw_header: item.raw_header_position(),
                    raw_end: end,
                    extended,
                    replace_safe,
                });
                continue;
            };
            if !explicit.insert(name.clone()) {
                return Err(invalid(format!("TAR contains duplicate paths: {name:?}")));
            }
            for (index, _) in name.match_indices('/') {
                let parent = &name[..index];
                if entries.get(parent).is_some_and(|entry| !entry.directory) {
                    return Err(invalid(format!(
                        "TAR has a file and directory named {parent:?}"
                    )));
                }
                entries.entry(parent.to_owned()).or_insert_with(|| Entry {
                    path: parent.to_owned(),
                    directory: true,
                    size: 0,
                    link: false,
                    stored: None,
                });
            }
            let directory = kind.is_dir();
            if directory && size != 0 {
                return Err(invalid("TAR directory has data"));
            }
            if entries.contains_key(&name) && !directory {
                return Err(invalid(format!(
                    "TAR has a file and directory named {name:?}"
                )));
            }
            entries.insert(
                name.clone(),
                Entry {
                    path: name,
                    directory,
                    size,
                    link: kind.is_symlink() || kind.is_hard_link(),
                    stored: Some(Stored {
                        header: item.header().clone(),
                        offset,
                        raw_start,
                        raw_header: item.raw_header_position(),
                        raw_end: end,
                        extended,
                        replace_safe,
                    }),
                },
            );
        }
    }
    // Rewrites cannot safely discard concatenated archives or other trailing data.
    source.seek(SeekFrom::Start(next_record))?;
    let mut trailing = [0; 8192];
    let mut trailing_length = 0u64;
    loop {
        let count = source.read(&mut trailing)?;
        if count == 0 {
            break;
        }
        trailing_length += count as u64;
        if trailing[..count].iter().any(|byte| *byte != 0) {
            return Err(invalid("TAR has nonzero trailing data"));
        }
    }
    // An empty file is a new archive (`container.create`), with no entries.
    if length != 0 && (trailing_length < 1024 || length % 512 != 0) {
        return Err(invalid("TAR has an incomplete end marker"));
    }
    Ok(Archive {
        source: Mutex::new(source),
        entries,
        root,
        identity: Arc::new(()),
        rewrite_safe,
    })
}

impl Archive {
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.values()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    fn snapshot(files: &[(&str, &[u8])]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        {
            let mut tar = tar::Builder::new(&mut file);
            let mut root = tar::Header::new_ustar();
            root.set_entry_type(tar::EntryType::Directory);
            root.set_mode(0o750);
            root.set_size(0);
            tar.append_data(&mut root, ".", io::empty()).unwrap();
            for (name, data) in files {
                let mut header = tar::Header::new_ustar();
                header.set_mode(0o640);
                header.set_uid(42);
                header.set_mtime(123);
                header.set_size(data.len() as u64);
                tar.append_data(&mut header, name, *data).unwrap();
            }
            tar.finish().unwrap();
        }
        file
    }

    #[test]
    fn indexes_and_rewrites_files_without_changing_original() {
        let mut file = snapshot(&[("folder/one", b"one"), ("two", b"two")]);
        let before = {
            file.seek(SeekFrom::Start(0)).unwrap();
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).unwrap();
            bytes
        };
        let archive = open(file.try_clone().unwrap()).unwrap();
        assert_eq!(
            archive
                .entries()
                .map(|e| e.path.as_str())
                .collect::<Vec<_>>(),
            ["folder", "folder/one", "two"]
        );
        let mut data = Vec::new();
        archive.read_file("folder/one", &mut data, 3).unwrap();
        assert_eq!(data, b"one");
        let mut plan = archive.edit();
        plan.rename("folder", "renamed").unwrap();
        plan.replace_file("two", 0).unwrap();
        plan.add_file("new", 1).unwrap();
        let mut output = tempfile::tempfile().unwrap();
        archive
            .rewrite(&plan, &mut output, |id, sink| {
                sink.write_all(if id == 0 { b"changed" } else { b"new" })
            })
            .unwrap();
        let edited = open(output.try_clone().unwrap()).unwrap();
        let mut data = Vec::new();
        edited.read_file("renamed/one", &mut data, 3).unwrap();
        assert_eq!(data, b"one");
        data.clear();
        edited.read_file("two", &mut data, 7).unwrap();
        assert_eq!(data, b"changed");
        let entry = edited.entries().find(|entry| entry.path == "two").unwrap();
        let header = &entry.stored.as_ref().unwrap().header;
        assert_eq!(header.mode().unwrap(), 0o640);
        assert_eq!(header.uid().unwrap(), 42);
        assert_eq!(header.mtime().unwrap(), 123);
        assert_eq!(edited.root.as_ref().unwrap().header.mode().unwrap(), 0o750);
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut after = Vec::new();
        file.read_to_end(&mut after).unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn rewrite_changes_times_and_permissions_of_existing_entries() {
        use xcmd_container::{ContainerArchive as _, MetaChange};
        use xcmd_protocol::{ModeChange, ModeOp};
        let file = snapshot(&[("folder/one", b"one"), ("two", b"two")]);
        let archive = open(file).unwrap();
        assert_eq!(archive.entry("two").map(|e| (e.mtime, e.mode)), Some((Some(123), Some(0o640))));
        let mut plan = archive.edit();
        let change = MetaChange { mtime: None, mode: Some(ModeChange::same(ModeOp::Change { add: 0o004, remove: 0o040 })), hidden: None };
        plan.set_meta("folder", change, true).unwrap();
        plan.set_meta("two", MetaChange { mtime: Some(1_700_000_000), ..Default::default() }, false).unwrap();
        let mut output = tempfile::tempfile().unwrap();
        archive.rewrite(&plan, &mut output, |_, _| unreachable!()).unwrap();
        let edited = open(output).unwrap();
        assert_eq!(edited.entry("folder/one").map(|e| (e.mtime, e.mode)), Some((Some(123), Some(0o604))));
        assert_eq!(edited.entry("two").map(|e| (e.mtime, e.mode)), Some((Some(1_700_000_000), Some(0o640))));
        let mut data = Vec::new();
        edited.read_file("folder/one", &mut data, 3).unwrap();
        assert_eq!(data, b"one");
    }

    #[test]
    fn rejects_truncation_and_duplicate_names() {
        let file = snapshot(&[("same", b"one"), ("same", b"two")]);
        assert!(open(file).is_err());
        let file = snapshot(&[("one", b"one")]);
        let length = file.metadata().unwrap().len();
        file.set_len(length - 512).unwrap();
        assert!(open(file).is_err());
    }

    #[test]
    fn rejects_unsafe_paths_and_oversized_extended_metadata() {
        let mut file = tempfile::tempfile().unwrap();
        {
            let mut tar = tar::Builder::new(&mut file);
            let mut header = tar::Header::new_ustar();
            header.set_size(0);
            header.as_mut_bytes()[..7].copy_from_slice(b"../evil");
            header.set_cksum();
            tar.append(&header, io::empty()).unwrap();
            tar.finish().unwrap();
        }
        assert!(open(file).is_err());

        let mut file = tempfile::tempfile().unwrap();
        {
            let mut tar = tar::Builder::new(&mut file);
            let mut header = tar::Header::new_ustar();
            header.set_entry_type(tar::EntryType::XHeader);
            header.set_size(1024 * 1024 + 1);
            tar.append_data(&mut header, "metadata", io::repeat(0).take(1024 * 1024 + 1))
                .unwrap();
            tar.finish().unwrap();
        }
        assert!(matches!(open(file), Err(error) if error.kind() == io::ErrorKind::Unsupported));
    }

    #[test]
    fn preserves_links_while_editing_other_entries() {
        let mut file = tempfile::tempfile().unwrap();
        {
            let mut tar = tar::Builder::new(&mut file);
            let mut header = tar::Header::new_ustar();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_link_name("target").unwrap();
            tar.append_data(&mut header, "link", io::empty()).unwrap();
            tar.finish().unwrap();
        }
        let archive = open(file).unwrap();
        assert!(archive.entries().next().unwrap().link);
        let mut plan = archive.edit();
        plan.add_file("new", 0).unwrap();
        let mut output = tempfile::tempfile().unwrap();
        archive.rewrite(&plan, &mut output, |_, _| Ok(())).unwrap();
        let edited = open(output).unwrap();
        let link = edited.entries().find(|entry| entry.path == "link").unwrap();
        assert!(link.link);
        assert_eq!(
            link.stored
                .as_ref()
                .unwrap()
                .header
                .link_name()
                .unwrap()
                .unwrap()
                .as_ref(),
            std::path::Path::new("target")
        );
    }

    #[test]
    fn preserves_extended_records_for_unchanged_files() {
        let name = "a".repeat(200);
        let file = snapshot(&[(&name, b"long"), ("other", b"old")]);
        let archive = open(file).unwrap();
        let mut plan = archive.edit();
        plan.replace_file("other", 0).unwrap();
        let mut output = tempfile::tempfile().unwrap();
        archive
            .rewrite(&plan, &mut output, |_, sink| sink.write_all(b"new"))
            .unwrap();
        let edited = open(output).unwrap();
        let mut data = Vec::new();
        edited.read_file(&name, &mut data, 4).unwrap();
        assert_eq!(data, b"long");
        let mut replacement = edited.edit();
        replacement.replace_file(&name, 0).unwrap();
        let mut output = tempfile::tempfile().unwrap();
        edited
            .rewrite(&replacement, &mut output, |_, sink| {
                sink.write_all(b"changed")
            })
            .unwrap();
        let replaced = open(output).unwrap();
        let mut contents = Vec::new();
        replaced.read_file(&name, &mut contents, 7).unwrap();
        assert_eq!(contents, b"changed");
        let mut unsupported = replaced.edit();
        unsupported.rename(&name, "renamed").unwrap();
        assert_eq!(
            replaced
                .rewrite(&unsupported, &mut Vec::new(), |_, _| Ok(()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported,
        );
    }

    #[test]
    fn replaces_pax_file_without_losing_metadata() {
        let mut file = tempfile::tempfile().unwrap();
        {
            let mut tar = tar::Builder::new(&mut file);
            tar.append_pax_extensions([("path", &b"actual.txt"[..]), ("mtime", &b"123.25"[..])])
                .unwrap();
            let mut header = tar::Header::new_ustar();
            header.set_mode(0o644);
            header.set_size(3);
            tar.append_data(&mut header, "placeholder", &b"old"[..])
                .unwrap();
            tar.finish().unwrap();
        }
        let archive = open(file).unwrap();
        let mut plan = archive.edit();
        plan.replace_file("actual.txt", 0).unwrap();
        let mut output = tempfile::tempfile().unwrap();
        archive
            .rewrite(&plan, &mut output, |_, sink| sink.write_all(b"new data"))
            .unwrap();
        output.seek(SeekFrom::Start(0)).unwrap();
        let mut tar = tar::Archive::new(&mut output);
        let mut entries = tar.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path_bytes().as_ref(), b"actual.txt");
        let fields: Vec<_> = entry
            .pax_extensions()
            .unwrap()
            .unwrap()
            .map(|field| {
                let field = field.unwrap();
                (field.key_bytes().to_vec(), field.value_bytes().to_vec())
            })
            .collect();
        assert!(fields
            .iter()
            .any(|(key, value)| key == b"mtime" && value == b"123.25"));
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        assert_eq!(data, b"new data");
    }

    #[test]
    fn refuses_replacement_when_pax_size_cannot_be_preserved() {
        let mut file = tempfile::tempfile().unwrap();
        {
            let mut tar = tar::Builder::new(&mut file);
            tar.append_pax_extensions([("size", &b"3"[..])]).unwrap();
            let mut header = tar::Header::new_ustar();
            header.set_mode(0o644);
            header.set_size(3);
            tar.append_data(&mut header, "file", &b"old"[..]).unwrap();
            tar.finish().unwrap();
        }
        let archive = open(file).unwrap();
        let mut plan = archive.edit();
        plan.replace_file("file", 0).unwrap();
        assert_eq!(
            archive
                .rewrite(&plan, &mut Vec::new(), |_, sink| sink
                    .write_all(b"new data"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported,
        );
    }
}

impl Archive {
    pub fn edit(&self) -> EditPlan {
        EditPlan::from_entries(
            self.entries()
                .map(|entry| (entry.path.as_str(), entry.directory, entry.stored.is_some())),
            self.identity.clone(),
        )
    }

    pub fn read_file(
        &self,
        path: &str,
        output: &mut (impl Write + ?Sized),
        limit: u64,
    ) -> io::Result<u64> {
        let entry = self
            .entries
            .get(path)
            .filter(|entry| !entry.directory)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "TAR file not found"))?;
        let stored = entry.stored.as_ref().expect("file has a stored record");
        if !stored.header.entry_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Reading this TAR entry type is not supported",
            ));
        }
        if entry.size > limit {
            return Err(invalid("TAR entry exceeds the read limit"));
        }
        let mut source = self
            .source
            .lock()
            .map_err(|_| io::Error::other("TAR source lock failed"))?;
        source.seek(SeekFrom::Start(stored.offset))?;
        let count = io::copy(&mut (&mut *source).take(entry.size), output)?;
        if count != entry.size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Incomplete TAR entry",
            ));
        }
        Ok(count)
    }

    /// Writes a replacement without modifying the source snapshot.
    pub fn rewrite(
        &self,
        plan: &EditPlan,
        output: &mut impl Write,
        mut input: impl FnMut(u64, &mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        if !plan.belongs_to(&self.identity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Edit plan belongs to another TAR",
            ));
        }
        if !self.rewrite_safe {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Cannot safely rewrite TAR with hard links",
            ));
        }
        let mut source = self
            .source
            .lock()
            .map_err(|_| io::Error::other("TAR source lock failed"))?;
        let mut builder = tar::Builder::new(output);
        if let Some(root) = &self.root {
            copy_record(&mut source, &mut builder, root)?;
        }
        for entry in plan.entries() {
            if let Origin::Existing(original) = &entry.origin {
                if original == &entry.path && entry.changed.is_none() {
                    let old = self
                        .entries
                        .get(original)
                        .and_then(|entry| entry.stored.as_ref())
                        .ok_or_else(|| invalid("Missing original TAR entry"))?;
                    copy_record(&mut source, &mut builder, old)?;
                    continue;
                }
            }
            let (mut header, old, input_id) = match &entry.origin {
                Origin::Existing(original) => {
                    let old = self
                        .entries
                        .get(original)
                        .and_then(|entry| entry.stored.as_ref())
                        .ok_or_else(|| invalid("Missing original TAR entry"))?;
                    (old.header.clone(), Some(old), None)
                }
                Origin::Replacement { original, source } => {
                    let old = self
                        .entries
                        .get(original)
                        .and_then(|entry| entry.stored.as_ref())
                        .ok_or_else(|| invalid("Missing original TAR entry"))?;
                    (old.header.clone(), Some(old), Some(*source))
                }
                Origin::File(id) => (tar::Header::new_ustar(), None, Some(*id)),
                Origin::Directory => (tar::Header::new_ustar(), None, None),
                Origin::ImplicitDirectory => continue,
            };
            let preserve_extended = matches!(&entry.origin, Origin::Replacement { original, .. } if original == &entry.path)
                && old.is_some_and(|old| old.extended && old.replace_safe);
            if old.is_some_and(|old| old.extended) && !preserve_extended {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Cannot safely change a TAR entry with extended metadata",
                ));
            }
            if old.is_some_and(|old| {
                !(old.header.entry_type().is_file()
                    || old.header.entry_type().is_dir()
                    || old.header.entry_type().is_symlink())
            }) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Cannot safely change this TAR entry type",
                ));
            }
            if input_id.is_some() && old.is_some_and(|old| !old.header.entry_type().is_file()) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Cannot replace this TAR entry type",
                ));
            }
            if old.is_none() {
                // A new entry: its source's permissions and time, if known.
                let mode = entry.meta.mode.map(|mode| mode & 0o7777);
                header.set_mode(mode.unwrap_or(if entry.directory { 0o755 } else { 0o644 }));
                header.set_uid(0);
                header.set_gid(0);
                header.set_mtime(entry.meta.mtime.map_or_else(now, |mtime| mtime.max(0) as u64));
                header.set_entry_type(if entry.directory {
                    tar::EntryType::Directory
                } else {
                    tar::EntryType::Regular
                });
                header.set_size(0);
            }
            // `set_meta`: the entry's own time and permissions, changed.
            let change_meta = |header: &mut tar::Header| {
                if let Some(change) = entry.changed {
                    let own_mode = header.mode().ok();
                    let (mtime, mode, _) = change.apply(header.mtime().ok().map(|t| t as i64), own_mode.map(|m| m & 0o7777), false, entry.directory);
                    if let Some(t) = mtime {
                        header.set_mtime(t.max(0) as u64);
                    }
                    if let Some(m) = mode {
                        header.set_mode((own_mode.unwrap_or(0) & !0o7777) | m);
                    }
                }
            };
            change_meta(&mut header);

            if let Some(id) = input_id {
                let mut data = tempfile::tempfile()?;
                input(id, &mut data)?;
                let size = data.seek(SeekFrom::End(0))?;
                data.seek(SeekFrom::Start(0))?;
                header.set_size(size);
                if preserve_extended {
                    let old = old.expect("extended entry");
                    copy_range(&mut source, &mut builder, old.raw_start, old.raw_header)?;
                    source.seek(SeekFrom::Start(old.raw_header))?;
                    source.read_exact(header.as_mut_bytes())?;
                    header.set_size(size);
                    change_meta(&mut header);
                    header.set_cksum();
                    builder.append(&header, &mut data)?;
                } else {
                    builder.append_data(&mut header, &entry.path, &mut data)?;
                }
            } else if let Some(old) = old {
                source.seek(SeekFrom::Start(old.offset))?;
                let size = header.entry_size()?;
                let mut data = (&mut *source).take(size);
                builder.append_data(&mut header, &entry.path, &mut data)?;
                if data.limit() != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Incomplete TAR entry",
                    ));
                }
            } else {
                builder.append_data(&mut header, &entry.path, io::empty())?;
            }
        }
        builder.finish()
    }
}

fn copy_record(
    source: &mut Box<dyn Source>,
    builder: &mut tar::Builder<&mut impl Write>,
    stored: &Stored,
) -> io::Result<()> {
    copy_range(source, builder, stored.raw_start, stored.raw_end)
}

fn copy_range(
    source: &mut Box<dyn Source>,
    builder: &mut tar::Builder<&mut impl Write>,
    start: u64,
    end: u64,
) -> io::Result<()> {
    source.seek(SeekFrom::Start(start))?;
    let size = end - start;
    let copied = io::copy(&mut Read::take(&mut **source, size), builder.get_mut())?;
    if copied != size {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Incomplete TAR record",
        ));
    }
    Ok(())
}
