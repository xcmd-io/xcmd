//! What a file is, judged from its first bytes: text (in which encoding) or
//! binary data.

use super::encoding::Encoding;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Text,
    Binary,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Detected {
    pub kind: Kind,
    /// For text; binary data is shown with Windows-1252 characters.
    pub encoding: Encoding,
    /// Length of the byte order mark the text starts with (not shown).
    pub bom: usize,
    /// An image format, by its signature ("PNG", "JPEG"…).
    pub image: Option<&'static str>,
}

/// How much of the start of a file `detect` looks at.
pub const SAMPLE: usize = 8 * 1024;

pub fn detect(head: &[u8]) -> Detected {
    let head = &head[..head.len().min(SAMPLE)];
    let text = |encoding, bom| Detected { kind: Kind::Text, encoding, bom, image: None };
    if head.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return text(Encoding::Utf8, 3);
    }
    if head.starts_with(&[0xFF, 0xFE]) {
        return text(Encoding::Utf16Le, 2);
    }
    if head.starts_with(&[0xFE, 0xFF]) {
        return text(Encoding::Utf16Be, 2);
    }
    let binary = Detected { kind: Kind::Binary, encoding: Encoding::Windows1252, bom: 0, image: image_format(head) };
    if binary.image.is_some() {
        return binary;
    }
    if let Some(e) = utf16_without_bom(head) {
        return text(e, 0);
    }
    if head.contains(&0) {
        return binary;
    }
    // Control characters other than tab, newlines, form feed and escape.
    let controls = head.iter().filter(|&&b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0C | 0x1B | 0x08)).count();
    if controls * 20 > head.len() {
        return binary;
    }
    match std::str::from_utf8(head) {
        Ok(_) => text(Encoding::Utf8, 0),
        // Cut off in the middle of a character at the end of the sample.
        Err(e) if e.error_len().is_none() => text(Encoding::Utf8, 0),
        Err(_) => text(Encoding::Windows1252, 0),
    }
}

/// UTF-16 text without a byte order mark: mostly ASCII, so every other byte
/// is zero, on one side only.
fn utf16_without_bom(head: &[u8]) -> Option<Encoding> {
    let pairs = head.len() / 2;
    if pairs < 4 {
        return None;
    }
    let (mut even, mut odd) = (0, 0);
    for p in head.chunks_exact(2) {
        even += usize::from(p[0] == 0);
        odd += usize::from(p[1] == 0);
    }
    if odd * 10 >= pairs * 4 && even * 20 < pairs {
        Some(Encoding::Utf16Le)
    } else if even * 10 >= pairs * 4 && odd * 20 < pairs {
        Some(Encoding::Utf16Be)
    } else {
        None
    }
}

/// The image format a file's signature belongs to.
pub fn image_format(head: &[u8]) -> Option<&'static str> {
    let starts = |s: &[u8]| head.starts_with(s);
    if starts(b"\x89PNG\r\n\x1a\n") {
        Some("PNG")
    } else if starts(&[0xFF, 0xD8, 0xFF]) {
        Some("JPEG")
    } else if starts(b"GIF87a") || starts(b"GIF89a") {
        Some("GIF")
    } else if head.len() >= 12 && starts(b"RIFF") && &head[8..12] == b"WEBP" {
        Some("WebP")
    } else if starts(b"BM") && head.len() >= 26 && head[6..10] == [0, 0, 0, 0] {
        Some("BMP")
    } else if starts(&[0, 0, 1, 0]) && head.len() >= 6 && head[4..6] != [0, 0] {
        Some("ICO")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_text_from_binary() {
        assert_eq!(detect(b"").kind, Kind::Text);
        let d = detect("hello\nwörld\n".as_bytes());
        assert_eq!((d.kind, d.encoding, d.bom), (Kind::Text, Encoding::Utf8, 0));
        let d = detect(b"\xEF\xBB\xBFhi");
        assert_eq!((d.encoding, d.bom), (Encoding::Utf8, 3));
        assert_eq!(detect(b"caf\xe9 au lait\n").encoding, Encoding::Windows1252);
        // Cut in the middle of "é" at the end of the sample: still UTF-8.
        let mut long = "é".repeat(SAMPLE / 2 + 10).into_bytes();
        long.insert(0, b'a');
        assert_eq!(detect(&long).encoding, Encoding::Utf8);
        assert_eq!(detect(b"MZ\x90\x00\x03\x00\x00\x00").kind, Kind::Binary);
        assert_eq!(detect(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]).kind, Kind::Binary);
    }

    #[test]
    fn finds_utf16() {
        let le: Vec<u8> = "Hello, world\r\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let d = detect(&le);
        assert_eq!((d.kind, d.encoding, d.bom), (Kind::Text, Encoding::Utf16Le, 0));
        let be: Vec<u8> = "Hello, world\r\n".encode_utf16().flat_map(u16::to_be_bytes).collect();
        assert_eq!(detect(&be).encoding, Encoding::Utf16Be);
        let d = detect(&[0xFF, 0xFE, b'h', 0]);
        assert_eq!((d.encoding, d.bom), (Encoding::Utf16Le, 2));
    }

    #[test]
    fn recognises_images() {
        assert_eq!(detect(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").image, Some("PNG"));
        assert_eq!(detect(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10]).image, Some("JPEG"));
        assert_eq!(detect(b"GIF89a\x01\x00").kind, Kind::Binary);
        assert_eq!(detect(b"RIFF\x10\0\0\0WEBPVP8 ").image, Some("WebP"));
        assert_eq!(detect(b"plain text").image, None);
    }
}
