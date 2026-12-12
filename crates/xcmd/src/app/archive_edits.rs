//! Changing what an open archive holds: the edit, written back through the
//! archives it is in, and what happens when it ends.

use super::*;

impl XcmdApp {
    pub(super) fn archive_root(&self, mut plugin: usize) -> Option<(usize, usize, String, String)> {
        loop {
            let provider = self.hosts.get(plugin)?.as_ref()?;
            if !provider.info.supports(op::CONTAINER_REWRITE) || provider.info.sep != "/" {
                return None;
            }
            let parent = self.mount_parents.get(plugin)?.as_ref()?;
            if self.mount_parents.get(parent.plugin)?.is_none() {
                let host = self.hosts.get(parent.plugin)?.as_ref()?;
                if (host.info.local && !host.info.supports(op::WRITE_COMPARE))
                    || (!host.info.local && (!host.info.supports(op::READ)
                        || (!host.info.supports(op::WRITE) && !host.info.supports(op::WRITE_COMPARE)))) {
                    return None;
                }
                let path = path::join(&parent.dir, &parent.name, &host.info.sep);
                return Some((plugin, parent.plugin, path, parent.revision.clone()?));
            }
            plugin = parent.plugin;
        }
    }

    pub(super) fn start_archive_edit(&mut self, plugin: usize, edit: crate::container_writeback::Edit, name: Option<String>, items: Vec<(String, Option<String>)>, destination: Option<String>) -> std::io::Result<u64> {
        let (root_mount, root_plugin, path, revision) = self.archive_root(plugin)
            .ok_or_else(|| std::io::Error::other("Archive source does not support safe write-back"))?;
        if self.archive_edits.values().any(|(source, target, _)| *source == root_plugin && *target == path) {
            return Err(std::io::Error::other("An edit of this archive is already running"));
        }
        let root = self.hosts[root_plugin].as_ref().expect("checked archive source").clone();
        let mut current = plugin;
        let mut inner = None;
        let mut layers = Vec::new();
        let mut chain = Vec::new();
        let mut commands = Vec::new();
        loop {
            let host = self.hosts[current].as_ref().ok_or_else(|| std::io::Error::other("Archive provider is unavailable"))?.clone();
            layers.push((host.clone(), inner));
            chain.push((current, host));
            let parent = self.mount_parents[current].as_ref().expect("checked archive chain");
            commands.push(parent.command.as_ref().ok_or_else(|| std::io::Error::other("Container provider command is unavailable"))?.clone());
            if current == root_mount { break; }
            inner = Some(path::join(&parent.dir, &parent.name, "/").trim_start_matches('/').to_owned());
            current = parent.plugin;
        }
        let id = root.next_id();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let tx = self.archive_edit_tx.clone();
        let waker = self.waker.clone();
        let target_path = path.clone();
        let mounted = chain.iter().map(|(plugin, _)| *plugin).collect();
        thread::Builder::new().name("xcmd-archive-edit".into()).spawn(move || {
            let result = layers.into_iter()
                .map(|(host, inner)| Ok(crate::container_writeback::Layer { snapshot: host.snapshot(worker_cancelled.clone())?, host, inner }))
                .collect::<std::io::Result<Vec<_>>>()
                .map_err(|error| crate::container_writeback::Failure { error, may_have_changed: false })
                .and_then(|layers| crate::container_writeback::commit(layers, edit, root, &target_path, &revision, worker_cancelled.clone()))
                .and_then(|(outputs, revision, removals)| {
                    let mut hosts = Vec::with_capacity(outputs.len());
                    for (snapshot, command) in outputs.into_iter().zip(commands) {
                        let host = PluginHost::spawn_with_snapshot(command.command(), snapshot, waker.clone())
                            .map_err(|error| crate::container_writeback::Failure { error, may_have_changed: true })?;
                        hosts.push(host);
                    }
                    if let Some(removals) = removals {
                        removals.remove(&worker_cancelled)
                            .map_err(|error| {
                                crate::container_writeback::Failure {
                                    error: std::io::Error::other(format!("{error}; archive was written, but source removal may be partial")),
                                    may_have_changed: true,
                                }
                            })?;
                    }
                    Ok((hosts, revision))
                });
            if tx.send(ArchiveEditResult { id, root_mount, chain, name, items, destination, result }).is_ok() { waker(); }
        })?;
        self.archive_edits.insert(id, (root_plugin, path, mounted));
        self.archive_cancel.insert(id, cancelled);
        Ok(id)
    }

