//! ZIP archive support.

mod provider;
mod rewrite;

pub use xcmd_container::{EditPlan, Origin, PlannedEntry};
pub use provider::{info as plugin_info, run};

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Read, Seek, Write};
use std::sync::Arc;

use rawzip::{
    CompressionMethod, ReaderAt, ZipArchive, ZipArchiveEntryWayfinder, RECOMMENDED_BUFFER_SIZE,
};

#[derive(Clone, Debug)]
pub struct Entry {
    pub path: String,
    pub directory: bool,
    pub size: u64,
    compressed_size: u64,
    wayfinder: Option<ZipArchiveEntryWayfinder>,
    method: CompressionMethod,
    encrypted: bool,
    central_offset: u64,
    local_offset: u64,
    /// Modification time (Unix seconds), Unix permissions (when made on
    /// Unix) and the MS-DOS hidden attribute.
    pub mtime: Option<i64>,
    pub mode: Option<u32>,
    pub hidden: Option<bool>,
}

/// A ZIP time as Unix seconds: the `UT` field's, else the MS-DOS time,
/// which is local. (One the clocks here skipped, from another time zone, is
/// as much later.)
fn unix_time(time: rawzip::time::ZipDateTimeKind) -> Option<i64> {
    match time {
        rawzip::time::ZipDateTimeKind::Utc(utc) => Some(utc.to_unix()),
        rawzip::time::ZipDateTimeKind::Local(local) => {
            let part = |n: u8| i8::try_from(n).ok();
            let time = jiff::civil::DateTime::new(
                i16::try_from(local.year()).ok()?,
                part(local.month())?,
                part(local.day())?,
                part(local.hour())?,
                part(local.minute())?,
                part(local.second())?,
                0,
            );
            jiff::tz::TimeZone::system().to_timestamp(time.ok()?).ok().map(|t| t.as_second())
        }
    }
}

pub struct Archive<R> {
    archive: ZipArchive<R>,
    entries: BTreeMap<String, Entry>,
    identity: Arc<()>,
    source_len: u64,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn valid_path(name: &str) -> bool {
    !name.is_empty()
        && !name
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == ".." || p.contains(['\\', '\0']))
}

/// Opens a ZIP from any seekable source, including a version-pinned plugin file.
pub fn open<R: Read + Seek + Send>(
    mut source: R,
) -> io::Result<Archive<impl ReaderAt + Send + Sync>> {
    let source_len = source.seek(io::SeekFrom::End(0))?;
    let mut buffer = vec![0; RECOMMENDED_BUFFER_SIZE];
    let archive = ZipArchive::from_seekable(source, &mut buffer).map_err(io::Error::other)?;
    let mut entries = BTreeMap::<String, Entry>::new();
    let mut explicit = HashSet::new();
    let expected = archive.entries_hint();
    let mut count = 0u64;
    let mut iter = archive.entries(&mut buffer);
    while let Some(record) = iter.next_entry().map_err(io::Error::other)? {
        count += 1;
        if count > 1_000_000 {
            return Err(invalid("ZIP has too many entries"));
        }
        let path = record.file_path();
        let name = std::str::from_utf8(path.as_ref())
            .map_err(|_| invalid("ZIP contains a filename that is not UTF-8"))?;
        let name = if record.is_dir() {
            name.strip_suffix('/').unwrap_or(name)
        } else {
            name
        };
        if !valid_path(name) {
            return Err(invalid(format!("ZIP contains an unsafe path: {name:?}")));
        }

        if !explicit.insert(name.to_owned()) {
            return Err(invalid(format!("ZIP contains duplicate paths: {name:?}")));
        }
        for (i, _) in name.match_indices('/') {
            let parent = &name[..i];
            if entries.get(parent).is_some_and(|entry| !entry.directory) {
                return Err(invalid(format!(
                    "ZIP has a file and directory named {parent:?}"
                )));
            }
            entries.entry(parent.to_owned()).or_insert_with(|| Entry {
                path: parent.to_owned(),
                directory: true,
                size: 0,
                compressed_size: 0,
                wayfinder: None,
                method: CompressionMethod::STORE,
                encrypted: false,
                central_offset: 0,
                local_offset: 0,
                mtime: None,
                mode: None,
                hidden: None,
            });
        }
        let directory = record.is_dir();
        if entries.contains_key(name) && !directory {
            return Err(invalid(format!(
                "ZIP has a file and directory named {name:?}"
            )));
        }
        entries.insert(
            name.to_owned(),
            Entry {
                path: name.to_owned(),
                directory,
                size: record.uncompressed_size_hint(),
                compressed_size: record.compressed_size_hint(),
                wayfinder: Some(record.wayfinder()),
                method: record.compression_method(),
                encrypted: record.flags().is_encrypted(),
                central_offset: record.central_directory_offset(),
                local_offset: record.local_header_offset(),
                mtime: unix_time(record.last_modified()),
                mode: matches!(record.version_made_by().creator_system(), rawzip::CreatorSystem::UNIX | rawzip::CreatorSystem::MACOS)
                    .then_some((record.external_attributes() >> 16) & 0o7777),
                hidden: Some(record.external_attributes() & 0x2 != 0),
            },
        );
    }
    if count != expected {
        return Err(invalid("ZIP central directory entry count does not match"));
    }
    Ok(Archive {
        archive,
        entries,
        identity: Arc::new(()),
        source_len,
    })
}

