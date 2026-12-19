//! XZ container provider.

use std::io::{self, Write};
use std::path::Path;

use lzma_rust2::{XzOptions, XzReader, XzWriter};
use xcmd_compressed::{level_setting, Codec, Settings};
use xcmd_container::{Output, Source};

struct Xz;

impl Codec for Xz {
    const NAME: &'static str = "XZ stream";
    const EXTENSIONS: &'static [&'static str] = &["xz", "txz"];
    const PREFIX: &'static str = "fd377a585a00";
    const SINGLE: &'static str = "xz";

    fn named_tar(name: &str) -> bool {
        name.ends_with(".tar.xz") || name.ends_with(".txz")
    }

    fn decompress(source: Box<dyn Source>, output: &mut std::fs::File) -> io::Result<Self> {
        let mut decoder = XzReader::new_mem_limit(source, true, 512 * 1024);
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
        let preset = level_setting(settings.level, 1, 6, 9)?;
        let mut encoder = XzWriter::new(output, XzOptions::with_preset(preset))?;
        write_content(&mut encoder)?;
        encoder.finish()?;
        Ok(())
    }
}

pub fn main() -> io::Result<()> {
    xcmd_compressed::main::<Xz>()
}

/// What the provider says in `hello`.
pub fn plugin_info() -> xcmd_compressed::ProviderInfo {
    xcmd_compressed::info::<Xz>()
}

pub fn run(snapshot: Option<&Path>) -> io::Result<()> {
    xcmd_compressed::run::<Xz>(snapshot)
}
