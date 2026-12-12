//! The path in a panel's header: the crumbs of the folders above an
//! archive, and the folders the path being edited may go on with.

use super::*;
use crate::crumbs::{self, Crumb};

impl XcmdApp {
    /// The crumbs of the folders above the archive that `plugin` is
    /// mounted from (and above the archive that one is in, if it is one):
    /// none for a plugin not mounted.
    pub(super) fn mount_crumbs(&self, plugin: usize) -> Vec<Crumb> {
        let Some(parent) = &self.mount_parents[plugin] else { return Vec::new() };
        let Some(info) = self.hosts[parent.plugin].as_ref().map(|h| &h.info) else { return Vec::new() };
        let root_name = crate::panel::root_name(info);
        let outer = self.mount_parents[parent.plugin].as_ref();
        let mut all = self.mount_crumbs(parent.plugin);
        all.extend(crumbs::crumbs(&crumbs::Level {
            plugin: parent.plugin,
            path: &parent.dir,
            sep: &info.sep,
            local: info.local,
            root_name: &root_name,
            mount: outer.map(|o| (o.name.as_str(), o.display.as_str())),
        }));
        all
    }

    /// A crumb of the path was clicked: its folder, in this tab.
    pub(super) fn go_to_crumb(&mut self, idx: usize, plugin: usize, path: String, select: Option<String>) {
        self.active = idx;
        if plugin == self.panel(idx).plugin {
            self.navigate(idx, path, select);
        } else {
            let tab = self.sides[idx].current;
            self.navigate_plugin(idx, tab, plugin, path, None, select);
        }
    }

    /// Tab `idx` needs the folders of folder `dir` in `plugin` (for the
    /// path being edited, or a separator's menu): listed, and given to the
    /// tab when all are read.
    pub(super) fn list_path_names(&mut self, idx: usize, plugin: usize, dir: String) {
        let uid = self.panel(idx).uid;
        let Some(host) = self.hosts.get(plugin).cloned().flatten() else { return };
        let id = host.next_id();
        // A folder that can't be read just has nothing to suggest.
        if host.send(&Request::List { id, path: dir.clone(), base: None }).is_ok() {
            self.pending.insert(id, Pending::PathNames { uid, plugin, dir, names: Vec::new() });
            self.request_plugins.insert(id, plugin);
        }
    }

    /// Answers to [`list_path_names`](Self::list_path_names) are taken
    /// here; any other is given back.
    pub(super) fn path_names_response(&mut self, resp: Response) -> Option<Response> {
        let id = resp.id();
        if !matches!(self.pending.get(&id), Some(Pending::PathNames { .. })) {
            return Some(resp);
        }
        match resp {
            Response::Items { items, .. } => {
                if let Some(Pending::PathNames { names, .. }) = self.pending.get_mut(&id) {
                    let hidden = self.show_hidden;
                    names.extend(items.into_iter().filter(|e| e.is_dir() && (hidden || !e.hidden)).map(|e| e.name));
                }
            }
            Response::Done { .. } | Response::Error { .. } => {
                if let Some(Pending::PathNames { uid, plugin, dir, names }) = self.pending.remove(&id) {
                    self.request_plugins.remove(&id);
                    if let Some(p) = self.tab_by_uid(uid) {
                        p.set_path_names(plugin, dir, names);
                    }
                }
            }
            // A form or question (a password): not for a suggestion.
            Response::Form { .. } | Response::Ask { .. } => {
                if let Some(host) = self.request_plugins.get(&id).and_then(|&plugin| self.hosts[plugin].as_ref()) {
                    host.cancel(id);
                }
            }
            _ => {}
        }
        None
    }

    /// A panel's path is being edited, or a menu of its path is open: the
    /// keyboard is theirs.
    pub(super) fn path_editing(&self) -> bool {
        (0..2).any(|side| self.panel(side).path_edit.is_some() || self.panel(side).path_menu_open)
    }
}
