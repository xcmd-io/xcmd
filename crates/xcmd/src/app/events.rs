//! What plugins answer: listings, operations' progress and ends, and the
//! answers of workers that report as plugins do (cross-plugin copies, Pack,
//! Extract).

use super::*;

impl XcmdApp {
    pub(super) fn process_events(&mut self) {
        self.finish_archive_edits();
        while let Ok(response) = self.transfer_rx.try_recv() {
            if let Response::Done { id, path, .. } = &response {
                if self.ops.iter().any(|o| o.req == Some(*id) && o.cross_move_source.is_some()) {
                    self.finish_cross_move_copy(*id, path.clone(), false);
                    continue;
                }
            }
            self.handle_response(response);
        }
        self.request_plugins.retain(|id, _| self.pending.contains_key(id));
        for plugin in 0..self.hosts.len() {
            let host = match &self.hosts[plugin] {
                Some(h) => h.clone(),
                None => continue,
            };
            let events = host.drain();
            for ev in events {
                match ev {
                HostEvent::Response(r) => {
                    if let Response::Unlock { id, q } = r {
                        let name = self.plugin_name(&self.plugin_keys[plugin].clone());
                        self.unlock_asked(host.clone(), id, q, name);
                        continue;
                    }
                    if let Response::Form { id, q, title, message, sections, fields, choices } = r {
                        if !host.is_form_active(id, q) { continue; }
                        self.plugin_forms.retain(|f| !(Arc::ptr_eq(&f.host, &host) && f.target == id));
                        self.plugin_forms.push(crate::plugin_form::PluginForm::new(host.clone(), id, q, title, message, sections, fields, choices));
                        continue;
                    }
                    if matches!(r, Response::Done { .. } | Response::Error { .. }) {
                        self.plugin_forms.retain(|f| !(Arc::ptr_eq(&f.host, &host) && f.target == r.id()));
                    }
                    if self.request_plugins.get(&r.id()) == Some(&plugin) {
                        self.handle_response(r);
                    }
                }
                HostEvent::RequestFinished(id) => {
                    self.plugin_forms.retain(|f| !(Arc::ptr_eq(&f.host, &host) && f.target == id));
                }
                HostEvent::Exited => {
                    self.plugin_terminals.retain(|(owner, _), _| *owner != plugin);
                    self.terminal_windows.retain(|w| w.plugin != Some(plugin));
                    self.plugin_terminal_errors.retain(|(owner, _), _| *owner != plugin);
                    self.plugin_forms.retain(|f| !Arc::ptr_eq(&f.host, &host));
                    let message = format!("The {} plugin stopped unexpectedly", self.plugin_keys[plugin]);
                    self.plugin_errors[plugin] = Some(message.clone());
                    self.hosts[plugin] = None;
                    let ids: Vec<_> = self.request_plugins.iter()
                        .filter_map(|(&id, &p)| (p == plugin && self.pending.contains_key(&id)
                            && !self.ops.iter().any(|o| o.req == Some(id) && o.cross_cancel.is_some())
                            && !self.archive_edits.contains_key(&id)).then_some(id))
                        .collect();
                    for id in ids {
                        self.handle_response(Response::Error { id, message: message.clone(), code: None });
                    }
                    self.drives.failed(plugin, message);
                }
                }
            }
        }
        self.request_plugins.retain(|id, _| self.pending.contains_key(id));
        self.collect_mounts();
    }

