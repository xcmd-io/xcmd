//! Settings → Plugins: installing and removing plugin packages while xcmd
//! runs, and taking in what that changed (the plugins found again).

use super::*;
use xcmd_core::registry::Origin;

/// A package being installed or removed, in the background.
pub(super) struct PluginJob {
    pub(super) removing: bool,
    name: String,
    rx: Receiver<Result<(), String>>,
}

/// The version this xcmd was released as; `None` for a build of one's own,
/// which has no packages of its own version to install.
#[cfg(not(test))]
fn running_version() -> Option<&'static str> {
    option_env!("XCMD_BUILD_VERSION")
}

/// Tests are of a released build, however they were built.
#[cfg(test)]
fn running_version() -> Option<&'static str> {
    Some("1.0")
}

impl XcmdApp {
    /// Install (Settings → Plugins): package `id` of the channel's
    /// release, now when that release is this version; else with the update
    /// to it, which then downloads with the package.
    pub(super) fn install_plugin(&mut self, ctx: &egui::Context, id: &str) {
        if self.plugin_jobs.contains_key(id) {
            return;
        }
        let name = self.updater.catalog().iter().find(|e| e.id == id).map_or_else(|| id.to_owned(), |e| e.name.clone());
        let Some(running) = running_version() else {
            return self.toast("Plugins install with released builds of xcmd");
        };
        if xcmd_core::config::portable().is_some_and(|p| p.read_only()) {
            return self.toast("xcmd's portable folder is read-only");
        }
        let Some(root) = xcmd_core::config::plugins_dir() else {
            return self.toast("There is no folder for plugins here");
        };
        let Some((asset, version)) = self.updater.latest_package(id) else {
            return self.toast(format!("The {name} plugin isn't in the release for this system"));
        };
        if version != running {
            self.updater.install_with_update(id, ctx);
            return self.toast(format!("The {name} plugin comes with the update to {version}"));
        }
        let (tx, rx) = mpsc::channel();
        let waker = self.waker.clone();
        let package = id.to_owned();
        std::thread::spawn(move || {
            let result = (|| {
                let download = tempfile::tempdir().map_err(|e| e.to_string())?;
                let file = download.path().join(&asset.name);
                let progress = crate::release::Progress::default();
                crate::release::fetch(&asset.url, &asset.digest, asset.size, &file, &progress)?;
                crate::release::packages::install(&file, &asset.name, &root, &package, &version)
            })();
            let _ = tx.send(result);
            waker();
        });
        self.plugin_jobs.insert(id.to_owned(), PluginJob { removing: false, name, rx });
    }

    /// The contributions' keys of package `id`, as found.
    fn package_keys(&self, id: &str) -> Vec<String> {
        self.registry.entries.iter().filter(|e| e.package_id() == id).map(|e| e.key.clone()).collect()
    }

    /// Remove (Settings → Plugins): installed package `id` goes; its file
    /// systems stop first, their tabs saying so. Not while an archive it
    /// opens is open as a folder, whose program uses its files. Its settings
    /// and saved passwords stay, for when it is installed again.
    pub(super) fn remove_plugin(&mut self, id: &str) {
        if self.plugin_jobs.contains_key(id) {
            return;
        }
        let Some(package) = self.registry.packages.iter().find(|p| p.manifest.id == id && p.origin == Origin::Installed) else {
            return;
        };
        let name = package.manifest.name.clone();
        let keys = self.package_keys(id);
        let mounted = (0..self.plugin_keys.len())
            .any(|slot| !self.file_systems.contains(&slot) && self.hosts[slot].is_some() && keys.contains(&self.plugin_keys[slot]));
        if mounted {
            return self.toast(format!("Close the archives the {name} plugin has open first"));
        }
        if xcmd_core::config::portable().is_some_and(|p| p.read_only()) {
            return self.toast("xcmd's portable folder is read-only");
        }
        let Some(root) = xcmd_core::config::plugins_dir() else { return };
        let stopping: Vec<usize> = self.file_systems.iter().copied().filter(|&s| keys.contains(&self.plugin_keys[s])).collect();
        for slot in stopping {
            self.stop_plugin(slot, format!("The {name} plugin was removed"));
        }
        let (tx, rx) = mpsc::channel();
        let waker = self.waker.clone();
        let package = id.to_owned();
        std::thread::spawn(move || {
            let _ = tx.send(crate::release::packages::remove(&root, &package));
            waker();
        });
        self.plugin_jobs.insert(id.to_owned(), PluginJob { removing: true, name, rx });
    }

