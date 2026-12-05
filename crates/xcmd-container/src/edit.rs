use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use xcmd_protocol::{ContainerOptions, EntryMeta};

fn valid_path(name: &str) -> bool {
    !name.is_empty()
        && !name
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == ".." || p.contains(['\\', '\0']))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    Existing(String),
    Replacement { original: String, source: u64 },
    File(u64),
    Directory,
    ImplicitDirectory,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedEntry {
    pub path: String,
    pub directory: bool,
    pub origin: Origin,
    /// For new entries (`File`, `Directory`): what they keep of their
    /// source. Existing entries keep their own.
    pub meta: EntryMeta,
}

/// A checked set of changes; the original archive is never modified.
#[derive(Clone, Debug)]
pub struct EditPlan {
    entries: BTreeMap<String, PlannedEntry>,
    identity: Arc<()>,
    options: ContainerOptions,
}

impl EditPlan {
    pub fn from_entries<'a>(
        entries: impl Iterator<Item = (&'a str, bool, bool)>,
        identity: Arc<()>,
    ) -> Self {
        Self {
            identity,
            options: ContainerOptions::default(),
            entries: entries
                .map(|(path, directory, explicit)| {
                    let origin = if !explicit {
                        Origin::ImplicitDirectory
                    } else {
                        Origin::Existing(path.to_owned())
                    };
                    (
                        path.to_owned(),
                        PlannedEntry {
                            path: path.to_owned(),
                            directory,
                            origin,
                            meta: EntryMeta::default(),
                        },
                    )
                })
                .collect(),
        }
    }

    pub fn belongs_to(&self, identity: &Arc<()>) -> bool {
        Arc::ptr_eq(&self.identity, identity)
    }

    pub fn entries(&self) -> impl Iterator<Item = &PlannedEntry> {
        self.entries.values()
    }

    /// How the replacement is to be written (level, comment).
    pub fn options(&self) -> &ContainerOptions {
        &self.options
    }

    pub fn set_options(&mut self, options: ContainerOptions) {
        self.options = options;
    }

    fn destination(&self, path: &str) -> io::Result<()> {
        if !valid_path(path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid archive path",
            ));
        }
        if self.entries.contains_key(path) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Archive destination already exists",
            ));
        }
        if let Some((parent, _)) = path.rsplit_once('/') {
            if !self
                .entries
                .get(parent)
                .is_some_and(|entry| entry.directory)
            {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Archive destination folder not found",
                ));
            }
        }
        Ok(())
    }

    pub fn add_file(&mut self, path: &str, source: u64) -> io::Result<()> {
        self.add_file_with(path, source, EntryMeta::default())
    }

    pub fn add_file_with(&mut self, path: &str, source: u64, meta: EntryMeta) -> io::Result<()> {
        self.destination(path)?;
        self.entries.insert(
            path.to_owned(),
            PlannedEntry {
                path: path.to_owned(),
                directory: false,
                origin: Origin::File(source),
                meta,
            },
        );
        Ok(())
    }

    pub fn add_directory(&mut self, path: &str) -> io::Result<()> {
        self.add_directory_with(path, EntryMeta::default())
    }

    pub fn add_directory_with(&mut self, path: &str, meta: EntryMeta) -> io::Result<()> {
        self.destination(path)?;
        self.entries.insert(
            path.to_owned(),
            PlannedEntry {
                path: path.to_owned(),
                directory: true,
                origin: Origin::Directory,
                meta,
            },
        );
        Ok(())
    }

    /// Replaces a file's contents while retaining its existing metadata.
    pub fn replace_file(&mut self, path: &str, source: u64) -> io::Result<()> {
        let entry = self
            .entries
            .get_mut(path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Archive file not found"))?;
        if entry.directory {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cannot replace an archive folder as a file",
            ));
        }
        entry.origin = match &entry.origin {
            Origin::Existing(original) | Origin::Replacement { original, .. } => {
                Origin::Replacement {
                    original: original.clone(),
                    source,
                }
            }
            Origin::File(_) => Origin::File(source),
            Origin::Directory | Origin::ImplicitDirectory => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Archive file has a directory origin",
                ))
            }
        };
        Ok(())
    }

    pub fn remove(&mut self, path: &str) -> io::Result<()> {
        if !self.entries.contains_key(path) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Archive entry not found",
            ));
        }
        let prefix = format!("{path}/");
        self.entries
            .retain(|name, _| name != path && !name.starts_with(&prefix));
        self.preserve_empty_folders();
        Ok(())
    }

    fn preserve_empty_folders(&mut self) {
        let empty: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.origin == Origin::ImplicitDirectory)
            .filter(|(path, _)| {
                let prefix = format!("{path}/");
                !self
                    .entries
                    .range(prefix.clone()..)
                    .next()
                    .is_some_and(|(next, _)| next.starts_with(&prefix))
            })
            .map(|(path, _)| path.clone())
            .collect();
        for path in empty {
            self.entries.get_mut(&path).expect("existing folder").origin = Origin::Directory;
        }
    }

    pub fn copy(&mut self, from: &str, to: &str) -> io::Result<()> {
        self.transfer(from, to, false)
    }

    pub fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        self.transfer(from, to, true)
    }

    fn transfer(&mut self, from: &str, to: &str, moving: bool) -> io::Result<()> {
        let source = self
            .entries
            .get(from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Archive entry not found"))?;
        self.destination(to)?;
        let prefix = format!("{from}/");
        if source.directory && to.starts_with(&prefix) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "An archive folder cannot be moved or copied into itself",
            ));
        }
        let changes: Vec<_> = self
            .entries
            .iter()
            .filter(|(path, _)| path.as_str() == from || path.starts_with(&prefix))
            .map(|(path, entry)| {
                let target = format!("{to}{}", &path[from.len()..]);
                let mut copy = entry.clone();
                copy.path = target.clone();
                (path.clone(), target, copy)
            })
            .collect();
        if changes
            .iter()
            .any(|(_, target, _)| self.entries.contains_key(target))
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Archive destination already exists",
            ));
        }
        if moving {
            for (original, _, _) in &changes {
                self.entries.remove(original);
            }
        }
        for (_, target, entry) in changes {
            self.entries.insert(target, entry);
        }
        if moving {
            self.preserve_empty_folders();
        }
        Ok(())
    }
}
