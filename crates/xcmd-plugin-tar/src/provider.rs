use std::io::{self, Write};
use std::path::Path;

use xcmd_container::{
    ArchiveEntry, ContainerArchive, EditPlan, EditableArchive, Output, Staging,
};
use xcmd_protocol::{
    op, ColumnDef, ColumnType, ContainerCreate, ContainerRules, ContainerSignature, NameRules, PluginInfo,
    PROTOCOL_VERSION,
};

use crate::{Archive, Entry};

pub fn info() -> PluginInfo {
    PluginInfo {
        props: xcmd_container::props_decls(true, true, false),
        layouts: Vec::new(),
        root_item_icon: None,
        root_columns: Vec::new(),
        name: "TAR archive".into(),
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
            extensions: vec!["tar".into()],
            signatures: ["757374617200", "757374617220"]
                .into_iter()
                .map(|bytes| ContainerSignature {
                    offset: 257,
                    bytes: bytes.into(),
                })
                .collect(),
            create: Some(ContainerCreate {
                extensions: vec!["tar".into()],
                // Not compressed: no levels.
                levels: Vec::new(),
                one_file: Vec::new(),
            }),
        }),
        package: Some("archives".into()),
        contribution: Some("tar".into()),
        roles: vec!["container".into()],
        actions: Vec::new(),
    }
}

fn visible(entry: &Entry) -> ArchiveEntry<'_> {
    ArchiveEntry {
        path: &entry.path,
        directory: entry.directory,
        size: entry.size,
        link: entry.link,
        readable: entry
            .stored
            .as_ref()
            .is_some_and(|stored| stored.header.entry_type().is_file()),
        mtime: entry.stored.as_ref().and_then(|s| s.header.mtime().ok()).map(|t| t as i64),
        mode: entry.stored.as_ref().and_then(|s| s.header.mode().ok()).map(|m| m & 0o7777),
        hidden: None,
    }
}

impl ContainerArchive for Archive {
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

impl EditableArchive for Archive {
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