    /// Takes in the packages installed or removed since the last frame; one
    /// installed from an offer does again what needed it.
    pub(super) fn poll_plugin_jobs(&mut self, ctx: &egui::Context) {
        let mut done = Vec::new();
        for (id, job) in &self.plugin_jobs {
            match job.rx.try_recv() {
                Ok(result) => done.push((id.clone(), result)),
                Err(mpsc::TryRecvError::Disconnected) => done.push((id.clone(), Err("It stopped unexpectedly".into()))),
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        for (id, result) in done {
            let Some(job) = self.plugin_jobs.remove(&id) else { continue };
            self.reload_registry();
            let then = self.offered.remove(&id);
            match (result, job.removing) {
                (Ok(()), false) => {
                    self.toast(format!("The {} plugin is installed", job.name));
                    if let Some(then) = then {
                        self.repeat_offered(ctx, then);
                    }
                }
                (Ok(()), true) => self.toast(format!("The {} plugin is removed", job.name)),
                (Err(e), false) => self.long_toast(format!("The {} plugin couldn't be installed: {e}", job.name)),
                (Err(e), true) => self.long_toast(format!("The {} plugin couldn't be removed: {e}", job.name)),
            }
        }
    }

    /// Finds the plugins again, after a package came or went: a file system
    /// it adds joins the drive menu (and starts when first needed), one it
    /// took stops; archives open with the formats found now.
    pub(super) fn reload_registry(&mut self) {
        let registry = Registry::discover(built_in_packages());
        for problem in &registry.problems {
            eprintln!("xcmd: plugin: {problem}");
        }
        self.apply_registry(registry);
    }

    pub(super) fn apply_registry(&mut self, registry: Registry) {
        let changed_starting: Vec<usize> = self.starting_plugins.keys().copied().filter(|&slot| {
            let key = &self.plugin_keys[slot];
            match (self.registry.entry(key), registry.entry(key)) {
                (Some(old), Some(new)) => old.launch != new.launch,
                _ => false,
            }
        }).collect();
        for &slot in &changed_starting {
            self.starting_plugins.remove(&slot);
        }
        let found: Vec<(String, xcmd_protocol::manifest::Executable)> = registry
            .serving(xcmd_protocol::manifest::role::FILESYSTEM)
            .filter(|e| e.key != crate::settings::LOCAL_KEY)
            .map(|e| (e.key.clone(), e.exe.clone()))
            .collect();
        let gone: Vec<usize> = self.file_systems.iter().copied()
            .filter(|&s| s != LOCAL && !found.iter().any(|(k, _)| *k == self.plugin_keys[s]))
            .collect();
        for slot in gone {
            let name = self.plugin_name(&self.plugin_keys[slot].clone());
            self.stop_plugin(slot, format!("The {name} plugin was removed"));
            self.file_systems.retain(|&s| s != slot);
        }
        for (key, exe) in found {
            // A file system's slot keeps its manifest members (mounts' have none).
            let known = (0..self.plugin_keys.len())
                .find(|&s| self.plugin_keys[s] == key && self.plugin_exes.get(s).is_some_and(Option::is_some));
            let slot = match known {
                Some(slot) => slot,
                None => {
                    let slot = self.plugin_keys.len();
                    self.plugin_keys.push(key.clone());
                    self.hosts.push(None);
                    self.plugin_errors.push(None);
                    self.columns.push(Arc::new(plugin_columns(&self.settings, &key, Vec::new(), None)));
                    slot
                }
            };
            if self.plugin_exes.len() <= slot {
                self.plugin_exes.resize(slot + 1, None);
            }
            self.plugin_exes[slot] = Some(exe);
            if !self.file_systems.contains(&slot) {
                self.file_systems.push(slot);
                self.plugin_errors[slot] = None;
            }
        }
        // Tabs of a file system that wasn't installed (restored, or saved
        // with another set of plugins) are read with it now.
        let rebound: Vec<(usize, usize, usize)> = self.sides.iter().enumerate()
            .flat_map(|(si, s)| s.tabs.iter().enumerate().map(move |(ti, p)| (si, ti, p)))
            .filter(|(_, _, p)| p.plugin == UNKNOWN)
            .filter_map(|(si, ti, p)| {
                let slot = self.file_systems.iter().copied().find(|&s| self.plugin_keys[s] == p.plugin_key)?;
                Some((si, ti, slot))
            })
            .collect();
        for (si, ti, slot) in rebound {
            let p = &mut self.sides[si].tabs[ti];
            let path = p.listing.path.clone();
            p.plugin = slot;
            if self.sides[si].current == ti {
                self.navigate_plugin(si, ti, slot, path, None, None);
            } else {
                self.sides[si].tabs[ti].needs_load = true;
            }
        }
        let registry = Arc::new(registry);
        crate::containers::set_registry(registry.clone());
        crate::containers::inspect_again();
        // Pack's formats are asked again.
        self.pack_formats = None;
        self.pack_formats_rx = None;
        self.registry = registry;
        for slot in changed_starting {
            if !self.file_systems.contains(&slot) || self.plugin_disabled(&self.plugin_keys[slot]) {
                continue;
            }
            let Some(entry) = self.registry.entry(&self.plugin_keys[slot]) else { continue };
            match start_plugin_in_background(&entry.launch, slot, self.waker.clone()) {
                Ok(starting) => { self.starting_plugins.insert(slot, starting); }
                Err(error) => self.fail_plugin_start(slot, error),
            }
        }
    }

    /// What Settings → Plugins lists of the packages found, and of those
    /// the channel's release offers that aren't.
    pub(super) fn package_views(&self) -> (Vec<crate::settings_dlg::PackageView>, Vec<crate::settings_dlg::AvailableView>, Option<String>) {
        use crate::settings_dlg::{AvailableAction, AvailableView, PackageView};
        let running = running_version();
        let installed: Vec<PackageView> = self.registry.packages.iter().enumerate()
            .map(|(i, p)| {
                let id = &p.manifest.id;
                let keys = self.registry.entries.iter().filter(|e| e.package == i).map(|e| e.key.clone()).collect();
                let differs = p.origin == Origin::Installed
                    && running.is_some_and(|r| p.manifest.version.as_deref().is_some_and(|v| v != r));
                PackageView {
                    id: id.clone(),
                    keys,
                    name: p.manifest.name.clone(),
                    version: p.manifest.version.clone(),
                    origin: p.origin.label(),
                    removable: p.origin == Origin::Installed,
                    busy: self.plugin_jobs.contains_key(id),
                    note: differs.then(|| "Of another version than xcmd: the next update brings it in step".to_owned()),
                }
            })
            .collect();
        let latest = self.updater.latest_version();
        let available = self.updater.catalog().iter()
            .filter(|e| !self.registry.packages.iter().any(|p| p.manifest.id == e.id))
            .map(|e| AvailableView {
                id: e.id.clone(),
                name: e.name.clone(),
                description: e.description.clone(),
                action: match () {
                    _ if self.plugin_jobs.contains_key(&e.id) => AvailableAction::Installing,
                    _ if self.updater.requested(&e.id) => AvailableAction::WithUpdate,
                    _ if running.is_none() => AvailableAction::Unavailable,
                    _ if latest == running => AvailableAction::Install,
                    _ => AvailableAction::InstallWithUpdate(latest.unwrap_or_default().to_owned()),
                },
            })
            .collect();
        let note = if !self.updater.enabled() {
            Some(format!("{} Plugins install with xcmd's updates.", self.updater.status))
        } else if running.is_none() {
            Some("This is a build of your own: build plugins with it (cargo build --workspace), or install a released xcmd to install them here.".to_owned())
        } else if latest.is_none() {
            Some("Check for updates in About to see the plugins you can install.".to_owned())
        } else {
            self.updater.catalog_error()
                .filter(|_| self.updater.catalog().is_empty())
                .map(|why| format!("{why}. Check for updates in About to see the plugins you can install."))
        };
        (installed, available, note)
    }
}

/// What an offer to install a plugin does again once it is installed.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Offered {
    /// Opening archive `name` of folder `dir`, in tab `uid` (Ctrl+PgDn, the
    /// viewer, Find Files): `cursor` is where the cursor was.
    OpenArchive { uid: u64, dir: String, name: String, cursor: Option<String> },
    /// Extract (Alt+F9) in tab `uid`, showing folder `dir`.
    Extract { uid: u64, dir: String },
    /// Tab `uid` (restored, of a file system that isn't installed): read.
    Tab { uid: u64 },
    /// Opening the bookmark of file system `key` at `path` on side `side`.
    Bookmark { side: usize, key: String, path: String, new_tab: Option<bool> },
    /// Pack (Alt+F5, or moving: Alt+Shift+F5) in tab `uid`.
    Pack { uid: u64, moving: bool },
    /// The search of tab `uid`, again (it skipped archives).
    Search { uid: u64 },
}

/// An offer to install a plugin, waiting to be shown.
pub(super) struct Offer {
    pub(super) package: crate::release::CatalogEntry,
    /// What needs it ("Opening backup.7z").
    pub(super) what: String,
    pub(super) then: Offered,
}

impl XcmdApp {
    /// The package of the channel's release, not installed, that opens
    /// archive `name`: by its first bytes `prefix` when one does, else by its
    /// name (as choosing an archive plugin goes).
    pub(super) fn offered_archive_plugin(&self, name: &str, prefix: Option<&[u8]>) -> Option<crate::release::CatalogEntry> {
        let offered: Vec<_> = self.offerable().collect();
        prefix
            .and_then(|prefix| offered.iter().find(|e| e.opens(name, Some(prefix))))
            .or_else(|| offered.iter().find(|e| e.opens(name, None)))
            .map(|e| (*e).clone())
    }

