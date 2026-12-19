//! Reads the file version of Windows PE images (DLL, EXE, SYS, …).
//!
//! Pure Rust, works on every OS: we locate the `.rsrc` section and look for the
//! `VS_FIXEDFILEINFO` structure (signature `0xFEEF04BD`) inside it.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const HEADER_READ: u64 = 64 * 1024;
const MAX_RSRC: u64 = 64 * 1024 * 1024;
const FIXED_SIG: [u8; 4] = 0xFEEF_04BDu32.to_le_bytes();

fn u16le(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn u32le(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

/// Returns `"major.minor.build.revision"`, or `None` if the file is not a PE
/// image or has no version resource.
pub fn file_version(path: &Path) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let mut hdr = Vec::new();
    (&mut f).take(HEADER_READ).read_to_end(&mut hdr).ok()?;
    if hdr.get(0..2)? != b"MZ" {
        return None;
    }
    let pe = u32le(&hdr, 0x3C)? as usize;
    if hdr.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    let coff = pe + 4;
    let sections = u16le(&hdr, coff + 2)? as usize;
    let opt_size = u16le(&hdr, coff + 16)? as usize;
    let table = coff + 20 + opt_size;
    let (raw_size, raw_ptr) = (0..sections.min(96)).find_map(|i| {
        let s = table + i * 40;
        let name = hdr.get(s..s + 8)?;
        if name.starts_with(b".rsrc") {
            Some((u32le(&hdr, s + 16)?, u32le(&hdr, s + 20)?))
        } else {
            None
        }
    })?;
    f.seek(SeekFrom::Start(raw_ptr as u64)).ok()?;
    let mut rsrc = Vec::new();
    f.take((raw_size as u64).min(MAX_RSRC)).read_to_end(&mut rsrc).ok()?;
    find_fixed_file_info(&rsrc)
}

fn find_fixed_file_info(data: &[u8]) -> Option<String> {
    let mut i = 0;
    while i + 16 <= data.len() {
        // Cheap scan for the first signature byte, then verify.
        let off = data[i..].iter().position(|&b| b == FIXED_SIG[0])?;
        let p = i + off;
        if data.get(p..p + 4) == Some(&FIXED_SIG[..]) {
            let struc_version = u32le(data, p + 4)?;
            // dwStrucVersion is 0x00010000 in every real-world file.
            if struc_version >> 16 <= 1 {
                let ms = u32le(data, p + 8)?;
                let ls = u32le(data, p + 12)?;
                return Some(format!("{}.{}.{}.{}", ms >> 16, ms & 0xFFFF, ls >> 16, ls & 0xFFFF));
            }
        }
        i = p + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_signature() {
        let mut data = vec![0u8; 37];
        data.extend_from_slice(&FIXED_SIG);
        data.extend_from_slice(&0x0001_0000u32.to_le_bytes());
        data.extend_from_slice(&((10u32 << 16) | 2).to_le_bytes());
        data.extend_from_slice(&((19041u32 << 16) | 3636).to_le_bytes());
        assert_eq!(find_fixed_file_info(&data).as_deref(), Some("10.2.19041.3636"));
        assert_eq!(find_fixed_file_info(&[0xBD; 40]), None);
    }

    #[test]
    fn not_pe() {
        assert_eq!(file_version(Path::new(file!())), None);
    }

    #[test]
    fn synthetic_pe() {
        let img = test_image();
        let path = std::env::temp_dir().join(format!("xcmd-pe-test-{}.dll", std::process::id()));
        std::fs::write(&path, &img).unwrap();
        let got = file_version(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(got.as_deref(), Some("1.2.3.4"));
    }
}

/// A minimal PE image with a `.rsrc` section holding version 1.2.3.4.
#[cfg(test)]
pub(crate) fn test_image() -> Vec<u8> {
    let mut img = vec![0u8; 0x400];
    img[0..2].copy_from_slice(b"MZ");
    img[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    img[0x80..0x84].copy_from_slice(b"PE\0\0");
    let coff = 0x84;
    img[coff + 2..coff + 4].copy_from_slice(&1u16.to_le_bytes()); // 1 section
    img[coff + 16..coff + 18].copy_from_slice(&0xE0u16.to_le_bytes()); // optional header size
    let s = coff + 20 + 0xE0;
    img[s..s + 5].copy_from_slice(b".rsrc");
    img[s + 16..s + 20].copy_from_slice(&0x100u32.to_le_bytes()); // raw size
    img[s + 20..s + 24].copy_from_slice(&0x300u32.to_le_bytes()); // raw pointer
    let v = 0x300 + 0x40;
    img[v..v + 4].copy_from_slice(&FIXED_SIG);
    img[v + 4..v + 8].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    img[v + 8..v + 12].copy_from_slice(&((1u32 << 16) | 2).to_le_bytes());
    img[v + 12..v + 16].copy_from_slice(&((3u32 << 16) | 4).to_le_bytes());
    img
}
