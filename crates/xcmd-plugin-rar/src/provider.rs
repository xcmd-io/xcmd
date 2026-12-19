use std::io::{self, Write};
use std::path::Path;

use xcmd_container::{
    ArchiveEntry, ContainerArchive, EditPlan, EditableArchive, Output, Staging,
};
use xcmd_protocol::{
    op, ColumnDef, ColumnType, ContainerRules, ContainerSignature, NameRules, PluginInfo,
    PROTOCOL_VERSION,
};

use crate::{Archive, Entry};

pub fn info() -> PluginInfo {
    PluginInfo {
        props: xcmd_container::props_decls(false, true, true),
        layouts: Vec::new(),
        root_item_icon: None,
        root_columns: Vec::new(),
        name: "RAR archive".into(),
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
        ops: vec![op::READ.into(), op::CONTAINER_REWRITE.into(), op::PROPS.into()],
        names: NameRules::basic("/"),
        local: false,
        container: Some(ContainerRules {
            extensions: vec!["rar".into()],
            signatures: vec![
                ContainerSignature {
                    offset: 0,
                    bytes: "52457e5e".into(),
                },
                ContainerSignature {
                    offset: 0,
                    bytes: "526172211a0700".into(),
                },
                ContainerSignature {
                    offset: 0,
                    bytes: "526172211a070100".into(),
                },
            ],
            create: None,
        }),
        package: Some("archives".into()),
        contribution: Some("rar".into()),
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
        readable: entry.readable,
        mtime: entry.mtime,
        mode: entry.mode,
        hidden: entry.hidden,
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
        output: &mut dyn Output,
        input: &mut dyn FnMut(u64, &mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        self.rewrite(plan, output, input)
    }
}

pub fn run(snapshot: Option<&Path>) -> io::Result<()> {
    xcmd_container::run(snapshot, info(), crate::open)
}
