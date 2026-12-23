//! ISO 9660 (with Rock Ridge and Joliet) and UDF disc images, read-only.
//!
//! An image is indexed once when it is opened: its directories are read
//! and every file's extents are kept, so reading a file is a copy of those
//! byte ranges. UDF wins where an image has both (as DVD, Blu-ray and
//! Windows install images do); otherwise Rock Ridge names and permissions,
//! then Joliet names, then plain ISO 9660 names.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Mutex;

use xcmd_container::Source;

mod iso9660;
mod provider;
mod udf;

pub use provider::{info as plugin_info, run};

/// The sector size of the images read (CD, DVD and Blu-ray alike).
const SECTOR: u64 = 2048;
/// At most this many entries in an image.
const MAX_ENTRIES: usize = 1_000_000;
/// At most this many bytes in one directory.
const MAX_DIRECTORY: u64 = 64 * 1024 * 1024;
/// Folders at most this deep.
const MAX_DEPTH: usize = 256;

/// A byte range of the image holding part of a file, or a range the image
/// leaves unrecorded (read as zeros).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Extent {
    offset: u64,
    length: u64,
    recorded: bool,
}

#[derive(Clone, Debug)]
enum Data {
    Extents(Vec<Extent>),
    /// Small UDF files kept in their file entry.
    Inline(Vec<u8>),
}

/// An item as a file system of the image describes it.
#[derive(Clone, Debug)]
struct Node {
    /// Relative to the root, `/`-separated.
    path: String,
    directory: bool,
    size: u64,
    data: Data,
    link: bool,
    /// A regular file (not a device, socket or other special file).
    regular: bool,
    mtime: Option<i64>,
    mode: Option<u32>,
    hidden: Option<bool>,
}

pub struct Archive {
    source: Mutex<Box<dyn Source>>,
    entries: BTreeMap<String, Node>,
    /// The file system read: `UDF`, `Rock Ridge`, `Joliet` or `ISO 9660`.
    pub format: &'static str,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn unsupported(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message.into())
}

fn read_at(source: &mut dyn Source, offset: u64, length: usize) -> io::Result<Vec<u8>> {
    source.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0; length];
    source.read_exact(&mut bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            invalid("The disc image ends early")
        } else {
            error
        }
    })?;
    Ok(bytes)
}

fn u16_le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("four bytes"))
}

fn u64_le(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("eight bytes"))
}

/// Days from 1970-01-01 to a date of the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Unix seconds of a local date and time `offset_minutes` east of UTC;
/// None for a date that isn't one.
fn unix_time(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64, offset_minutes: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset_minutes * 60)
}

/// A name as an entry of a `/`-separated path: None for names that can't
/// be one (empty, `.`, `..`); separators and NULs become `_`.
fn entry_name(name: &str) -> Option<String> {
    let name: String = name.chars().map(|c| if matches!(c, '/' | '\\' | '\0') { '_' } else { c }).collect();
    (!name.is_empty() && name != "." && name != "..").then_some(name)
}

/// Opens a disc image: indexes its directories.
pub fn open(source: impl Source + 'static) -> io::Result<Archive> {
    let mut source: Box<dyn Source> = Box::new(source);
    let found = iso9660::descriptors(&mut *source)?;
    let mut udf_error = None;
    let (nodes, format) = if found.nsr {
        match udf::read(&mut *source) {
            Ok(nodes) => (nodes, "UDF"),
            Err(error) if found.primary.is_some() => {
                udf_error = Some(error);
                iso9660::read(&mut *source, &found)?
            }
            Err(error) => return Err(error),
        }
    } else if found.primary.is_some() {
        iso9660::read(&mut *source, &found)?
    } else {
        return Err(invalid("Not an ISO 9660 or UDF disc image"));
    };
    if let Some(error) = udf_error {
        // The ISO 9660 view is what can be read.
        eprintln!("xcmd-plugin-iso: UDF not read ({error}); showing {format}");
    }
    let mut entries = BTreeMap::new();
    // Folders known only from their contents so far.
    let mut implicit = HashSet::new();
    for node in nodes {
        for (index, _) in node.path.match_indices('/') {
            let parent = &node.path[..index];
            if !entries.contains_key(parent) {
                implicit.insert(parent.to_owned());
                entries.insert(parent.to_owned(), Node {
                    path: parent.to_owned(),
                    directory: true,
                    size: 0,
                    data: Data::Extents(Vec::new()),
                    link: false,
                    regular: false,
                    mtime: None,
                    mode: None,
                    hidden: None,
                });
            }
        }
        // The first of two items of one name wins (two versions of a
        // file, or names that differ only where they were replaced).
        if entries.contains_key(&node.path) && !(node.directory && implicit.remove(&node.path)) {
            continue;
        }
        entries.insert(node.path.clone(), node);
    }
    Ok(Archive { source: Mutex::new(source), entries, format })
}

impl Archive {
    pub fn read_file(&self, path: &str, output: &mut dyn Write, limit: u64) -> io::Result<u64> {
        let node = self
            .entries
            .get(path)
            .filter(|node| !node.directory)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "File not found in the disc image"))?;
        if node.link || !node.regular {
            return Err(unsupported("Links and special files of disc images can't be read"));
        }
        if node.size > limit {
            return Err(invalid("The file exceeds the read limit"));
        }
        match &node.data {
            Data::Inline(bytes) => {
                output.write_all(bytes)?;
                Ok(bytes.len() as u64)
            }
            Data::Extents(extents) => {
                let mut source = self.source.lock().map_err(|_| io::Error::other("Disc image lock failed"))?;
                let mut left = node.size;
                for extent in extents {
                    let length = extent.length.min(left);
                    if length == 0 {
                        break;
                    }
                    if extent.recorded {
                        source.seek(SeekFrom::Start(extent.offset))?;
                        let copied = io::copy(&mut (&mut *source).take(length), output)?;
                        if copied != length {
                            return Err(invalid("The disc image ends early"));
                        }
                    } else {
                        io::copy(&mut io::repeat(0).take(length), output)?;
                    }
                    left -= length;
                }
                if left != 0 {
                    return Err(invalid("A file of the disc image is shorter than its size"));
                }
                Ok(node.size)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(unix_time(2023, 11, 14, 22, 13, 20, 0), Some(1_700_000_000));
        assert_eq!(unix_time(2023, 11, 14, 23, 13, 20, 60), Some(1_700_000_000));
        assert_eq!(unix_time(2023, 0, 14, 22, 13, 20, 0), None);
    }

    #[test]
    fn names() {
        assert_eq!(entry_name("a/b\\c").as_deref(), Some("a_b_c"));
        assert_eq!(entry_name(".."), None);
        assert_eq!(entry_name(""), None);
    }
}
