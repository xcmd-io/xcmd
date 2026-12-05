//! New archives and compression through the container transaction, as the
//! provider runs it: an empty source, `add_file` / `mkdir` with metadata,
//! and `options.level`.

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::atomic::AtomicBool;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use xcmd_container::Staging;
use xcmd_protocol::{level, ContainerChange, ContainerOptions, EntryMeta};

const EMPTY_ZIP: [u8; 22] = [0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

fn rewrite(source: Vec<u8>, changes: Vec<ContainerChange>, inputs: &[&[u8]], level: Option<&str>) -> std::io::Result<Vec<u8>> {
    let archive = xcmd_plugin_zip::open(Cursor::new(source))?;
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

fn u16_at(b: &[u8], at: usize) -> u16 { u16::from_le_bytes([b[at], b[at + 1]]) }
fn u32_at(b: &[u8], at: usize) -> u32 { u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) }

#[derive(Debug)]
struct Central {
    name: String,
    made_by: u16,
    method: u16,
    time: u16,
    date: u16,
    compressed: u32,
    size: u32,
    external: u32,
    extra: Vec<u8>,
}

/// The central directory of an archive without ZIP64 end records.
fn central(bytes: &[u8]) -> Vec<Central> {
    let end = bytes.len() - 22;
    assert_eq!(u32_at(bytes, end), 0x06054b50);
    let count = u16_at(bytes, end + 10) as usize;
    let mut at = u32_at(bytes, end + 16) as usize;
    let mut out = Vec::new();
    for _ in 0..count {
        assert_eq!(u32_at(bytes, at), 0x02014b50);
        let (n, e, c) = (u16_at(bytes, at + 28) as usize, u16_at(bytes, at + 30) as usize, u16_at(bytes, at + 32) as usize);
        out.push(Central {
            name: String::from_utf8(bytes[at + 46..at + 46 + n].to_vec()).unwrap(),
            made_by: u16_at(bytes, at + 4),
            method: u16_at(bytes, at + 10),
            time: u16_at(bytes, at + 12),
            date: u16_at(bytes, at + 14),
            compressed: u32_at(bytes, at + 20),
            size: u32_at(bytes, at + 24),
            external: u32_at(bytes, at + 38),
            extra: bytes[at + 46 + n..at + 46 + n + e].to_vec(),
        });
        at += 46 + n + e + c;
    }
    out
}

/// The ZIP64 sizes (uncompressed, compressed) and `UT` time in `extra`.
fn extra_fields(extra: &[u8]) -> (Option<(u64, u64)>, Option<i32>) {
    let (mut sizes, mut time, mut at) = (None, None, 0);
    while at < extra.len() {
        let (id, len) = (u16_at(extra, at), u16_at(extra, at + 2) as usize);
        let data = &extra[at + 4..at + 4 + len];
        match id {
            1 if len >= 16 => sizes = Some((u64::from_le_bytes(data[..8].try_into().unwrap()), u64::from_le_bytes(data[8..16].try_into().unwrap()))),
            0x5455 => {
                assert_eq!(data[0] & 1, 1);
                time = Some(i32::from_le_bytes(data[1..5].try_into().unwrap()));
            }
            _ => {}
        }
        at += 4 + len;
    }
    (sizes, time)
}

fn read(bytes: &[u8], path: &str) -> Vec<u8> {
    let archive = xcmd_plugin_zip::open(Cursor::new(bytes.to_vec())).unwrap();
    let mut data = Vec::new();
    archive.read_file(path, &mut data, u64::MAX).unwrap();
    data
}

fn text(n: usize) -> Vec<u8> {
    (0..n).map(|i| b"the quick brown fox jumps over the lazy dog\n"[i % 44]).collect()
}

fn noise(n: usize) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    (0..n).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect()
}