    pub(super) fn finish_archive_edits(&mut self) {
        while let Ok(edit) = self.archive_edit_rx.try_recv() {
            self.archive_edits.remove(&edit.id);
            let cancelled = self.archive_cancel.remove(&edit.id).is_some_and(|flag| flag.load(Ordering::Acquire));
            // Writing an edited copy back (F4): it is told how it went.
            let edit_save = self.edit_saves.remove(&edit.id);
            // Adding a file to edit (Shift+F4): it opens once there.
            let new_file = self.new_files.remove(&edit.id);
            match edit.result {
                Ok((hosts, revision)) => {
                    if edit.chain.iter().any(|(plugin, old)| !self.hosts[*plugin].as_ref().is_some_and(|current| Arc::ptr_eq(current, old))) {
                        if let Some(parent) = self.mount_parents[edit.root_mount].as_mut() { parent.revision = None; }
                        self.handle_response(Response::Error { id: edit.id, code: None, message: "Archive was written, but its view changed; reopen it".into() });
                        if let Some(id) = edit_save {
                            let more = self.edits.archive_finished(id, Ok(Some("the archive's view changed; reopen it".into())));
                            self.apply_edit_outcomes(more);
                        }
                        if let Some(new) = new_file {
                            self.new_file_created(new, Some("it was added, but the archive's view changed; reopen it".into()));
                        }
                        continue;
                    }
                    let plugins: HashSet<usize> = edit.chain.iter().map(|(plugin, _)| *plugin).collect();
                    let obsolete: Vec<_> = self.pending.iter().filter_map(|(&id, pending)| {
                        let plugin = self.request_plugins.get(&id)?;
                        (plugins.contains(plugin) && matches!(pending, Pending::List(_) | Pending::Details(..) | Pending::Size { .. })).then_some((id, *plugin))
                    }).collect();
                    for (id, plugin) in obsolete {
                        if let Some(host) = &self.hosts[plugin] { host.cancel(id); }
                        self.pending.remove(&id);
                        self.started.remove(&id);
                    }
                    for ((plugin, _), host) in edit.chain.into_iter().zip(hosts) {
                        self.hosts[plugin] = Some(Arc::new(host));
                    }
                    if let Some(parent) = self.mount_parents[edit.root_mount].as_mut() { parent.revision = Some(revision); }
                    self.cache.retain(|(plugin, _)| !plugins.contains(plugin));
                    if let Some(parent) = self.mount_parents[edit.root_mount].as_ref() {
                        let (source, dir) = (parent.plugin, parent.dir.clone());
                        self.reread_folder(source, &dir);
                    }
                    let cross_move = self.ops.iter().any(|op| op.req == Some(edit.id) && op.cross_move_source.is_some());
                    if cross_move {
                        let tabs: Vec<_> = self.sides.iter().enumerate().flat_map(|(side, value)| {
                            value.tabs.iter().enumerate().filter(|(_, tab)| plugins.contains(&tab.plugin))
                                .map(move |(tab, panel)| (side, tab, panel.listing.path.clone(), panel.cursor_name()))
                        }).collect();
                        for (side, tab, path, cursor) in tabs { self.navigate_tab(side, tab, path, cursor); }
                        self.finish_cross_move_copy(edit.id, edit.destination, cancelled);
                        continue;
                    }
                    for (name, to) in edit.items {
                        self.handle_response(Response::Item { id: edit.id, name, to });
                    }
                    let tabs: Vec<_> = self.sides.iter().enumerate().flat_map(|(side, value)| {
                        value.tabs.iter().enumerate().filter(|(_, tab)| plugins.contains(&tab.plugin))
                            .map(move |(tab, panel)| (side, tab, panel.listing.path.clone(), panel.cursor_name()))
                    }).collect();
                    for (side, tab, path, cursor) in tabs { self.navigate_tab(side, tab, path, cursor); }
                    self.handle_response(Response::Done { id: edit.id, path: edit.destination, parent: None, name: edit.name });
                    if let Some(id) = edit_save {
                        let more = self.edits.archive_finished(id, Ok(None));
                        self.apply_edit_outcomes(more);
                    }
                    if let Some(new) = new_file {
                        self.new_file_created(new, None);
                    }
                }
                Err(failure) => {
                    if failure.may_have_changed {
                        if let Some(parent) = self.mount_parents[edit.root_mount].as_mut() { parent.revision = None; }
                    }
                    let message = if failure.may_have_changed {
                        format!("{}; the archive may have changed, reopen it before editing", failure.error)
                    } else { failure.error.to_string() };
                    let message = if self.ops.iter().any(|op| op.req == Some(edit.id) && op.cross_move_copied) {
                        format!("{message}; items were copied to the destination")
                    } else { message };
                    let code = (failure.error.kind() == std::io::ErrorKind::Interrupted && !failure.may_have_changed
                        && !self.ops.iter().any(|op| op.req == Some(edit.id) && op.cross_move_copied))
                        .then(|| code::CANCELLED.to_owned());
                    if let Some(id) = edit_save {
                        let more = self.edits.archive_finished(id, Err(message.clone()));
                        self.apply_edit_outcomes(more);
                    }
                    if let Some(new) = new_file {
                        // There already: edited as it is.
                        let exists = failure.error.kind() == std::io::ErrorKind::AlreadyExists && !failure.may_have_changed;
                        self.new_file_created(new, (!exists).then(|| message.clone()));
                    }
                    self.handle_response(Response::Error { id: edit.id, code, message });
                }
            }
        }
    }
}
