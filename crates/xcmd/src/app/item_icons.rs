//! What a location or an item is drawn as, the same wherever it is named:
//! its tab, the path in the panel's header, the lists and the dialogs.

use super::*;
use crate::drives::PlaceIcon;
use crate::panel::ObjectIcon;

impl XcmdApp {
    /// What location `path` of `plugin` is drawn as: a plugin's top level as
    /// the plugin, a drive, a server or an archive as that, any other folder
    /// as one on this computer or not.
    pub(super) fn location_icon(&self, plugin: usize, path: &str) -> PlaceIcon {
        if plugin == BOOKMARKS {
            return PlaceIcon::Top(crate::tabs::RootIcon::Bookmark);
        }
        let info = self.hosts.get(plugin).and_then(Option::as_ref).map(|h| &h.info);
        let sep = info.map_or("/", |i| i.sep.as_str());
        if self.mount_parents.get(plugin).is_some_and(Option::is_some) {
            return if path.is_empty() || path == sep { PlaceIcon::Archive } else { self.folder_icon(plugin, path) };
        }
        let key = self.plugin_keys.get(plugin).map_or("", String::as_str);
        let local = info.map_or(key == crate::settings::LOCAL_KEY, |i| i.local);
        if path.is_empty() || (!local && path == sep) {
            return PlaceIcon::Top(self.plugin_icon(key));
        }
        let parent = path::parent(path, sep).unwrap_or_default();
        let at_top = parent.is_empty() || (!local && parent == sep);
        if let Some(icon) = self.object_icon_in(plugin, if at_top { "" } else { &parent }) {
            return PlaceIcon::Object(icon);
        }
        // The folder says what it is itself (the one above wasn't listed).
        let layout = self.folder_layouts.get(&(plugin, path.to_owned())).map(String::as_str);
        if let Some(icon) = info.and_then(|i| i.folder_icon(layout)).and_then(ObjectIcon::from_name) {
            return PlaceIcon::Object(icon);
        }
        // (A connection that opens in one of its databases has that as its
        // place: only the top level's items are servers.)
        if info.is_none_or(|i| i.root_item_icon.is_none()) {
            if let Some(icon) = self.drives.place_icon_at(plugin, path) {
                return icon;
            }
        }
        // A drive not told of yet is a drive.
        if local && at_top && !path.starts_with(r"\\") { PlaceIcon::Drive } else { self.folder_icon(plugin, path) }
    }

    /// What tab `p`'s folder is drawn as: until it is known, as when the tab
    /// was saved.
    pub(super) fn tab_icon(&self, p: &Panel) -> PlaceIcon {
        match (self.location_icon(p.plugin, &p.listing.path), p.saved_icon) {
            (PlaceIcon::Folder | PlaceIcon::RemoteFolder | PlaceIcon::Grouping, Some(saved)) => saved,
            (icon, _) => icon,
        }
    }

    /// What item `name` of folder `dir` of `plugin` is drawn as.
    pub(super) fn item_icon_at(&self, plugin: usize, dir: &str, name: &str, is_dir: bool) -> PlaceIcon {
        if !is_dir {
            return self.object_icon_in(plugin, dir).map_or(PlaceIcon::File, PlaceIcon::Object);
        }
        let info = self.hosts.get(plugin).and_then(Option::as_ref).map(|h| &h.info);
        let sep = info.map_or("/", |i| i.sep.as_str());
        if dir.is_empty() && info.is_some_and(|i| !i.local) {
            self.location_icon(plugin, &format!("{sep}{name}"))
        } else {
            self.location_icon(plugin, &path::join(dir, name, sep))
        }
    }

    /// What a folder at `path` of `plugin` is drawn as, that is nothing
    /// more: in an archive, as the folder the archive is in; in a database,
    /// as a group of objects.
    pub(super) fn folder_icon(&self, plugin: usize, path: &str) -> PlaceIcon {
        if let Some(Some(mount)) = self.mount_parents.get(plugin) {
            return self.folder_icon(mount.plugin, &mount.dir);
        }
        let local = match self.hosts.get(plugin).and_then(Option::as_ref) {
            Some(host) if crate::drives::groups_objects(&host.info) => return PlaceIcon::Grouping,
            Some(host) => host.info.local,
            None => self.plugin_keys.get(plugin).is_some_and(|k| k == crate::settings::LOCAL_KEY),
        };
        self.drives.folder_icon(plugin, path, local)
    }

    /// How the plugin draws the items of folder `dir`, if it says: by the
    /// layout the folder had when it was last listed.
    fn object_icon_in(&self, plugin: usize, dir: &str) -> Option<ObjectIcon> {
        let info = &self.hosts.get(plugin)?.as_ref()?.info;
        let layout = self.folder_layouts.get(&(plugin, dir.to_owned())).map(String::as_str);
        info.item_icon(dir, layout).and_then(ObjectIcon::from_name)
    }

    /// The icons of operation `o`'s dialog: of what it acts on, and of where
    /// that goes.
    pub(super) fn op_icons(&self, o: &OpenOp) -> (PlaceIcon, PlaceIcon) {
        let from = match (o.names.as_slice(), &o.dlg.several) {
            ([one], None) => self.item_icon_at(o.plugin, &o.dir, one, o.dlg.is_dir),
            _ => self.location_icon(o.plugin, &o.dir),
        };
        let to = o.dlg.dest.as_ref().map_or(PlaceIcon::Folder, |d| match d.name {
            None => self.location_icon(o.destination_plugin, d.dir.trim()),
            // (What is packed becomes an archive.)
            Some(_) if o.dlg.is_dir && o.dlg.op != Op::Pack => self.folder_icon(o.destination_plugin, d.dir.trim()),
            Some(_) => PlaceIcon::File,
        });
        (from, to)
    }
}
