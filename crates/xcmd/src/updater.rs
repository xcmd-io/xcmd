//! Release checks and staged, user-approved replacement.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use sha2::{Digest, Sha256};

use crate::release::packages::{self, PackageAsset, LEGACY};
pub use crate::release::{Channel, NO_RELEASES};
use crate::release::{
    asset_version, check, fetch, fetch_text, hash_file, parse_catalog, parse_release, release_json, Asset,
    CatalogEntry, Progress, Release, CANCELLED, GONE, MAX_BINARY,
};

const INTERVAL: u64 = 24 * 60 * 60;

fn binary(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn check_wait(checked: u64, current: u64) -> u64 {
    INTERVAL.saturating_sub(current.saturating_sub(checked))
}

fn semver(version: &str) -> Option<semver::Version> {
    let (main, suffix) = version
        .split_once(['-', '+'])
        .map_or((version, ""), |(a, _)| (a, &version[a.len()..]));
    let dots = main.bytes().filter(|b| *b == b'.').count();
    if dots > 2 {
        return None;
    }
    semver::Version::parse(&format!("{main}{}{suffix}", ".0".repeat(2 - dots))).ok()
}

fn newer(
    release: &Release,
    installed_channel: Option<Channel>,
    installed_version: Option<&str>,
) -> bool {
    if installed_channel != Some(release.channel) {
        return true;
    }
    let (Some(remote), Some(local)) = (asset_version(&release.name), installed_version) else {
        return true;
    };
    if release.channel == Channel::Prerelease {
        remote > local
    } else {
        match (semver(remote), semver(local)) {
            (Some(remote), Some(local)) => remote > local,
            _ => remote != local,
        }
    }
}

fn installed(exe: &Path) -> (Option<Channel>, Option<String>) {
    if let Some(dir) = exe.parent() {
        if let Ok(marker) = fs::read_to_string(dir.join(".xcmd-release")) {
            let mut lines = marker.lines();
            let channel = lines.next().and_then(Channel::parse);
            let asset = lines.next().and_then(asset_version).map(str::to_owned);
            let prefix = format!("{} sha256:", binary("xcmd"));
            let main_hash = lines.find_map(|line| line.strip_prefix(&prefix));
            if main_hash
                .is_some_and(|expected| hash_file(exe).is_ok_and(|actual| actual == expected))
            {
                return (channel, asset);
            }
        }
    }
    (
        option_env!("XCMD_BUILD_CHANNEL").and_then(Channel::parse),
        option_env!("XCMD_BUILD_VERSION").map(str::to_owned),
    )
}

fn marker_channel(exe: &Path) -> Option<Channel> {
    let marker = fs::read_to_string(exe.parent()?.join(".xcmd-release")).ok()?;
    marker.lines().next().and_then(Channel::parse)
}

/// The key of this installation's update settings: by its path, as one
/// settings file serves every xcmd installed; a portable one's settings
/// are its own, and the folder may move.
fn config_key(exe: &Path) -> String {
    match xcmd_core::config::portable() {
        Some(_) => "portable".to_owned(),
        None => format!("{:x}", Sha256::digest(exe.as_os_str().as_encoded_bytes())),
    }
}

fn config_read(exe: &Path) -> Result<toml::Table, String> {
    let root =
        xcmd_core::config::load().map_err(|e| format!("Cannot load update settings: {e}"))?;
    let Some(updates) = root.get("updates") else {
        return Ok(toml::Table::new());
    };
    let updates = updates.as_table().ok_or("Invalid updates settings")?;
    let Some(installation) = updates.get(&config_key(exe)) else {
        return Ok(toml::Table::new());
    };
    installation
        .as_table()
        .cloned()
        .ok_or_else(|| "Invalid installation update settings".into())
}

fn config_write(exe: &Path, values: &toml::Table, expected: Option<Channel>) -> Result<(), String> {
    xcmd_core::config::update(|root| {
        let updates = root
            .entry("updates")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid updates settings")
            })?;
        let key = config_key(exe);
        if let Some(expected) = expected {
            if let Some(channel) = updates
                .get(&key)
                .and_then(toml::Value::as_table)
                .and_then(|v| v.get("channel"))
                .and_then(toml::Value::as_str)
                .and_then(Channel::parse)
            {
                if channel != expected {
                    return Err(io::Error::other(
                        "update channel changed in another instance; restart xcmd to refresh",
                    ));
                }
            }
        }
        let mut values = values.clone();
        // No absolute path in a portable folder, which may move.
        if xcmd_core::config::portable().is_none() {
            values.insert("exe".into(), exe.to_string_lossy().into_owned().into());
        }
        updates.insert(key.clone(), toml::Value::Table(values));
        prune(updates, &key, now());
        Ok(())
    })
    .map_err(|e| format!("Cannot save update settings: {e}"))
}

/// How long an installation's update settings are kept after its
/// executable is gone and it stopped checking.
const KEEP_GONE: u64 = 30 * INTERVAL;

/// Drops the update settings of other installations (`keep` is this one's
/// key) whose executable is gone and which haven't checked for
/// [`KEEP_GONE`]. An entry from before `exe` was saved counts as gone, so
/// it goes once it hasn't checked for that long. A missing executable alone
/// isn't enough: it may be on a drive that isn't connected right now.
fn prune(updates: &mut toml::Table, keep: &str, now: u64) {
    updates.retain(|key, value| {
        if key == keep {
            return true;
        }
        let Some(entry) = value.as_table() else { return false };
        let exists = entry.get("exe").and_then(toml::Value::as_str).is_some_and(|exe| Path::new(exe).exists());
        let checked = entry.get("checked").and_then(toml::Value::as_integer).and_then(|n| u64::try_from(n).ok()).unwrap_or(0);
        exists || now.saturating_sub(checked) < KEEP_GONE
    });
}

enum Event {
    /// A check's release (cached form), with its catalog's text.
    Checked(Channel, Result<(String, Option<String>), String>),
    /// A download finished, failed or stopped; by its [`Download::id`].
    Downloaded(u64, Result<Box<Prepared>, String>),
}

/// The download in progress.
struct Download {
    /// Tells its `Downloaded` event from that of a download cancelled earlier.
    id: u64,
    name: String,
    started: Instant,
    progress: Arc<Progress>,
}

/// A running download, as the background tasks list shows it.
pub struct DownloadTask {
    /// The release's file name.
    pub name: String,
    pub received: u64,
    pub total: Option<u64>,
    pub verifying: bool,
    pub started: Instant,
}

pub struct Updater {
    exe: PathBuf,
    exe_hash: String,
    config: toml::Table,
    pub channel: Channel,
    pub status: String,
    pub busy: bool,
    pub conflicts: Vec<String>,
    pub replace_unknown: bool,
    /// Why the last download or install failed (the status bar's button
    /// says so); cleared when one starts again.
    pub failure: Option<String>,
    /// The update was handed to the helper: xcmd is closing to be updated.
    pub installing: bool,
    release: Option<Release>,
    /// The channel's release as last checked, also when it isn't newer.
    latest: Option<Release>,
    /// The plugin packages it offers (its catalog), and why there are none.
    catalog: Vec<CatalogEntry>,
    catalog_error: Option<String>,
    /// Plugin packages to install with the update (Settings → Plugins'
    /// Install, when the channel's release isn't this version).
    requested: BTreeSet<String>,
    /// Settings → Plugins asked for the catalog this session.
    catalog_asked: bool,
    prepared: Option<Prepared>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    enabled: bool,
    helper_stdin: Option<std::process::ChildStdin>,
    download: Option<Download>,
    downloads: u64,
}