impl<R: ReaderAt> Archive<R> {
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.values()
    }

    pub fn edit(&self) -> EditPlan {
        EditPlan::from_entries(
            self.entries().map(|entry| (entry.path.as_str(), entry.directory, entry.wayfinder.is_some())),
            self.identity.clone(),
        )
    }

    /// Decodes one file to a caller-supplied sink and checks its size and CRC.
    pub fn read_file(&self, path: &str, output: &mut (impl Write + ?Sized), limit: u64) -> io::Result<u64> {
        let entry = self
            .entries
            .get(path)
            .filter(|entry| !entry.directory)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "ZIP file not found"))?;
        if entry.encrypted {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Encrypted ZIP entries are not supported",
            ));
        }
        if entry.size > limit {
            return Err(invalid("ZIP entry exceeds the read limit"));
        }
        let local = self
            .archive
            .get_entry(entry.wayfinder.expect("file entry has a wayfinder"))
            .map_err(io::Error::other)?;
        let raw = local.reader();
        let reader: Box<dyn Read> = match entry.method {
            CompressionMethod::STORE => Box::new(raw),
            CompressionMethod::DEFLATE => Box::new(flate2::read::DeflateDecoder::new(raw)),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("Unsupported ZIP compression: {:?}", entry.method),
                ))
            }
        };
        let mut verified = local.verifying_reader(reader);
        io::copy(&mut verified, output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn zip(files: &[(&str, &[u8], CompressionMethod)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = rawzip::ZipArchiveWriter::new(&mut bytes);
        for (name, data, method) in files {
            let (mut file, config) = writer
                .new_file(*name)
                .compression_method(*method)
                .start()
                .unwrap();
            if *method == CompressionMethod::DEFLATE {
                let encoder =
                    flate2::write::DeflateEncoder::new(&mut file, flate2::Compression::default());
                let mut sink = config.wrap(encoder);
                sink.write_all(data).unwrap();
                let (encoder, descriptor) = sink.finish().unwrap();
                encoder.finish().unwrap();
                file.finish(descriptor).unwrap();
            } else {
                let mut sink = config.wrap(&mut file);
                sink.write_all(data).unwrap();
                let (_, descriptor) = sink.finish().unwrap();
                file.finish(descriptor).unwrap();
            }
        }
        writer.finish().unwrap();
        bytes
    }

    #[test]
    fn reads_stored_and_deflated_files_and_synthesizes_folders() {
        let bytes = zip(&[
            ("a/nested.txt", b"compressed", CompressionMethod::DEFLATE),
            ("empty", b"", CompressionMethod::STORE),
        ]);
        let archive = open(xcmd_core::view::source::SeekableSource::new(
            xcmd_core::view::source::MemSource(bytes),
        ))
        .unwrap();
        let paths: Vec<_> = archive
            .entries()
            .map(|e| (e.path.as_str(), e.directory, e.size))
            .collect();
        assert_eq!(
            paths,
            [
                ("a", true, 0),
                ("a/nested.txt", false, 10),
                ("empty", false, 0)
            ]
        );
        let mut output = Vec::new();
        assert_eq!(
            archive.read_file("a/nested.txt", &mut output, 10).unwrap(),
            10
        );
        assert_eq!(output, b"compressed");
        assert!(archive
            .read_file("a/nested.txt", &mut Vec::new(), 9)
            .is_err());
        assert_eq!(archive.read_file("empty", &mut Vec::new(), 0).unwrap(), 0);
    }

    #[test]
    fn rejects_ambiguous_and_unsafe_paths() {
        let duplicate = zip(&[
            ("same", b"a", CompressionMethod::STORE),
            ("same", b"b", CompressionMethod::STORE),
        ]);
        assert!(open(Cursor::new(duplicate)).is_err());
        let conflict = zip(&[
            ("folder", b"a", CompressionMethod::STORE),
            ("folder/file", b"b", CompressionMethod::STORE),
        ]);
        assert!(open(Cursor::new(conflict)).is_err());
        let mut traversal = zip(&[("aa/outside", b"a", CompressionMethod::STORE)]);
        for i in (0..=traversal.len() - 10).rev() {
            if &traversal[i..i + 10] == b"aa/outside" {
                traversal[i..i + 10].copy_from_slice(b"../outside");
            }
        }
        assert!(open(Cursor::new(traversal)).is_err());
    }

    #[test]
    fn refuses_corrupt_entry_data() {
        let mut bytes = zip(&[("file", b"distinct-content", CompressionMethod::STORE)]);
        let offset = bytes
            .windows(b"distinct-content".len())
            .position(|window| window == b"distinct-content")
            .unwrap();
        bytes[offset] ^= 1;
        let archive = open(Cursor::new(bytes)).unwrap();
        assert!(archive.read_file("file", &mut Vec::new(), 100).is_err());
    }

    #[test]
    fn plans_nested_edits_without_modifying_the_source() {
        let archive = open(Cursor::new(zip(&[
            ("dir/child.txt", b"one", CompressionMethod::DEFLATE),
            ("other", b"two", CompressionMethod::STORE),
        ])))
        .unwrap();
        let mut plan = archive.edit();
        plan.add_directory("target").unwrap();
        plan.copy("dir", "target/copy").unwrap();
        plan.rename("dir/child.txt", "target/moved.txt").unwrap();
        plan.add_file("target/new.txt", 42).unwrap();
        plan.remove("other").unwrap();
        let entries: Vec<_> = plan
            .entries()
            .map(|e| (e.path.as_str(), e.origin.clone()))
            .collect();
        assert_eq!(
            entries,
            [
                ("dir", Origin::Directory),
                ("target", Origin::Directory),
                ("target/copy", Origin::ImplicitDirectory),
                (
                    "target/copy/child.txt",
                    Origin::Existing("dir/child.txt".into())
                ),
                ("target/moved.txt", Origin::Existing("dir/child.txt".into())),
                ("target/new.txt", Origin::File(42)),
            ]
        );
        assert!(archive.entries().any(|e| e.path == "other"));
    }

    #[test]
    fn failed_edits_do_not_change_the_plan() {
        let archive = open(Cursor::new(zip(&[(
            "a/file",
            b"x",
            CompressionMethod::STORE,
        )])))
        .unwrap();
        let mut plan = archive.edit();
        let before: Vec<_> = plan.entries().cloned().collect();
        assert!(plan.rename("a", "a/sub").is_err());
        assert!(plan.copy("a/file", "a/file").is_err());
        assert!(plan.add_file("../escape", 1).is_err());
        assert!(plan.add_file("missing/file", 1).is_err());
        assert!(plan.remove("missing").is_err());
        assert_eq!(plan.entries().cloned().collect::<Vec<_>>(), before);
    }

    #[test]
    fn rewrite_applies_edits_and_preserves_untouched_contents() {
        let mut source = zip(&[
            (
                "keep.txt",
                b"compressed content",
                CompressionMethod::DEFLATE,
            ),
            ("remove.txt", b"remove", CompressionMethod::STORE),
        ]);
        let end = source.len() - 22;
        source[end + 20..end + 22].copy_from_slice(&7u16.to_le_bytes());
        source.extend_from_slice(b"comment");
        let archive = open(Cursor::new(source.clone())).unwrap();
        let mut plan = archive.edit();
        plan.remove("remove.txt").unwrap();
        plan.add_directory("folder").unwrap();
        plan.add_file("folder/new.txt", 42).unwrap();
        let mut output = Cursor::new(Vec::new());
        archive
            .rewrite(&plan, &mut output, |id, sink| {
                assert_eq!(id, 42);
                sink.write_all(b"new content")
            })
            .unwrap();
        let replacement = output.into_inner();
        assert!(replacement.ends_with(b"comment"));
        let rewritten = open(Cursor::new(replacement.clone())).unwrap();
        let old_keep = archive.entries.get("keep.txt").unwrap().local_offset as usize;
        let old_next = archive.entries.get("remove.txt").unwrap().local_offset as usize;
        let new_keep = rewritten.entries.get("keep.txt").unwrap().local_offset as usize;
        assert_eq!(
            &source[old_keep..old_next],
            &replacement[new_keep..new_keep + old_next - old_keep]
        );
        let paths: Vec<_> = rewritten.entries().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["folder", "folder/new.txt", "keep.txt"]);
        let mut bytes = Vec::new();
        rewritten.read_file("keep.txt", &mut bytes, 100).unwrap();
        assert_eq!(bytes, b"compressed content");
        bytes.clear();
        rewritten
            .read_file("folder/new.txt", &mut bytes, 100)
            .unwrap();
        assert_eq!(bytes, b"new content");
    }

    #[test]
    fn rewrite_changes_times_permissions_and_hidden_of_existing_entries() {
        use xcmd_container::MetaChange;
        use xcmd_protocol::{ModeChange, ModeOp};
        let archive = open(Cursor::new(zip(&[
            ("dir/a.txt", b"alpha", CompressionMethod::DEFLATE),
            ("b.txt", b"beta", CompressionMethod::STORE),
        ])))
        .unwrap();
        let mut plan = archive.edit();
        let change = MetaChange {
            mtime: Some(1_700_000_000),
            mode: Some(ModeChange::same(ModeOp::Set(0o600))),
            hidden: Some(true),
        };
        // A folder only implied by its contents, with what is inside.
        plan.set_meta("dir", change, true).unwrap();
        plan.set_meta("b.txt", MetaChange { mtime: Some(1_600_000_000), ..Default::default() }, false).unwrap();
        let mut output = Cursor::new(Vec::new());
        archive.rewrite(&plan, &mut output, |_, _| unreachable!()).unwrap();
        let rewritten = open(Cursor::new(output.into_inner())).unwrap();
        let a = rewritten.entries.get("dir/a.txt").unwrap();
        assert_eq!((a.mtime, a.mode, a.hidden), (Some(1_700_000_000), Some(0o600), Some(true)));
        let dir = rewritten.entries.get("dir").unwrap();
        assert_eq!((dir.mtime, dir.hidden), (Some(1_700_000_000), Some(true)));
        let b = rewritten.entries.get("b.txt").unwrap();
        assert_eq!(b.mtime, Some(1_600_000_000));
        assert_eq!(b.hidden, Some(false), "untouched");
        let mut bytes = Vec::new();
        rewritten.read_file("dir/a.txt", &mut bytes, 100).unwrap();
        assert_eq!(bytes, b"alpha", "contents are copied as they were");
        // A relative change keeps the other bits.
        let mut plan = rewritten.edit();
        plan.set_meta("dir/a.txt", MetaChange { mode: Some(ModeChange::same(ModeOp::Change { add: 0o040, remove: 0 })), ..Default::default() }, false).unwrap();
        let mut output = Cursor::new(Vec::new());
        rewritten.rewrite(&plan, &mut output, |_, _| unreachable!()).unwrap();
        let again = open(Cursor::new(output.into_inner())).unwrap();
        let a = again.entries.get("dir/a.txt").unwrap();
        assert_eq!((a.mtime, a.mode, a.hidden), (Some(1_700_000_000), Some(0o640), Some(true)));
    }

    #[test]
    fn rewrite_rejects_wrong_plan_and_propagates_input_failure() {
        let bytes = zip(&[("file", b"original", CompressionMethod::STORE)]);
        let archive = open(Cursor::new(bytes.clone())).unwrap();
        let other = open(Cursor::new(bytes)).unwrap();
        let mut output = Cursor::new(Vec::new());
        assert!(archive
            .rewrite(&other.edit(), &mut output, |_, _| Ok(()))
            .is_err());
        assert!(output.get_ref().is_empty());
        let mut plan = archive.edit();
        plan.add_file("new", 1).unwrap();
        let error = archive
            .rewrite(&plan, &mut output, |_, _| {
                Err(io::Error::other("input failed"))
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "input failed");
        let mut original = Vec::new();
        archive.read_file("file", &mut original, 100).unwrap();
        assert_eq!(original, b"original");
    }

    #[test]
    fn rewrite_renames_and_copies_deflated_entries() {
        let archive = open(Cursor::new(zip(&[(
            "old.txt",
            b"contents",
            CompressionMethod::DEFLATE,
        )])))
        .unwrap();
        let mut plan = archive.edit();
        plan.copy("old.txt", "copy.txt").unwrap();
        plan.rename("old.txt", "new.txt").unwrap();
        let mut output = Cursor::new(Vec::new());
        archive
            .rewrite(&plan, &mut output, |_, _| unreachable!())
            .unwrap();
        let rewritten = open(Cursor::new(output.into_inner())).unwrap();
        for path in ["copy.txt", "new.txt"] {
            let mut bytes = Vec::new();
            rewritten.read_file(path, &mut bytes, 100).unwrap();
            assert_eq!(bytes, b"contents");
        }
    }

    #[test]
    fn rewrite_rejects_trailing_data_and_bad_descriptor() {
        let mut bytes = zip(&[("file", b"contents", CompressionMethod::DEFLATE)]);
        let mut trailing = bytes.clone();
        trailing.extend_from_slice(b"trailing");
        let archive = open(Cursor::new(trailing)).unwrap();
        assert!(archive
            .rewrite(&archive.edit(), &mut Cursor::new(Vec::new()), |_, _| Ok(()))
            .is_err());
        let descriptor = bytes
            .windows(4)
            .position(|w| w == [0x50, 0x4b, 0x07, 0x08])
            .unwrap();
        bytes[descriptor + 4] ^= 1;
        let archive = open(Cursor::new(bytes)).unwrap();
        let mut output = Cursor::new(Vec::new());
        assert!(archive
            .rewrite(&archive.edit(), &mut output, |_, _| Ok(()))
            .is_err());
        assert!(output.get_ref().is_empty());
    }

    #[test]
    fn rewrite_does_not_change_comment_encoding_when_renaming() {
        let mut bytes = zip(&[("file", b"contents", CompressionMethod::STORE)]);
        let central = bytes
            .windows(4)
            .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
            .unwrap();
        let end = bytes.len() - 22;
        bytes[7] &= !0x08;
        bytes[central + 9] &= !0x08;
        bytes[central + 32..central + 34].copy_from_slice(&1u16.to_le_bytes());
        let central_size = u32::from_le_bytes(bytes[end + 12..end + 16].try_into().unwrap());
        bytes[end + 12..end + 16].copy_from_slice(&(central_size + 1).to_le_bytes());
        bytes.insert(end, 0xff);
        let archive = open(Cursor::new(bytes)).unwrap();
        let mut ascii = archive.edit();
        ascii.rename("file", "other").unwrap();
        let mut output = Cursor::new(Vec::new());
        archive
            .rewrite(&ascii, &mut output, |_, _| unreachable!())
            .unwrap();
        let rewritten = open(Cursor::new(output.into_inner())).unwrap();
        let mut content = Vec::new();
        rewritten.read_file("other", &mut content, 100).unwrap();
        assert_eq!(content, b"contents");
        let mut unicode = archive.edit();
        unicode.rename("file", "č").unwrap();
        assert_eq!(
            archive
                .rewrite(
                    &unicode,
                    &mut Cursor::new(Vec::new()),
                    |_, _| unreachable!()
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn replaces_nested_archive_contents_and_preserves_entry_metadata() {
        let inner = zip(&[("old.txt", b"old", CompressionMethod::STORE)]);
        let replacement = zip(&[("new.txt", b"new", CompressionMethod::STORE)]);
        let mut bytes = zip(&[("inner.zip", &inner, CompressionMethod::DEFLATE)]);
        let central = bytes
            .windows(4)
            .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
            .unwrap();
        let end = bytes.len() - 22;
        bytes[10..14].copy_from_slice(&[0x21, 0x32, 0x45, 0x56]);
        bytes[central + 12..central + 16].copy_from_slice(&[0x21, 0x32, 0x45, 0x56]);
        bytes[central + 38..central + 42].copy_from_slice(&0x81a40000u32.to_le_bytes());
        bytes[central + 32..central + 34].copy_from_slice(&4u16.to_le_bytes());
        let central_size = u32::from_le_bytes(bytes[end + 12..end + 16].try_into().unwrap());
        bytes[end + 12..end + 16].copy_from_slice(&(central_size + 4).to_le_bytes());
        bytes.splice(end..end, b"note".iter().copied());
        let archive = open(Cursor::new(bytes.clone())).unwrap();
        let mut plan = archive.edit();
        plan.replace_file("inner.zip", 42).unwrap();
        let mut output = Cursor::new(Vec::new());
        archive
            .rewrite(&plan, &mut output, |id, sink| {
                assert_eq!(id, 42);
                sink.write_all(&replacement)
            })
            .unwrap();
        let result = output.into_inner();
        let rewritten = open(Cursor::new(result.clone())).unwrap();
        let mut inner_result = Vec::new();
        rewritten
            .read_file("inner.zip", &mut inner_result, 1_000_000)
            .unwrap();
        let inner = open(Cursor::new(inner_result)).unwrap();
        let mut content = Vec::new();
        inner.read_file("new.txt", &mut content, 100).unwrap();
        assert_eq!(content, b"new");
        let new_central = rewritten.entries.get("inner.zip").unwrap().central_offset as usize;
        assert_eq!(
            &bytes[central + 12..central + 16],
            &result[new_central + 12..new_central + 16]
        );
        assert_eq!(
            &bytes[central + 38..central + 42],
            &result[new_central + 38..new_central + 42]
        );
        assert_eq!(&bytes[end..end + 4], b"note");
        let extra_len = u16::from_le_bytes(result[new_central + 30..new_central + 32].try_into().unwrap()) as usize;
        assert_eq!(
            &result[new_central + 46 + "inner.zip".len() + extra_len..new_central + 50 + "inner.zip".len() + extra_len],
            b"note"
        );
        let mut original_inner = Vec::new();
        archive
            .read_file("inner.zip", &mut original_inner, 1_000_000)
            .unwrap();
        assert_ne!(original_inner, replacement);
    }

    #[test]
    fn rewrites_zip64_entries_and_can_edit_the_result_again() {
        let bytes = zip(&[("a", b"old", CompressionMethod::DEFLATE)]);
        let archive = open(Cursor::new(bytes)).unwrap();
        let mut plan = archive.edit();
        plan.replace_file("a", 0).unwrap();
        plan.add_file("new", 1).unwrap();
        let mut output = Cursor::new(Vec::new());
        archive.rewrite(&plan, &mut output, |id, sink| {
            sink.write_all(if id == 0 { b"replacement" } else { b"added" })
        }).unwrap();
        let bytes = output.into_inner();
        assert!(bytes.windows(4).any(|window| window == [0x50, 0x4b, 0x06, 0x06]));
        let archive = open(Cursor::new(bytes)).unwrap();
        let mut plan = archive.edit();
        plan.rename("a", "renamed").unwrap();
        plan.copy("new", "copy").unwrap();
        let mut output = Cursor::new(Vec::new());
        archive.rewrite(&plan, &mut output, |_, _| unreachable!()).unwrap();
        let archive = open(Cursor::new(output.into_inner())).unwrap();
        let mut contents = Vec::new();
        archive.read_file("renamed", &mut contents, 100).unwrap();
        assert_eq!(contents, b"replacement");
        contents.clear();
        archive.read_file("copy", &mut contents, 100).unwrap();
        assert_eq!(contents, b"added");
    }

    #[test]
    fn rewrites_zip64_entry_count_at_the_classic_limit() {
        let mut bytes = Vec::new();
        let mut writer = rawzip::ZipArchiveWriter::new(&mut bytes);
        for i in 0..u16::MAX {
            writer.new_dir(format!("d{i:05}/")).create().unwrap();
        }
        writer.finish().unwrap();
        let archive = open(Cursor::new(bytes)).unwrap();
        assert_eq!(archive.entries().count(), u16::MAX as usize);
        let mut plan = archive.edit();
        plan.add_directory("additional").unwrap();
        let mut output = Cursor::new(Vec::new());
        archive.rewrite(&plan, &mut output, |_, _| unreachable!()).unwrap();
        let archive = open(Cursor::new(output.into_inner())).unwrap();
        assert_eq!(archive.entries().count(), u16::MAX as usize + 1);
        assert!(archive.entries().any(|entry| entry.path == "additional"));
    }

    #[test]
    #[ignore = "streams more than 4 GiB through the ZIP writer"]
    fn rewrites_payloads_and_offsets_past_four_gib() {
        #[derive(Default)]
        struct Sparse {
            position: u64,
            length: u64,
            writes: BTreeMap<u64, Vec<u8>>,
        }
        impl Write for Sparse {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if data.iter().any(|byte| *byte != 0) {
                    self.writes.insert(self.position, data.to_vec());
                }
                self.position += data.len() as u64;
                self.length = self.length.max(self.position);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> { Ok(()) }
        }
        impl Read for Sparse {
            fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
                let count = self.length.saturating_sub(self.position).min(data.len() as u64) as usize;
                data[..count].fill(0);
                let end = self.position + count as u64;
                for (&start, bytes) in self.writes.range(..end) {
                    let from = start.max(self.position);
                    let to = (start + bytes.len() as u64).min(end);
                    if from < to {
                        data[(from - self.position) as usize..(to - self.position) as usize]
                            .copy_from_slice(&bytes[(from - start) as usize..(to - start) as usize]);
                    }
                }
                self.position = end;
                Ok(count)
            }
        }
        impl Seek for Sparse {
            fn seek(&mut self, from: io::SeekFrom) -> io::Result<u64> {
                let position = match from {
                    io::SeekFrom::Start(value) => Some(value),
                    io::SeekFrom::Current(value) => self.position.checked_add_signed(value),
                    io::SeekFrom::End(value) => self.length.checked_add_signed(value),
                }.ok_or_else(|| invalid("invalid sparse seek"))?;
                self.position = position;
                Ok(position)
            }
        }
        let archive = open(Cursor::new(zip(&[]))).unwrap();
        let mut plan = archive.edit();
        // Stored, so that the data itself goes past 4 GiB.
        plan.set_options(xcmd_protocol::ContainerOptions {
            level: Some(xcmd_protocol::level::STORE.into()),
            comment: None,
        });
        plan.add_file("a-large", 0).unwrap();
        plan.add_file("b-small", 1).unwrap();
        let mut output = Sparse::default();
        let zeros = vec![0; 1024 * 1024];
        archive.rewrite(&plan, &mut output, |id, sink| {
            if id == 0 {
                for _ in 0..4096 {
                    sink.write_all(&zeros)?;
                }
                Ok(())
            } else {
                sink.write_all(b"small")
            }
        }).unwrap();
        let archive = open(output).unwrap();
        let large = archive.entries().find(|entry| entry.path == "a-large").unwrap();
        assert_eq!(large.size, 1u64 << 32);
        assert!(archive.entries().find(|entry| entry.path == "b-small").unwrap().local_offset > u32::MAX as u64);
        let mut small = Vec::new();
        archive.read_file("b-small", &mut small, 100).unwrap();
        assert_eq!(small, b"small");
        let mut plan = archive.edit();
        plan.remove("a-large").unwrap();
        let mut output = Cursor::new(Vec::new());
        archive.rewrite(&plan, &mut output, |_, _| unreachable!()).unwrap();
        let rewritten = open(Cursor::new(output.into_inner())).unwrap();
        small.clear();
        rewritten.read_file("b-small", &mut small, 100).unwrap();
        assert_eq!(small, b"small");
    }

    #[test]
    fn replacement_rejects_unsupported_metadata_and_invalid_targets() {
        let mut bytes = zip(&[("folder/file", b"old", CompressionMethod::STORE)]);
        let central = bytes
            .windows(4)
            .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
            .unwrap();
        let end = bytes.len() - 22;
        bytes[central + 30..central + 32].copy_from_slice(&4u16.to_le_bytes());
        let size = u32::from_le_bytes(bytes[end + 12..end + 16].try_into().unwrap());
        bytes[end + 12..end + 16].copy_from_slice(&(size + 4).to_le_bytes());
        bytes.splice(end..end, [0x55, 0x55, 0, 0]);
        let archive = open(Cursor::new(bytes)).unwrap();
        let mut plan = archive.edit();
        assert!(plan.replace_file("missing", 1).is_err());
        assert!(plan.replace_file("folder", 1).is_err());
        plan.replace_file("folder/file", 1).unwrap();
        let error = archive
            .rewrite(&plan, &mut Cursor::new(Vec::new()), |_, sink| {
                sink.write_all(b"new")
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        let mut original = Vec::new();
        archive
            .read_file("folder/file", &mut original, 100)
            .unwrap();
        assert_eq!(original, b"old");
    }

    #[test]
    fn replacement_handles_empty_data_and_propagates_input_failure() {
        let archive = open(Cursor::new(zip(&[(
            "file",
            b"old",
            CompressionMethod::DEFLATE,
        )])))
        .unwrap();
        let mut plan = archive.edit();
        plan.replace_file("file", 1).unwrap();
        let mut output = Cursor::new(Vec::new());
        archive.rewrite(&plan, &mut output, |_, _| Ok(())).unwrap();
        let rewritten = open(Cursor::new(output.into_inner())).unwrap();
        let mut data = Vec::new();
        rewritten.read_file("file", &mut data, 100).unwrap();
        assert!(data.is_empty());

        let error = archive
            .rewrite(&plan, &mut Cursor::new(Vec::new()), |_, sink| {
                sink.write_all(b"partial")?;
                Err(io::Error::other("source failed"))
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "source failed");
        let mut original = Vec::new();
        archive.read_file("file", &mut original, 100).unwrap();
        assert_eq!(original, b"old");

        struct FailingOutput(Cursor<Vec<u8>>);
        impl Write for FailingOutput {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.0.position() >= 34 {
                    return Err(io::Error::other("destination failed"));
                }
                self.0.write(data)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.0.flush()
            }
        }
        impl Seek for FailingOutput {
            fn seek(&mut self, position: io::SeekFrom) -> io::Result<u64> {
                self.0.seek(position)
            }
        }
        let error = archive
            .rewrite(
                &plan,
                &mut FailingOutput(Cursor::new(Vec::new())),
                |_, sink| sink.write_all(b"new"),
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "destination failed");
    }
}