#[test]
fn creates_a_new_archive_with_folders_times_and_modes() {
    let (readme, data) = (text(10_000), noise(5_000));
    let changes = vec![
        ContainerChange::Mkdir { path: "docs".into(), parents: false, meta: EntryMeta { mtime: Some(1_600_000_000), mode: Some(0o755), hidden: false } },
        ContainerChange::AddFile { path: "docs/readme.txt".into(), input: 0, meta: EntryMeta { mtime: Some(1_700_000_001), mode: Some(0o644), hidden: false } },
        ContainerChange::AddFile { path: "data.bin".into(), input: 1, meta: EntryMeta { mtime: Some(1_700_000_000), mode: None, hidden: true } },
        ContainerChange::Mkdir { path: "empty".into(), parents: false, meta: EntryMeta::default() },
    ];
    let bytes = rewrite(EMPTY_ZIP.to_vec(), changes, &[&readme, &data], None).unwrap();
    assert_eq!(read(&bytes, "docs/readme.txt"), readme);
    assert_eq!(read(&bytes, "data.bin"), data);
    let archive = xcmd_plugin_zip::open(Cursor::new(bytes.clone())).unwrap();
    let names: Vec<_> = archive.entries().map(|e| (e.path.clone(), e.directory)).collect();
    assert_eq!(names, [("data.bin".into(), false), ("docs".into(), true), ("docs/readme.txt".into(), false), ("empty".into(), true)]);

    let entries = central(&bytes);
    let by = |name: &str| entries.iter().find(|e| e.name == name).unwrap();
    // Text: deflated (Normal without a level), much smaller.
    let readme_entry = by("docs/readme.txt");
    assert_eq!(readme_entry.method, 8);
    let (sizes, time) = extra_fields(&readme_entry.extra);
    let (size, compressed) = sizes.unwrap();
    assert_eq!(size, 10_000);
    assert!(compressed < 1_000, "{compressed}");
    assert_eq!(time, Some(1_700_000_001));
    assert_eq!(readme_entry.made_by >> 8, 3);
    assert_eq!(readme_entry.external >> 16, 0o100644);
    assert_eq!(readme_entry.time & 0x1f, (readme_entry.time & 0x1f).min(29), "2-second steps");
    assert!(readme_entry.date >> 9 >= 2023 - 1980);
    // Noise: deflating doesn't help, so it is stored, as large as it is.
    let data_entry = by("data.bin");
    assert_eq!(data_entry.method, 0);
    assert_eq!(extra_fields(&data_entry.extra).0, Some((5_000, 5_000)));
    assert_eq!(data_entry.made_by >> 8, 0, "no mode: MS-DOS");
    assert_eq!(data_entry.external, 0x02, "hidden");
    // Folders: their own entries, with the folder attribute.
    let docs = by("docs/");
    assert_eq!((docs.method, docs.compressed, docs.size), (0, 0, 0));
    assert_eq!(docs.external, (0o040755 << 16) | 0x10);
    assert_eq!(extra_fields(&docs.extra).1, Some(1_600_000_000));
    assert_eq!(by("empty/").external, 0x10);

    // Adding to it keeps what's there, raw.
    let more = text(3_000);
    let changes = vec![ContainerChange::AddFile { path: "docs/more.txt".into(), input: 0, meta: EntryMeta::default() }];
    let again = rewrite(bytes.clone(), changes, &[&more], Some(level::FAST)).unwrap();
    assert_eq!(read(&again, "docs/readme.txt"), readme);
    assert_eq!(read(&again, "docs/more.txt"), more);
    let entries = central(&again);
    assert_eq!(entries.iter().find(|e| e.name == "docs/more.txt").unwrap().method, 8);
    let kept = entries.iter().find(|e| e.name == "docs/readme.txt").unwrap();
    assert_eq!((kept.method, kept.time, kept.date), (readme_entry.method, readme_entry.time, readme_entry.date));
}

#[test]
fn levels_choose_the_method_and_size() {
    let input = text(200_000);
    let size_at = |level| {
        let changes = vec![ContainerChange::AddFile { path: "a.txt".into(), input: 0, meta: EntryMeta::default() }];
        let bytes = rewrite(EMPTY_ZIP.to_vec(), changes, &[&input], Some(level)).unwrap();
        assert_eq!(read(&bytes, "a.txt"), input);
        let entry = &central(&bytes)[0];
        (entry.method, extra_fields(&entry.extra).0.unwrap().1)
    };
    assert_eq!(size_at(level::STORE), (0, 200_000));
    let (fast, normal, best) = (size_at(level::FAST), size_at(level::NORMAL), size_at(level::BEST));
    assert_eq!((fast.0, normal.0, best.0), (8, 8, 8));
    assert!(fast.1 < 20_000 && best.1 <= normal.1, "{fast:?} {normal:?} {best:?}");
}

#[test]
fn spools_large_entries_and_stores_empty_files() {
    // Over the 4 MiB in memory, compressible: spooled to disk.
    let big: Vec<u8> = (0..6 * 1024 * 1024u32).map(|i| (i / 4096) as u8).collect();
    let changes = vec![
        ContainerChange::AddFile { path: "big".into(), input: 0, meta: EntryMeta::default() },
        ContainerChange::AddFile { path: "empty".into(), input: 1, meta: EntryMeta::default() },
    ];
    let bytes = rewrite(EMPTY_ZIP.to_vec(), changes, &[&big, &[]], Some(level::NORMAL)).unwrap();
    assert_eq!(read(&bytes, "big"), big);
    assert_eq!(read(&bytes, "empty"), b"");
    let entries = central(&bytes);
    assert_eq!(entries[0].name, "big");
    assert_eq!(entries[0].method, 8);
    assert_eq!((entries[1].method, extra_fields(&entries[1].extra).0), (0, Some((0, 0))));
    // Incompressible and over 4 MiB: stored, read again.
    let noise = noise(5 * 1024 * 1024);
    let changes = vec![ContainerChange::AddFile { path: "noise".into(), input: 0, meta: EntryMeta::default() }];
    let bytes = rewrite(EMPTY_ZIP.to_vec(), changes, &[&noise], None).unwrap();
    assert_eq!(read(&bytes, "noise"), noise);
    assert_eq!(central(&bytes)[0].method, 0);
}