impl Updater {
    pub fn disabled() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            exe: PathBuf::new(),
            exe_hash: String::new(),
            config: toml::Table::new(),
            channel: Channel::Prerelease,
            status: String::new(),
            busy: false,
            conflicts: Vec::new(),
            replace_unknown: false,
            failure: None,
            installing: false,
            release: None,
            latest: None,
            catalog: Vec::new(),
            catalog_error: None,
            requested: BTreeSet::new(),
            catalog_asked: false,
            prepared: None,
            tx,
            rx,
            enabled: false,
            helper_stdin: None,
            download: None,
            downloads: 0,
        }
    }

    pub fn new() -> Self {
        let mut u = Self::disabled();
        if xcmd_core::config::portable().is_some_and(|p| p.read_only()) {
            u.status = "xcmd's portable folder is read-only, so it isn't updated".into();
            return u;
        }
        u.enabled = true;
        match std::env::current_exe() {
            Ok(exe) => {
                u.exe = exe;
                match file_state(&u.exe) {
                    Ok(hash) => u.exe_hash = hash,
                    Err(error) => {
                        u.status = error;
                        u.enabled = false;
                        return u;
                    }
                }
                match config_read(&u.exe) {
                    Ok(config) => u.config = config,
                    Err(error) => {
                        u.status = error;
                        u.enabled = false;
                        return u;
                    }
                }
                u.channel = if let Some(value) = u.config.get("channel") {
                    match value.as_str().and_then(Channel::parse) {
                        Some(channel) => channel,
                        None => {
                            u.status = "Invalid update channel in settings".into();
                            u.enabled = false;
                            return u;
                        }
                    }
                } else {
                    marker_channel(&u.exe)
                        .or_else(|| option_env!("XCMD_BUILD_CHANNEL").and_then(Channel::parse))
                        .unwrap_or(Channel::Prerelease)
                };
                u.config.insert("channel".into(), u.channel.key().into());
                if let Some(text) = u.config.get("release").and_then(toml::Value::as_str) {
                    match parse_release(text, u.channel) {
                        Ok(release) => u.accept(release),
                        Err(error) => u.status = format!("Cannot read cached update: {error}"),
                    }
                }
            }
            Err(error) => {
                u.enabled = false;
                u.status = format!("Cannot locate xcmd: {error}");
            }
        }
        u
    }

    fn accept(&mut self, release: Release) {
        self.latest = Some(release.clone());
        self.load_catalog();
        let (channel, version) = installed(&self.exe);
        if newer(&release, channel, version.as_deref()) {
            let staged = self.prepared.as_ref().is_some_and(|p| {
                p.release.name == release.name
                    && p.release.digest == release.digest
                    && p.release.channel == release.channel
            });
            if staged {
                self.status = "Update downloaded and verified. Restart when ready.".into();
            } else {
                self.prepared = None;
                self.conflicts.clear();
                self.replace_unknown = false;
                self.status = format!("Update available: {}", release.name);
            }
            self.release = Some(release);
        } else {
            self.prepared = None;
            self.conflicts.clear();
            self.replace_unknown = false;
            self.status = "xcmd is up to date on this channel".into();
            self.release = None;
        }
    }

    /// Reads the cached catalog of the latest release.
    fn load_catalog(&mut self) {
        self.catalog.clear();
        self.catalog_error = None;
        let Some(version) = self.latest.as_ref().and_then(Release::version) else { return };
        match self.config.get("catalog").and_then(toml::Value::as_str) {
            Some(text) => match parse_catalog(text, version) {
                Ok(entries) => self.catalog = entries,
                Err(error) => self.catalog_error = Some(error),
            },
            None if self.latest.as_ref().is_some_and(|r| r.catalog.is_none()) => {
                self.catalog_error = Some("The release has no plugin catalog".into());
            }
            None => self.catalog_error = Some("The plugin catalog couldn't be downloaded".into()),
        }
    }

    /// Settings → Plugins is shown: without a catalog, checks once now
    /// (the daily check fetches it too).
    pub(crate) fn want_catalog(&mut self, ctx: &egui::Context) {
        if self.catalog.is_empty() && !self.catalog_asked && !self.busy {
            self.catalog_asked = true;
            self.start_check(ctx);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_catalog_for_test(&mut self, entries: Vec<CatalogEntry>) {
        self.catalog = entries;
        self.catalog_asked = true;
    }

    /// The plugin packages the channel's release offers.
    pub(crate) fn catalog(&self) -> &[CatalogEntry] {
        &self.catalog
    }

    /// Why the channel's release offers no packages, if it doesn't.
    pub(crate) fn catalog_error(&self) -> Option<&str> {
        self.catalog_error.as_deref()
    }

    /// The version of the channel's release, as last checked.
    pub(crate) fn latest_version(&self) -> Option<&str> {
        self.latest.as_ref().and_then(Release::version)
    }

    /// Package `id`'s asset in the channel's release, with its version.
    pub(crate) fn latest_package(&self, id: &str) -> Option<(Asset, String)> {
        let release = self.latest.as_ref()?;
        let asset = release.packages.iter().find(|p| p.id == id)?.asset.clone();
        Some((asset, release.version()?.to_owned()))
    }

    /// Package `id` is to come with the update.
    pub(crate) fn requested(&self, id: &str) -> bool {
        self.requested.contains(id)
    }

    /// Installs package `id` with the update (the channel's release isn't
    /// this version, so its package isn't either): downloads the update
    /// again with it, unless the one downloaded has it.
    pub(crate) fn install_with_update(&mut self, id: &str, ctx: &egui::Context) {
        self.requested.insert(id.to_owned());
        if self.prepared.as_ref().is_some_and(|p| p.packages.iter().any(|s| s.id == id)) {
            return;
        }
        self.cancel_download();
        self.prepared = None;
        self.download(ctx);
    }

    /// The cached release's file was replaced by a newer build: forget it
    /// so `poll` checks again at once (the check saves what it finds),
    /// rather than retrying a file that will never come back.
    fn forget_release(&mut self) {
        self.release = None;
        self.failure = None;
        self.config.remove("release");
        self.config.remove("checked");
        self.status = "The update was replaced by a newer one; checking again…".into();
    }

    pub fn available(&self) -> bool {
        self.release.is_some()
    }

    /// It can check for updates here (else `status` says why not).
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Checking, with no download running.
    pub fn checking(&self) -> bool {
        self.busy && self.download.is_none()
    }

    /// The version of the update available, from its file's name
    /// (`xcmd-<target>-<version>.zip`), else that name.
    pub fn release_version(&self) -> Option<String> {
        let name = &self.release.as_ref()?.name;
        Some(asset_version(name).unwrap_or(name).to_owned())
    }

    /// When it last checked, in seconds since 1970.
    pub fn last_checked(&self) -> Option<u64> {
        self.config.get("checked").and_then(toml::Value::as_integer).and_then(|n| u64::try_from(n).ok()).filter(|&n| n > 0)
    }

    /// The channel's name as the settings show it.
    pub fn channel_label(&self) -> &'static str {
        self.channel.label()
    }
    pub fn downloaded(&self) -> bool {
        self.prepared.is_some()
    }

    pub fn select(&mut self, channel: Channel, ctx: &egui::Context) {
        if self.busy || channel == self.channel {
            return;
        }
        let mut config = self.config.clone();
        config.insert("channel".into(), channel.key().into());
        config.remove("release");
        config.remove("catalog");
        config.remove("checked");
        if let Err(error) = config_write(&self.exe, &config, None) {
            self.status = error;
            return;
        }
        self.config = config;
        self.channel = channel;
        self.release = None;
        self.latest = None;
        self.load_catalog();
        self.prepared = None;
        self.conflicts.clear();
        self.replace_unknown = false;
        self.start_check(ctx);
    }

    pub fn start_check(&mut self, ctx: &egui::Context) {
        if !self.enabled || self.busy {
            return;
        }
        self.busy = true;
        self.status = "Checking for updates…".into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let channel = self.channel;
        std::thread::spawn(move || {
            // With the catalog of its packages; a release without one (or
            // that can't be read now) still updates xcmd.
            let result = check(channel).map(|release| {
                let catalog = release.catalog.as_ref().and_then(|asset| fetch_text(asset).ok());
                (release_json(&release), catalog)
            });
            let _ = tx.send(Event::Checked(channel, result));
            ctx.request_repaint();
        });
    }

    pub fn download(&mut self, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        let Some(release) = self.release.clone() else {
            return;
        };
        let (id, progress) = self.begin_download(release.name.clone());
        let exe = self.exe.clone();
        let exe_hash = self.exe_hash.clone();
        let requested = self.requested.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let plugins = xcmd_core::config::plugins_dir();
            let result = prepare(&exe, &exe_hash, release, plugins.as_deref(), &requested, &progress);
            let _ = tx.send(Event::Downloaded(id, result.map(Box::new)));
            ctx.request_repaint();
        });
    }

    fn begin_download(&mut self, name: String) -> (u64, Arc<Progress>) {
        self.downloads += 1;
        let progress = Arc::new(Progress::default());
        self.download =
            Some(Download { id: self.downloads, name, started: Instant::now(), progress: progress.clone() });
        self.busy = true;
        self.failure = None;
        self.status = "Downloading and verifying the update…".into();
        (self.downloads, progress)
    }

    /// The download in progress, if any.
    pub fn download_task(&self) -> Option<DownloadTask> {
        let d = self.download.as_ref()?;
        let total = d.progress.total.load(Ordering::Relaxed);
        Some(DownloadTask {
            name: d.name.clone(),
            received: d.progress.received.load(Ordering::Relaxed),
            total: (total > 0).then_some(total),
            verifying: d.progress.verifying.load(Ordering::Relaxed),
            started: d.started,
        })
    }

    /// Stops the download in progress. The UI is free at once; the thread
    /// stops at its next read (at most the read timeout on a stalled
    /// connection), deletes what it staged, and its result is ignored.
    pub fn cancel_download(&mut self) -> bool {
        let Some(d) = self.download.take() else { return false };
        d.progress.cancel.store(true, Ordering::Release);
        self.busy = false;
        self.status = match &self.release {
            Some(release) => format!("Update download cancelled. Update available: {}", release.name),
            None => "Update download cancelled".into(),
        };
        true
    }

    pub fn poll(&mut self, ctx: &egui::Context, auto_restart: bool) {
        if !self.enabled {
            return;
        }
        let mut downloaded = false;
        while let Ok(event) = self.rx.try_recv() {
            if let Event::Downloaded(id, _) = &event {
                // A download cancelled earlier: the UI already moved on.
                if self.download.as_ref().map(|d| d.id) != Some(*id) {
                    continue;
                }
                self.download = None;
            }
            self.busy = false;
            match event {
                Event::Checked(channel, result) if channel == self.channel => {
                    self.config.insert("checked".into(), (now() as i64).into());
                    match result {
                        Ok((text, catalog)) => {
                            match catalog {
                                Some(catalog) => self.config.insert("catalog".into(), catalog.into()),
                                None => self.config.remove("catalog"),
                            };
                            self.config.insert("release".into(), text.clone().into());
                            match parse_release(&text, channel) {
                                Ok(release) => self.accept(release),
                                Err(e) => self.status = e,
                            }
                        }
                        Err(error) if error == NO_RELEASES => {
                            self.release = None;
                            self.status = format!("{NO_RELEASES}.");
                        }
                        Err(error) => self.status = format!("Update check failed: {error}"),
                    }
                    if let Err(error) = config_write(&self.exe, &self.config, Some(channel)) {
                        self.status = error;
                    }
                }
                Event::Checked(_, _) => {}
                Event::Downloaded(_, Ok(prepared)) => {
                    self.conflicts = prepared.conflicts.clone();
                    let ids: Vec<&str> = prepared.packages.iter().map(|p| p.id.as_str()).collect();
                    self.status = match ids.is_empty() {
                        true => "Update downloaded and verified. Restart when ready.".into(),
                        false => format!("Update downloaded and verified, with plugins {}. Restart when ready.", ids.join(", ")),
                    };
                    self.prepared = Some(*prepared);
                    downloaded = true;
                }
                Event::Downloaded(_, Err(error)) if error == GONE => self.forget_release(),
                Event::Downloaded(_, Err(error)) => {
                    self.status = format!("Update download failed: {error}");
                    self.failure = Some(self.status.clone());
                }
            }
        }
        if downloaded && auto_restart {
            self.restart_and_close(ctx);
        }
        let checked = self
            .config
            .get("checked")
            .and_then(toml::Value::as_integer)
            .and_then(|n| u64::try_from(n).ok())
            .unwrap_or(0);
        let wait = check_wait(checked, now());
        if wait == 0 && !self.busy {
            self.start_check(ctx);
        } else if wait > 0 {
            ctx.request_repaint_after(Duration::from_secs(wait));
        }
    }

    pub fn restart_and_close(&mut self, ctx: &egui::Context) {
        match self.restart() {
            Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Err(error) => {
                self.status = format!("Cannot install update: {error}");
                self.failure = Some(self.status.clone());
            }
        }
    }

    pub fn restart(&mut self) -> Result<(), String> {
        self.install(true)
    }

    /// xcmd is closing with an update downloaded: it is installed once xcmd
    /// has exited, without starting it again; the next start says how it
    /// went (see [`take_quiet_result`]). Nothing if none is downloaded.
    pub fn install_on_exit(&mut self) {
        if self.prepared.is_none() {
            return;
        }
        if let Err(error) = self.install(false) {
            eprintln!("xcmd: cannot install the update on exit: {error}");
        }
    }

    /// Hands the downloaded update to the helper, which installs it once xcmd
    /// has exited, and starts xcmd again if `relaunch`.
    fn install(&mut self, relaunch: bool) -> Result<(), String> {
        let prepared = self
            .prepared
            .as_ref()
            .ok_or("No update has been downloaded")?;
        let parent = self.exe.parent().ok_or("Invalid executable path")?;
        let unchanged = |source: &str, destination: &Path| -> Result<String, String> {
            let state = file_state(destination)?;
            if prepared.before.get(source) != Some(&state) {
                return Err(format!(
                    "{} changed after the download; check and download again",
                    destination.display()
                ));
            }
            Ok(state)
        };
        let entry = |source: &str, before: String, after: String| {
            toml::Value::Table(toml::Table::from_iter([
                ("source".into(), source.into()),
                ("before".into(), before.into()),
                ("after".into(), after.into()),
            ]))
        };
        let mut entries = Vec::new();
        let before = unchanged("xcmd", &self.exe)?;
        let staged = prepared.dir.path().join("xcmd");
        let staged_hash = hash_file(&staged).map_err(|e| e.to_string())?;
        if prepared.after.get("xcmd") != Some(&staged_hash) {
            return Err(format!("Staged file changed: {}", staged.display()));
        }
        entries.push(entry("xcmd", before, staged_hash.clone()));
        // Plugins an earlier release put next to xcmd go: packages replace them.
        let custom = if self.replace_unknown { prepared.conflicts.as_slice() } else { &[] };
        for name in prepared.legacy.iter().chain(custom) {
            let before = unchanged(name, &parent.join(name))?;
            entries.push(entry(name, before, "missing".into()));
        }
        let marker = parent.join(".xcmd-release");
        let text = format!(
            "{}\n{}\n{} sha256:{staged_hash}\n",
            prepared.release.channel.key(),
            prepared.release.name,
            binary("xcmd")
        );
        let staged_marker = prepared.dir.path().join("release-marker");
        fs::write(&staged_marker, text).map_err(|e| format!("Cannot stage release marker: {e}"))?;
        let marker_hash = hash_file(&staged_marker).map_err(|e| e.to_string())?;
        entries.push(entry("release-marker", file_state(&marker)?, marker_hash));
        let mut packages = Vec::new();
        for package in &prepared.packages {
            let staged = package.dir.path().to_str().ok_or("The plugin folder's path isn't valid Unicode")?;
            packages.push(toml::Value::Table(toml::Table::from_iter([
                ("id".into(), package.id.clone().into()),
                ("version".into(), package.version.clone().into()),
                ("staged".into(), staged.into()),
            ])));
        }
        let manifest = toml::Table::from_iter([
            ("files".into(), toml::Value::Array(entries)),
            ("packages".into(), toml::Value::Array(packages)),
        ]);
        fs::write(
            prepared.dir.path().join("manifest.toml"),
            toml::to_string(&manifest).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("Cannot write update plan: {e}"))?;
        let helper = prepared.dir.path().join(binary("update-helper"));
        fs::copy(&self.exe, &helper).map_err(|e| format!("Cannot prepare update helper: {e}"))?;
        if hash_file(&helper).map_err(|e| e.to_string())? != self.exe_hash {
            return Err("The running executable changed; restart xcmd before updating".into());
        }
        let mut command = Command::new(helper);
        command.arg("--xcmd-update-helper").arg(prepared.dir.path()).arg(&self.exe);
        if !relaunch {
            command.arg(NO_RELAUNCH);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Cannot start update helper: {e}"))?;
        self.helper_stdin = child.stdin.take();
        if self.helper_stdin.is_none() {
            return Err("Cannot communicate with update helper".into());
        }
        let prepared = self.prepared.take().ok_or("Update was lost")?;
        let _stage = prepared.dir.keep();
        for package in prepared.packages {
            let _staged = package.dir.keep();
        }
        self.installing = true;
        Ok(())
    }
}

