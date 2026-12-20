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
fn running_version() -> Option<&'static str> {
    option_env!("XCMD_BUILD_VERSION")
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

    /// Takes in the packages installed or removed since the last frame.
    pub(super) fn poll_plugin_jobs(&mut self) {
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
            match (result, job.removing) {
                (Ok(()), false) => self.toast(format!("The {} plugin is installed", job.name)),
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
        let registry = Arc::new(registry);
        crate::containers::set_registry(registry.clone());
        crate::containers::inspect_again();
        // Pack's formats are asked again.
        self.pack_formats = None;
        self.pack_formats_rx = None;
        self.registry = registry;
    }

    /// What Settings → Plugins lists of the packages found, and of those
    /// the channel's release offers that aren't.
    pub(super) fn package_views(&self) -> (Vec<crate::settings_dlg::PackageView>, Vec<crate::settings_dlg::AvailableView>, Option<String>) {
        use crate::settings_dlg::{AvailableAction, AvailableView, PackageView};
        let running = running_version();
        let installed: Vec<PackageView> = self.registry.packages.iter()
            .filter(|p| p.origin != Origin::BuiltIn)
            .map(|p| {
                let id = &p.manifest.id;
                let differs = p.origin == Origin::Installed
                    && running.is_some_and(|r| p.manifest.version.as_deref().is_some_and(|v| v != r));
                PackageView {
                    id: id.clone(),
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
