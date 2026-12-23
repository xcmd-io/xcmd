//! New 7z archives (Pack): an empty source, `add_file` / `mkdir` with
//! metadata, and `options.level`.

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::atomic::AtomicBool;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use sevenz_rust2::{ArchiveReader, EncoderMethod, Password};
use xcmd_container::Staging;
use xcmd_protocol::{level, ContainerChange, ContainerOptions, EntryMeta};

fn rewrite(source: Vec<u8>, changes: Vec<ContainerChange>, inputs: &[&[u8]], level: Option<&str>) -> std::io::Result<Vec<u8>> {
    let archive = xcmd_plugin_7z::open(Cursor::new(source))?;
    let options = ContainerOptions { level: level.map(str::to_owned), comment: None };
    let mut staging = Staging::new(changes, inputs.iter().map(|i| i.len() as u64).collect(), options)?;
    let mut offset = 0;
    for input in inputs {
        for chunk in input.chunks(1024 * 1024) {
            offset = staging.chunk(offset, &STANDARD.encode(chunk))?;
        }
    }
    let mut file = staging.rewrite(&archive, &AtomicBool::new(false))?;
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn add(path: &str, input: u64, mtime: Option<i64>) -> ContainerChange {
    ContainerChange::AddFile { path: path.into(), input, meta: EntryMeta { mtime, ..Default::default() } }
}

/// A file's name and contents.
type File = (String, Vec<u8>);

/// Each file, and the coders (method ids) of the first block.
fn contents(bytes: &[u8]) -> (Vec<File>, Vec<Vec<u8>>) {
    let mut reader = ArchiveReader::new(Cursor::new(bytes), Password::empty()).unwrap();
    let methods = reader.archive().blocks.first().map(|block| block.coders.iter().map(|c| c.encoder_method_id().to_vec()).collect()).unwrap_or_default();
    let mut files = Vec::new();
    reader
        .for_each_entries(|entry, data| {
            if entry.is_directory {
                return Ok(true);
            }
            let mut bytes = Vec::new();
            data.read_to_end(&mut bytes)?;
            files.push((entry.name.clone(), bytes));
            Ok(true)
        })
        .unwrap();
    files.sort();
    (files, methods)
}

#[test]
fn creates_a_7z_from_an_empty_snapshot() {
    let changes = vec![
        ContainerChange::Mkdir { path: "docs".into(), parents: true, meta: EntryMeta::default() },
        add("docs/a.txt", 0, Some(1_700_000_000)),
        add("b.txt", 1, None),
    ];
    let bytes = rewrite(Vec::new(), changes, &[b"alpha", b"beta beta"], None).unwrap();
    assert_eq!(&bytes[..6], b"7z\xbc\xaf\x27\x1c");
    let (files, methods) = contents(&bytes);
    assert_eq!(files, [("b.txt".to_owned(), b"beta beta".to_vec()), ("docs/a.txt".to_owned(), b"alpha".to_vec())]);
    assert_eq!(methods, [EncoderMethod::ID_LZMA2.to_vec()]);
    // The new archive opens again, keeping the time it was given.
    let archive = xcmd_plugin_7z::open(Cursor::new(bytes)).unwrap();
    let reader = ArchiveReader::new(Cursor::new(rewrite_back(&archive)), Password::empty()).unwrap();
    let files = &reader.archive().files;
    assert!(files.iter().any(|f| f.name == "docs" && f.is_directory));
    assert!(files.iter().find(|f| f.name == "docs/a.txt").unwrap().has_last_modified_date);
}

/// The archive written again without changes.
fn rewrite_back(archive: &xcmd_plugin_7z::Archive) -> Vec<u8> {
    let staging = Staging::new(vec![], vec![], ContainerOptions::default()).unwrap();
    let mut file = staging.rewrite(archive, &AtomicBool::new(false)).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    bytes
}

#[test]
fn levels_choose_copy_or_lzma2_presets() {
    let data: Vec<u8> = (0..100_000u32).map(|i| (i % 7) as u8).collect();
    let mut sizes = Vec::new();
    for level in [level::STORE, level::FAST, level::NORMAL, level::BEST] {
        let bytes = rewrite(Vec::new(), vec![add("data.bin", 0, None)], &[&data], Some(level)).unwrap();
        let (files, methods) = contents(&bytes);
        assert_eq!(files, [("data.bin".to_owned(), data.clone())]);
        let expected = if level == level::STORE { EncoderMethod::ID_COPY } else { EncoderMethod::ID_LZMA2 };
        assert_eq!(methods, [expected.to_vec()], "{level}");
        sizes.push(bytes.len());
    }
    assert!(sizes[0] > 100_000 && sizes[1] < 10_000, "{sizes:?}");
}

#[test]
fn an_unknown_level_is_refused() {
    assert!(rewrite(Vec::new(), vec![add("a", 0, None)], &[b"a"], Some("ultra")).is_err());
}

#[test]
fn an_empty_new_archive_is_a_valid_7z() {
    let bytes = rewrite(Vec::new(), vec![], &[], None).unwrap();
    let (files, _) = contents(&bytes);
    assert!(files.is_empty());
}