/// A plugin package unpacked for an update, beside its installed versions.
struct StagedPackage {
    id: String,
    version: String,
    dir: tempfile::TempDir,
}

struct Prepared {
    dir: tempfile::TempDir,
    release: Release,
    /// Plugins next to xcmd that an earlier release didn't put there as
    /// they are: kept, unless `replace_unknown`.
    conflicts: Vec<String>,
    /// Plugins an earlier release put next to xcmd, unchanged: removed.
    legacy: Vec<String>,
    packages: Vec<StagedPackage>,
    before: BTreeMap<String, String>,
    after: BTreeMap<String, String>,
}

fn file_state(path: &Path) -> Result<String, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
            hash_file(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))
        }
        Ok(_) => Err(format!(
            "Cannot replace non-regular file {}",
            path.display()
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok("missing".into()),
        Err(e) => Err(format!("Cannot inspect {}: {e}", path.display())),
    }
}

/// The plugins the release marker lists next to xcmd (earlier releases
/// shipped them there), with their digests.
fn legacy_known(exe: &Path) -> BTreeMap<String, String> {
    let Some(dir) = exe.parent() else {
        return BTreeMap::new();
    };
    let Ok(marker) = fs::read_to_string(dir.join(".xcmd-release")) else {
        return BTreeMap::new();
    };
    marker
        .lines()
        .skip(2)
        .filter_map(|line| {
            let (name, hash) = line.split_once(" sha256:")?;
            LEGACY
                .iter()
                .any(|(p, _)| binary(p) == name)
                .then(|| (name.into(), hash.into()))
        })
        .collect()
}
/// What is next to xcmd before an update: xcmd, and the plugins earlier
/// releases put there.
struct Snapshot {
    /// The state of each (`missing` if it isn't there).
    before: BTreeMap<String, String>,
    /// The plugins there as the release marker lists them: removed.
    legacy: Vec<String>,
    /// Those changed since, or not listed: kept as overrides.
    conflicts: Vec<String>,
    /// The packages that replace them, when the marker lists any: an
    /// installation from before packages.
    migrating: HashSet<&'static str>,
}