#[test]
fn times_out_of_range_are_clamped_and_unknown_levels_refused() {
    let changes = |mtime| vec![ContainerChange::AddFile { path: "f".into(), input: 0, meta: EntryMeta { mtime: Some(mtime), ..EntryMeta::default() } }];
    let old = rewrite(EMPTY_ZIP.to_vec(), changes(-86_400 * 365 * 100), &[b"x"], None).unwrap();
    let entry = &central(&old)[0];
    assert_eq!((entry.time, entry.date), (0, (1 << 5) | 1), "1980-01-01");
    assert_eq!(extra_fields(&entry.extra).1, None, "before 1901: no UT");
    let late = rewrite(EMPTY_ZIP.to_vec(), changes(4_102_444_800), &[b"x"], None).unwrap(); // 2100-01-01 UTC
    let year = 1980 + (central(&late)[0].date >> 9);
    assert!(year == 2099 || year == 2100, "{year}");
    assert_eq!(extra_fields(&central(&late)[0].extra).1, None, "after 2038: no UT");
    let later = rewrite(EMPTY_ZIP.to_vec(), changes(7_258_118_400), &[b"x"], None).unwrap(); // 2200
    assert_eq!(central(&later)[0].date, (127 << 9) | (12 << 5) | 31, "2107-12-31");
    let error = rewrite(EMPTY_ZIP.to_vec(), changes(0), &[b"x"], Some("ultra")).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn replacements_are_compressed_too() {
    let first = rewrite(
        EMPTY_ZIP.to_vec(),
        vec![ContainerChange::AddFile { path: "a.txt".into(), input: 0, meta: EntryMeta::default() }],
        &[b"old"],
        Some(level::STORE),
    ).unwrap();
    assert_eq!(central(&first)[0].method, 0);
    let new = text(50_000);
    let second = rewrite(
        first,
        vec![ContainerChange::ReplaceFile { path: "a.txt".into(), input: 0, expected: 1 }],
        &[&new, b"old"],
        None,
    ).unwrap();
    assert_eq!(read(&second, "a.txt"), new);
    let entry = &central(&second)[0];
    assert_eq!(entry.method, 8);
    let (size, compressed) = extra_fields(&entry.extra).0.unwrap();
    assert_eq!(size, 50_000);
    assert!(compressed < 5_000);
}

#[test]
fn created_entries_can_be_renamed() {
    let readme = text(20_000);
    let bytes = rewrite(
        EMPTY_ZIP.to_vec(),
        vec![
            ContainerChange::Mkdir { path: "Žltý".into(), parents: false, meta: EntryMeta { mtime: Some(1_700_000_000), mode: Some(0o755), hidden: false } },
            ContainerChange::AddFile { path: "Žltý/readme.txt".into(), input: 0, meta: EntryMeta { mtime: Some(1_700_000_000), mode: Some(0o600), hidden: false } },
            ContainerChange::AddFile { path: "noise".into(), input: 1, meta: EntryMeta::default() },
        ],
        &[&readme, &noise(3_000)],
        None,
    ).unwrap();
    let renamed = rewrite(
        bytes.clone(),
        vec![ContainerChange::Rename { from: "Žltý/readme.txt".into(), to: "Žltý/read-me.txt".into() }],
        &[],
        None,
    ).unwrap();
    assert_eq!(read(&renamed, "Žltý/read-me.txt"), readme);
}

#[test]
#[ignore = "deflates 4 GiB"]
fn deflates_more_than_four_gib() {
    // Through the plan directly, without staging 4 GiB of input.
    let archive = xcmd_plugin_zip::open(Cursor::new(EMPTY_ZIP.to_vec())).unwrap();
    let mut plan = archive.edit();
    plan.set_options(ContainerOptions { level: Some(level::FAST.into()), comment: None });
    plan.add_file("zeros", 0).unwrap();
    let mut output = Cursor::new(Vec::new());
    let zeros = vec![0u8; 1024 * 1024];
    archive.rewrite(&plan, &mut output, |_, sink| {
        for _ in 0..4097 {
            sink.write_all(&zeros)?;
        }
        Ok(())
    }).unwrap();
    let bytes = output.into_inner();
    assert!(bytes.len() < 50 * 1024 * 1024);
    let entry = &central(&bytes)[0];
    assert_eq!(entry.method, 8);
    assert_eq!(extra_fields(&entry.extra).0.unwrap().0, 4097 * 1024 * 1024);
    let archive = xcmd_plugin_zip::open(Cursor::new(bytes)).unwrap();
    struct Count(u64);
    impl std::io::Write for Count {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            assert!(data.iter().all(|b| *b == 0));
            self.0 += data.len() as u64;
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let mut count = Count(0);
    archive.read_file("zeros", &mut count, u64::MAX).unwrap();
    assert_eq!(count.0, 4097 * 1024 * 1024);
}
