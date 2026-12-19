use rawzip::ReaderAt;
use std::io::{self, Cursor, Seek, SeekFrom, Write};
use std::path::Path;
use xcmd_container::{ArchiveEntry, ContainerArchive, EditPlan, EditableArchive, Output, Source, Staging};
use xcmd_protocol::{level, op, ColumnDef, ColumnType, NameRules, PluginInfo, PROTOCOL_VERSION};

use crate::Archive;

pub fn info() -> PluginInfo {
    PluginInfo {
        props: xcmd_container::props_decls(true, true, true),
        layouts: Vec::new(),
        root_item_icon: None,
        root_columns: Vec::new(),
        name: "ZIP archive".into(),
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
        container: Some(xcmd_protocol::ContainerRules {
            extensions: ["zip", "jar", "war", "ear", "apk", "aab", "cbz", "xpi"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            signatures: ["504b0304", "504b0506"]
                .into_iter()
                .map(|bytes| xcmd_protocol::ContainerSignature {
                    offset: 0,
                    bytes: bytes.into(),
                })
                .collect(),
            create: Some(xcmd_protocol::ContainerCreate {
                extensions: vec!["zip".into()],
                levels: [level::STORE, level::FAST, level::NORMAL, level::BEST]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                one_file: Vec::new(),
            }),
        }),
        package: Some("archives".into()),
        contribution: Some("zip".into()),
        roles: vec!["container".into()],
        actions: Vec::new(),
    }
}

fn visible(entry: &crate::Entry) -> ArchiveEntry<'_> {
    ArchiveEntry {
        path: &entry.path,
        directory: entry.directory,
        size: entry.size,
        link: false,
        mtime: entry.mtime,
        mode: entry.mode,
        hidden: entry.hidden,
        readable: !entry.directory
            && !entry.encrypted
            && matches!(
                entry.method,
                rawzip::CompressionMethod::STORE | rawzip::CompressionMethod::DEFLATE
            ),
    }
}

impl<R: ReaderAt + Send + Sync + 'static> ContainerArchive for Archive<R> {
    type Staging = Staging;

    fn entries_from<'a>(&'a self, start: &str) -> Box<dyn Iterator<Item = ArchiveEntry<'a>> + 'a> {
        Box::new(
            self.entries
                .range(start.to_owned()..)
                .map(|(_, entry)| visible(entry)),
        )
    }

    fn entry(&self, path: &str) -> Option<ArchiveEntry<'_>> {
        self.entries.get(path).map(visible)
    }

    fn read_file(&self, path: &str, output: &mut dyn Write, limit: u64) -> io::Result<u64> {
        self.read_file(path, output, limit)
    }
}

impl<R: ReaderAt + Send + Sync + 'static> EditableArchive for Archive<R> {
    fn edit(&self) -> EditPlan {
        self.edit()
    }

    fn write_replacement(
        &self,
        plan: &EditPlan,
        mut output: &mut dyn Output,
        input: &mut dyn FnMut(u64, &mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        self.rewrite(plan, &mut output, input)
    }
}

/// The end record of a ZIP with no entries.
pub(crate) const EMPTY_ZIP: [u8; 22] = [
    0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// An empty source is a new archive (`container.create`): it opens as a
/// ZIP with no entries.
fn open_or_new(mut source: Box<dyn Source>) -> io::Result<Box<dyn Source>> {
    if source.seek(SeekFrom::End(0))? == 0 {
        return Ok(Box::new(Cursor::new(EMPTY_ZIP.to_vec())));
    }
    source.seek(SeekFrom::Start(0))?;
    Ok(source)
}

pub fn run(snapshot: Option<&Path>) -> io::Result<()> {
    xcmd_container::run(snapshot, info(), |source| crate::open(open_or_new(source)?))
}