fn snapshot(exe: &Path, exe_hash: &str) -> Result<Snapshot, String> {
    let parent = exe.parent().ok_or("Invalid executable path")?;
    let known = legacy_known(exe);
    let mut snapshot = Snapshot { before: BTreeMap::new(), legacy: Vec::new(), conflicts: Vec::new(), migrating: HashSet::new() };
    let main_state = file_state(exe)?;
    if main_state != exe_hash {
        return Err("The running executable changed; restart xcmd before updating".into());
    }
    snapshot.before.insert("xcmd".into(), main_state);
    if !known.is_empty() {
        snapshot.migrating.insert(packages::BUILT_IN_BEFORE);
    }
    for (plugin, package) in LEGACY {
        let name = binary(plugin);
        let path = parent.join(&name);
        let state = match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
                "non-regular".to_owned()
            }
            _ => file_state(&path)?,
        };
        if state != "missing" {
            if known.get(&name) == Some(&state) {
                snapshot.legacy.push(name.clone());
            } else {
                snapshot.conflicts.push(name.clone());
            }
            if !known.is_empty() {
                snapshot.migrating.extend(package);
            }
        }
        snapshot.before.insert(name, state);
    }
    Ok(snapshot)
}

/// Downloads, unpacks and checks the release in a staging folder next to
/// xcmd, with the plugin packages it updates (each installed one, and on
/// the first update of an installation from before packages, those that
/// replace its plugins) unpacked beside their installed versions under
/// `plugins`. Returns `Err(CANCELLED)` soon after `progress.cancel` is
/// set; every staging folder is deleted on every error.
fn prepare(
    exe: &Path,
    exe_hash: &str,
    release: Release,
    plugins: Option<&Path>,
    requested: &BTreeSet<String>,
    progress: &Progress,
) -> Result<Prepared, String> {
    let cancelled = || progress.cancel.load(Ordering::Acquire);
    let parent = exe.parent().ok_or("Invalid executable path")?;
    let snapshot = snapshot(exe, exe_hash)?;
    let version = asset_version(&release.name).ok_or("Invalid package name")?;
    // Besides those installed: those replacing plugins next to xcmd, and
    // those asked for in Settings → Plugins.
    let mut also: HashSet<&str> = snapshot.migrating.clone();
    also.extend(requested.iter().map(String::as_str));
    let wanted: Vec<PackageAsset> = match plugins {
        Some(root) => packages::wanted(root, &release.packages, version, &also).into_iter().cloned().collect(),
        None => Vec::new(),
    };
    let dir = tempfile::Builder::new()
        .prefix(".xcmd-update-")
        .tempdir_in(parent)
        .map_err(|e| format!("Cannot stage update in {}: {e}", parent.display()))?;
    let sizes = std::iter::once(release.size).chain(wanted.iter().map(|p| p.asset.size));
    progress.total.store(sizes.map(|s| s.unwrap_or(0)).sum(), Ordering::Relaxed);
    fetch(&release.url, &release.digest, release.size, &dir.path().join("package"), progress)?;
    let file_of = |p: &PackageAsset| dir.path().join(format!("package-{}", p.id));
    for package in &wanted {
        fetch(&package.asset.url, &package.asset.digest, package.asset.size, &file_of(package), progress)?;
    }
    progress.verifying.store(true, Ordering::Relaxed);
    if cancelled() {
        return Err(CANCELLED.into());
    }
    extract(dir.path(), &release.name)?;
    let mut staged = Vec::new();
    for package in &wanted {
        if cancelled() {
            return Err(CANCELLED.into());
        }
        let root = plugins.ok_or("No plugin folder")?;
        let unpacked = packages::unpack(&file_of(package), &package.asset.name, root, &package.id, version)?;
        staged.push(StagedPackage { id: package.id.clone(), version: version.to_owned(), dir: unpacked });
    }
    let mut after = BTreeMap::new();
    after.insert("xcmd".to_owned(), hash_file(&dir.path().join("xcmd")).map_err(|e| e.to_string())?);
    Ok(Prepared {
        dir,
        release,
        conflicts: snapshot.conflicts,
        legacy: snapshot.legacy,
        packages: staged,
        before: snapshot.before,
        after,
    })
}

#[cfg(windows)]
fn extract(stage: &Path, asset: &str) -> Result<(), String> {
    let root = asset.strip_suffix(".zip").ok_or("Invalid ZIP asset")?;
    for name in [binary("xcmd")] {
        let source = format!("{root}/{name}");
        let mut output = File::create(stage.join(if name == binary("xcmd") {
            "xcmd"
        } else {
            &name
        }))
        .map_err(|e| e.to_string())?;
        let package = File::open(stage.join("package")).map_err(|e| format!("Invalid update ZIP: {e}"))?;
        let size = read_zip_file(package, &source, &mut output, MAX_BINARY)
            .map_err(|e| format!("Cannot extract {source}: {e}"))?;
        if size == 0 {
            return Err(format!("Empty update executable: {source}"));
        }
    }
    Ok(())
}

/// Copies file `name` of ZIP `file` to `output`, checking its CRC; at most
/// `limit` bytes. The updater (and the plugin installer) read packages
/// themselves, so no archive plugin is needed to update or to install one.
#[cfg_attr(not(windows), allow(dead_code))]
fn read_zip_file(file: File, name: &str, output: &mut impl Write, limit: u64) -> io::Result<u64> {
    use rawzip::CompressionMethod;
    let invalid = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_owned());
    let mut buffer = vec![0; rawzip::RECOMMENDED_BUFFER_SIZE];
    let archive = rawzip::ZipArchive::from_seekable(file, &mut buffer).map_err(io::Error::other)?;
    let mut found = None;
    let mut entries = archive.entries(&mut buffer);
    while let Some(record) = entries.next_entry().map_err(io::Error::other)? {
        if record.is_dir() || record.file_path().as_ref() != name.as_bytes() {
            continue;
        }
        if record.flags().is_encrypted() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "Encrypted ZIP entries are not supported"));
        }
        if record.uncompressed_size_hint() > limit {
            return Err(invalid("ZIP entry exceeds the read limit"));
        }
        found = Some((record.wayfinder(), record.compression_method()));
        break;
    }
    let (wayfinder, method) = found.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "ZIP file not found"))?;
    let local = archive.get_entry(wayfinder).map_err(io::Error::other)?;
    let raw = local.reader();
    let reader: Box<dyn Read> = match method {
        CompressionMethod::STORE => Box::new(raw),
        CompressionMethod::DEFLATE => Box::new(flate2::read::DeflateDecoder::new(raw)),
        other => return Err(io::Error::new(io::ErrorKind::Unsupported, format!("Unsupported ZIP compression: {other:?}"))),
    };
    let mut verified = local.verifying_reader(reader);
    let copied = io::copy(&mut (&mut verified).take(limit + 1), output)?;
    if copied > limit {
        return Err(invalid("ZIP entry exceeds the read limit"));
    }
    Ok(copied)
}

