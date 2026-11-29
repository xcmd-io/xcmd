//! Gzip container provider.

use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

use flate2::{Compression, GzBuilder, GzHeader};
use xcmd_compressed::Codec;
use xcmd_container::{Output, Source};

struct Gzip {
    header: GzHeader,
    rewrite_safe: bool,
}

impl Codec for Gzip {
    const NAME: &'static str = "Gzip stream";
    const EXTENSIONS: &'static [&'static str] = &["gz", "tgz"];
    const PREFIX: &'static str = "1f8b";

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

    fn compress(
        &self,
        output: &mut dyn Output,
        write_content: &mut dyn FnMut(&mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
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
        let mut encoder = builder.write(output, Compression::default());
        write_content(&mut encoder)?;
        encoder.finish()?;
        Ok(())
    }
}

pub fn main() -> io::Result<()> {
    xcmd_compressed::main::<Gzip>()
}

pub fn run(snapshot: Option<&Path>) -> io::Result<()> {
    xcmd_compressed::run::<Gzip>(snapshot)
}
