//! bzip2 container provider.

use std::io::{self, BufReader, Write};
use std::path::Path;

use bzip2::bufread::MultiBzDecoder;
use bzip2::write::BzEncoder;
use bzip2::Compression;
use xcmd_compressed::{level_setting, Codec, Settings};
use xcmd_container::{Output, Source};

struct Bzip2;

impl Codec for Bzip2 {
    const NAME: &'static str = "bzip2 stream";
    const SINGLE: &'static str = "bz2";

    fn named_tar(name: &str) -> bool {
        name.ends_with(".tar.bz2") || name.ends_with(".tbz2") || name.ends_with(".tbz")
    }

    fn decompress(source: Box<dyn Source>, output: &mut std::fs::File) -> io::Result<Self> {
        // Several streams one after another (pbzip2, lbzip2) are one file.
        let mut decoder = MultiBzDecoder::new(BufReader::new(source));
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
        // Block sizes of 100 to 900 kB; bzip2's own default is the largest.
        let level = level_setting(settings.level, 1, 9, 9)?;
        let mut encoder = BzEncoder::new(output, Compression::new(level));
        write_content(&mut encoder)?;
        encoder.finish()?;
        Ok(())
    }
}

pub fn main() -> io::Result<()> {
    xcmd_compressed::main::<Bzip2>()
}

/// What the provider says in `hello`.
pub fn plugin_info() -> xcmd_compressed::ProviderInfo {
    xcmd_compressed::info::<Bzip2>()
}

pub fn run(snapshot: Option<&Path>) -> io::Result<()> {
    xcmd_compressed::run::<Bzip2>(snapshot)
}
