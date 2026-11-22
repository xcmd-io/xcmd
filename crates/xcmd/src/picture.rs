//! Decoding images for the viewer's Image mode, on a thread of its own.
//!
//! Only the newest request is decoded: asking for another image while one
//! is being decoded drops what was waiting, so moving through a folder of
//! photos decodes the one the cursor stops on, not every one passed over.
//! Images larger than the GPU takes are scaled down (keeping their
//! proportions), and turned as their EXIF orientation says.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use eframe::egui::ColorImage;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
use xcmd_core::host::Waker;
use xcmd_core::view::source::{ByteSource, LocalFile};

/// Larger files are not decoded.
pub const MAX_FILE: u64 = 256 * 1024 * 1024;
/// Nor images with a side longer than this.
const MAX_SIDE: u32 = 32 * 1024;
/// Memory a decoder may use.
const MAX_ALLOC: u64 = 2 * 1024 * 1024 * 1024;

/// A decoded image.
pub struct Picture {
    /// What is shown (scaled down if it was too large).
    pub image: ColorImage,
    /// Its size in the file, in pixels (after turning it upright).
    pub width: u32,
    pub height: u32,
}

pub type Answer = Result<Picture, String>;

struct Job {
    source: Source,
    max_side: u32,
    reply: Sender<Answer>,
}

enum Source {
    File(PathBuf),
    Bytes(Vec<u8>),
}

#[derive(Default)]
struct Shared {
    job: Mutex<(Option<Job>, bool)>, // (waiting job, quit)
    cv: Condvar,
}

pub struct Decoder {
    shared: Arc<Shared>,
}

impl Decoder {
    pub fn new(waker: Waker) -> Self {
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        thread::Builder::new()
            .name("xcmd-image".into())
            .spawn(move || loop {
                let job = {
                    let mut guard = s.job.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if guard.1 {
                            return;
                        }
                        if let Some(job) = guard.0.take() {
                            break job;
                        }
                        guard = s.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                };
                let answer = match job.source {
                    Source::File(path) => decode_file(&path, job.max_side),
                    Source::Bytes(bytes) => decode_bytes(&bytes, job.max_side),
                };
                // Nobody waits for it any more if another one was asked for.
                if job.reply.send(answer).is_ok() {
                    waker();
                }
            })
            .expect("image thread");
        Decoder { shared }
    }

    /// Decodes `path`, scaled to at most `max_side` pixels a side. Replaces
    /// a request that hasn't started yet.
    pub fn decode(&self, path: PathBuf, max_side: u32) -> Receiver<Answer> {
        self.submit(Source::File(path), max_side)
    }

    pub fn decode_data(&self, bytes: Vec<u8>, max_side: u32) -> Receiver<Answer> {
        self.submit(Source::Bytes(bytes), max_side)
    }

    fn submit(&self, source: Source, max_side: u32) -> Receiver<Answer> {
        let (reply, rx) = mpsc::channel();
        let mut guard = self.shared.job.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = Some(Job { source, max_side, reply });
        self.shared.cv.notify_one();
        rx
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.shared.job.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
        self.shared.cv.notify_one();
    }
}

fn decode_file(path: &Path, max_side: u32) -> Answer {
    // Opened like the viewer opens files: it can still be renamed or deleted.
    let mut file = LocalFile::open(path).map_err(|e| e.to_string())?;
    if file.len() > MAX_FILE {
        return Err(format!("It is larger than {} MB", MAX_FILE / 1024 / 1024));
    }
    let mut bytes = vec![0; file.len() as usize];
    let n = file.read_at(0, &mut bytes).map_err(|e| e.to_string())?;
    bytes.truncate(n);
    decode_bytes(&bytes, max_side)
}

pub fn decode_bytes(bytes: &[u8], max_side: u32) -> Answer {
    let failed = |e: image::ImageError| match e {
        image::ImageError::Unsupported(_) => "This kind of image can't be shown".to_owned(),
        image::ImageError::Limits(_) => "The image is too large".to_owned(),
        e => format!("The image is damaged ({e})"),
    };
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|e| e.to_string())?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_ALLOC);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(failed)?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(failed)?;
    img.apply_orientation(orientation);
    let (width, height) = (img.width(), img.height());
    if width.max(height) > max_side {
        img = img.thumbnail(max_side, max_side);
    }
    let rgba = img.into_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Ok(Picture { image: ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()), width, height })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(w, h, |x, y| image::Rgba([(x % 256) as u8, (y % 256) as u8, 0, 255]));
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn decodes_and_scales_down() {
        let p = decode_bytes(&png(300, 200), 4096).unwrap();
        assert_eq!((p.width, p.height), (300, 200));
        assert_eq!(p.image.size, [300, 200]);
        let p = decode_bytes(&png(3000, 1000), 1500).unwrap();
        assert_eq!((p.width, p.height), (3000, 1000), "the size in the file");
        assert_eq!(p.image.size, [1500, 500], "scaled to fit, proportions kept");
        assert!(decode_bytes(b"not an image at all", 4096).is_err());
        let mut broken = png(50, 50);
        broken.truncate(60);
        assert!(decode_bytes(&broken, 4096).is_err());
        let decoder = Decoder::new(Arc::new(|| {}));
        let picture = decoder.decode_data(png(12, 8), 4096).recv_timeout(std::time::Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!((picture.width, picture.height), (12, 8));
    }

    #[test]
    fn the_newest_request_wins() {
        let dir = std::env::temp_dir().join(format!("xcmd-pictures-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths: Vec<_> = (0..20)
            .map(|i| {
                let p = dir.join(format!("{i}.png"));
                std::fs::write(&p, png(600, 400 + i)).unwrap();
                p
            })
            .collect();
        let d = Decoder::new(Arc::new(|| {}));
        let rxs: Vec<_> = paths.iter().map(|p| d.decode(p.clone(), 4096)).collect();
        let last = rxs.last().unwrap().recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();
        assert_eq!(last.height, 419);
        let answered = rxs.iter().filter(|rx| rx.try_recv().is_ok()).count();
        assert!(answered < 5, "the ones passed over are mostly skipped ({answered})");
        assert!(d.decode(dir.join("missing.png"), 4096).recv().unwrap().is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
