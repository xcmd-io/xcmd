//! Gzip container provider.

use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

use flate2::{Compression, GzBuilder, GzHeader};
use xcmd_compressed::{level_setting, Codec, Settings};
use xcmd_container::{Output, Source};

struct Gzip {
    header: GzHeader,
    rewrite_safe: bool,
}

impl Codec for Gzip {
    const NAME: &'static str = "Gzip stream";
    const EXTENSIONS: &'static [&'static str] = &["gz", "tgz"];
    const PREFIX: &'static str = "1f8b";
    const SINGLE: &'static str = "gz";

    fn named_tar(name: &str) -> bool {
        name.ends_with(".tar.gz") || name.ends_with(".tgz")
    }

    fn decompress(mut source: Box<dyn Source>, output: &mut std::fs::File) -> io::Result<Self> {
        let mut prefix = [0; 10];
        source.read_exact(&mut prefix)?;
        source.seek(SeekFrom::Start(0))?;
        let mut rewrite_safe = prefix[3] & 0x07 == 0;
        let mut buffered = BufReader::new(source);
        let header;
        {
            let mut decoder = flate2::bufread::GzDecoder::new(&mut buffered);
            io::copy(&mut decoder, &mut *output)?;
            header = decoder
                .header()
                .cloned()
                .ok_or_else(|| io::Error::other("Missing gzip header"))?;
        }
        if !buffered.fill_buf()?.is_empty() {
            rewrite_safe = false;
            let mut remaining = flate2::bufread::MultiGzDecoder::new(buffered);
            io::copy(&mut remaining, output)?;
        }
        Ok(Self {
            header,
            rewrite_safe,
        })
    }

    fn new_stream() -> Self {
        Self {
            header: GzHeader::default(),
            rewrite_safe: true,
        }
    }

    fn compress(
        &self,
        output: &mut dyn Output,
        settings: &Settings<'_>,
        write_content: &mut dyn FnMut(&mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        let level = Compression::new(level_setting(settings.level, 1, 6, 9)?);
        // A new stream of one file: its name and time in the header, as
        // gzip does.
        if let Some((name, mtime)) = settings.file {
            let mtime = mtime.and_then(|mtime| u32::try_from(mtime).ok()).unwrap_or(0);
            let mut encoder = GzBuilder::new()
                .filename(name.as_bytes().to_vec())
                .mtime(mtime)
                .write(output, level);
            write_content(&mut encoder)?;
            encoder.finish()?;
            return Ok(());
        }
        if !self.rewrite_safe {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Cannot safely rewrite this gzip stream's metadata or multiple members",
            ));
        }
        let mut builder = GzBuilder::new()
            .mtime(self.header.mtime())
            .operating_system(self.header.operating_system());
        if let Some(name) = self.header.filename() {
            builder = builder.filename(name.to_vec());
        }
        if let Some(comment) = self.header.comment() {
            builder = builder.comment(comment.to_vec());
        }
        let mut encoder = builder.write(output, level);
        write_content(&mut encoder)?;
        encoder.finish()?;
        Ok(())
    }
}

pub fn main() -> io::Result<()> {
    xcmd_compressed::main::<Gzip>()
}

/// What the provider says in `hello`.
pub fn plugin_info() -> xcmd_compressed::ProviderInfo {
    xcmd_compressed::info::<Gzip>()
}

pub fn run(snapshot: Option<&Path>) -> io::Result<()> {
    xcmd_compressed::run::<Gzip>(snapshot)
}
