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
use std::sync::{Arc, Condvar, Mutex, OnceLock};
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
    /// Parsed SVG, retained so zooming does not re-read the file.
    pub svg: Option<Arc<resvg::usvg::Tree>>,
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
    Svg(Arc<resvg::usvg::Tree>),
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
                    Source::Svg(tree) => rasterize_svg(tree, job.max_side),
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

    pub fn rasterize_svg(&self, tree: Arc<resvg::usvg::Tree>, side: u32) -> Receiver<Answer> {
        self.submit(Source::Svg(tree), side)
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
    if xcmd_core::view::detect::detect(bytes).image == Some("SVG") {
        return decode_svg(bytes, max_side);
    }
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
    Ok(Picture { image: ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()), width, height, svg: None })
}

fn decode_svg(bytes: &[u8], max_side: u32) -> Answer {
    // (The system's fonts are loaded once an image has text.)
    static FONTS: OnceLock<resvg::usvg::FontdbResolver> = OnceLock::new();
    let mut resolvers = resvg::usvg::Resolvers { font: FONTS.get_or_init(resvg::usvg::FontdbResolver::system), ..Default::default() };
    // SVGs from plugins must not read arbitrary files from the local machine.
    resolvers.image_href.resolve_string = Box::new(|_, _, _| None);
    let tree = Arc::new(resvg::usvg::Tree::from_data(bytes, &resvg::usvg::Options::default(), &resolvers)
        .map_err(|error| format!("The image is damaged ({error})"))?);
    let size = tree.size();
    if size.width() > MAX_SIDE as f32 || size.height() > MAX_SIDE as f32 || max_side == 0 {
        return Err("The image is too large".into());
    }
    let side = (size.width().max(size.height()).round().max(1.0) as u32).min(max_side);
    rasterize_svg(tree, side)
}

fn rasterize_svg(tree: Arc<resvg::usvg::Tree>, side: u32) -> Answer {
    if side == 0 {
        return Err("The image is too large".into());
    }
    let size = tree.size();
    let width = size.width().round().max(1.0) as u32;
    let height = size.height().round().max(1.0) as u32;
    let scale = side as f32 / size.width().max(size.height());
    let raster_width = (size.width() * scale).round().max(1.0) as u32;
    let raster_height = (size.height() * scale).round().max(1.0) as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(raster_width, raster_height)
        .ok_or_else(|| "The image is too large".to_owned())?;
    resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    Ok(Picture {
        image: ColorImage::from_rgba_premultiplied([raster_width as usize, raster_height as usize], pixmap.data()),
        width,
        height,
        svg: Some(tree),
    })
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
        assert_eq!(p.image.resolution(), [300, 200]);
        let p = decode_bytes(&png(3000, 1000), 1500).unwrap();
        assert_eq!((p.width, p.height), (3000, 1000), "the size in the file");
        assert_eq!(p.image.resolution(), [1500, 500], "scaled to fit, proportions kept");
        assert!(decode_bytes(b"not an image at all", 4096).is_err());
        let mut broken = png(50, 50);
        broken.truncate(60);
        assert!(decode_bytes(&broken, 4096).is_err());
        let decoder = Decoder::new(Arc::new(|| {}));
        let picture = decoder.decode_data(png(12, 8), 4096).recv_timeout(std::time::Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!((picture.width, picture.height), (12, 8));
    }

    #[test]
    fn renders_svg_with_transparency_and_scales() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="300" height="100"><rect width="300" height="100" fill="#ff0000" opacity="0.5"/></svg>"##;
        let picture = decode_bytes(svg, 150).unwrap();
        assert_eq!((picture.width, picture.height), (300, 100));
        assert_eq!(picture.image.resolution(), [150, 50]);
        let pixel = picture.image.pixels()[0];
        assert_eq!((pixel.r(), pixel.g(), pixel.b(), pixel.a()), (128, 0, 0, 128));
        let zoomed = rasterize_svg(picture.svg.unwrap(), 600).unwrap();
        assert_eq!((zoomed.width, zoomed.height), (300, 100));
        assert_eq!(zoomed.image.resolution(), [600, 200]);
        assert_eq!(zoomed.image.pixels()[0], pixel);
        assert!(decode_bytes(br#"<svg width="999999" height="1"/>"#, 4096).is_err());
        assert!(decode_bytes(br#"<svg width="10">"#, 4096).is_err());
    }

    #[test]
    fn an_svg_reads_no_files_here_not_even_through_one_inside_it() {
        use base64::Engine;
        let path = std::env::temp_dir().join(format!("xcmd-svg-secret-{}.png", std::process::id()));
        std::fs::write(&path, png(10, 10)).unwrap();
        let svg = |href: &str| format!(r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="{href}"/></svg>"#);
        let data = |mime: &str, bytes: &[u8]| format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes));
        let drawn = |svg: String| decode_bytes(svg.as_bytes(), 10).unwrap().image.pixels().iter().any(|p| p.a() > 0);
        assert!(drawn(svg(&data("image/png", &png(10, 10)))), "an image in it is drawn");
        let file = path.to_string_lossy().into_owned();
        assert!(!drawn(svg(&file)));
        assert!(!drawn(svg(&data("image/svg+xml", svg(&file).as_bytes()))));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn decodes_svg_from_a_local_file() {
        let path = std::env::temp_dir().join(format!("xcmd-svg-{}.svg", std::process::id()));
        std::fs::write(&path, br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 10"><path d="M0 0h20v10H0z"/></svg>"#).unwrap();
        let decoder = Decoder::new(Arc::new(|| {}));
        let picture = decoder.decode(path.clone(), 4096).recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();
        assert_eq!((picture.width, picture.height), (20, 10));
        std::fs::remove_file(path).unwrap();
        let zoomed = decoder.rasterize_svg(picture.svg.unwrap(), 100).recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();
        assert_eq!(zoomed.image.resolution(), [100, 50]);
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
