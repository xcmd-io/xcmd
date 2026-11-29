use rawzip::ReaderAt;
use std::io::{self, Write};
use std::path::Path;
use xcmd_container::{ArchiveEntry, ContainerArchive, EditPlan, EditableArchive, Output, Staging};
use xcmd_protocol::{op, ColumnDef, ColumnType, NameRules, PluginInfo, PROTOCOL_VERSION};

use crate::Archive;

pub fn info() -> PluginInfo {
    PluginInfo {
        name: "ZIP archive".into(),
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
        }),
    }
}

fn visible(entry: &crate::Entry) -> ArchiveEntry<'_> {
    ArchiveEntry {
        path: &entry.path,
        directory: entry.directory,
        size: entry.size,
        link: false,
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

pub fn run(snapshot: Option<&Path>) -> io::Result<()> {
    xcmd_container::run(snapshot, info(), crate::open)
}