    pub(super) fn finish_cross_move_copy(&mut self, id: u64, destination: Option<String>, cancelled: bool) {
        let Some(k) = self.ops.iter().position(|op| op.req == Some(id)) else { return };
        let o = &self.ops[k];
        let plugin = o.plugin;
        let dir = o.dir.clone();
        let uid = o.uid;
        let source = o.cross_move_source.as_ref().expect("cross move source").clone();
        let stopped = cancelled || o.cross_cancel.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire));
        let same_snapshot = self.hosts[plugin].as_ref().is_some_and(|host| Arc::ptr_eq(host, &source));
        let rename = o.dlg.dest.as_ref().and_then(|dest| dest.name.clone());
        let names = match &o.cross_move_complete {
            Some(complete) => complete.lock().map(|names| names.clone()).unwrap_or_default(),
            None => o.names.clone(),
        };
        let items: Vec<_> = names.iter().map(|name| (name.clone(), Some(rename.clone().unwrap_or_else(|| name.clone())))).collect();
        let paths: Vec<_> = names.iter().map(|name| path::join(&dir, name, "/").trim_start_matches('/').to_owned()).collect();
        // Nothing was copied whole: the archive stays as it is.
        if paths.is_empty() && !stopped {
            self.ops[k].cross_move_source = None;
            self.handle_response(Response::Done { id, path: destination, parent: None, name: None });
            return;
        }
        self.ops[k].cross_move_copied = true;
        if stopped || !same_snapshot {
            let reason = if stopped { "Move stopped" } else { "Source archive changed during the copy" };
            self.handle_response(Response::Error { id, code: None, message: format!("{reason}; items were copied but not removed from the source") });
            return;
        }
        match self.start_archive_edit(plugin, crate::container_writeback::Edit::Delete(paths), None, items, destination) {
            Ok(edit_id) => {
                self.pending.remove(&id);
                self.request_plugins.remove(&id);
                let o = &mut self.ops[k];
                o.req = Some(edit_id);
                o.cross_cancel = None;
                o.cross_move_source = None;
                self.pending.insert(edit_id, Pending::Op { uid, dir });
                self.request_plugins.insert(edit_id, plugin);
            }
            Err(error) => {
                self.handle_response(Response::Error {
                    id, code: None, message: format!("{error}; items were copied but not removed from the source"),
                });
            }
        }
    }

    pub(super) fn handle_response(&mut self, resp: Response) {
        let Some(&plugin) = self.request_plugins.get(&resp.id()) else { return };
        let Some(resp) = self.path_names_response(resp) else { return };
        let Some(resp) = self.reread_response(resp) else { return };
        let Some(resp) = self.multi_rename_response(plugin, resp) else { return };
        let Some(resp) = self.properties_response(plugin, resp) else { return };
        match resp {
            Response::ShellContext { id, path, key } => {
                if let Some(&Pending::List(uid)) = self.pending.get(&id) {
                    if self.tab_by_uid(uid).is_some_and(|p| p.plugin == plugin && p.listing.path == path) {
                        self.terminal_contexts.insert(uid, (path, key));
                    }
                }
            }
            Response::Location { id, path, parent, layout } => {
                // How its items are drawn, where they are named elsewhere.
                match &layout {
                    Some(layout) => self.folder_layouts.insert((plugin, path.clone()), layout.clone()),
                    None => self.folder_layouts.remove(&(plugin, path.clone())),
                };
                // The plugin's normalized form of the requested path.
                if let Some(&Pending::List(uid)) = self.pending.get(&id) {
                    // Another layout than the rows shown have (normalized to
                    // or from the top level, a folder naming another): its
                    // columns, before any items come.
                    let info = self.hosts[plugin].as_ref().map(|h| &h.info);
                    let key = &self.plugin_keys[plugin];
                    let columns = info.zip(self.sides.iter().flat_map(|s| s.tabs.iter()).find(|p| p.uid == uid))
                        .filter(|(info, p)| {
                            info.layout_at(&p.listing.path, p.listing.layout.as_deref()) != info.layout_at(&path, layout.as_deref())
                        })
                        .map(|(info, p)| Arc::new(columns_at(&self.settings, key, info, &path, layout.as_deref(), p.column_set.as_deref())));
                    let ordered = info.is_some_and(|i| i.ordered_in(layout.as_deref()));
                    if let Some(p) = self.tab_by_uid(uid) {
                        if let Some(columns) = columns {
                            p.listing.set_columns(columns);
                        }
                        // A folder entered whose items come in an order:
                        // shown in it.
                        if std::mem::take(&mut p.entering) && ordered {
                            p.set_sort(Sort::as_listed());
                        }
                        p.listing.path = path;
                        p.listing.parent = parent;
                        p.listing.layout = layout;
                    }
                    self.mark_settings_dirty();
                }
            }
            Response::Items { id, items } => match self.pending.get(&id) {
                Some(&Pending::List(uid)) => {
                    if let Some(p) = self.tab_by_uid(uid) {
                        p.listing.apply_items(items);
                    }
                }
                // The created or renamed item, as it is now.
                Some(Pending::Mkdir { dir, .. } | Pending::Link { dir, .. }) => {
                    let dir = dir.clone();
                    self.sizes_changed(plugin, &dir, &[]);
                    self.update_folder(plugin, &dir, &[], items);
                }
                Some(Pending::Rename { dir, old, .. }) => {
                    let (dir, old) = (dir.clone(), old.clone());
                    self.sizes_changed(plugin, &dir, &[&old]);
                    self.update_folder(plugin, &dir, &[&old], items);
                }
                _ => {}
            },
            Response::Details { id, items } => {
                if let Some(Pending::Details(uid, dir, _)) = self.pending.get(&id) {
                    let (uid, dir) = (*uid, dir.clone());
                    if let Some(p) = self.tab_by_uid(uid) {
                        if p.listing.path == dir {
                            p.listing.apply_details(items);
                        }
                    }
                }
            }
            Response::Size { id, name, bytes, files, folders, complete, partial } => {
                if let Some(Pending::Size { uid, dir, .. }) = self.pending.get(&id) {
                    let (uid, dir) = (*uid, dir.clone());
                    // (Not all of it could be read: shown, but not kept.)
                    if complete && !partial {
                        if let Some(sep) = self.hosts[plugin].as_ref().map(|h| h.info.sep.clone()) {
                            self.cache_size(plugin, &path::join(&dir, &name, &sep), bytes, files, folders);
                        }
                    }
                    let size = FolderSize { bytes: Value::Int(bytes.min(i64::MAX as u64) as i64), files, folders, complete, cached: None };
                    self.set_folder_size(uid, &dir, &name, size);
                }
            }
            Response::SubSize { id, path: sub, bytes, files, folders } => {
                if let Some(Pending::Size { .. }) = self.pending.get(&id) {
                    self.cache_size(plugin, &sub, bytes, files, folders);
                    // Shown at once where its folder is.
                    if let Some(sep) = self.hosts[plugin].as_ref().map(|h| h.info.sep.clone()) {
                        if let Some(parent) = path::parent(&sub, &sep) {
                            self.show_cached_sizes(plugin, &parent);
                        }
                    }
                }
            }
            Response::Done { id, path, parent, name } => match self.pending.remove(&id) {
                Some(Pending::Size { uid, dir, names }) => self.sizes_stopped(uid, &dir, &names),
                Some(Pending::Roots(plugin)) => self.drives.finished(plugin),
                // What the action made: shown, as if chosen in the menu.
                Some(Pending::RootAction { plugin, side, new_tab, at_end, open }) => {
                    let Some(path) = path else { return };
                    if open {
                        self.open_menu_place(side, plugin, path, new_tab, at_end);
                    } else if self.panel(side).plugin == plugin && self.panel(side).is_plugin_list() {
                        // F7 in the list: the new entry, under the cursor.
                        let sep = self.panel(side).sep.clone();
                        let name = path.trim_end_matches(sep.as_str()).rsplit(sep.as_str()).next().unwrap_or_default().to_owned();
                        self.navigate(side, String::new(), Some(name));
                    }
                }
                Some(Pending::Reorder { side, name }) => {
                    if self.panel(side).is_plugin_list() {
                        self.navigate(side, String::new(), Some(name));
                    }
                }
                Some(Pending::Mkdir { uid, dir, .. }) => self.mkdir_done(id, uid, &dir, name),
                Some(Pending::Rename { uid, dir, old }) => self.rename_done(id, uid, &dir, &old, name),
                Some(Pending::Link { uid, dir, hard }) => self.link_done(id, uid, &dir, hard, name),
                Some(Pending::Op { uid, dir }) => self.op_finished(id, uid, &dir, path, None),
                Some(Pending::List(uid)) => {
                    let focused = self.is_focused_tab(uid);
                    let Some(p) = self.tab_by_uid(uid) else { return };
                    p.list_req = None;
                    if let Some(path) = path {
                        p.listing.path = path; // plugins without `location`
                    }
                    p.finish_listing(parent);
                    p.refresh();
                    // The rows stay in the panel; they go to the cache when it leaves.
                    if focused {
                        let s = p.listing.stats();
                        let place = p.display_path();
                        let shown = s.dirs + s.files;
                        let msg = if p.listing.filter().is_some() {
                            format!("{place}, {shown} of {} items shown by the filter", shown + s.filtered)
                        } else {
                            format!("{place}, {shown} items")
                        };
                        self.announce(msg);
                    }
                    self.listed_for_sizes(uid);
                }
                _ => {}
            },
            Response::Error { id, message, code } => match self.pending.remove(&id) {
                Some(Pending::Size { uid, dir, names }) => {
                    if code.as_deref() != Some(code::CANCELLED) {
                        self.toast(format!("Can't calculate folder sizes: {message}"));
                    }
                    self.sizes_stopped(uid, &dir, &names);
                }
                Some(Pending::Roots(plugin)) => self.drives.failed(plugin, message),
                Some(Pending::RootAction { .. }) => {
                    if code.as_deref() != Some(code::CANCELLED) {
                        self.toast(message);
                    }
                }
                // Not kept: the list as the plugin has it again.
                Some(Pending::Reorder { side, name }) => {
                    self.toast(message);
                    if self.panel(side).is_plugin_list() {
                        self.navigate(side, String::new(), Some(name));
                    }
                }
                Some(Pending::Mkdir { uid, dir, typed }) => self.mkdir_failed(id, uid, &dir, &typed, code, message),
                Some(Pending::Rename { uid, dir, .. }) => self.rename_failed(id, uid, &dir, code, message),
                Some(Pending::Link { .. }) => self.link_failed(id, code, message),
                Some(Pending::Op { uid, dir }) => self.op_finished(id, uid, &dir, None, Some((code, message))),
                Some(Pending::List(uid)) => {
                    if code.as_deref() != Some(code::CANCELLED) && self.is_focused_tab(uid) {
                        self.announcement = format!("Error: {message}");
                    }
                    let Some(p) = self.tab_by_uid(uid) else { return };
                    p.list_req = None;
                    match code.as_deref() {
                        Some(code::CANCELLED) => {}
                        Some(code::NOT_FOUND) | Some(code::INVALID_PATH) => {
                            // Gone: drop its rows and everything cached below it.
                            p.listing.clear_rows();
                            p.listing.fail(message);
                            // (Compare mode tells a folder that isn't there
                            // from one it can't read.)
                            p.listing.missing = code.as_deref() == Some(code::NOT_FOUND);
                            p.refresh();
                            let (plugin, dir) = (p.plugin, p.listing.path.clone());
                            let prefix = path::join(&dir, "", &p.sep);
                            if !prefix.is_empty() {
                                self.cache
                                    .retain(|(pl, k)| *pl != plugin || (k != &dir && !k.starts_with(&prefix)));
                            }
                        }
                        _ => {
                            // Other errors (access denied, network…): keep showing what we had.
                            p.listing.fail(message);
                            p.refresh();
                        }
                    }
                }
                _ => {}
            },
            Response::Progress { id, done, total, bytes, total_bytes, current, skipped, waiting } => {
                if let Some(o) = self.ops.iter_mut().find(|o| o.req == Some(id)) {
                    let d = &mut o.dlg;
                    (d.done, d.total, d.bytes, d.total_bytes, d.skipped) = (done, total, bytes, total_bytes, skipped);
                    d.waiting = waiting;
                    if current.is_some() {
                        d.current = current;
                    }
                }
            }
            Response::Item { id, name, to } => {
                let Some(Pending::Op { uid, dir }) = self.pending.get(&id) else { return };
                let (uid, dir) = (*uid, dir.clone());
                let Some(o) = self.ops.iter_mut().find(|o| o.req == Some(id)) else { return };
                let op = o.dlg.op;
                if op.is_transfer() {
                    o.arrived.push(to.clone().unwrap_or_else(|| name.clone()));
                }
                // The name in the tab: with its folder, for an item found.
                let (root, tab_name) = (o.dir.clone(), path::join(o.sub(), &name, &o.sep));
                if op == Op::Copy {
                    // Done with it: no longer selected.
                    if let Some((s, t)) = self.tab_index(uid) {
                        let p = &mut self.sides[s].tabs[t];
                        if p.listing.path == root && p.selected.remove(&tab_name) {
                            p.refresh();
                        }
                    }
                } else {
                    // Deleted or moved away: its row goes at once.
                    let sep = o.sep.clone();
                    // Where it is now, if that is plain to see: within the
                    // plugin, and not into folders made for search results.
                    let whole = op == Op::Move && o.destination_plugin == o.plugin && o.groups.len() <= 1 && !o.keeps_folders();
                    let to_dir = o.dlg.dest.as_ref().map(|d| d.dir.trim().to_owned()).filter(|_| whole);
                    let local = self.hosts[plugin].as_ref().is_some_and(|h| h.info.local);
                    let to_dir = to_dir.filter(|d| if local { std::path::Path::new(d).is_absolute() } else { d.starts_with(&sep) });
                    self.update_folder(plugin, &dir, &[&name], Vec::new());
                    if let Some(to_dir) = to_dir {
                        let new = path::join(&to_dir, to.as_deref().unwrap_or(&name), &sep);
                        self.folder_moved(plugin, &sep, &path::join(&dir, &name, &sep), &new);
                    }
                    self.forget_below(plugin, &sep, &dir, &name);
                }
            }
            Response::Ask { id, q, kind, name: _, message, choices, all, src, dst } => {
                if let Some(o) = self.ops.iter_mut().find(|o| o.req == Some(id)) {
                    o.dlg.ask(Question { q, kind, message, choices, all_allowed: all, for_all: false, src, dst });
                    self.focus_viewport = Some(o.win.viewport);
                    let msg = format!("A question needs your answer in the {} window", o.dlg.op.verb());
                    self.announce(msg);
                }
            }
            Response::Roots { id, group, path, items, actions } => {
                if let Some(&Pending::Roots(plugin)) = self.pending.get(&id) {
                    self.drives.set(plugin, group, path, items);
                    self.root_actions.insert(plugin, actions.clone());
                    self.drives.set_actions(plugin, actions);
                }
            }
            Response::Hello { .. } | Response::Data { .. } | Response::WriteReady { .. } | Response::Form { .. } | Response::Unlock { .. }
            | Response::Props { .. } | Response::Principals { .. }
            | Response::ShellData { .. } | Response::ShellCwd { .. } => {}
            // A table's rows: its grid takes them (see `grid`).
            Response::Schema { .. } | Response::RowsStatus { .. } | Response::Rows { .. } | Response::CellValue { .. } => {}
        }
    }
}