    /// The rules of the archives packages not installed open.
    pub(super) fn offered_archive_rules(&self) -> Vec<xcmd_protocol::ContainerRules> {
        self.offerable().flat_map(|e| e.container_rules().cloned()).collect()
    }

    /// The package of the channel's release, not installed, that creates
    /// archives (Pack).
    pub(super) fn offered_creator(&self) -> Option<crate::release::CatalogEntry> {
        self.offerable().find(|e| e.creates()).cloned()
    }

    /// A search that ended skipped archives only a plugin not installed
    /// opens: it offers the plugin, and searches again once it is in.
    pub(super) fn offer_for_searches(&mut self) {
        let mut ended = Vec::new();
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            if std::mem::take(&mut p.search_ended) {
                if let Some(n) = p.results.as_ref().map(|r| r.skipped_archives()).filter(|&n| n > 0) {
                    ended.push((p.uid, n));
                }
            }
        }
        for (uid, n) in ended {
            let rules = self.offered_archive_rules();
            if rules.is_empty() {
                continue;
            }
            let Some(package) = self.offerable().find(|e| e.container_rules().next().is_some()).cloned() else { continue };
            let what = format!("Searching in the {} it skipped", crate::fmt::plural(n, "archive", "archives"));
            self.offer_plugin(package, what, Offered::Search { uid });
        }
    }

