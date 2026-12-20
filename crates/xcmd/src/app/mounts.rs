//! Opening archives as folders: finding the container provider for a file,
//! starting it (on the file, or on its bytes from another plugin), and
//! showing it in the tab.

use super::*;

impl XcmdApp {
    pub(super) fn open_container_at_cursor(&mut self, idx: usize) {
        let panel = self.panel(idx);
        let row = match panel.item(panel.cursor) {
            Some(Item::Row(row)) if !row.entry.is_dir() => row,
            _ => return self.open_at_cursor(idx),
        };
        let name = row.entry.name.clone();
        let dir = panel.listing.path.clone();
        let cursor = panel.cursor_name();
        self.open_container(idx, dir, name, cursor);
    }

    /// Opens file `name` of folder `dir` (the folder side `idx`'s tab is
    /// in, or going to) with the container provider for it, as Enter on it
    /// does. `cursor`: where the cursor goes back to if that fails.
    pub(super) fn open_container(&mut self, idx: usize, dir: String, name: String, cursor: Option<String>) {
        let panel = self.panel(idx);
        let file = path::join(&dir, &name, &panel.sep);
        let uid = panel.uid;
        let plugin = panel.plugin;
        let display = path::join(&panel.display_path(), &name, &panel.sep);
        let Some(source_host) = self.hosts[plugin].clone() else {
            return self.toast("Source plugin is not available");
        };
        if !source_host.info.local && !source_host.info.supports(op::READ) {
            return self.toast("This plugin cannot read files for container browsing");
        }
        let depth = self.mount_parents[plugin].as_ref().map_or(1, |parent| parent.depth + 1);
        if depth > MAX_MOUNT_DEPTH {
            return self.toast("Archive nesting limit reached");
        }
        if let Some(old) = self.mounting.remove(&uid) {
            old.cancelled.store(true, Ordering::Release);
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.mounting.insert(uid, Mounting { cancelled: cancelled.clone(), name: name.clone(), cursor, started: Instant::now() });
        let parent = MountParent { plugin, dir, name: name.clone(), display, depth, revision: None, command: None };
        let tx = self.mount_tx.clone();
        let waker = self.waker.clone();
        let worker_cancelled = cancelled.clone();
        let worker_name = name.clone();
        let spawned = thread::Builder::new().name("xcmd-container-detect".into()).spawn(move || {
            let mut parent = parent;
            let mut provider = String::new();
            let mut head = Vec::new();
            let result = (|| {
                let local_version = if source_host.info.local {
                    Some(xcmd_core::mount::LocalVersion::of(std::path::Path::new(&file))?)
                } else {
                    None
                };
                let mut source: Box<dyn ByteSource> = if source_host.info.local {
                    Box::new(LocalFile::open(std::path::Path::new(&file))?)
                } else {
                    let source = PluginFile::open(source_host.clone(), file.clone(), worker_cancelled.clone())?;
                    parent.revision = Some(source.revision().to_owned());
                    Box::new(source)
                };
                let mut prefix = vec![0; source.len().min(xcmd_protocol::MAX_CONTAINER_PROBE_BYTES as u64) as usize];
                let count = source.read_at(0, &mut prefix)?;
                prefix.truncate(count);
                head = prefix.clone();
                let (key, command) = crate::containers::find(&worker_name, &prefix, &worker_cancelled)?;
                provider = key;
                parent.command = Some(ContainerCommand::capture(&command));
                if worker_cancelled.load(Ordering::Acquire) {
                    return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Mount cancelled"));
                }
                if let Some(version) = local_version {
                    parent.revision = Some("local".into());
                    PluginHost::spawn_with_local(command, std::path::Path::new(&file), version, &worker_cancelled, waker.clone())
                } else {
                    let source = PluginFile::open(source_host, file, worker_cancelled.clone())?;
                    if parent.revision.as_deref() != Some(source.revision()) {
                        return Err(std::io::Error::other("File changed during container detection"));
                    }
                    PluginHost::spawn_with_ranges(command, source, worker_cancelled.clone(), waker.clone())
                }
            })();
            let _ = tx.send(MountResult { uid, parent, provider, head, cancelled: worker_cancelled, result });
            waker();
        });
        if let Err(error) = spawned {
            self.mounting.remove(&uid);
            return self.toast(format!("Cannot start container detection: {error}"));
        }
        self.announce(format!("Opening {name}"));
    }

    #[cfg(test)]
    pub(super) fn enter_container_with_command(&mut self, idx: usize, file: String, dir: String, name: String, provider: &'static ContainerProvider, command: Command) {
        let panel = self.panel(idx);
        let uid = panel.uid;
        let plugin = panel.plugin;
        let cursor = panel.cursor_name();
        let display = path::join(&panel.display_path(), &name, &panel.sep);
        let Some(source_host) = self.hosts[plugin].clone() else {
            return self.toast("Source plugin is not available");
        };
        if !source_host.info.local && !source_host.info.supports(op::READ) {
            return self.toast("This plugin cannot read files for archive browsing");
        }
        let depth = self.mount_parents[plugin].as_ref().map_or(1, |parent| parent.depth + 1);
        if depth > MAX_MOUNT_DEPTH {
            return self.toast("Archive nesting limit reached");
        }
        if let Some(old) = self.mounting.remove(&uid) {
            old.cancelled.store(true, Ordering::Release);
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.mount_targets.remove(&uid);
        self.mounting.insert(uid, Mounting { cancelled: cancelled.clone(), name: name.clone(), cursor, started: Instant::now() });
        let parent = MountParent { plugin, dir, name: name.clone(), display, depth, revision: None, command: Some(ContainerCommand::capture(&command)) };
        let tx = self.mount_tx.clone();
        let waker = self.waker.clone();
        let worker_cancelled = cancelled.clone();
        let spawned = thread::Builder::new().name("xcmd-container-mount".into()).spawn(move || {
            let mut parent = parent;
            let result = (|| {
                if source_host.info.local {
                    let path = std::path::Path::new(&file);
                    let version = xcmd_core::mount::LocalVersion::of(path)?;
                    parent.revision = Some("local".into());
                    if worker_cancelled.load(Ordering::Acquire) {
                        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Mount cancelled"));
                    }
                    PluginHost::spawn_with_local(command, path, version, &worker_cancelled, waker.clone())
                } else {
                    let source = PluginFile::open(source_host, file, worker_cancelled.clone())?;
                    parent.revision = Some(source.revision().to_owned());
                    if worker_cancelled.load(Ordering::Acquire) {
                        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Mount cancelled"));
                    }
                    PluginHost::spawn_with_ranges(command, source, worker_cancelled.clone(), waker.clone())
                }
            })();
            let _ = tx.send(MountResult { uid, parent, head: Vec::new(), provider: provider.key.into(), cancelled: worker_cancelled, result });
            waker();
        });
        if let Err(error) = spawned {
            self.mounting.remove(&uid);
            return self.toast(format!("Cannot start archive mount: {error}"));
        }
        self.announce(format!("Opening {name}"));
    }

    pub(super) fn cancel_mount(&mut self, uid: u64) -> bool {
        let Some(mount) = self.mounting.remove(&uid) else { return false };
        mount.cancelled.store(true, Ordering::Release);
        self.toast(format!("Opening {} cancelled", mount.name));
        true
    }

    pub(super) fn cancel_moved_mounts(&mut self) -> bool {
        let moved: Vec<_> = self.sides.iter().flat_map(|side| side.tabs.iter())
            .filter_map(|panel| self.mounting.get(&panel.uid)
                .filter(|mount| mount.cursor != panel.cursor_name())
                .map(|_| panel.uid))
            .collect();
        let changed = !moved.is_empty();
        for uid in moved {
            self.cancel_mount(uid);
        }
        changed
    }

    pub(super) fn finish_mounts(&mut self) -> bool {
        let mut changed = false;
        while let Ok(mount) = self.mount_rx.try_recv() {
            if !self.mounting.get(&mount.uid).is_some_and(|pending| Arc::ptr_eq(&pending.cancelled, &mount.cancelled)) {
                continue;
            }
            let cursor = self.mounting.remove(&mount.uid).and_then(|m| m.cursor);
            let target = self.mount_targets.remove(&mount.uid);
            changed = true;
            if mount.cancelled.load(Ordering::Acquire) {
                continue;
            }
            let Some((side, tab)) = self.tab_index(mount.uid) else { continue };
            if self.sides[side].tabs[tab].plugin != mount.parent.plugin
                || self.sides[side].tabs[tab].listing.path != mount.parent.dir
            {
                continue;
            }
            match mount.result {
                Ok(host) => {
                    crate::containers::observe(&mount.provider, &host.info);
                    let plugin = self.hosts.len();
                    let root = host.info.home.clone();
                    let name = mount.parent.name.clone();
                    self.columns.push(Arc::new(plugin_columns(&self.settings, &mount.provider, host.info.columns.clone(), None)));
                    self.hosts.push(Some(Arc::new(host)));
                    self.plugin_errors.push(None);
                    self.plugin_keys.push(mount.provider);
                    self.mount_parents.push(Some(mount.parent));
                    // Opened for an item found in it: at the item.
                    let (path, select) = match target {
                        Some((folders, item)) => {
                            let sep = self.hosts[plugin].as_ref().map_or_else(|| "/".to_owned(), |h| h.info.sep.clone());
                            (folders.iter().fold(root, |dir, name| path::join(&dir, name, &sep)), Some(item))
                        }
                        None => (root, None),
                    };
                    self.navigate_plugin(side, tab, plugin, path, None, select);
                    let suffix = if self.archive_root(plugin).is_some() { "" } else { " read-only" };
                    self.toast(format!("{name} opened{suffix}"));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                // No plugin here opens it: one the release has may.
                Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {
                    let name = mount.parent.name.clone();
                    match self.offered_archive_plugin(&name, Some(&mount.head)) {
                        Some(package) => {
                            let then = plugin_packages::Offered::OpenArchive { uid: mount.uid, dir: mount.parent.dir.clone(), name: name.clone(), cursor };
                            self.offer_plugin(package, format!("Opening {name}"), then);
                        }
                        None => self.toast(format!("Cannot open archive: {error}")),
                    }
                }
                Err(error) => self.toast(format!("Cannot open archive: {error}")),
            }
        }
        changed
    }

    pub(super) fn finish_mounts_after_input(&mut self, ctx: &egui::Context) {
        let interacting = ctx.input(|input| {
            input.pointer.any_down() && input.pointer.interact_pos().is_some_and(|position| {
                self.sides.iter().any(|side| {
                    let panel = side.cur();
                    self.mounting.contains_key(&panel.uid) && panel.last_rect.contains(position)
                })
            })
        });
        if !interacting && self.finish_mounts() {
            ctx.request_repaint();
        }
    }

    pub(super) fn collect_mounts(&mut self) {
        let mut used = HashSet::new();
        for panel in self.sides.iter().flat_map(|side| &side.tabs) {
            used.insert(panel.plugin);
            used.extend(panel.back.iter().chain(&panel.forward).map(|v| v.plugin));
        }
        used.extend(self.closed_tabs.iter().map(|(_, _, plugin)| *plugin));
        used.extend(self.request_plugins.values().copied());
        used.extend(self.archive_edits.values().flat_map(|(_, _, plugins)| plugins.iter().copied()));
        // Archives with files being edited (F4), to write them back into.
        used.extend(self.edits.plugins());
        let mut ancestors: Vec<_> = used.iter().copied().collect();
        while let Some(plugin) = ancestors.pop() {
            if let Some(Some(parent)) = self.mount_parents.get(plugin) {
                if used.insert(parent.plugin) {
                    ancestors.push(parent.plugin);
                }
            }
        }
        for plugin in 3..self.mount_parents.len() {
            if self.mount_parents[plugin].is_some() && !used.contains(&plugin) {
                self.plugin_terminals.retain(|(owner, _), _| *owner != plugin);
                self.terminal_windows.retain(|w| w.plugin != Some(plugin));
                self.plugin_terminal_errors.retain(|(owner, _), _| *owner != plugin);
                self.hosts[plugin] = None;
                self.mount_parents[plugin] = None;
                self.cache.retain(|(cached_plugin, _)| *cached_plugin != plugin);
            }
        }
    }
}
