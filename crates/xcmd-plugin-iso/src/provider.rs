use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use xcmd_container::{ArchiveEntry, ContainerArchive, ContainerStaging};
use xcmd_protocol::{op, ColumnDef, ColumnType, ContainerChange, ContainerOptions, NameRules, PluginInfo, PROTOCOL_VERSION};

use crate::{Archive, Node};

/// The archives package's manifest: what this provider opens.
const ARCHIVES: &str = include_str!("../../../packages/archives/plugin.json");

pub fn info() -> PluginInfo {
    PluginInfo {
        props: xcmd_container::props_decls(false, true, true),
        layouts: Vec::new(),
        root_item_icon: None,
        root_columns: Vec::new(),
        name: "Disc image".into(),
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
        // Read-only: no `container_rewrite`.
        ops: vec![op::READ.into(), op::PROPS.into()],
        names: NameRules::basic("/"),
        local: false,
        container: Some(xcmd_protocol::manifest::container_rules(ARCHIVES, "iso")),
        package: Some("archives".into()),
        contribution: Some("iso".into()),
        roles: vec!["container".into()],
        actions: Vec::new(),
    }
}

fn visible(node: &Node) -> ArchiveEntry<'_> {
    ArchiveEntry {
        path: &node.path,
        directory: node.directory,
        size: node.size,
        link: node.link,
        readable: !node.directory && !node.link && node.regular,
        mtime: node.mtime,
        mode: node.mode,
        hidden: node.hidden,
    }
}

/// Disc images aren't rewritten: the provider doesn't announce
/// `container_rewrite`, and refuses one if asked anyway.
pub struct ReadOnly;

impl ContainerStaging<Archive> for ReadOnly {
    fn new(_: Vec<ContainerChange>, _: Vec<u64>, _: ContainerOptions) -> io::Result<Self> {
        Err(crate::unsupported("Disc images are read-only"))
    }
    fn chunk(&mut self, _: u64, _: &str) -> io::Result<u64> {
        Err(crate::unsupported("Disc images are read-only"))
    }
    fn rewrite(&self, _: &Archive, _: &AtomicBool) -> io::Result<File> {
        Err(crate::unsupported("Disc images are read-only"))
    }
}

impl ContainerArchive for Archive {
    type Staging = ReadOnly;

    fn entries_from<'a>(&'a self, start: &str) -> Box<dyn Iterator<Item = ArchiveEntry<'a>> + 'a> {
        Box::new(self.entries.range(start.to_owned()..).map(|(_, node)| visible(node)))
    }

    fn entry(&self, path: &str) -> Option<ArchiveEntry<'_>> {
        self.entries.get(path).map(visible)
    }

    fn read_file(&self, path: &str, output: &mut dyn Write, limit: u64) -> io::Result<u64> {
        self.read_file(path, output, limit)
    }
}

pub fn run(snapshot: Option<&Path>) -> io::Result<()> {
    xcmd_container::run(snapshot, info(), crate::open)
}