#[cfg(unix)]
fn extract(stage: &Path, asset: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let root = asset.strip_suffix(".tar.gz").ok_or("Invalid tar asset")?;
    let names = HashSet::from(["xcmd".to_owned()]);
    let file = File::open(stage.join("package")).map_err(|e| e.to_string())?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut found = HashSet::new();
    for item in archive
        .entries()
        .map_err(|e| format!("Invalid update archive: {e}"))?
    {
        let mut item = item.map_err(|e| format!("Invalid update entry: {e}"))?;
        let path = item.path().map_err(|e| e.to_string())?;
        let Some(path) = path.to_str() else { continue };
        let Some(name) = path.strip_prefix(&format!("{root}/")) else {
            continue;
        };
        if !names.contains(name) {
            continue;
        }
        let name = name.to_owned();
        if !item.header().entry_type().is_file()
            || item.size() == 0
            || item.size() > MAX_BINARY
            || !found.insert(name.clone())
        {
            return Err(format!("Invalid or duplicate update executable: {name}"));
        }
        let output = stage.join(&name);
        let mut file = File::create(&output).map_err(|e| e.to_string())?;
        io::copy(&mut item, &mut file).map_err(|e| format!("Cannot extract {name}: {e}"))?;
        fs::set_permissions(output, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    if found != names {
        return Err("Update package is missing an executable".into());
    }
    Ok(())
}

#[cfg(not(any(windows, unix)))]
fn extract(_: &Path, _: &str) -> Result<(), String> {
    Err("Updates are unsupported on this platform".into())
}

struct PlanEntry {
    source: PathBuf,
    destination: PathBuf,
    before: String,
    after: String,
}

/// The update plan the helper was given (`manifest.toml`), checked: the
/// files to replace or remove next to xcmd, and the packages to switch
/// under `plugins`.
fn plan(stage: &Path, exe: &Path, plugins: Option<&Path>) -> Result<(Vec<PlanEntry>, Vec<packages::Switch>), String> {
    let parent = exe.parent().ok_or("Invalid executable path")?;
    if stage.parent() != Some(parent)
        || !stage
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.starts_with(".xcmd-update-"))
    {
        return Err("Invalid update staging directory".into());
    }
    let manifest: toml::Table = fs::read_to_string(stage.join("manifest.toml"))
        .map_err(|e| format!("Cannot read update plan: {e}"))?
        .parse()
        .map_err(|e| format!("Invalid update plan: {e}"))?;
    let files = manifest
        .get("files")
        .and_then(toml::Value::as_array)
        .ok_or("Missing update files")?;
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut destinations = HashSet::new();
    for file in files {
        let table = file.as_table().ok_or("Invalid update file")?;
        let source = table
            .get("source")
            .and_then(toml::Value::as_str)
            .ok_or("Missing update source")?;
        let destination = if source == "xcmd" {
            exe.to_path_buf()
        } else if source == "release-marker" {
            parent.join(".xcmd-release")
        } else if LEGACY.iter().any(|(p, _)| binary(p) == source) {
            parent.join(source)
        } else {
            return Err("Invalid update source".into());
        };
        if !destinations.insert(destination.clone()) {
            return Err("Multiple update files target the same path".into());
        }
        if !seen.insert(source.to_owned()) {
            return Err("Duplicate update source".into());
        }
        let before = table
            .get("before")
            .and_then(toml::Value::as_str)
            .ok_or("Missing original file digest")?
            .to_owned();
        let after = table
            .get("after")
            .and_then(toml::Value::as_str)
            .ok_or("Missing update file digest")?
            .to_owned();
        // Plugins an earlier release put next to xcmd are only removed.
        let removed = LEGACY.iter().any(|(p, _)| binary(p) == source);
        let source = stage.join(source);
        if removed != (after == "missing") {
            return Err("Invalid update file".into());
        }
        if !removed && file_state(&source)? != after {
            return Err(format!("Staged file changed: {}", source.display()));
        }
        if file_state(&destination)? != before {
            return Err(format!(
                "File changed before update: {}",
                destination.display()
            ));
        }
        entries.push(PlanEntry {
            source,
            destination,
            before,
            after,
        });
    }
    if !seen.contains("xcmd") || !seen.contains("release-marker") {
        return Err("Incomplete update plan".into());
    }
    let switches = packages::plan(&manifest, plugins)?;
    Ok((entries, switches))
}

/// Switches the packages, then replaces the files; a failure undoes both.
fn install_planned(stage: &Path, entries: &[PlanEntry], switches: &[packages::Switch]) -> Result<(), String> {
    let done = packages::switch(switches)?;
    replace_files(stage, entries).map_err(|error| {
        let failures = packages::undo(&done);
        match failures.is_empty() {
            true => error,
            false => format!("{error} Plugin packages could not be restored: {}", failures.join("; ")),
        }
    })
}

fn replace_files(stage: &Path, entries: &[PlanEntry]) -> Result<(), String> {
    let backup_dir = stage.join("backup");
    fs::create_dir(&backup_dir).map_err(|e| format!("Cannot create backup directory: {e}"))?;
    let mut backed_up = Vec::<usize>::new();
    let mut installed = Vec::<usize>::new();
    let result = (|| {
        for (i, entry) in entries.iter().enumerate() {
            if file_state(&entry.destination)? != entry.before {
                return Err(format!(
                    "File changed before replacement: {}",
                    entry.destination.display()
                ));
            }
            if entry.before != "missing" {
                let backup = backup_dir.join(i.to_string());
                let mut last_error = None;
                for _ in 0..100 {
                    match fs::rename(&entry.destination, &backup) {
                        Ok(()) => {
                            last_error = None;
                            break;
                        }
                        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                            last_error = Some(error);
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        Err(error) => {
                            return Err(format!(
                                "Cannot back up {}: {error}",
                                entry.destination.display()
                            ))
                        }
                    }
                }
                if let Some(error) = last_error {
                    return Err(format!(
                        "Cannot back up {}: {error}",
                        entry.destination.display()
                    ));
                }
                backed_up.push(i);
                if file_state(&backup)? != entry.before {
                    return Err(format!(
                        "File changed during replacement: {}",
                        entry.destination.display()
                    ));
                }
            }
            if entry.after == "missing" {
                continue;
            }
            let parent = entry.destination.parent().ok_or("Invalid destination")?;
            let mut temp = tempfile::NamedTempFile::new_in(parent)
                .map_err(|e| format!("Cannot stage replacement: {e}"))?;
            let mut source =
                File::open(&entry.source).map_err(|e| format!("Cannot read staged file: {e}"))?;
            io::copy(&mut source, &mut temp)
                .map_err(|e| format!("Cannot copy staged file: {e}"))?;
            temp.as_file()
                .set_permissions(source.metadata().map_err(|e| e.to_string())?.permissions())
                .map_err(|e| format!("Cannot set executable permissions: {e}"))?;
            temp.as_file()
                .sync_all()
                .map_err(|e| format!("Cannot flush staged file: {e}"))?;
            if hash_file(temp.path()).map_err(|e| format!("Cannot verify replacement: {e}"))?
                != entry.after
            {
                return Err(format!(
                    "Staged file changed during replacement: {}",
                    entry.source.display()
                ));
            }
            temp.persist_noclobber(&entry.destination).map_err(|e| {
                format!(
                    "Cannot install {}: {}",
                    entry.destination.display(),
                    e.error
                )
            })?;
            installed.push(i);
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut failures = Vec::new();
        for &i in installed.iter().rev() {
            let entry = &entries[i];
            match file_state(&entry.destination) {
                Ok(state) if state == entry.after => {
                    if let Err(e) = fs::remove_file(&entry.destination) {
                        failures.push(format!("{}: {e}", entry.destination.display()));
                    }
                }
                other => failures.push(format!(
                    "{} changed during rollback: {other:?}",
                    entry.destination.display()
                )),
            }
        }
        for &i in backed_up.iter().rev() {
            let entry = &entries[i];
            let backup = backup_dir.join(i.to_string());
            if let Err(e) = fs::hard_link(&backup, &entry.destination) {
                failures.push(format!("{}: {e}", entry.destination.display()));
            }
        }
        if failures.is_empty() {
            return Err(format!("{error}. Previous files were restored."));
        }
        return Err(format!(
            "{error}. Rollback failed: {}. Backups remain in {}",
            failures.join("; "),
            backup_dir.display()
        ));
    }
    Ok(())
}

/// The helper's last argument when xcmd closed with an update downloaded:
/// install, but don't start xcmd again.
pub const NO_RELAUNCH: &str = "--no-relaunch";

/// Where the helper leaves how a quiet install went (installed on exit),
/// next to xcmd: its message, then the staging folder to clean up.
fn quiet_result_file(exe: &Path) -> Option<PathBuf> {
    Some(exe.parent()?.join(".xcmd-update-result"))
}

/// At startup: how an update installed when xcmd last closed went, if one
/// was, as `--xcmd-update-result` gives it (the message, and the staging
/// folder to clean up); the note is removed.
pub fn take_quiet_result() -> Option<(String, Option<PathBuf>)> {
    let file = quiet_result_file(&std::env::current_exe().ok()?)?;
    let text = fs::read_to_string(&file).ok()?;
    let _ = fs::remove_file(&file);
    let mut lines = text.lines();
    let message = lines.next()?.to_owned();
    let stage = lines.next().filter(|l| !l.is_empty()).map(PathBuf::from);
    Some((message, stage))
}

/// Runs in a copy of the old executable; stdin closes when the original app
/// exits. Then starts xcmd again, unless `relaunch` is false (xcmd was
/// closed): then it leaves how it went for the next start.
pub fn helper(stage: &Path, exe: &Path, relaunch: bool) -> Result<(), String> {
    io::stdin()
        .read_to_end(&mut Vec::new())
        .map_err(|e| format!("Cannot wait for xcmd to exit: {e}"))?;
    let plugins = xcmd_core::config::plugins_dir();
    let result = plan(stage, exe, plugins.as_deref())
        .and_then(|(entries, switches)| install_planned(stage, &entries, &switches));
    let success = result.is_ok();
    let message = match result {
        Ok(()) => "Update installed successfully.".to_owned(),
        Err(error) => format!("Update failed: {error}"),
    };
    if !relaunch {
        let note = quiet_result_file(exe).ok_or("Invalid executable path")?;
        let stage = if success { stage.display().to_string() } else { String::new() };
        return fs::write(&note, format!("{message}\n{stage}\n")).map_err(|e| format!("{message} Cannot note it: {e}"));
    }
    let mut command = Command::new(exe);
    command.arg("--xcmd-update-result").arg(&message);
    if success {
        command.arg(stage);
    }
    command.spawn().map_err(|e| {
        format!(
            "{message} Cannot restart {}: {e}. Update files remain in {}",
            exe.display(),
            stage.display()
        )
    })?;
    Ok(())
}

/// At startup, in the background: removes the plugin package versions an
/// update replaced, and what failed updates left.
pub fn clean_plugins() {
    if let Some(root) = xcmd_core::config::plugins_dir() {
        std::thread::spawn(move || packages::clean(&root));
    }
}

pub fn clean_after_restart(stage: PathBuf) {
    std::thread::spawn(move || {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        if stage.parent() != exe.parent()
            || !stage
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with(".xcmd-update-"))
            || !stage.join("manifest.toml").is_file()
            || fs::symlink_metadata(&stage)
                .map_or(true, |m| !m.is_dir() || m.file_type().is_symlink())
        {
            eprintln!(
                "xcmd: refusing to remove invalid update staging directory {}",
                stage.display()
            );
            return;
        }
        for _ in 0..100 {
            match fs::remove_dir_all(&stage) {
                Ok(()) => return,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return,
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        eprintln!(
            "xcmd: cannot clean up update staging directory {}",
            stage.display()
        );
    });
}

#[cfg(test)]
mod tests {
    use crate::release::target;

    #[test]
    fn an_update_installed_on_exit_is_reported_at_the_next_start() {
        let note = super::quiet_result_file(&std::env::current_exe().unwrap()).unwrap();
        std::fs::write(&note, "Update installed successfully.\n/x/.xcmd-update-1\n").unwrap();
        let (message, stage) = super::take_quiet_result().expect("noted");
        assert_eq!(message, "Update installed successfully.");
        assert_eq!(stage, Some(std::path::PathBuf::from("/x/.xcmd-update-1")));
        assert!(!note.exists(), "said once");
        assert!(super::take_quiet_result().is_none());
    }

    use super::*;

    #[test]
    fn packages_are_read_without_an_archive_plugin() {
        use rawzip::CompressionMethod;
        let mut bytes = Vec::new();
        let mut writer = rawzip::ZipArchiveWriter::new(&mut bytes);
        for (name, data, method) in [("pkg/xcmd.exe", &b"stored bytes"[..], CompressionMethod::STORE), ("pkg/big.exe", &[7u8; 5000][..], CompressionMethod::DEFLATE)] {
            let (mut file, config) = writer.new_file(name).compression_method(method).start().unwrap();
            if method == CompressionMethod::DEFLATE {
                let encoder = flate2::write::DeflateEncoder::new(&mut file, flate2::Compression::default());
                let mut sink = config.wrap(encoder);
                sink.write_all(data).unwrap();
                let (encoder, descriptor) = sink.finish().unwrap();
                encoder.finish().unwrap();
                file.finish(descriptor).unwrap();
            } else {
                let mut sink = config.wrap(&mut file);
                sink.write_all(data).unwrap();
                let (_, descriptor) = sink.finish().unwrap();
                file.finish(descriptor).unwrap();
            }
        }
        writer.finish().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package");
        fs::write(&path, &bytes).unwrap();
        let read = |name: &str, limit: u64| {
            let mut out = Vec::new();
            read_zip_file(File::open(&path).unwrap(), name, &mut out, limit).map(|_| out)
        };
        assert_eq!(read("pkg/xcmd.exe", 100).unwrap(), b"stored bytes");
        assert_eq!(read("pkg/big.exe", 10_000).unwrap(), vec![7u8; 5000]);
        assert_eq!(read("pkg/missing.exe", 100).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(read("pkg/big.exe", 100).is_err(), "over the limit");
    }

    #[test]
    fn update_settings_of_installations_long_gone_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("xcmd.exe");
        std::fs::write(&here, b"").unwrap();
        let gone = dir.path().join("gone").join("xcmd.exe");
        let now = 100 * INTERVAL;
        let entry = |exe: Option<&Path>, checked: u64| {
            let mut t = toml::Table::new();
            if let Some(exe) = exe {
                t.insert("exe".into(), exe.to_string_lossy().into_owned().into());
            }
            t.insert("checked".into(), (checked as i64).into());
            toml::Value::Table(t)
        };
        let mut updates = toml::Table::new();
        updates.insert("this".into(), entry(Some(&gone), 0));
        updates.insert("present".into(), entry(Some(&here), 0));
        updates.insert("gone, recent".into(), entry(Some(&gone), now - INTERVAL));
        updates.insert("gone, old".into(), entry(Some(&gone), now - KEEP_GONE));
        updates.insert("old format, recent".into(), entry(None, now - INTERVAL));
        updates.insert("old format, old".into(), entry(None, 0));
        updates.insert("never checked, gone".into(), entry(Some(&gone), 0));
        updates.insert("not a table".into(), toml::Value::from(1));
        prune(&mut updates, "this", now);
        let mut kept: Vec<_> = updates.keys().map(String::as_str).collect();
        kept.sort_unstable();
        assert_eq!(kept, ["gone, recent", "old format, recent", "present", "this"]);
    }

    fn metadata(channel: Channel, version: &str) -> String {
        metadata_with(channel, version, &[])
    }

    /// Release metadata with the app's asset and these other assets.
    fn metadata_with(channel: Channel, version: &str, others: &[String]) -> String {
        let asset = |name: &str| format!(
            r#"{{"name":"{name}","digest":"sha256:{}","size":10,"browser_download_url":"https://github.com/xcmd-io/xcmd/releases/download/tag/{name}"}}"#,
            "a".repeat(64)
        );
        let (t, ext) = target().unwrap();
        let names = std::iter::once(format!("xcmd-{t}-{version}{ext}")).chain(others.iter().cloned());
        let assets: Vec<String> = names.map(|n| asset(&n)).collect();
        format!(
            r#"{{"draft":false,"prerelease":{},"assets":[{}]}}"#,
            channel == Channel::Prerelease,
            assets.join(",")
        )
    }

    #[test]
    fn releases_bring_their_plugin_packages_for_this_platform() {
        let (t, ext) = target().unwrap();
        let others = [
            format!("xcmd-plugin-sftp-{t}-1.2.0{ext}"),
            format!("xcmd-plugin-archives-{t}-1.2.0{ext}"),
            format!("xcmd-plugin-s3-{t}-1.1.0{ext}"),
            format!("xcmd-plugin-sftp-other-target-1.2.0{ext}"),
            // The compatibility archive, for xcmd from before packages.
            format!("xcmd-1.2.0-{t}{ext}"),
            "plugins-1.2.0.json".to_owned(),
        ];
        let release = parse_release(&metadata_with(Channel::Release, "1.2.0", &others), Channel::Release).unwrap();
        assert_eq!(release.name, format!("xcmd-{t}-1.2.0{ext}"), "the app's asset, not a package's");
        assert_eq!(asset_version(&release.name), Some("1.2.0"));
        assert_eq!(asset_version(&format!("xcmd-1.1.0-{t}{ext}")), Some("1.1.0"), "as release markers from before packages name it");
        assert_eq!(asset_version(&format!("xcmd-plugin-sftp-{t}-1.2.0{ext}")), None);
        assert_eq!(release.size, Some(10));
        let ids: Vec<&str> = release.packages.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["sftp", "archives"], "this version and target only");

        // What is cached reads back the same.
        assert_eq!(release.catalog.as_ref().map(|c| c.name.as_str()), Some("plugins-1.2.0.json"));
        let cached = parse_release(&release_json(&release), Channel::Release).unwrap();
        assert!(cached.catalog.is_some());
        assert_eq!(cached.packages.len(), 2);
        assert_eq!(cached.packages[1].asset.url, release.packages[1].asset.url);
        assert_eq!(cached.size, Some(10));

        let twice = [format!("xcmd-plugin-sftp-{t}-1.2.0{ext}"), format!("xcmd-plugin-sftp-{t}-1.2.0{ext}")];
        assert!(parse_release(&metadata_with(Channel::Release, "1.2.0", &twice), Channel::Release).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn zip_extraction_does_not_extract_unsafe_paths() {
        let dir = tempfile::tempdir().unwrap();
        let (t, ext) = target().unwrap();
        let asset = format!("xcmd-{t}-1.0{ext}");
        let root = asset.strip_suffix(".zip").unwrap();
        let mut writer =
            rawzip::ZipArchiveWriter::new(File::create(dir.path().join("package")).unwrap());
        for name in [binary("xcmd")] {
            let (mut output, config) = writer.new_file(format!("{root}/{name}")).start().unwrap();
            let mut sink = config.wrap(&mut output);
            sink.write_all(b"binary").unwrap();
            let (_, descriptor) = sink.finish().unwrap();
            output.finish(descriptor).unwrap();
        }
        let unsafe_path = format!("{root}/../escape");
        let (mut output, config) = writer
            .new_file(rawzip::path::EntryPath::verbatim(unsafe_path.as_bytes()))
            .start()
            .unwrap();
        let mut sink = config.wrap(&mut output);
        sink.write_all(b"unsafe").unwrap();
        let (_, descriptor) = sink.finish().unwrap();
        output.finish(descriptor).unwrap();
        writer.finish().unwrap();
        if extract(dir.path(), &asset).is_ok() {
            assert_eq!(fs::read(dir.path().join("xcmd")).unwrap(), b"binary");
        }
        assert!(!dir.path().join("escape").exists());
    }

    #[cfg(unix)]
    #[test]
    fn tar_extraction_rejects_duplicate_executables() {
        let dir = tempfile::tempdir().unwrap();
        let (t, ext) = target().unwrap();
        let asset = format!("xcmd-{t}-1.0{ext}");
        let root = asset.strip_suffix(".tar.gz").unwrap();
        let writer = flate2::write::GzEncoder::new(
            File::create(dir.path().join("package")).unwrap(),
            flate2::Compression::default(),
        );
        let mut archive = tar::Builder::new(writer);
        for name in ["xcmd", "xcmd"] {
            let mut header = tar::Header::new_gnu();
            header.set_size(6);
            header.set_mode(0o755);
            header.set_cksum();
            archive
                .append_data(&mut header, format!("{root}/{name}"), &b"binary"[..])
                .unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
        assert!(extract(dir.path(), &asset).is_err());
    }

    #[test]
    fn catalogs_list_the_packages_of_their_version() {
        let text = r#"{"catalog":1,"version":"1.2.0","packages":[
            {"id":"sftp","name":"SFTP","description":"Files on SSH servers","version":"1.2.0","contributes":[
                {"type":"executable","id":"files","roles":["filesystem"],"name":"SFTP"}],"assets":{}},
            {"id":"bare","contributes":[
                {"type":"executable","id":"zip","roles":["container"],"match":{"extensions":["zip"],"signatures":[{"bytes":"504b0304"}]}}]}]}"#;
        let entries = parse_catalog(text, "1.2.0").unwrap();
        assert_eq!((entries[0].id.as_str(), entries[0].name.as_str(), entries[0].description.as_str()), ("sftp", "SFTP", "Files on SSH servers"));
        assert!(entries[0].adds_file_system("sftp.files"));
        assert!(!entries[0].adds_file_system("bare.zip") && !entries[1].adds_file_system("bare.zip"), "not a file system");
        assert!(entries[1].opens("a.ZIP", None), "by its name");
        assert!(entries[1].opens("a.bin", Some(b"PK\x03\x04rest")), "by its content");
        assert!(!entries[1].opens("a.zip", Some(b"other")), "content says no");
        assert!(!entries[0].opens("a.zip", None));
        assert_eq!(entries[1].name, "bare", "named by its id when it has no name");
        assert!(parse_catalog(text, "1.3.0").is_err(), "another version's");
        assert!(parse_catalog(&text.replace("\"bare\"", "\"../x\""), "1.2.0").is_err());
        assert!(parse_catalog(&text.replace("\"catalog\":1", "\"catalog\":2"), "1.2.0").is_err());
    }

    #[test]
    fn checks_channels_versions_and_metadata() {
        let release =
            parse_release(&metadata(Channel::Release, "1.2.0"), Channel::Release).unwrap();
        assert!(newer(&release, Some(Channel::Release), Some("1.1")));
        assert!(!newer(&release, Some(Channel::Release), Some("1.3")));
        assert!(newer(
            &release,
            Some(Channel::Prerelease),
            Some("20990101-000000")
        ));
        let pre = parse_release(
            &metadata(Channel::Prerelease, "20261129-010000"),
            Channel::Prerelease,
        )
        .unwrap();
        assert!(newer(
            &pre,
            Some(Channel::Prerelease),
            Some("20261129-000000")
        ));
        assert!(!newer(
            &pre,
            Some(Channel::Prerelease),
            Some("20261129-020000")
        ));
        assert!(newer(&pre, None, None));
        assert!(parse_release(&metadata(Channel::Release, "1.2.0"), Channel::Prerelease).is_err());
        assert!(parse_release(
            &metadata(Channel::Release, "1.2.0").replace("sha256:", "sha1:"),
            Channel::Release
        )
        .is_err());
        assert!(parse_release(
            &metadata(Channel::Release, "1.2.0")
                .replace("https://github.com/", "https://example.com/"),
            Channel::Release
        )
        .is_err());
    }

    #[test]
    fn automatic_restart_requires_opt_in_and_still_checks_staged_files() {
        for automatic in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join(binary("xcmd"));
            fs::write(&exe, b"app").unwrap();
            let mut updater = Updater::disabled();
            updater.enabled = true;
            updater.exe = exe.clone();
            updater.config.insert("checked".into(), (now() as i64).into());
            let (id, _) = updater.begin_download("xcmd-1.2.0.zip".into());
            updater.tx.send(Event::Downloaded(id, Ok(Box::new(Prepared {
                dir: tempfile::tempdir().unwrap(),
                release: parse_release(&metadata(Channel::Release, "1.2.0"), Channel::Release).unwrap(),
                conflicts: Vec::new(),
                legacy: Vec::new(),
                packages: Vec::new(),
                before: BTreeMap::new(),
                after: BTreeMap::new(),
            })))).unwrap();
            let ctx = egui::Context::default();
            let output = ctx.run_ui(egui::RawInput::default(), |_| updater.poll(&ctx, automatic));
            assert!(!output.viewport_output.values().any(|viewport| viewport.commands.contains(&egui::ViewportCommand::Close)));
            output.drop_without_applying_deltas();
            assert!(updater.downloaded());
            assert!(!updater.busy);
            if automatic {
                assert!(updater.status.starts_with("Cannot install update: "), "{}", updater.status);
                assert!(updater.status.contains("changed after the download"), "{}", updater.status);
            } else {
                assert_eq!(updater.status, "Update downloaded and verified. Restart when ready.");
            }
            assert_eq!(fs::read(&exe).unwrap(), b"app");
            let status = updater.status.clone();
            updater.poll(&ctx, true);
            assert_eq!(updater.status, status, "automatic restarts are only attempted when a download completes");
        }
    }

    #[test]
    fn automatic_restart_is_not_attempted_after_download_failure() {
        let mut updater = Updater::disabled();
        updater.enabled = true;
        updater.config.insert("checked".into(), (now() as i64).into());
        let (id, _) = updater.begin_download("xcmd-1.2.0.zip".into());
        updater.tx.send(Event::Downloaded(id, Err("digest mismatch".into()))).unwrap();
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |_| updater.poll(&ctx, true));
        assert!(!output.viewport_output.values().any(|viewport| viewport.commands.contains(&egui::ViewportCommand::Close)));
        output.drop_without_applying_deltas();
        assert!(!updater.downloaded());
        assert_eq!(updater.status, "Update download failed: digest mismatch");
    }

    #[test]
    fn a_replaced_update_file_is_forgotten_and_checked_again() {
        let mut updater = Updater::disabled();
        updater.config.insert("checked".into(), (now() as i64).into());
        updater.config.insert("release".into(), "{}".into());
        updater.release = Some(Release {
            channel: Channel::Prerelease,
            name: "xcmd-1.2.0-x.zip".into(),
            digest: "0".repeat(64),
            url: String::new(),
            size: None,
            packages: Vec::new(),
            catalog: None,
        });
        updater.forget_release();
        assert!(!updater.available());
        assert!(updater.failure.is_none());
        assert!(updater.config.get("release").is_none());
        assert_eq!(check_wait(updater.last_checked().unwrap_or(0), now()), 0);
    }

    #[test]
    fn cancelled_download_frees_the_ui_and_its_late_result_is_ignored() {
        let mut updater = Updater::disabled();
        updater.enabled = true;
        updater.config.insert("checked".into(), (now() as i64).into());
        assert!(!updater.cancel_download(), "nothing to cancel");
        let (first, progress) = updater.begin_download("xcmd-1.2.0.zip".into());
        progress.received.store(1024, Ordering::Relaxed);
        let task = updater.download_task().unwrap();
        assert_eq!((task.received, task.total, task.verifying), (1024, None, false));
        assert!(updater.cancel_download());
        assert!(progress.cancel.load(Ordering::Acquire), "the thread is told to stop");
        assert!(!updater.busy);
        assert!(updater.download_task().is_none());
        assert_eq!(updater.status, "Update download cancelled");

        // A new download starts before the first thread notices.
        let (second, _) = updater.begin_download("xcmd-1.2.0.zip".into());
        assert_ne!(first, second);
        updater.tx.send(Event::Downloaded(first, Err(CANCELLED.into()))).unwrap();
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |_| updater.poll(&ctx, false));
        output.drop_without_applying_deltas();
        assert!(updater.busy, "the late result does not end the new download");
        assert!(updater.download_task().is_some());
        assert_eq!(updater.status, "Downloading and verifying the update…");
    }

    #[test]
    fn checks_are_scheduled_after_24_hours() {
        assert_eq!(check_wait(100, 100), INTERVAL);
        assert_eq!(check_wait(100, 100 + INTERVAL - 1), 1);
        assert_eq!(check_wait(100, 100 + INTERVAL), 0);
        assert_eq!(check_wait(100, 99), INTERVAL);
    }

    #[test]
    fn the_plugins_earlier_releases_shipped_have_packages() {
        // An update replaces each plugin xcmd used to ship with the package
        // in packages/ that holds the same executable.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("packages");
        for (plugin, package) in LEGACY {
            let Some(package) = package else { continue };
            let text = fs::read_to_string(root.join(package).join("plugin.json")).unwrap();
            let manifest = xcmd_protocol::manifest::Manifest::parse(&text).unwrap();
            let holds = manifest.contributions.iter().any(|c| matches!(&c.kind,
                xcmd_protocol::manifest::Kind::Executable(e) if e.path == format!("bin/{plugin}")));
            assert!(holds, "{package} holds {plugin}");
        }
    }

    #[test]
    fn recognizes_only_unchanged_bundled_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join(binary("xcmd"));
        let plugin = binary("xcmd-plugin-sftp");
        fs::write(&exe, b"app").unwrap();
        let app_hash = file_state(&exe).unwrap();
        fs::write(dir.path().join(&plugin), b"original").unwrap();
        let first = snapshot(&exe, &app_hash).unwrap();
        assert_eq!(first.conflicts, vec![plugin.clone()], "without a marker, not ours");
        assert!(first.migrating.is_empty(), "nor an installation from before packages");

        let digest = hash_file(&dir.path().join(&plugin)).unwrap();
        fs::write(
            dir.path().join(".xcmd-release"),
            format!("prerelease\nasset\n{plugin} sha256:{digest}\n"),
        )
        .unwrap();
        let unchanged = snapshot(&exe, &app_hash).unwrap();
        assert!(unchanged.conflicts.is_empty());
        assert_eq!(unchanged.legacy, vec![plugin.clone()], "removed by the update");
        assert_eq!(unchanged.migrating, HashSet::from(["archives", "sftp"]), "the packages that replace them");
        fs::write(dir.path().join(&plugin), b"custom").unwrap();
        let custom = snapshot(&exe, &app_hash).unwrap();
        assert_eq!(custom.conflicts, vec![plugin]);
        assert!(custom.legacy.is_empty());
        assert!(custom.migrating.contains("sftp"));
    }

    #[test]
    fn replacement_rolls_back_after_a_later_failure() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(".xcmd-update-test");
        fs::create_dir(&stage).unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let source = stage.join("new");
        fs::write(&first, b"old first").unwrap();
        fs::write(&second, b"old second").unwrap();
        fs::write(&source, b"new first").unwrap();
        let entries = vec![
            PlanEntry {
                source: source.clone(),
                destination: first.clone(),
                before: file_state(&first).unwrap(),
                after: file_state(&source).unwrap(),
            },
            PlanEntry {
                source: stage.join("missing"),
                destination: second.clone(),
                before: file_state(&second).unwrap(),
                after: "unused".into(),
            },
        ];
        let error = replace_files(&stage, &entries).unwrap_err();
        assert!(error.contains("Previous files were restored"), "{error}");
        assert_eq!(fs::read(first).unwrap(), b"old first");
        assert_eq!(fs::read(second).unwrap(), b"old second");
    }

    #[test]
    fn refuses_changed_or_unexpected_update_files() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(".xcmd-update-test");
        fs::create_dir(&stage).unwrap();
        let exe = dir.path().join(binary("xcmd"));
        fs::write(&exe, b"old").unwrap();
        fs::write(stage.join("xcmd"), b"new").unwrap();
        fs::write(stage.join("release-marker"), b"marker").unwrap();
        let entry = |source: &str, before: &str, after: String| {
            toml::Value::Table(toml::Table::from_iter([
                ("source".into(), source.into()),
                ("before".into(), before.into()),
                ("after".into(), after.into()),
            ]))
        };
        let entries = vec![
            entry(
                "xcmd",
                &file_state(&exe).unwrap(),
                file_state(&stage.join("xcmd")).unwrap(),
            ),
            entry(
                "release-marker",
                "missing",
                file_state(&stage.join("release-marker")).unwrap(),
            ),
        ];
        fs::write(
            stage.join("manifest.toml"),
            toml::to_string(&toml::Table::from_iter([("files".into(), entries.clone().into())])).unwrap(),
        )
        .unwrap();
        let write_plan = |entries: Vec<toml::Value>| {
            fs::write(
                stage.join("manifest.toml"),
                toml::to_string(&toml::Table::from_iter([("files".into(), entries.into())])).unwrap(),
            )
            .unwrap()
        };
        assert!(plan(&stage, &exe, None).is_ok());

        // A plugin an earlier release put there is removed, never installed.
        let legacy = dir.path().join(binary("xcmd-plugin-zip"));
        fs::write(&legacy, b"bundled").unwrap();
        let mut removing = entries.clone();
        removing.push(entry(&binary("xcmd-plugin-zip"), &file_state(&legacy).unwrap(), "missing".into()));
        write_plan(removing.clone());
        let (planned, switches) = plan(&stage, &exe, None).unwrap();
        assert!(switches.is_empty());
        let mut installing = entries.clone();
        installing.push(entry(&binary("xcmd-plugin-zip"), &file_state(&legacy).unwrap(), file_state(&stage.join("xcmd")).unwrap()));
        write_plan(installing);
        assert!(plan(&stage, &exe, None).is_err());
        let mut unknown = entries.clone();
        unknown.push(entry(&binary("xcmd-plugin-other"), "missing", "missing".into()));
        write_plan(unknown);
        assert!(plan(&stage, &exe, None).is_err());

        // Packages in the plan need a plugin folder.
        let mut with_packages = toml::Table::from_iter([("files".into(), toml::Value::Array(removing.clone()))]);
        with_packages.insert("packages".into(), toml::Value::Array(vec![toml::Value::Table(toml::Table::from_iter([
            ("id".into(), "sftp".into()), ("version".into(), "2.0".into()), ("staged".into(), "/x/.xcmd-update-1".into()),
        ]))]));
        fs::write(stage.join("manifest.toml"), toml::to_string(&with_packages).unwrap()).unwrap();
        assert!(plan(&stage, &exe, None).is_err());

        replace_files(&stage, &planned).unwrap();
        assert!(!legacy.exists(), "removed");
        assert_eq!(fs::read(&exe).unwrap(), b"new");

        write_plan(entries.clone());
        assert!(plan(&stage, &exe, None).is_err(), "xcmd changed since the plan");
        fs::write(stage.join("xcmd"), b"tampered").unwrap();
        assert!(plan(&stage, &exe, None).is_err());
    }

    #[test]
    fn helper_process_fixture() {
        if let (Some(stage), Some(exe)) = (
            std::env::var_os("XCMD_TEST_UPDATE_STAGE"),
            std::env::var_os("XCMD_TEST_UPDATE_EXE"),
        ) {
            helper(Path::new(&stage), Path::new(&exe), true).unwrap();
        }
    }

    #[test]
    fn helper_waits_for_parent_before_replacing() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(".xcmd-update-test");
        fs::create_dir(&stage).unwrap();
        let exe = dir.path().join(binary("xcmd"));
        fs::write(&exe, b"old executable").unwrap();
        #[cfg(windows)]
        fs::copy(
            PathBuf::from(std::env::var_os("COMSPEC").expect("COMSPEC")),
            stage.join("xcmd"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let runnable = stage.join("xcmd");
            fs::write(&runnable, b"#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&runnable, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(stage.join("release-marker"), b"marker").unwrap();
        let entry = |source: &str, before: &str| {
            toml::Value::Table(toml::Table::from_iter([
                ("source".into(), source.into()),
                ("before".into(), before.into()),
                (
                    "after".into(),
                    file_state(&stage.join(source)).unwrap().into(),
                ),
            ]))
        };
        let entries = vec![
            entry("xcmd", &file_state(&exe).unwrap()),
            entry("release-marker", "missing"),
        ];
        fs::write(
            stage.join("manifest.toml"),
            toml::to_string(&toml::Table::from_iter([("files".into(), entries.into())])).unwrap(),
        )
        .unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "updater::tests::helper_process_fixture",
                "--nocapture",
            ])
            .env("XCMD_TEST_UPDATE_STAGE", &stage)
            .env("XCMD_TEST_UPDATE_EXE", &exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(fs::read(&exe).unwrap(), b"old executable");
        drop(child.stdin.take());
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "update helper did not exit"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            hash_file(&exe).unwrap(),
            hash_file(&stage.join("xcmd")).unwrap()
        );
        assert_eq!(
            fs::read(dir.path().join(".xcmd-release")).unwrap(),
            b"marker"
        );
    }
}
