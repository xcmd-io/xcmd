//! Zstandard container provider.

use std::io::{self, BufReader, Write};
use std::path::Path;

use xcmd_compressed::{level_setting, Codec, Settings};
use xcmd_container::{Output, Source};

struct Zstd;

/// The largest window a stream may ask for (2 GiB, `zstd --long=31`); the
/// decoder refuses bigger ones instead of allocating them.
const WINDOW_LOG_MAX: u32 = 31;

impl Codec for Zstd {
    const NAME: &'static str = "Zstandard stream";
    const SINGLE: &'static str = "zst";

    fn named_tar(name: &str) -> bool {
        name.ends_with(".tar.zst") || name.ends_with(".tzst")
    }

    fn decompress(source: Box<dyn Source>, output: &mut std::fs::File) -> io::Result<Self> {
        // Reads every frame, and skips skippable ones.
        let mut decoder = zstd::stream::read::Decoder::with_buffer(BufReader::new(source))?;
        decoder.window_log_max(WINDOW_LOG_MAX)?;
        io::copy(&mut decoder, output)?;
        Ok(Self)
    }

    fn new_stream() -> Self {
        Self
    }

    fn compress(
        &self,
        output: &mut dyn Output,
        settings: &Settings<'_>,
        write_content: &mut dyn FnMut(&mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        // zstd's own default is 3; 19 is its best without --ultra.
        let level = level_setting(settings.level, 1, 3, 19)?;
        let mut encoder = zstd::stream::write::Encoder::new(output, level as i32)?;
        encoder.include_checksum(true)?;
        write_content(&mut encoder)?;
        encoder.finish()?;
        Ok(())
    }
}

pub fn main() -> io::Result<()> {
    xcmd_compressed::main::<Zstd>()
}

/// What the provider says in `hello`.
pub fn plugin_info() -> xcmd_compressed::ProviderInfo {
    xcmd_compressed::info::<Zstd>()
}

pub fn run(snapshot: Option<&Path>) -> io::Result<()> {
    xcmd_compressed::run::<Zstd>(snapshot)
}