    /// The package of the channel's release, not installed, that adds file
    /// system `key`.
    pub(super) fn offered_file_system(&self, key: &str) -> Option<crate::release::CatalogEntry> {
        self.offerable().find(|e| e.adds_file_system(key)).cloned()
    }

    /// The catalog's packages that aren't found here (installed, next to
    /// xcmd or from XCMD_PLUGIN_PATH): those an offer may name. None while
    /// a build of one's own runs, which installs none.
    fn offerable(&self) -> impl Iterator<Item = &crate::release::CatalogEntry> {
        let installs = running_version().is_some();
        self.updater.catalog().iter()
            .filter(move |e| installs && !self.registry.packages.iter().any(|p| p.manifest.id == e.id))
    }

    /// Offers to install `package` because `what` needs it; Install does
    /// `then` again once it is installed. Shown at the next frame.
    pub(super) fn offer_plugin(&mut self, package: crate::release::CatalogEntry, what: String, then: Offered) {
        self.offers.push(Offer { package, what, then });
    }

    /// The offers made since the last frame, as dialogs: "Opening
    /// backup.7z needs the Archives plugin", Install or Not now.
    pub(super) fn show_offers(&mut self, ctx: &egui::Context) {
        for offer in std::mem::take(&mut self.offers) {
            let id = offer.package.id.clone();
            if self.focus_prompt(ctx, |w| matches!(w, PromptFor::InstallPlugin { package, .. } if *package == id)) {
                continue;
            }
            let name = offer.package.name.clone();
            let prompt = Prompt::new(
                PromptText {
                    title: format!("Install the {name} plugin"),
                    context_label: "Plugin",
                    context: name.clone(),
                    context_is_dir: false,
                    label: "",
                    action: "Install",
                    busy_action: "Installing…",
                },
                String::new(),
            )
            .confirm(format!("{} needs the {name} plugin.", offer.what), None, offer.package.description.clone());
            self.open_prompt_for(ctx, PromptFor::InstallPlugin { package: id, then: offer.then }, UNKNOWN, "/".into(), prompt);
        }
    }

