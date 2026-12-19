//! Shared compressed-stream container provider support.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use xcmd_container::{
    ArchiveEntry, ContainerArchive, EditPlan, EditableArchive, Origin, Output, Source, Staging,
};
use xcmd_protocol::{
    level, op, ColumnDef, ColumnType, ContainerCreate, ContainerRules, ContainerSignature,
    NameRules, PluginInfo, PROTOCOL_VERSION,
};

pub trait Codec: Send + Sync + 'static {
    const NAME: &'static str;
    const EXTENSIONS: &'static [&'static str];
    const PREFIX: &'static str;
    /// The extension of a stream of one file (`gz`); `tar.` before it is a
    /// TAR in such a stream. Both are created (`container.create`).
    const SINGLE: &'static str;

    fn named_tar(name: &str) -> bool;
    fn decompress(source: Box<dyn Source>, output: &mut std::fs::File) -> io::Result<Self>
    where
        Self: Sized;
    /// A codec for a new stream (an empty snapshot).
    fn new_stream() -> Self
    where
        Self: Sized;
    fn compress(
        &self,
        output: &mut dyn Output,
        settings: &Settings<'_>,
        write_content: &mut dyn FnMut(&mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()>;
}

/// How a stream is written.
pub struct Settings<'a> {
    /// One of [`level`]; None: the codec's default.
    pub level: Option<&'a str>,
    /// A new stream of one file: its name and modification time (for
    /// formats whose header keeps them).
    pub file: Option<(&'a str, Option<i64>)>,
}

/// The codec's setting (`fast`, `normal`, `best`) for `level`; None is
/// `normal`.
pub fn level_setting(level: Option<&str>, fast: u32, normal: u32, best: u32) -> io::Result<u32> {
    match level {
        None | Some(level::NORMAL) => Ok(normal),
        Some(level::FAST) => Ok(fast),
        Some(level::BEST) => Ok(best),
        Some(other) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Unknown compression level \"{other}\""),
        )),
    }
}

enum Content {
    Tar(Box<xcmd_plugin_tar::Archive>),
    Single {
        name: String,
        data: Mutex<std::fs::File>,
        size: u64,
        identity: Arc<()>,
    },
    /// A new stream of one file, empty until that file is added.
    NewSingle { identity: Arc<()> },
}

struct Archive<C> {
    content: Content,
    codec: C,
}

pub use xcmd_protocol::PluginInfo as ProviderInfo;

/// What a codec's provider says in `hello`.
pub fn info<C: Codec>() -> PluginInfo {
    PluginInfo {
        props: xcmd_container::props_decls(true, true, false),
        layouts: Vec::new(),
        root_item_icon: None,
        root_columns: Vec::new(),
        name: C::NAME.into(),
        version: Some(option_env!("XCMD_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")).into()),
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
        ops: vec![op::READ.into(), op::CONTAINER_REWRITE.into(), op::PROPS.into(), op::CONTAINER_META.into()],
        names: NameRules::basic("/"),
        local: false,
        container: Some(ContainerRules {
            extensions: C::EXTENSIONS
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
            signatures: vec![ContainerSignature { offset: 0, bytes: C::PREFIX.into() }],
            create: Some(ContainerCreate {
                extensions: vec![format!("tar.{}", C::SINGLE), C::SINGLE.into()],
                levels: [level::FAST, level::NORMAL, level::BEST].into_iter().map(str::to_owned).collect(),
                one_file: vec![C::SINGLE.into()],
            }),
        }),
        package: Some("archives".into()),
        contribution: Some(C::SINGLE.into()),
        roles: vec!["container".into()],
        actions: Vec::new(),
    }
}

fn open<C: Codec>(name: &str, mut source: Box<dyn Source>) -> io::Result<Archive<C>> {
    // Empty: a new stream (`container.create`), of a TAR or of one file.
    if source.seek(SeekFrom::End(0))? == 0 {
        let content = if C::named_tar(&name.to_ascii_lowercase()) {
            Content::Tar(Box::new(xcmd_plugin_tar::open(tempfile::tempfile()?)?))
        } else {
            Content::NewSingle { identity: Arc::new(()) }
        };
        return Ok(Archive { content, codec: C::new_stream() });
    }
    source.seek(SeekFrom::Start(0))?;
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
        Content::Tar(Box::new(xcmd_plugin_tar::open(data)?))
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
                    mtime: None,
                    mode: None,
                    hidden: None,
                }))
            }
            Content::Single { .. } | Content::NewSingle { .. } => Box::new(std::iter::empty()),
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
                mtime: None,
                mode: None,
                hidden: None,
            }),
            Content::Single { .. } | Content::NewSingle { .. } => None,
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
            Content::NewSingle { .. } => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Compressed file not found",
            )),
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
                if entry.changed.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "A compressed file keeps no time or permissions of its own to change",
                    ));
                }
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
            Content::NewSingle { identity } => {
                if !plan.belongs_to(identity) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Edit plan belongs to another stream",
                    ));
                }
                let (_, id) = new_file(plan)?;
                input(id, output)
            }
        }
    }
}

/// The one file of a new single-file stream, and its input.
fn new_file(plan: &EditPlan) -> io::Result<(&xcmd_container::PlannedEntry, u64)> {
    let mut entries = plan.entries();
    match (entries.next(), entries.next()) {
        (Some(entry), None) => match entry.origin {
            Origin::File(id) if !entry.directory => Ok((entry, id)),
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "This kind of archive holds one file, not a folder",
            )),
        },
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "This kind of archive holds exactly one file",
        )),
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
            Content::NewSingle { identity } => {
                EditPlan::from_entries(std::iter::empty(), identity.clone())
            }
        }
    }

    fn write_replacement(
        &self,
        plan: &EditPlan,
        output: &mut dyn Output,
        input: &mut dyn FnMut(u64, &mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        let file = match &self.content {
            Content::NewSingle { .. } => {
                let (entry, _) = new_file(plan)?;
                Some((entry.path.as_str(), entry.meta.mtime))
            }
            _ => None,
        };
        let settings = Settings { level: plan.options().level.as_deref(), file };
        self.codec.compress(output, &settings, &mut |writer| {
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
