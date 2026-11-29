//! Shared compressed-stream container provider support.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use xcmd_container::{
    ArchiveEntry, ContainerArchive, EditPlan, EditableArchive, Origin, Output, Source, Staging,
};
use xcmd_protocol::{
    op, ColumnDef, ColumnType, ContainerRules, ContainerSignature, NameRules, PluginInfo,
    PROTOCOL_VERSION,
};

pub trait Codec: Send + Sync + 'static {
    const NAME: &'static str;
    const EXTENSIONS: &'static [&'static str];
    const PREFIX: &'static str;

    fn named_tar(name: &str) -> bool;
    fn decompress(source: Box<dyn Source>, output: &mut std::fs::File) -> io::Result<Self>
    where
        Self: Sized;
    fn compress(
        &self,
        output: &mut dyn Output,
        write_content: &mut dyn FnMut(&mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()>;
}

enum Content {
    Tar(xcmd_plugin_tar::Archive),
    Single {
        name: String,
        data: Mutex<std::fs::File>,
        size: u64,
        identity: Arc<()>,
    },
}

struct Archive<C> {
    content: Content,
    codec: C,
}

fn info<C: Codec>() -> PluginInfo {
    PluginInfo {
        name: C::NAME.into(),
        protocol: PROTOCOL_VERSION,
        sep: "/".into(),
        home: "/".into(),
        root_name: None,
        root_icon: None,
        columns: vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef::new("ext", "Ext", ColumnType::Ext),
            ColumnDef::new("size", "Size", ColumnType::Size),
        ],
        ops: vec![op::READ.into(), op::CONTAINER_REWRITE.into()],
        names: NameRules::basic("/"),
        local: false,
        container: Some(ContainerRules {
            extensions: C::EXTENSIONS
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
            signatures: vec![ContainerSignature { offset: 0, bytes: C::PREFIX.into() }],
        }),
    }
}

fn open<C: Codec>(name: &str, source: Box<dyn Source>) -> io::Result<Archive<C>> {
    let mut data = tempfile::tempfile()?;
    let codec = C::decompress(source, &mut data)?;
    let size = data.metadata()?.len();
    data.seek(SeekFrom::Start(0))?;
    let mut prefix = [0; 512];
    let count = size.min(prefix.len() as u64) as usize;
    data.read_exact(&mut prefix[..count])?;
    let lower = name.to_ascii_lowercase();
    let is_tar = C::named_tar(&lower) || (count >= 263 && &prefix[257..262] == b"ustar");
    let content = if is_tar {
        Content::Tar(xcmd_plugin_tar::open(data)?)
    } else {
        let name = name
            .rsplit_once('.')
            .map(|(stem, _)| stem)
            .filter(|stem| !stem.is_empty())
            .unwrap_or("content");
        if name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid compressed stream name",
            ));
        }
        Content::Single {
            name: name.to_owned(),
            data: Mutex::new(data),
            size,
            identity: Arc::new(()),
        }
    };
    Ok(Archive { content, codec })
}

impl<C: Codec> ContainerArchive for Archive<C> {
    type Staging = Staging;

    fn entries_from<'a>(&'a self, start: &str) -> Box<dyn Iterator<Item = ArchiveEntry<'a>> + 'a> {
        match &self.content {
            Content::Tar(archive) => archive.entries_from(start),
            Content::Single { name, size, .. } if name.as_str() >= start => {
                Box::new(std::iter::once(ArchiveEntry {
                    path: name,
                    directory: false,
                    size: *size,
                    link: false,
                    readable: true,
                }))
            }
            Content::Single { .. } => Box::new(std::iter::empty()),
        }
    }

    fn entry(&self, path: &str) -> Option<ArchiveEntry<'_>> {
        match &self.content {
            Content::Tar(archive) => archive.entry(path),
            Content::Single { name, size, .. } if name == path => Some(ArchiveEntry {
                path: name,
                directory: false,
                size: *size,
                link: false,
                readable: true,
            }),
            Content::Single { .. } => None,
        }
    }

    fn read_file(&self, path: &str, output: &mut dyn Write, limit: u64) -> io::Result<u64> {
        match &self.content {
            Content::Tar(archive) => archive.read_file(path, output, limit),
            Content::Single {
                name, data, size, ..
            } => {
                if path != name {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "Compressed file not found",
                    ));
                }
                if *size > limit {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Compressed file exceeds the read limit",
                    ));
                }
                let mut data = data
                    .lock()
                    .map_err(|_| io::Error::other("Compressed source lock failed"))?;
                data.seek(SeekFrom::Start(0))?;
                let count = io::copy(&mut (&mut *data).take(*size), output)?;
                if count != *size {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Incomplete compressed file",
                    ));
                }
                Ok(count)
            }
        }
    }
}

impl<C: Codec> Archive<C> {
    fn write_content(
        &self,
        plan: &EditPlan,
        mut output: &mut dyn Write,
        input: &mut dyn FnMut(u64, &mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        match &self.content {
            Content::Tar(archive) => archive.rewrite(plan, &mut output, input),
            Content::Single { name, identity, .. } => {
                if !plan.belongs_to(identity) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Edit plan belongs to another stream",
                    ));
                }
                let mut entries = plan.entries();
                let entry = entries.next().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        "A compressed stream must contain one file",
                    )
                })?;
                if entries.next().is_some() || entry.path != *name || entry.directory {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "A compressed stream must retain its single file",
                    ));
                }
                match &entry.origin {
                    Origin::Existing(original) if original == name => {
                        self.read_file(name, output, u64::MAX)?;
                        Ok(())
                    }
                    Origin::Replacement { original, source } if original == name => {
                        input(*source, output)
                    }
                    _ => Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "A compressed stream must retain its single file",
                    )),
                }
            }
        }
    }
}

impl<C: Codec> EditableArchive for Archive<C> {
    fn edit(&self) -> EditPlan {
        match &self.content {
            Content::Tar(archive) => archive.edit(),
            Content::Single { name, identity, .. } => EditPlan::from_entries(
                std::iter::once((name.as_str(), false, true)),
                identity.clone(),
            ),
        }
    }

    fn write_replacement(
        &self,
        plan: &EditPlan,
        output: &mut dyn Output,
        input: &mut dyn FnMut(u64, &mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        self.codec.compress(output, &mut |writer| {
            self.write_content(plan, writer, input)
        })
    }
}

pub fn main<C: Codec>() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let snapshot = args.next().map(PathBuf::from);
    if args.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected at most one archive snapshot path",
        ));
    }
    run::<C>(snapshot.as_deref())
}

pub fn run<C: Codec>(snapshot: Option<&Path>) -> io::Result<()> {
    let name = match std::env::var("XCMD_CONTAINER_NAME") {
        Ok(name) => name,
        Err(std::env::VarError::NotPresent) => "content".into(),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Container name is not Unicode",
            ))
        }
    };
    xcmd_container::run(snapshot, info::<C>(), move |source| {
        open::<C>(&name, source)
    })
}