    /// Install, in an offer's dialog: installs the package, and then does
    /// again what needed it.
    pub(super) fn accept_offer(&mut self, ctx: &egui::Context, package: String, then: Offered) {
        self.offered.insert(package.clone(), then);
        self.install_plugin(ctx, &package);
        // Not installed now (it comes with an update, or couldn't start).
        if !self.plugin_jobs.contains_key(&package) {
            self.offered.remove(&package);
        }
    }

    /// Does again what an offer was for, now that its plugin is installed.
    pub(super) fn repeat_offered(&mut self, ctx: &egui::Context, then: Offered) {
        match then {
            Offered::OpenArchive { uid, dir, name, cursor } => {
                let Some((side, tab)) = self.tab_index(uid) else { return };
                if self.sides[side].current != tab || self.sides[side].tabs[tab].listing.path != dir {
                    return;
                }
                self.open_container(side, dir, name, cursor);
            }
            Offered::Extract { uid, dir } => {
                let Some((side, tab)) = self.tab_index(uid) else { return };
                if self.sides[side].current == tab && self.sides[side].tabs[tab].listing.path == dir {
                    self.active = side;
                    self.start_extract(ctx);
                }
            }
            // The tab is read with its plugin found (see `apply_registry`).
            Offered::Tab { .. } => {}
            Offered::Pack { uid, moving } => {
                let Some((side, tab)) = self.tab_index(uid) else { return };
                if self.sides[side].current == tab {
                    self.active = side;
                    self.start_pack_as(ctx, moving);
                }
            }
            Offered::Search { uid } => {
                let Some((side, tab)) = self.tab_index(uid) else { return };
                if self.sides[side].current == tab && self.sides[side].tabs[tab].results.is_some() {
                    self.active = side;
                    self.refresh(side);
                }
            }
            Offered::Bookmark { side, key, path, new_tab } => {
                if let Some(i) = self.settings.bookmarks.iter().position(|b| b.plugin == key && b.path == path) {
                    self.open_bookmark_in(side, i, new_tab);
                }
            }
        }
    }
}
